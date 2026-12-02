//! Dispatched tasks and their state transitions.

use super::*;
use crate::ipc_error::codes;

/// Which session end of a task a listing is narrowed to
/// ([`Store::list_tasks`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TaskEnd {
    /// Every task.
    #[default]
    Any,
    /// Tasks this session dispatched.
    Requester(i64),
    /// Tasks this session was given to do (its worker).
    Worker(i64),
    /// Tasks this session dispatched OR works on: "mine".
    Either(i64),
}

impl Store {
    /// Create a task in state `queued`. Returns the row. Emits `task_updated`.
    pub fn insert_task(
        &self,
        requester_session_id: Option<i64>,
        worker_session_id: Option<i64>,
        prompt: &str,
        nonce: &str,
    ) -> Result<TaskRow, crate::ipc_error::IpcError> {
        self.conn.execute(
            "INSERT INTO tasks (requester_session_id, worker_session_id, prompt, state, \
                                    created_at, nonce) \
                 VALUES (?1, ?2, ?3, 'queued', ?4, ?5)",
            rusqlite::params![
                requester_session_id,
                worker_session_id,
                prompt,
                now_unix(),
                nonce
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        let row = self.fetch_task(id)?.ok_or_else(|| {
            crate::ipc_error::IpcError::new(codes::E_INTERNAL, "task vanished after insert")
        })?;
        self.bus.task_updated(&row);
        Ok(row)
    }

    pub fn get_task(&self, id: i64) -> Result<Option<TaskRow>, crate::ipc_error::IpcError> {
        self.fetch_task(id)
    }

    fn fetch_task(&self, id: i64) -> Result<Option<TaskRow>, crate::ipc_error::IpcError> {
        self.conn
            .query_row(
                &format!("SELECT {TASK_COLUMNS} FROM tasks WHERE id = ?1"),
                rusqlite::params![id],
                map_task_row,
            )
            .optional()
            .map_err(crate::ipc_error::IpcError::from)
    }

    /// Tasks newest-first, optionally narrowed by one session end (see
    /// [`TaskEnd`]) and/or state, capped at `limit`.
    ///
    /// `host` scopes the result for a per-host caller IN SQL: only tasks
    /// whose requester or worker session lives on that host.
    pub fn list_tasks(
        &self,
        end: TaskEnd,
        state: Option<&str>,
        host: Option<&str>,
        limit: i64,
    ) -> Result<Vec<TaskRow>, crate::ipc_error::IpcError> {
        self.list_tasks_page(end, state, host, limit, 0)
    }

    /// [`Self::list_tasks`] after skipping the `offset` newest: for a
    /// caller that filters the rows afterwards and reads on.
    pub fn list_tasks_page(
        &self,
        end: TaskEnd,
        state: Option<&str>,
        host: Option<&str>,
        limit: i64,
        offset: i64,
    ) -> Result<Vec<TaskRow>, crate::ipc_error::IpcError> {
        let (requester, worker, either) = match end {
            TaskEnd::Any => (None, None, None),
            TaskEnd::Requester(id) => (Some(id), None, None),
            TaskEnd::Worker(id) => (None, Some(id), None),
            TaskEnd::Either(id) => (None, None, Some(id)),
        };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {cols} FROM tasks t \
                 LEFT JOIN sessions r ON r.id = t.requester_session_id \
                 LEFT JOIN sessions w ON w.id = t.worker_session_id \
                 WHERE (?1 IS NULL OR t.requester_session_id = ?1) \
                   AND (?5 IS NULL OR t.worker_session_id = ?5) \
                   AND (?6 IS NULL OR t.requester_session_id = ?6 \
                        OR t.worker_session_id = ?6) \
                   AND (?2 IS NULL OR t.state = ?2) \
                   AND (?3 IS NULL OR r.host_alias = ?3 OR w.host_alias = ?3) \
                 ORDER BY t.created_at DESC, t.id DESC LIMIT ?4 OFFSET ?7",
            cols = task_columns_t()
        ))?;
        let rows = stmt.query_map(
            rusqlite::params![requester, state, host, limit, worker, either, offset],
            map_task_row,
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Every `queued` / `running` task (oldest first), for the liveness sweep.
    pub fn open_tasks(&self) -> Result<Vec<TaskRow>, crate::ipc_error::IpcError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TASK_COLUMNS} FROM tasks WHERE state IN ('queued','running') \
                 ORDER BY created_at ASC, id ASC"
        ))?;
        let rows = stmt.query_map([], map_task_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Remember the worker's Claude conversation id for a task.
    pub fn set_task_worker_claude_id(
        &self,
        id: i64,
        claude_session_id: &str,
    ) -> Result<(), crate::ipc_error::IpcError> {
        self.conn.execute(
            "UPDATE tasks SET worker_claude_session_id = ?1 WHERE id = ?2",
            rusqlite::params![claude_session_id, id],
        )?;
        Ok(())
    }

    /// Mark a task as an attempt at a work item (`work_link { run }`,
    /// migration 110): its item, attempt number and role. Emits
    /// `task_updated`.
    pub fn set_task_run(
        &self,
        id: i64,
        work_item_id: i64,
        attempt: i64,
        role: &str,
    ) -> Result<Option<TaskRow>, crate::ipc_error::IpcError> {
        self.conn.execute(
            "UPDATE tasks SET work_item_id = ?1, attempt = ?2, role = ?3 WHERE id = ?4",
            rusqlite::params![work_item_id, attempt, role, id],
        )?;
        self.emit_task(id)
    }

    /// The open (`queued` / `running`) attempt at `work_item_id` in `role`,
    /// newest first: a second `run` returns it instead of starting another.
    pub fn open_task_for_item(
        &self,
        work_item_id: i64,
        role: &str,
    ) -> Result<Option<TaskRow>, crate::ipc_error::IpcError> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {TASK_COLUMNS} FROM tasks \
                     WHERE work_item_id = ?1 AND role = ?2 AND state IN ('queued','running') \
                     ORDER BY created_at DESC, id DESC LIMIT 1"
                ),
                rusqlite::params![work_item_id, role],
                map_task_row,
            )
            .optional()
            .map_err(crate::ipc_error::IpcError::from)
    }

    /// The number the next attempt at `work_item_id` in `role` takes: one
    /// past the highest so far, `1` for the first.
    pub fn next_task_attempt(
        &self,
        work_item_id: i64,
        role: &str,
    ) -> Result<i64, crate::ipc_error::IpcError> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(MAX(attempt), 0) + 1 FROM tasks \
             WHERE work_item_id = ?1 AND role = ?2",
            rusqlite::params![work_item_id, role],
            |r| r.get(0),
        )?)
    }

    /// Every attempt at `work_item_id`, newest first.
    pub fn tasks_for_item(
        &self,
        work_item_id: i64,
    ) -> Result<Vec<TaskRow>, crate::ipc_error::IpcError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TASK_COLUMNS} FROM tasks WHERE work_item_id = ?1 \
                 ORDER BY created_at DESC, id DESC"
        ))?;
        let rows = stmt.query_map(rusqlite::params![work_item_id], map_task_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The `queued` / `running` tasks a worker session is executing (oldest
    /// first — the marker scan resolves them in dispatch order).
    ///
    /// Reuse-safe since migration 101 (multi-user M1, T9d): `sessions.id` is
    /// recycled, and this bound a dead session's open tasks to whoever next
    /// held its rowid — so the Stop hook scanned a stranger's transcript for
    /// another person's task markers (`service::tasks::handle_stop_for_
    /// worker`). The trigger NULLs `worker_session_id` on delete, so a new
    /// session under a recycled id matches nothing here.
    pub fn open_tasks_for_worker(
        &self,
        worker_session_id: i64,
    ) -> Result<Vec<TaskRow>, crate::ipc_error::IpcError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {TASK_COLUMNS} FROM tasks \
                 WHERE worker_session_id = ?1 AND state IN ('queued','running') \
                 ORDER BY created_at ASC, id ASC"
        ))?;
        let rows = stmt.query_map(rusqlite::params![worker_session_id], map_task_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// A moved session's open tasks follow it to its new row: the ones it
    /// works on and the ones it waits on. Answers the task ids moved for each
    /// role, so a move that fails at the kill can put exactly those back.
    /// Both roles move in one savepoint, so a failure moves neither (and no
    /// id is lost to the caller), and each moved task emits `task_updated`:
    /// the task lists hold the old session id otherwise.
    pub fn repoint_open_tasks(
        &self,
        from: i64,
        to: i64,
    ) -> Result<(Vec<i64>, Vec<i64>), crate::ipc_error::IpcError> {
        let (worker, requester) = self.in_savepoint(
            "repoint_open_tasks",
            |conn| -> Result<(Vec<i64>, Vec<i64>), crate::ipc_error::IpcError> {
                let moved = |col: &str| -> Result<Vec<i64>, crate::ipc_error::IpcError> {
                    let mut stmt = conn.prepare(&format!(
                        "UPDATE tasks SET {col} = ?2 \
                         WHERE {col} = ?1 AND state IN ('queued','running') RETURNING id"
                    ))?;
                    let ids = stmt.query_map(rusqlite::params![from, to], |r| r.get(0))?;
                    Ok(ids.collect::<rusqlite::Result<Vec<i64>>>()?)
                };
                Ok((moved("worker_session_id")?, moved("requester_session_id")?))
            },
        )?;
        self.emit_tasks(worker.iter().chain(&requester));
        Ok((worker, requester))
    }

    /// The tasks `worker_session_id` still works on or worked on, whatever
    /// their state: after [`Self::repoint_open_tasks`], the ones a move left
    /// on the source.
    pub fn worker_task_ids(
        &self,
        worker_session_id: i64,
    ) -> Result<Vec<i64>, crate::ipc_error::IpcError> {
        let mut stmt = self
            .conn
            .prepare("SELECT id FROM tasks WHERE worker_session_id = ?1 ORDER BY id")?;
        let ids = stmt.query_map([worker_session_id], |r| r.get(0))?;
        Ok(ids.collect::<rusqlite::Result<Vec<i64>>>()?)
    }

    /// After a move killed its source: the spend migration 227's trigger
    /// wrote onto the source's `left` tasks (the ones not re-pointed) is
    /// dropped for each mission that one of the `repointed` tasks is on,
    /// since the whole of it was carried to the target row, which that task
    /// names and the mission reads live. Left on, the mission would count
    /// it twice (review w16-1). Tasks on no mission keep theirs. Answers
    /// how many tasks were cleared.
    pub fn drop_moved_worker_spend(
        &self,
        left: &[i64],
        repointed: &[i64],
    ) -> Result<usize, crate::ipc_error::IpcError> {
        if left.is_empty() || repointed.is_empty() {
            return Ok(0);
        }
        let ids = |v: &[i64]| serde_json::to_string(v).unwrap_or_else(|_| "[]".into());
        Ok(self.conn.execute(
            "UPDATE tasks SET worker_spent_micros = 0 \
              WHERE id IN (SELECT value FROM json_each(?1)) \
                AND worker_session_id IS NULL \
                AND worker_spent_micros IS NOT NULL \
                AND (SELECT i.orchestration_project_id FROM work_items i \
                      WHERE i.id = tasks.work_item_id) IN \
                    (SELECT i.orchestration_project_id FROM tasks t \
                       JOIN work_items i ON i.id = t.work_item_id \
                      WHERE t.id IN (SELECT value FROM json_each(?2)) \
                        AND i.orchestration_project_id IS NOT NULL)",
            rusqlite::params![ids(left), ids(repointed)],
        )?)
    }

    /// Undo [`Self::repoint_open_tasks`] for the given tasks, in one
    /// savepoint; emits `task_updated` for each.
    pub fn restore_task_sessions(
        &self,
        worker: &[i64],
        requester: &[i64],
        to: i64,
    ) -> Result<(), crate::ipc_error::IpcError> {
        self.in_savepoint(
            "restore_task_sessions",
            |conn| -> Result<(), crate::ipc_error::IpcError> {
                for (col, ids) in [
                    ("worker_session_id", worker),
                    ("requester_session_id", requester),
                ] {
                    let mut stmt =
                        conn.prepare(&format!("UPDATE tasks SET {col} = ?1 WHERE id = ?2"))?;
                    for id in ids {
                        stmt.execute(rusqlite::params![to, id])?;
                    }
                }
                Ok(())
            },
        )?;
        self.emit_tasks(worker.iter().chain(requester));
        Ok(())
    }

    /// `task_updated` for each id, once each, after the write committed. A
    /// failed read only loses the event (logged): the write stands.
    fn emit_tasks<'a>(&self, ids: impl Iterator<Item = &'a i64>) {
        let mut seen = std::collections::BTreeSet::new();
        for &id in ids {
            if seen.insert(id) {
                if let Err(e) = self.emit_task(id) {
                    tracing::warn!(task_id = id, error = %e.message, "emitting task_updated failed");
                }
            }
        }
    }

    /// `queued → running`; stamps `started_at`. A no-op (returns the current
    /// row) for any other state.
    pub fn mark_task_running(
        &self,
        id: i64,
    ) -> Result<Option<TaskRow>, crate::ipc_error::IpcError> {
        self.conn.execute(
            "UPDATE tasks SET state = 'running', started_at = ?1 \
                 WHERE id = ?2 AND state = 'queued'",
            rusqlite::params![now_unix(), id],
        )?;
        self.emit_task(id)
    }

    /// Move a task to a terminal state (`done` / `failed` / `cancelled`),
    /// storing `result` / `error` and stamping `finished_at`. Only an open
    /// (`queued` / `running`) task transitions — a terminal task is never
    /// rewritten, so a late marker scan cannot resurrect a cancelled task.
    /// Returns the row and whether THIS call performed the transition.
    pub fn finish_task(
        &self,
        id: i64,
        state: &str,
        result: Option<&str>,
        error: Option<&str>,
    ) -> Result<(Option<TaskRow>, bool), crate::ipc_error::IpcError> {
        if !TASK_TERMINAL_STATES.contains(&state) {
            return Err(crate::ipc_error::IpcError::new(
                codes::E_INVALID,
                format!("{state} is not a terminal task state"),
            ));
        }
        let changed = self.conn.execute(
            "UPDATE tasks SET state = ?1, result = ?2, error = ?3, finished_at = ?4 \
                 WHERE id = ?5 AND state IN ('queued','running')",
            rusqlite::params![state, result, error, now_unix(), id],
        )?;
        let row = if changed > 0 {
            // The transition is committed: a failed emit must not turn it
            // into an error the caller reads as "nothing happened" (review
            // w35-6), or what follows a finish is skipped and never retried.
            match self.emit_task(id) {
                Ok(row) => row,
                Err(e) => {
                    tracing::warn!(task_id = id, error = %e.message, "[tasks] finished, but the row event was not emitted");
                    self.fetch_task(id)?
                }
            }
        } else {
            self.fetch_task(id)?
        };
        Ok((row, changed > 0))
    }

    fn emit_task(&self, id: i64) -> Result<Option<TaskRow>, crate::ipc_error::IpcError> {
        let row = self.fetch_task(id)?;
        if let Some(ref r) = row {
            self.bus.task_updated(r);
        }
        Ok(row)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A move carries the open tasks the session works on and waits on;
    /// finished ones stay as history, and the undo puts back exactly those.
    #[test]
    fn open_tasks_follow_a_moved_session_and_come_back_on_undo() {
        let s = Store::open_in_memory().unwrap();
        let work = s.insert_task(Some(9), Some(2), "w", "n1").unwrap();
        let wait = s.insert_task(Some(2), Some(9), "r", "n2").unwrap();
        let done = s.insert_task(Some(9), Some(2), "d", "n3").unwrap();
        s.finish_task(done.id, "done", Some("ok"), None).unwrap();
        let (w, r) = s.repoint_open_tasks(2, 7).unwrap();
        assert_eq!((w, r), (vec![work.id], vec![wait.id]));
        assert_eq!(
            s.get_task(work.id).unwrap().unwrap().worker_session_id,
            Some(7)
        );
        assert_eq!(
            s.get_task(wait.id).unwrap().unwrap().requester_session_id,
            Some(7)
        );
        assert_eq!(
            s.get_task(done.id).unwrap().unwrap().worker_session_id,
            Some(2)
        );
        s.restore_task_sessions(&[work.id], &[wait.id], 2).unwrap();
        assert_eq!(
            s.get_task(work.id).unwrap().unwrap().worker_session_id,
            Some(2)
        );
        assert_eq!(
            s.get_task(wait.id).unwrap().unwrap().requester_session_id,
            Some(2)
        );
    }

    /// The re-point and its undo tell the task lists: one `task:updated`
    /// per moved task, carrying the new session id.
    #[test]
    fn repointing_open_tasks_emits_task_updated_for_each_moved_task() {
        let bus = std::sync::Arc::new(crate::events::RecordingEventBus::new());
        let s = Store::open_with_bus_in_memory(bus.clone()).unwrap();
        let work = s.insert_task(Some(9), Some(2), "w", "n1").unwrap();
        let wait = s.insert_task(Some(2), Some(9), "r", "n2").unwrap();
        let both = s.insert_task(Some(2), Some(2), "self", "n3").unwrap();
        bus.take();
        let (w, r) = s.repoint_open_tasks(2, 7).unwrap();
        let mut ev = bus.take();
        ev.sort();
        let mut want = vec![
            format!("task:updated:{}:queued", work.id),
            format!("task:updated:{}:queued", wait.id),
            format!("task:updated:{}:queued", both.id),
        ];
        want.sort();
        assert_eq!(ev, want);
        s.restore_task_sessions(&w, &r, 2).unwrap();
        let mut ev = bus.take();
        ev.sort();
        assert_eq!(ev, want);
        assert_eq!(
            s.get_task(both.id).unwrap().unwrap().requester_session_id,
            Some(2)
        );
    }

    #[test]
    fn tasks_crud_and_terminal_transitions() {
        let s = Store::open_in_memory().unwrap();
        let t = s
            .insert_task(Some(1), Some(2), "do it", "abcd1234")
            .unwrap();
        assert_eq!((t.state.as_str(), t.nonce.as_str()), ("queued", "abcd1234"));
        assert_eq!(s.get_task(t.id).unwrap().unwrap(), t);
        assert!(s.get_task(999).unwrap().is_none());
        let t2 = s.insert_task(None, Some(2), "later", "ffff0000").unwrap();
        // Listing: newest first, filters.
        let all = s.list_tasks(TaskEnd::Any, None, None, 50).unwrap();
        assert_eq!(
            all.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![t2.id, t.id]
        );
        assert_eq!(
            s.list_tasks(TaskEnd::Requester(1), None, None, 50)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            s.list_tasks(TaskEnd::Any, Some("queued"), None, 1)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(s.open_tasks_for_worker(2).unwrap().len(), 2);
        // running stamps started_at once.
        let r = s.mark_task_running(t.id).unwrap().unwrap();
        assert!(r.started_at.is_some());
        assert_eq!(s.mark_task_running(t.id).unwrap().unwrap(), r);
        // A non-terminal state is refused; a terminal one flips once.
        assert_eq!(
            s.finish_task(t.id, "running", None, None).unwrap_err().code,
            "E_INVALID"
        );
        let (row, changed) = s.finish_task(t.id, "done", Some("ok"), None).unwrap();
        assert!(changed);
        let row = row.unwrap();
        assert_eq!(
            (row.state.as_str(), row.result.as_deref()),
            ("done", Some("ok"))
        );
        assert!(row.finished_at.is_some());
        let (row, changed) = s
            .finish_task(t.id, "cancelled", None, Some("late"))
            .unwrap();
        assert!(!changed, "terminal tasks are never rewritten");
        assert_eq!(row.unwrap().state, "done");
        assert_eq!(s.open_tasks_for_worker(2).unwrap().len(), 1);
        // The nonce never serialises to the wire.
        let json = serde_json::to_value(&t).unwrap();
        assert!(json.get("nonce").is_none());
        assert_eq!(json["state"], "queued");
    }

    #[test]
    fn list_tasks_scopes_by_host_in_sql() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_host("a").unwrap();
        s.upsert_host("b").unwrap();
        let ra = s
            .upsert_session("r", "a", None, None, 1, 1, "running", None)
            .unwrap();
        let wb = s
            .upsert_session("w", "b", None, None, 1, 1, "running", None)
            .unwrap();
        let rb = s
            .upsert_session("r2", "b", None, None, 1, 1, "running", None)
            .unwrap();
        let t1 = s.insert_task(Some(ra), Some(wb), "x", "n1").unwrap();
        let t2 = s.insert_task(Some(rb), Some(wb), "y", "n2").unwrap();
        let _orphan = s.insert_task(None, None, "z", "n3").unwrap();
        let ids = |h: Option<&str>| -> Vec<i64> {
            let mut v: Vec<i64> = s
                .list_tasks(TaskEnd::Any, None, h, 50)
                .unwrap()
                .iter()
                .map(|t| t.id)
                .collect();
            v.sort();
            v
        };
        assert_eq!(ids(Some("a")), vec![t1.id]);
        assert_eq!(ids(Some("b")), vec![t1.id, t2.id]);
        assert_eq!(ids(None).len(), 3);
        assert!(ids(Some("c")).is_empty());
    }

    #[test]
    fn transcript_path_and_task_worker_claude_id_round_trip() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_host("local").unwrap();
        let id = s
            .upsert_session("a", "local", None, None, 1, 1, "running", None)
            .unwrap();
        assert_eq!(s.session_transcript_path(id).unwrap(), None);
        s.set_claude_session_id(id, "uuid-a").unwrap();
        s.set_transcript_path_by_claude_id("uuid-a", "/h/.claude/projects/x/uuid-a.jsonl")
            .unwrap();
        assert_eq!(
            s.session_transcript_path(id).unwrap().as_deref(),
            Some("/h/.claude/projects/x/uuid-a.jsonl")
        );
        let t = s.insert_task(None, Some(id), "p", "n").unwrap();
        assert_eq!(t.worker_claude_session_id, None);
        s.set_task_worker_claude_id(t.id, "uuid-a").unwrap();
        let t = s.get_task(t.id).unwrap().unwrap();
        assert_eq!(t.worker_claude_session_id.as_deref(), Some("uuid-a"));
        assert_eq!(s.open_tasks().unwrap().len(), 1);
        assert!(serde_json::to_value(&t)
            .unwrap()
            .get("worker_claude_session_id")
            .is_none());
    }

    #[test]
    fn task_writes_emit_task_updated_events() {
        let bus = Arc::new(crate::events::RecordingEventBus::new());
        let s = Store::open_with_bus_in_memory(bus.clone()).unwrap();
        let t = s.insert_task(None, Some(1), "x", "n").unwrap();
        s.mark_task_running(t.id).unwrap();
        s.finish_task(t.id, "failed", None, Some("boom")).unwrap();
        s.finish_task(t.id, "done", None, None).unwrap();
        assert_eq!(
            bus.take(),
            vec![
                format!("task:updated:{}:queued", t.id),
                format!("task:updated:{}:running", t.id),
                format!("task:updated:{}:failed", t.id),
            ],
            "no event for the refused rewrite of a terminal task"
        );
    }
}

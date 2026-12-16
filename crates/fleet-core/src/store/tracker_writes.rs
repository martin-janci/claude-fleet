//! The write-back outbox (work graph M13.4e, decision D3 / D29; migration
//! 061).
//!
//! A row is a write fleet owes a tracker. [`Store::enqueue_tracker_write`]
//! is idempotent on `(tracker_id, op, item_key, url)`: the same PR seen
//! twice queues once, and a row that is `done` is never queued again. The
//! sync pass takes the due rows ([`Store::due_tracker_writes`]) and settles
//! each ([`Store::finish_tracker_write`], [`Store::retry_tracker_write`]);
//! after [`WRITE_MAX_ATTEMPTS`] a row stays `failed` and counts in
//! `fleet_health`. Settled rows go once they are older than the journal's
//! retention window: the GC sweep deletes them as
//! [`RetentionTable::TrackerWrites`](super::RetentionTable::TrackerWrites)
//! (`store::work_retention`), so `work_admin { status }` reports the
//! outbox with the other swept tables.

use super::{now_unix, Store};
use crate::ipc_error::IpcError;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

/// A PR as a remote link on the item.
pub const WRITE_OP_PR_REMOTE_LINK: &str = "pr_remote_link";
/// A fleet comment posted to the item (migration 172): `url` is
/// [`comment_write_url`], `body` the text posted.
pub const WRITE_OP_COMMENT: &str = "comment";

/// A ticket created from a fleet task (owner decision 2026-10-11): `url`
/// is [`item_write_url`], `title` and `body` the ticket's title and
/// description, and `item_key` / `external_id` where it goes — the parent
/// ticket's key and id for a subtask (`external_id` set), else the
/// container (a Jira project key, an Asana project gid, or "" for the
/// Asana workspace; `external_id` NULL). Once sent, `remote_id` is the new
/// ticket's id and the task is that ticket ([`Store::promote_local_item`]).
pub const WRITE_OP_CREATE_ITEM: &str = "create_item";

/// A create write's `url`: which fleet task it promotes.
pub fn item_write_url(item_id: i64) -> String {
    format!("fleet-item:{item_id}")
}

/// A comment write's `url`: which fleet comment it posts, which keeps the
/// outbox's unique key meaningful (one post per comment per tracker).
pub fn comment_write_url(comment_id: i64) -> String {
    format!("fleet-comment:{comment_id}")
}

/// Attempts before a write is given up (`failed`).
/// Twelve: the doubling backoff (1 min … 6 h) then spans about 20 hours, so
/// a laptop offline for a train ride or a tracker down for an afternoon
/// does not give up every queued write (w32-2; five ended after ~15 min).
pub const WRITE_MAX_ATTEMPTS: i64 = 12;

/// One outbox row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackerWriteRow {
    pub id: i64,
    pub tracker_id: i64,
    pub item_key: String,
    pub op: String,
    pub url: String,
    pub title: String,
    pub link_id: Option<i64>,
    pub claude_session_id: Option<String>,
    pub session_org_id: Option<i64>,
    pub state: String,
    pub attempts: i64,
    pub last_error: Option<String>,
    pub next_at: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub done_at: Option<i64>,
    /// The text a `comment` write posts (migration 172).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// The item's tracker id, for a provider that addresses an item by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    /// The id the tracker gave what was written, once sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_id: Option<String>,
    /// Where the tracker shows it, when it said.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,
}

/// What [`Store::enqueue_tracker_write`] needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTrackerWrite<'a> {
    pub tracker_id: i64,
    pub item_key: &'a str,
    pub op: &'a str,
    pub url: &'a str,
    pub title: &'a str,
    pub link_id: Option<i64>,
    pub claude_session_id: Option<&'a str>,
    pub session_org_id: Option<i64>,
    /// A `comment` write's text.
    pub body: Option<&'a str>,
    /// The item's tracker id (see [`TrackerWriteRow::external_id`]).
    pub external_id: Option<&'a str>,
}

const COLUMNS: &str = "id, tracker_id, item_key, op, url, title, link_id, claude_session_id, \
     session_org_id, state, attempts, last_error, next_at, created_at, updated_at, done_at, \
     body, external_id, remote_id, remote_url";

fn map_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<TrackerWriteRow> {
    Ok(TrackerWriteRow {
        id: r.get(0)?,
        tracker_id: r.get(1)?,
        item_key: r.get(2)?,
        op: r.get(3)?,
        url: r.get(4)?,
        title: r.get(5)?,
        link_id: r.get(6)?,
        claude_session_id: r.get(7)?,
        session_org_id: r.get(8)?,
        state: r.get(9)?,
        attempts: r.get(10)?,
        last_error: r.get(11)?,
        next_at: r.get(12)?,
        created_at: r.get(13)?,
        updated_at: r.get(14)?,
        done_at: r.get(15)?,
        body: r.get(16)?,
        external_id: r.get(17)?,
        remote_id: r.get(18)?,
        remote_url: r.get(19)?,
    })
}

/// `tracker_writes.last_error` of a once-only write while it is being sent
/// ([`Store::mark_tracker_write_sending`]).
pub const WRITE_SENDING: &str = "sending";

/// An ended link's PR: `(link id, PR url, org, source)`.
pub type EndedPrLink = (i64, String, Option<i64>, String);

impl Store {
    /// Queue a write, due now. `true` when a row was added; `false` when the
    /// same write is already queued, done or given up.
    pub fn enqueue_tracker_write(&self, w: &NewTrackerWrite<'_>) -> Result<bool, IpcError> {
        let now = now_unix();
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO tracker_writes \
               (tracker_id, item_key, op, url, title, link_id, claude_session_id, \
                session_org_id, state, attempts, next_at, created_at, updated_at, body, \
                external_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'pending', 0, ?9, ?9, ?9, ?10, ?11)",
            rusqlite::params![
                w.tracker_id,
                w.item_key,
                w.op,
                w.url,
                w.title,
                w.link_id,
                w.claude_session_id,
                w.session_org_id,
                now,
                w.body,
                w.external_id
            ],
        )?;
        Ok(n > 0)
    }

    /// A tracker's pending writes that are due at `now`, oldest first.
    pub fn due_tracker_writes(
        &self,
        tracker_id: i64,
        now: i64,
        limit: usize,
    ) -> Result<Vec<TrackerWriteRow>, IpcError> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {COLUMNS} FROM tracker_writes \
             WHERE tracker_id = ?1 AND state = 'pending' AND next_at <= ?2 \
             ORDER BY next_at, id LIMIT ?3"
        ))?;
        let rows = stmt.query_map(rusqlite::params![tracker_id, now, limit as i64], map_row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// [`Self::due_tracker_writes`] of the ops in `ops` only: the drain asks
    /// for the ops whose setting is on, so rows queued under a setting that
    /// is off now cannot fill its batch and starve the rest (w07-2).
    pub fn due_tracker_writes_of(
        &self,
        tracker_id: i64,
        now: i64,
        ops: &[&str],
        limit: usize,
    ) -> Result<Vec<TrackerWriteRow>, IpcError> {
        if ops.is_empty() {
            return Ok(Vec::new());
        }
        let ops_json = serde_json::to_string(ops).unwrap_or_else(|_| "[]".into());
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {COLUMNS} FROM tracker_writes \
             WHERE tracker_id = ?1 AND state = 'pending' AND next_at <= ?2 \
               AND op IN (SELECT value FROM json_each(?4)) \
             ORDER BY next_at, id LIMIT ?3"
        ))?;
        let rows = stmt.query_map(
            rusqlite::params![tracker_id, now, limit as i64, ops_json],
            map_row,
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// One row by id.
    pub fn tracker_write(&self, id: i64) -> Result<Option<TrackerWriteRow>, IpcError> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM tracker_writes WHERE id = ?1"),
                [id],
                map_row,
            )
            .optional()?)
    }

    /// A write that is not idempotent (a comment, a new ticket) is about
    /// to go out: say so on its row first. A row found still saying it on a
    /// later pass was sent, or may have been, and its `done` was never
    /// stored (the hub stopped, the settle failed): it is not sent again
    /// (w35-2). `false` when the row is no longer pending.
    pub fn mark_tracker_write_sending(&self, id: i64) -> Result<bool, IpcError> {
        Ok(self.conn.execute(
            "UPDATE tracker_writes SET last_error = ?2, updated_at = ?3 \
             WHERE id = ?1 AND state = 'pending'",
            rusqlite::params![id, WRITE_SENDING, now_unix()],
        )? > 0)
    }

    /// The write landed.
    pub fn finish_tracker_write(&self, id: i64) -> Result<(), IpcError> {
        self.finish_tracker_write_as(id, None, None)
    }

    /// The write landed, as `remote_id` (the tracker's id for what was
    /// written: a comment's) shown at `remote_url`, when the tracker said.
    /// An id or URL past 512 characters is not kept.
    pub fn finish_tracker_write_as(
        &self,
        id: i64,
        remote_id: Option<&str>,
        remote_url: Option<&str>,
    ) -> Result<(), IpcError> {
        let now = now_unix();
        fn short(v: Option<&str>) -> Option<&str> {
            v.filter(|v| !v.is_empty() && v.len() <= 512)
        }
        self.conn.execute(
            "UPDATE tracker_writes SET state = 'done', attempts = attempts + 1, \
               last_error = NULL, done_at = ?2, updated_at = ?2, remote_id = ?3, \
               remote_url = ?4 \
             WHERE id = ?1 AND state = 'pending'",
            rusqlite::params![id, now, short(remote_id), short(remote_url)],
        )?;
        Ok(())
    }

    /// A comment or create write settled: the task it is about re-reads,
    /// so the comment's post state (or the promotion's) shows. Nothing for
    /// any other write.
    pub fn emit_comment_write(&self, url: &str) -> Result<(), IpcError> {
        if let Some(item) = url
            .strip_prefix("fleet-item:")
            .and_then(|n| n.parse::<i64>().ok())
        {
            if self.get_work_item(item)?.is_some() {
                self.emit_work_item(item, Default::default())?;
            }
            return Ok(());
        }
        let Some(id) = url
            .strip_prefix("fleet-comment:")
            .and_then(|n| n.parse::<i64>().ok())
        else {
            return Ok(());
        };
        let item: Option<i64> = self
            .conn
            .query_row(
                "SELECT item_id FROM work_item_comments WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(item) = item {
            self.emit_work_item(item, Default::default())?;
        }
        Ok(())
    }

    /// The tracker's ids of the comments fleet posted to `item_key` whose
    /// fleet comment is still live: what the tracker's own comment list
    /// leaves out, since fleet already shows each as its own. A comment
    /// deleted in fleet stays at the tracker, so it shows from there again.
    /// Matched by the fleet comment's task `item_id` too: a ticket whose key
    /// changed since (moved to another project or team) keeps its outbox
    /// rows under the old key (w39-3).
    pub fn posted_comment_ids(
        &self,
        tracker_id: i64,
        item_key: &str,
        item_id: i64,
    ) -> Result<std::collections::HashSet<String>, IpcError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT w.remote_id FROM tracker_writes w \
               JOIN work_item_comments c ON w.url = 'fleet-comment:' || c.id \
             WHERE w.tracker_id = ?1 AND (w.item_key = ?2 OR c.item_id = ?3) \
               AND w.op = 'comment' \
               AND w.state = 'done' AND w.remote_id IS NOT NULL AND c.deleted_at IS NULL",
        )?;
        let rows = stmt.query_map(rusqlite::params![tracker_id, item_key, item_id], |r| {
            r.get::<_, String>(0)
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Queue the ticket `w` creates from task `item_id` ([`WRITE_OP_CREATE_ITEM`],
    /// `w.url` its [`item_write_url`]). A promotion that failed before is
    /// replaced, so a person may try again; `false` when one is already
    /// pending or sent.
    pub fn enqueue_promotion(&self, w: &NewTrackerWrite<'_>) -> Result<bool, IpcError> {
        debug_assert_eq!(w.op, WRITE_OP_CREATE_ITEM);
        self.atomically(|s| {
            if s.promotion_of_url(w.url)?
                .is_some_and(|r| r.state != "failed")
            {
                return Ok(false);
            }
            s.conn.execute(
                "DELETE FROM tracker_writes WHERE op = ?1 AND url = ?2 AND state = 'failed'",
                rusqlite::params![WRITE_OP_CREATE_ITEM, w.url],
            )?;
            s.enqueue_tracker_write(w)
        })
    }

    /// The newest promotion of task `item_id` to a tracker, whatever its
    /// state: what the task page shows while it is sent, and why it was not.
    pub fn promotion_of(&self, item_id: i64) -> Result<Option<TrackerWriteRow>, IpcError> {
        self.promotion_of_url(&item_write_url(item_id))
    }

    fn promotion_of_url(&self, url: &str) -> Result<Option<TrackerWriteRow>, IpcError> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM tracker_writes WHERE op = ?1 AND url = ?2 \
                     ORDER BY id DESC LIMIT 1"
                ),
                rusqlite::params![WRITE_OP_CREATE_ITEM, url],
                map_row,
            )
            .optional()?)
    }

    /// The write failed with `error`. `next_at` is when to try again, or
    /// `None` to give up now (a refusal no retry can fix). The last allowed
    /// attempt gives up too. `counts` is false for a failure that is not the
    /// write's fault (a rate limit): the attempt is not spent.
    pub fn retry_tracker_write(
        &self,
        id: i64,
        error: &str,
        next_at: Option<i64>,
        counts: bool,
    ) -> Result<(), IpcError> {
        let now = now_unix();
        let error: String = error.chars().take(300).collect();
        self.conn.execute(
            "UPDATE tracker_writes SET \
               attempts = attempts + ?4, \
               last_error = ?2, \
               state = CASE WHEN ?3 IS NULL OR attempts + ?4 >= ?5 THEN 'failed' ELSE 'pending' END, \
               next_at = COALESCE(?3, next_at), \
               updated_at = ?6 \
             WHERE id = ?1 AND state = 'pending'",
            rusqlite::params![
                id,
                error,
                next_at,
                i64::from(counts),
                WRITE_MAX_ATTEMPTS,
                now
            ],
        )?;
        Ok(())
    }

    /// Give up every pending `op` write of `tracker_id` with `why`, and
    /// answer their `url`s (for [`Self::emit_comment_write`]). The admin
    /// turned the op's setting off (review w50-4): a queued create or
    /// comment would otherwise wait with no reason shown, block a second
    /// promotion, and be sent whenever the setting is next turned on.
    pub fn fail_pending_writes(
        &self,
        tracker_id: i64,
        op: &str,
        why: &str,
    ) -> Result<Vec<String>, IpcError> {
        let why: String = why.chars().take(300).collect();
        let mut stmt = self.conn.prepare(
            "UPDATE tracker_writes SET state = 'failed', last_error = ?3, updated_at = ?4 \
             WHERE tracker_id = ?1 AND op = ?2 AND state = 'pending' \
               AND COALESCE(last_error, '') <> ?5 RETURNING url",
        )?;
        // A write being sent right now is the drain's to settle (w39-2).
        let rows = stmt.query_map(
            rusqlite::params![tracker_id, op, why, now_unix(), WRITE_SENDING],
            |r| r.get::<_, String>(0),
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Sessions with a PR that hold a live confirmed link to an item of
    /// `tracker_id`: `(session_id, pr_url)`, once each. What turning the
    /// tracker's write-back on queues for (the caller filters sources and
    /// orgs through `write_back::on_pr`).
    pub fn pr_sessions_linked_to_tracker(
        &self,
        tracker_id: i64,
    ) -> Result<Vec<(i64, String)>, IpcError> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT s.id, s.pr_url FROM sessions s \
               JOIN participants p ON p.session_id = s.id \
               JOIN work_links l ON l.participant_id = p.id \
               JOIN work_items i ON i.id = l.item_id \
             WHERE s.pr_url IS NOT NULL AND l.ended_at IS NULL \
               AND l.state = 'confirmed' AND i.tracker_id = ?1 \
             ORDER BY s.id",
        )?;
        let rows = stmt.query_map([tracker_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// [`Self::pr_sessions_linked_to_tracker`] for one item: the live
    /// sessions with a PR and a confirmed link to it (review w29-7, a task
    /// just promoted to a ticket).
    pub fn pr_sessions_linked_to_item(&self, item_id: i64) -> Result<Vec<(i64, String)>, IpcError> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT s.id, s.pr_url FROM sessions s \
               JOIN participants p ON p.session_id = s.id \
               JOIN work_links l ON l.participant_id = p.id \
             WHERE s.pr_url IS NOT NULL AND l.ended_at IS NULL \
               AND l.state = 'confirmed' AND l.item_id = ?1 \
             ORDER BY s.id",
        )?;
        let rows = stmt.query_map([item_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The ended confirmed links to `item_id` whose session had a PR, as
    /// their snapshot keeps it: `(link id, PR url, org, source)` (review
    /// w44-3: after a merge the session is usually gone, and its PR lives
    /// only in the ended link).
    pub fn ended_pr_links_of_item(&self, item_id: i64) -> Result<Vec<EndedPrLink>, IpcError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, snap_pr_url, snap_org_id, source FROM work_links \
             WHERE item_id = ?1 AND ended_at IS NOT NULL AND state = 'confirmed' \
               AND snap_pr_url IS NOT NULL AND snap_pr_url <> '' \
             ORDER BY id",
        )?;
        let rows = stmt.query_map([item_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Writes a tracker has given up on (`fleet_health`'s `write_failures`).
    pub fn tracker_write_failures(&self, tracker_id: i64) -> Result<u64, IpcError> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM tracker_writes WHERE tracker_id = ?1 AND state = 'failed'",
            [tracker_id],
            |r| r.get(0),
        )?;
        Ok(n.max(0) as u64)
    }

    /// [`Self::tracker_write_failures`] for every tracker in one query
    /// (`fleet_health` used to ask once per tracker). A tracker with no
    /// failed write has no entry.
    pub fn tracker_write_failures_by_tracker(
        &self,
    ) -> Result<std::collections::HashMap<i64, u64>, IpcError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT tracker_id, COUNT(*) FROM tracker_writes WHERE state = 'failed' \
             GROUP BY tracker_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?.max(0) as u64))
        })?;
        Ok(rows.collect::<rusqlite::Result<std::collections::HashMap<i64, u64>>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_with_tracker() -> (Store, i64) {
        let s = Store::open_in_memory().unwrap();
        let t = s
            .add_tracker("jira", "J", "https://acme.atlassian.net")
            .unwrap();
        (s, t.id)
    }

    fn pr(tracker_id: i64, url: &str) -> NewTrackerWrite<'_> {
        NewTrackerWrite {
            tracker_id,
            item_key: "ABC-1",
            op: WRITE_OP_PR_REMOTE_LINK,
            url,
            title: "PR: o/r#1",
            link_id: Some(1),
            claude_session_id: None,
            session_org_id: None,
            body: None,
            external_id: None,
        }
    }

    #[test]
    fn the_same_write_queues_once_even_after_it_is_done() {
        let (s, t) = store_with_tracker();
        let url = "https://github.com/o/r/pull/1";
        assert!(s.enqueue_tracker_write(&pr(t, url)).unwrap());
        assert!(!s.enqueue_tracker_write(&pr(t, url)).unwrap());
        let due = s.due_tracker_writes(t, now_unix() + 1, 10).unwrap();
        assert_eq!(due.len(), 1);
        s.finish_tracker_write(due[0].id).unwrap();
        assert!(!s.enqueue_tracker_write(&pr(t, url)).unwrap());
        assert!(s
            .due_tracker_writes(t, now_unix() + 1, 10)
            .unwrap()
            .is_empty());
        let row = s.tracker_write(due[0].id).unwrap().unwrap();
        assert_eq!((row.state.as_str(), row.attempts), ("done", 1));
        assert!(row.done_at.is_some());
    }

    #[test]
    fn a_write_retries_then_gives_up_and_a_rate_limit_spends_no_attempt() {
        let (s, t) = store_with_tracker();
        s.enqueue_tracker_write(&pr(t, "https://github.com/o/r/pull/2"))
            .unwrap();
        let id = s.due_tracker_writes(t, now_unix() + 1, 10).unwrap()[0].id;
        let later = now_unix() + 600;
        s.retry_tracker_write(id, "rate limited", Some(later), false)
            .unwrap();
        let row = s.tracker_write(id).unwrap().unwrap();
        assert_eq!(
            (row.state.as_str(), row.attempts, row.next_at),
            ("pending", 0, later)
        );
        assert!(s
            .due_tracker_writes(t, now_unix() + 1, 10)
            .unwrap()
            .is_empty());
        for _ in 0..(WRITE_MAX_ATTEMPTS - 1) {
            s.retry_tracker_write(id, "503", Some(now_unix()), true)
                .unwrap();
        }
        assert_eq!(s.tracker_write(id).unwrap().unwrap().state, "pending");
        s.retry_tracker_write(id, "503 again", Some(now_unix()), true)
            .unwrap();
        let row = s.tracker_write(id).unwrap().unwrap();
        assert_eq!(
            (row.state.as_str(), row.attempts),
            ("failed", WRITE_MAX_ATTEMPTS)
        );
        assert_eq!(row.last_error.as_deref(), Some("503 again"));
        assert_eq!(s.tracker_write_failures(t).unwrap(), 1);
    }

    #[test]
    fn grouped_failures_equal_the_per_tracker_count() {
        let (s, t1) = store_with_tracker();
        let t2 = s
            .add_tracker("jira", "K", "https://other.atlassian.net")
            .unwrap()
            .id;
        let t3 = s
            .add_tracker("jira", "L", "https://third.atlassian.net")
            .unwrap()
            .id;
        for (t, n, fail) in [(t1, 1, true), (t1, 2, true), (t1, 3, false), (t2, 4, true)] {
            s.enqueue_tracker_write(&pr(t, &format!("https://github.com/o/r/pull/{n}")))
                .unwrap();
            if fail {
                let due = s.due_tracker_writes(t, now_unix() + 1, 10).unwrap();
                let id = due
                    .iter()
                    .find(|w| w.url.ends_with(&format!("/{n}")))
                    .unwrap()
                    .id;
                s.retry_tracker_write(id, "no", None, true).unwrap();
            }
        }
        let grouped = s.tracker_write_failures_by_tracker().unwrap();
        for t in [t1, t2, t3] {
            assert_eq!(
                grouped.get(&t).copied().unwrap_or(0),
                s.tracker_write_failures(t).unwrap(),
                "tracker {t}"
            );
        }
        assert_eq!(grouped.get(&t1), Some(&2));
        assert!(!grouped.contains_key(&t3));
    }

    #[test]
    fn a_refusal_gives_up_at_once() {
        let (s, t) = store_with_tracker();
        s.enqueue_tracker_write(&pr(t, "https://github.com/o/r/pull/3"))
            .unwrap();
        let id = s.due_tracker_writes(t, now_unix() + 1, 10).unwrap()[0].id;
        s.retry_tracker_write(id, "forbidden", None, true).unwrap();
        assert_eq!(s.tracker_write(id).unwrap().unwrap().state, "failed");
    }

    #[test]
    fn settled_rows_are_swept_and_pending_ones_kept() {
        let (s, t) = store_with_tracker();
        for n in 1..=3 {
            s.enqueue_tracker_write(&pr(t, &format!("https://github.com/o/r/pull/{n}")))
                .unwrap();
        }
        let due = s.due_tracker_writes(t, now_unix() + 1, 10).unwrap();
        s.finish_tracker_write(due[0].id).unwrap();
        s.retry_tracker_write(due[1].id, "no", None, true).unwrap();
        // The GC sweep's path: a one-day window seen from a day ahead, so
        // every row written just now is past the cutoff.
        let t_w = crate::store::RetentionTable::TrackerWrites;
        let now = now_unix() + 10 + 86_400;
        assert_eq!(s.retention_eligible(t_w, now, 1).unwrap(), 2);
        assert_eq!(s.retention_delete_batch(t_w, now, 1, 1).unwrap(), 1);
        assert_eq!(s.retention_delete_batch(t_w, now, 1, 100).unwrap(), 1);
        assert_eq!(s.retention_eligible(t_w, now, 1).unwrap(), 0);
        assert_eq!(s.retention_rows(t_w).unwrap(), 1, "the pending row");
        assert_eq!(
            s.due_tracker_writes(t, now_unix() + 1, 10).unwrap().len(),
            1
        );
    }

    #[test]
    fn removing_the_tracker_removes_its_writes() {
        let (s, t) = store_with_tracker();
        s.enqueue_tracker_write(&pr(t, "https://github.com/o/r/pull/4"))
            .unwrap();
        s.remove_tracker(t).unwrap();
        let n: i64 = s
            .conn_ref()
            .query_row("SELECT COUNT(*) FROM tracker_writes", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
    }
}

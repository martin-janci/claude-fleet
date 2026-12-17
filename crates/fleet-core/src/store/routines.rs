//! Routines and their runs (migration 131, redesign step 8.5). Who may see
//! and change a routine, the cron grammar, the scheduler tick and the
//! budget and overlap rules are in `service::routines`; this is the rows.

use super::{now_unix, Store};
use crate::ipc_error::IpcError;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

/// How long one tick may hold a routine.
pub const ROUTINE_LEASE_SECS: i64 = 120;

/// `routines.trigger` values.
pub const ROUTINE_TRIGGERS: [&str; 3] = ["cron", "event", "manual"];
/// `routines.overlap` values.
pub const ROUTINE_OVERLAPS: [&str; 2] = ["skip", "parallel"];
/// `routines.paused_reason` when the routine's project was removed: it can
/// no longer start a session there.
pub const PAUSED_PROJECT_REMOVED: &str = "paused: its project was removed";
/// `routines.project_id` of a routine whose project was removed: a project
/// id is a reused rowid (no AUTOINCREMENT), and SQLite never hands out 0,
/// so the next project added cannot inherit the routine. A save must pick
/// a project again (review R6).
pub const ROUTINE_NO_PROJECT: i64 = 0;
/// `routines.paused_reason` when the routine's owner was disabled
/// (`Store::disable_person`): nothing they own starts sessions any more,
/// and enabling the person does not turn it back on (review R6).
pub const PAUSED_OWNER_DISABLED: &str = "paused: its owner was disabled";
/// `routines.paused_reason` when the routine's host was removed.
pub const PAUSED_HOST_REMOVED: &str = "paused: its host was removed";
/// `routine_runs.state` values; `running` is the only open one.
pub const ROUTINE_RUN_STATES: [&str; 4] = ["running", "done", "failed", "skipped"];
/// How much longer than a done run's a failed run's session must be idle
/// before the routine-session GC closes it (review 23b w02-2): twelve more
/// hours, so a person has a day to open it and read why it failed.
pub const FAILED_RUN_EXTRA_IDLE_SECS: i64 = 12 * 3600;

/// One routine, as a reader receives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineRow {
    pub id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_person_id: Option<i64>,
    pub name: String,
    pub enabled: bool,
    /// cron | event | manual
    pub trigger: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    /// Minutes east of UTC the cron line is read at.
    #[serde(default)]
    pub utc_offset_min: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    /// The newest session event already looked at. The scheduler's own.
    #[serde(skip)]
    pub event_cursor: i64,
    pub host_alias: String,
    pub project_id: i64,
    /// The credential profile its sessions bill; `None` = the host's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_run_micros: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_day_micros: Option<i64>,
    /// skip | parallel
    pub overlap: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<i64>,
    #[serde(default)]
    pub skip_next: bool,
    /// Why the scheduler turned it off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_reason: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    /// A pull request event fires only for this repo (migration 156):
    /// `owner/name`, or `name` of any owner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_repo: Option<String>,
    /// `anyone`: a pull request opened by any session of its org; absent
    /// (or `me`) = its owner's sessions only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_author: Option<String>,
    /// At most one run per PR (or session) in this many seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_rate_secs: Option<i64>,
    /// The IANA zone it was saved in (migration 159, M15 G3.8): the
    /// schedule runs in it when the bundled tz database knows it, else at
    /// `utc_offset_min`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_zone: Option<String>,
    /// A run still going after this many seconds is stopped and failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_max_secs: Option<i64>,
    /// Where a run starts when `host_alias` cannot take it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_host: Option<String>,
    /// A failed run is started again once.
    #[serde(default)]
    pub retry_once: bool,
    /// 0 report only | 1 ask before push | 2 push and open PRs; absent = 2.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub autonomy: Option<i64>,
    /// An event fires only on this host (migration 201): a host event of
    /// it, a session on it, a pull request seen there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_host: Option<String>,
    /// The notebooks its runs read and may rewrite (migration 204):
    /// `routine` | `project` | `both`; absent = none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    /// The fleet notes each finished run in the notebook.
    #[serde(default)]
    pub memory_auto: bool,
    /// Its runs are shown what earlier runs handled, and report what they
    /// handled (migration 212, `service::routines::seen`). On unless a
    /// person turned it off; a hub older than it sends none, read as on.
    #[serde(default = "crate::serde_util::default_true")]
    pub track_seen: bool,
}

/// What a person writes: every field of a routine but its identity and the
/// scheduler's own state.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RoutineFields {
    pub name: String,
    pub enabled: bool,
    pub trigger: String,
    pub cron: Option<String>,
    pub utc_offset_min: i64,
    pub event: Option<String>,
    pub host_alias: String,
    pub project_id: i64,
    pub profile: Option<String>,
    pub prompt: String,
    pub budget_run_micros: Option<i64>,
    pub budget_day_micros: Option<i64>,
    pub overlap: String,
    pub event_repo: Option<String>,
    pub event_author: Option<String>,
    pub event_rate_secs: Option<i64>,
    pub time_zone: Option<String>,
    pub run_max_secs: Option<i64>,
    pub fallback_host: Option<String>,
    pub retry_once: bool,
    pub autonomy: Option<i64>,
    pub event_host: Option<String>,
    pub memory: Option<String>,
    pub memory_auto: bool,
    pub track_seen: bool,
}

/// One run of a routine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoutineRunRow {
    pub id: i64,
    /// The routine it ran for; 0 once that routine is deleted (migration
    /// 166: its runs stay, with `routine_runs.routine_name`).
    pub routine_id: i64,
    /// cron | event | run_now
    pub trigger: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_ref: Option<String>,
    /// running | done | failed | skipped
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<i64>,
    #[serde(default)]
    pub cost_micros: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled_for: Option<i64>,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at: Option<i64>,
    /// What the run came to (migration 133, step 8.10): one of
    /// [`ROUTINE_RUN_OUTCOMES`], `None` until something answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<String>,
    /// Who answered it: `exit` | `rule` | `jev`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome_source: Option<String>,
    /// Why it failed, as a code (migration 159): the start's `E_*`, or the
    /// scheduler's own (`service::routines::fix`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    /// The host its session started on: the routine's, or its fallback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_alias: Option<String>,
}

/// `routine_runs.outcome` (migration 133): every value its `CHECK` admits.
pub const ROUTINE_RUN_OUTCOMES: [&str; 4] = ["did_work", "nothing", "failed", "needs_person"];

/// `routine_runs.outcome_source`, weakest first: an answer never replaces
/// a stronger one, so a failed exit wins over a rule and both over Jev.
pub const ROUTINE_RUN_OUTCOME_SOURCES: [&str; 3] = ["jev", "rule", "exit"];

/// A run to record.
#[derive(Debug, Clone, Default)]
pub struct NewRoutineRun<'a> {
    pub routine_id: i64,
    pub trigger: &'a str,
    pub trigger_ref: Option<&'a str>,
    pub state: &'a str,
    pub reason: Option<&'a str>,
    pub session_id: Option<i64>,
    pub scheduled_for: Option<i64>,
    /// When it fired (the scheduler's clock).
    pub at: i64,
    /// Why it failed, as a code; `None` for a run that did not.
    pub error_code: Option<&'a str>,
    /// The host its session started on.
    pub host_alias: Option<&'a str>,
}

const COLS: &str = "id, org_id, owner_person_id, name, enabled, trigger, cron, utc_offset_min, \
                    event, event_cursor, host_alias, project_id, profile, prompt, \
                    budget_run_micros, budget_day_micros, overlap, next_run_at, skip_next, \
                    paused_reason, created_at, updated_at, event_repo, event_author, \
                    event_rate_secs, time_zone, run_max_secs, fallback_host, retry_once, \
                    autonomy, event_host, memory, memory_auto, track_seen";

fn routine(r: &rusqlite::Row<'_>) -> rusqlite::Result<RoutineRow> {
    Ok(RoutineRow {
        id: r.get(0)?,
        org_id: r.get(1)?,
        owner_person_id: r.get(2)?,
        name: r.get(3)?,
        enabled: r.get::<_, i64>(4)? != 0,
        trigger: r.get(5)?,
        cron: r.get(6)?,
        utc_offset_min: r.get(7)?,
        event: r.get(8)?,
        event_cursor: r.get(9)?,
        host_alias: r.get(10)?,
        project_id: r.get(11)?,
        profile: r.get(12)?,
        prompt: r.get(13)?,
        budget_run_micros: r.get(14)?,
        budget_day_micros: r.get(15)?,
        overlap: r.get(16)?,
        next_run_at: r.get(17)?,
        skip_next: r.get::<_, i64>(18)? != 0,
        paused_reason: r.get(19)?,
        created_at: r.get(20)?,
        updated_at: r.get(21)?,
        event_repo: r.get(22)?,
        event_author: r.get(23)?,
        event_rate_secs: r.get(24)?,
        time_zone: r.get(25)?,
        run_max_secs: r.get(26)?,
        fallback_host: r.get(27)?,
        retry_once: r.get::<_, i64>(28)? != 0,
        autonomy: r.get(29)?,
        event_host: r.get(30)?,
        memory: r.get(31)?,
        memory_auto: r.get::<_, i64>(32)? != 0,
        track_seen: r.get::<_, i64>(33)? != 0,
    })
}

const RUN_COLS: &str = "id, routine_id, trigger, trigger_ref, state, reason, session_id, \
                        cost_micros, scheduled_for, started_at, finished_at, outcome, \
                        outcome_source, error_code, host_alias";

/// [`RUN_COLS`] of `routine_runs rr`, for a query that joins it.
pub(super) const RUN_COLS_RR: &str = "rr.id, rr.routine_id, rr.trigger, rr.trigger_ref, \
                        rr.state, rr.reason, rr.session_id, rr.cost_micros, rr.scheduled_for, \
                        rr.started_at, rr.finished_at, rr.outcome, rr.outcome_source, \
                        rr.error_code, rr.host_alias";

pub(super) fn run(r: &rusqlite::Row<'_>) -> rusqlite::Result<RoutineRunRow> {
    Ok(RoutineRunRow {
        id: r.get(0)?,
        // NULL once its routine is deleted (166): read as 0.
        routine_id: r.get::<_, Option<i64>>(1)?.unwrap_or(0),
        trigger: r.get(2)?,
        trigger_ref: r.get(3)?,
        state: r.get(4)?,
        reason: r.get(5)?,
        session_id: r.get(6)?,
        cost_micros: r.get(7)?,
        scheduled_for: r.get(8)?,
        started_at: r.get(9)?,
        finished_at: r.get(10)?,
        outcome: r.get(11)?,
        outcome_source: r.get(12)?,
        error_code: r.get(13)?,
        host_alias: r.get(14)?,
    })
}

impl Store {
    /// Insert a routine; `next_run_at` and `event_cursor` are the
    /// scheduler's starting state, computed by the service.
    pub fn insert_routine(
        &self,
        org_id: Option<i64>,
        owner_person_id: Option<i64>,
        f: &RoutineFields,
        next_run_at: Option<i64>,
        event_cursor: i64,
    ) -> Result<RoutineRow, IpcError> {
        let now = now_unix();
        self.conn.execute(
            "INSERT INTO routines (org_id, owner_person_id, name, enabled, trigger, cron, \
               utc_offset_min, event, event_cursor, host_alias, project_id, profile, prompt, \
               budget_run_micros, budget_day_micros, overlap, next_run_at, created_at, updated_at, \
               event_repo, event_author, event_rate_secs, time_zone, run_max_secs, fallback_host, \
               retry_once, autonomy, event_host, memory, memory_auto, track_seen) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?18, \
               ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30)",
            rusqlite::params![
                org_id,
                owner_person_id,
                f.name,
                f.enabled as i64,
                f.trigger,
                f.cron,
                f.utc_offset_min,
                f.event,
                event_cursor,
                f.host_alias,
                f.project_id,
                f.profile,
                f.prompt,
                f.budget_run_micros,
                f.budget_day_micros,
                f.overlap,
                next_run_at,
                now,
                f.event_repo,
                f.event_author,
                f.event_rate_secs,
                f.time_zone,
                f.run_max_secs,
                f.fallback_host,
                f.retry_once as i64,
                f.autonomy,
                f.event_host,
                f.memory,
                f.memory_auto as i64,
                f.track_seen as i64
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        Ok(self.get_routine(id)?.expect("the row just inserted"))
    }

    /// Replace a routine's fields. A change clears `skip_next`: the
    /// schedule starts over. `paused_reason` is the caller's: the reason a
    /// routine that stays off stopped (`None` once it is on).
    pub fn update_routine(
        &self,
        id: i64,
        f: &RoutineFields,
        next_run_at: Option<i64>,
        event_cursor: i64,
        paused_reason: Option<&str>,
    ) -> Result<Option<RoutineRow>, IpcError> {
        self.conn.execute(
            "UPDATE routines SET name = ?1, enabled = ?2, trigger = ?3, cron = ?4, \
               utc_offset_min = ?5, event = ?6, event_cursor = ?7, host_alias = ?8, \
               project_id = ?9, profile = ?10, prompt = ?11, budget_run_micros = ?12, \
               budget_day_micros = ?13, overlap = ?14, next_run_at = ?15, skip_next = 0, \
               paused_reason = CASE WHEN ?2 = 0 THEN ?30 END, updated_at = ?16, event_repo = ?18, event_author = ?19, \
               event_rate_secs = ?20, time_zone = ?21, run_max_secs = ?22, fallback_host = ?23, \
               retry_once = ?24, autonomy = ?25, event_host = ?26, memory = ?27, \
               memory_auto = ?28, track_seen = ?29 \
             WHERE id = ?17",
            rusqlite::params![
                f.name,
                f.enabled as i64,
                f.trigger,
                f.cron,
                f.utc_offset_min,
                f.event,
                event_cursor,
                f.host_alias,
                f.project_id,
                f.profile,
                f.prompt,
                f.budget_run_micros,
                f.budget_day_micros,
                f.overlap,
                next_run_at,
                now_unix(),
                id,
                f.event_repo,
                f.event_author,
                f.event_rate_secs,
                f.time_zone,
                f.run_max_secs,
                f.fallback_host,
                f.retry_once as i64,
                f.autonomy,
                f.event_host,
                f.memory,
                f.memory_auto as i64,
                f.track_seen as i64,
                paused_reason
            ],
        )?;
        self.get_routine(id)
    }

    pub fn get_routine(&self, id: i64) -> Result<Option<RoutineRow>, IpcError> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLS} FROM routines WHERE id = ?1"),
                [id],
                routine,
            )
            .optional()?)
    }

    /// Every routine, by name.
    pub fn list_routines(&self) -> Result<Vec<RoutineRow>, IpcError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLS} FROM routines ORDER BY name COLLATE NOCASE, id"
        ))?;
        let rows = stmt.query_map([], routine)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Delete a routine; `false`: no such routine. Its runs stay (migration 166): each keeps the
    /// routine's name, written here, and loses its `routine_id`.
    pub fn delete_routine(&self, id: i64) -> Result<bool, IpcError> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE routine_runs SET routine_name = \
               (SELECT name FROM routines WHERE id = ?1) WHERE routine_id = ?1",
            [id],
        )?;
        // Its own notebook goes with it; its project's stays (migration 204).
        tx.execute(
            "DELETE FROM routine_memory WHERE scope = 'routine' AND owner_id = ?1",
            [id],
        )?;
        // So do the items its runs handled (migration 212).
        tx.execute("DELETE FROM routine_seen WHERE routine_id = ?1", [id])?;
        let gone = tx.execute("DELETE FROM routines WHERE id = ?1", [id])? == 1;
        tx.commit()?;
        Ok(gone)
    }

    /// Turn a routine on or off. On: the schedule restarts at `next_run_at`
    /// and the pause reason goes. Off: `reason` says why when the scheduler
    /// did it (`None` for a person's switch).
    pub fn set_routine_enabled(
        &self,
        id: i64,
        enabled: bool,
        reason: Option<&str>,
        next_run_at: Option<i64>,
    ) -> Result<Option<RoutineRow>, IpcError> {
        self.conn.execute(
            "UPDATE routines SET enabled = ?1, paused_reason = ?2, next_run_at = ?3, \
               updated_at = ?4 WHERE id = ?5",
            rusqlite::params![
                enabled as i64,
                if enabled { None } else { reason },
                next_run_at,
                now_unix(),
                id
            ],
        )?;
        self.get_routine(id)
    }

    /// Mark (or unmark) the next scheduled fire as skipped.
    pub fn set_routine_skip_next(
        &self,
        id: i64,
        skip: bool,
    ) -> Result<Option<RoutineRow>, IpcError> {
        self.conn.execute(
            "UPDATE routines SET skip_next = ?1, updated_at = ?2 WHERE id = ?3",
            rusqlite::params![skip as i64, now_unix(), id],
        )?;
        self.get_routine(id)
    }

    /// The enabled cron routines whose fire is due at `now`, oldest first.
    pub fn routines_due(&self, now: i64) -> Result<Vec<i64>, IpcError> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM routines WHERE enabled = 1 AND trigger = 'cron' \
               AND next_run_at IS NOT NULL AND next_run_at <= ?1 \
               AND (lease_until IS NULL OR lease_until < ?1) \
             ORDER BY next_run_at, id",
        )?;
        let rows = stmt.query_map([now], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<i64>>>()?)
    }

    /// The enabled event routines.
    pub fn event_routines(&self) -> Result<Vec<RoutineRow>, IpcError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {COLS} FROM routines WHERE enabled = 1 AND trigger = 'event' ORDER BY id"
        ))?;
        let rows = stmt.query_map([], routine)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Take the routine for one tick. `false`: another tick holds it.
    pub fn take_routine_lease(&self, id: i64, now: i64) -> Result<bool, IpcError> {
        Ok(self.conn.execute(
            "UPDATE routines SET lease_until = ?1 \
             WHERE id = ?2 AND (lease_until IS NULL OR lease_until < ?3)",
            rusqlite::params![now + ROUTINE_LEASE_SECS, id, now],
        )? == 1)
    }

    pub fn release_routine_lease(&self, id: i64) -> Result<(), IpcError> {
        self.conn
            .execute("UPDATE routines SET lease_until = NULL WHERE id = ?1", [id])?;
        Ok(())
    }

    /// The scheduler moved on: the next fire, and `skip_next` cleared when
    /// this fire spent it. A Skip next set while the fire ran stays for the
    /// next one (review r06 F3).
    pub fn advance_routine(
        &self,
        id: i64,
        next_run_at: Option<i64>,
        skip_spent: bool,
    ) -> Result<(), IpcError> {
        self.conn.execute(
            "UPDATE routines SET next_run_at = ?1, \
               skip_next = CASE WHEN ?3 THEN 0 ELSE skip_next END WHERE id = ?2",
            rusqlite::params![next_run_at, id, skip_spent],
        )?;
        Ok(())
    }

    pub fn set_routine_event_cursor(&self, id: i64, cursor: i64) -> Result<(), IpcError> {
        self.conn.execute(
            "UPDATE routines SET event_cursor = ?1 WHERE id = ?2",
            rusqlite::params![cursor, id],
        )?;
        Ok(())
    }

    /// The newest session event's id (0 for none): where a new event
    /// routine starts looking.
    pub fn latest_session_event_id(&self) -> Result<i64, IpcError> {
        Ok(self
            .conn
            .query_row("SELECT COALESCE(MAX(id), 0) FROM session_events", [], |r| {
                r.get(0)
            })?)
    }

    /// Session events of `kind` after `cursor`, oldest first, at most
    /// `limit`: `(event id, session id, detail)`.
    pub fn events_of_kind_after(
        &self,
        cursor: i64,
        kind: &str,
        limit: i64,
    ) -> Result<Vec<(i64, i64, Option<String>)>, IpcError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, session_id, detail FROM session_events \
             WHERE id > ?1 AND kind = ?2 ORDER BY id LIMIT ?3",
        )?;
        let rows = stmt.query_map(rusqlite::params![cursor, kind, limit], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Whether a run of routine `id` that was not skipped fired on
    /// `subject` (a `trigger_ref` prefix such as `pr:<id>:`) at or after
    /// `since`: the event rate (migration 156).
    pub fn routine_fired_on_since(
        &self,
        id: i64,
        subject: &str,
        since: i64,
    ) -> Result<bool, IpcError> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM routine_runs WHERE routine_id = ?1 AND started_at >= ?3 \
                   AND state <> 'skipped' \
                   AND substr(trigger_ref, 1, length(?2)) = ?2 LIMIT 1",
                rusqlite::params![id, subject, since],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Whether `session_id` has an event of `kind` after event `after`.
    pub fn session_event_since(
        &self,
        session_id: i64,
        kind: &str,
        after: i64,
    ) -> Result<bool, IpcError> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM session_events WHERE session_id = ?1 AND kind = ?2 AND id > ?3 \
                 LIMIT 1",
                rusqlite::params![session_id, kind, after],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Whether a run newer than `run_id` started session `session_id`: the
    /// id was handed on after the older run's session row was deleted.
    pub fn routine_session_taken_after(
        &self,
        session_id: i64,
        run_id: i64,
    ) -> Result<bool, IpcError> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM routine_runs WHERE session_id = ?1 AND id > ?2 LIMIT 1",
                rusqlite::params![session_id, run_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// When `session_id` first wrote an event of `kind` (unix secs), if it did.
    pub fn first_session_event_at(
        &self,
        session_id: i64,
        kind: &str,
    ) -> Result<Option<i64>, IpcError> {
        Ok(self.conn.query_row(
            "SELECT MIN(at) FROM session_events WHERE session_id = ?1 AND kind = ?2",
            rusqlite::params![session_id, kind],
            |r| r.get(0),
        )?)
    }

    pub fn insert_routine_run(&self, r: &NewRoutineRun<'_>) -> Result<RoutineRunRow, IpcError> {
        let now = r.at;
        let finished = (r.state != "running").then_some(now);
        self.conn.execute(
            // A run that failed before it started is `failed` from its exit
            // (step 8.10); nothing later may say otherwise. One inserted
            // closed is never `done`, so, as in `finish_routine_run`, only
            // a routine with notebooks has a reply worth reading.
            "INSERT INTO routine_runs (routine_id, trigger, trigger_ref, state, reason, \
               session_id, scheduled_for, started_at, finished_at, outcome, outcome_source, \
               error_code, host_alias, memory_read_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, \
               CASE ?4 WHEN 'failed' THEN 'failed' END, CASE ?4 WHEN 'failed' THEN 'exit' END, \
               ?10, ?11, \
               CASE WHEN ?9 IS NOT NULL \
                 AND (SELECT memory IS NULL FROM routines WHERE id = ?1) THEN ?9 END)",
            rusqlite::params![
                r.routine_id,
                r.trigger,
                r.trigger_ref,
                r.state,
                r.reason,
                r.session_id,
                r.scheduled_for,
                now,
                finished,
                r.error_code,
                r.host_alias
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        Ok(self.get_routine_run(id)?.expect("the row just inserted"))
    }

    pub fn get_routine_run(&self, id: i64) -> Result<Option<RoutineRunRow>, IpcError> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {RUN_COLS} FROM routine_runs WHERE id = ?1"),
                [id],
                run,
            )
            .optional()?)
    }

    /// A routine's runs, newest first.
    pub fn routine_runs(
        &self,
        routine_id: i64,
        limit: i64,
    ) -> Result<Vec<RoutineRunRow>, IpcError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {RUN_COLS} FROM routine_runs WHERE routine_id = ?1 \
             ORDER BY started_at DESC, id DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(rusqlite::params![routine_id, limit], run)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The routine's newest run that was not skipped: a skip did nothing,
    /// so it neither resolves a failure nor is one (the Inbox, review R6).
    pub fn latest_unskipped_routine_run(
        &self,
        routine_id: i64,
    ) -> Result<Option<RoutineRunRow>, IpcError> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {RUN_COLS} FROM routine_runs WHERE routine_id = ?1 \
                       AND state <> 'skipped' \
                     ORDER BY started_at DESC, id DESC LIMIT 1"
                ),
                rusqlite::params![routine_id],
                run,
            )
            .optional()?)
    }

    /// The routine's newest run (by id) that ran something: not a skip,
    /// unless it is the skipped retry of run `retry_of` (`retry:<id>`), and
    /// not run `except`. The predicate [`Self::routine_runs_to_retry`] ends
    /// a failed run's wait on, as one query: a fixed window of recent runs
    /// lost the failed run behind fifty skips, and its held retry with it
    /// (review w08-5).
    pub fn newest_routine_run_past_skips(
        &self,
        routine_id: i64,
        retry_of: Option<i64>,
        except: Option<i64>,
    ) -> Result<Option<RoutineRunRow>, IpcError> {
        let own_retry = retry_of.map(|id| format!("retry:{id}"));
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {RUN_COLS} FROM routine_runs WHERE routine_id = ?1 \
                     AND (state <> 'skipped' OR (?2 IS NOT NULL AND trigger_ref = ?2)) \
                     AND id IS NOT ?3 \
                     ORDER BY id DESC LIMIT 1"
                ),
                rusqlite::params![routine_id, own_retry, except],
                run,
            )
            .optional()?)
    }

    /// Every open run, oldest first.
    pub fn running_routine_runs(&self) -> Result<Vec<RoutineRunRow>, IpcError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {RUN_COLS} FROM routine_runs WHERE state = 'running' ORDER BY id"
        ))?;
        let rows = stmt.query_map([], run)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Delete at most `limit` closed runs that started before `cutoff`,
    /// keeping each routine's newest `keep` runs whatever their age; the
    /// number deleted. An open run is never swept. Runs had no retention: a
    /// routine fired every five minutes (its overlap skips included) wrote
    /// about 105k rows a year.
    pub fn sweep_routine_runs(
        &self,
        cutoff: i64,
        keep: i64,
        limit: usize,
    ) -> Result<usize, IpcError> {
        Ok(self.conn.execute(
            "DELETE FROM routine_runs WHERE id IN \
               (SELECT id FROM \
                  (SELECT id, state, started_at, ROW_NUMBER() OVER \
                     (PARTITION BY routine_id ORDER BY started_at DESC, id DESC) AS nth \
                   FROM routine_runs) \
                WHERE state <> 'running' AND started_at < ?1 AND nth > ?2 \
                ORDER BY id LIMIT ?3)",
            rusqlite::params![cutoff, keep, limit as i64],
        )?)
    }

    /// Whether the routine has a run still going: open, and its session has
    /// not finished a turn. A run whose turn finished stays open only to
    /// wait for a usage pass to read that turn's cost (`tick::settle`), and
    /// holds no `overlap: skip` while it does.
    pub fn routine_run_open(&self, routine_id: i64) -> Result<bool, IpcError> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM routine_runs r WHERE r.routine_id = ?1 AND r.state = 'running' \
                   AND NOT EXISTS (SELECT 1 FROM session_events e \
                     WHERE e.session_id = r.session_id AND e.kind = 'turn_done') \
                 LIMIT 1",
                [routine_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// What the routine's runs started at or after `since` spent.
    pub fn routine_cost_since(&self, routine_id: i64, since: i64) -> Result<i64, IpcError> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(SUM(cost_micros), 0) FROM routine_runs \
             WHERE routine_id = ?1 AND started_at >= ?2",
            rusqlite::params![routine_id, since],
            |r| r.get(0),
        )?)
    }

    /// What every routine's runs started at or after `since` spent: the
    /// fleet's routine spend (`automation.daily_budget`, M15 G3.8).
    pub fn routines_cost_since(&self, since: i64) -> Result<i64, IpcError> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(SUM(cost_micros), 0) FROM routine_runs WHERE started_at >= ?1",
            [since],
            |r| r.get(0),
        )?)
    }

    /// The sessions of finished routine runs the scheduler closes (w06-8):
    /// `(session id, host, tmux name)`, oldest run first, at most `limit`.
    /// A session qualifies when its run closed `done` with an outcome other
    /// than `needs_person`, or closed `failed` (review 23b w02-2: a routine
    /// whose runs keep failing left a live Claude per run), no run of it is
    /// open, it is still running on a reachable host that is not hidden,
    /// Claude has been idle in it and its pane quiet since `idle_before`
    /// (a failed run's since [`FAILED_RUN_EXTRA_IDLE_SECS`] earlier, so a
    /// person has a day to read why; its finish counts as idle when Claude
    /// never went idle, a session parked at a dialog), and it is not among
    /// the `keep` newest
    /// live sessions of its routine. A session a person touched is never
    /// one: pinned, prompted or attached after its run started
    /// (`last_touch_at`, which fleet's own prompts do not stamp), or opened
    /// (`last_viewed_at` after the run started; a `nothing` run is stamped
    /// viewed when it is read as such, so for it only a look over an hour
    /// after it closed counts). Nor is one a safe-kill is under way for,
    /// nor one waiting on a person's answer (a `blocked` status or an open
    /// form, review w27-4: an `E_RUN_WAITING` run's fix is "Answer its
    /// question"). Nor a row that is no longer the run's (w05-1): a session id is
    /// reused once its row is deleted, so a row this routine did not start,
    /// or one a later run started, is another session (as `run_session`).
    /// The runs of a deleted routine (`routine_id` NULL, migration 166) are
    /// one group and still close: their sessions stay, and nothing else
    /// would ever end them (w02-5). A reused id among them is still covered:
    /// the row is a routine's, and no later run holds it.
    pub fn routine_sessions_to_close(
        &self,
        idle_before: i64,
        keep: i64,
        limit: i64,
    ) -> Result<Vec<(i64, String, String)>, IpcError> {
        let mut stmt = self.conn.prepare(
            "WITH live AS ( \
               SELECT rr.id AS run_id, rr.state, rr.outcome, rr.started_at AS run_started, \
                      rr.finished_at, s.id AS sid, s.host_alias, s.tmux_name, s.idle_since, \
                      s.last_activity_at, s.claude_status, s.pinned_at, s.safe_kill_state, \
                      s.kind, s.last_touch_at, s.last_viewed_at, \
                      ROW_NUMBER() OVER (PARTITION BY rr.routine_id \
                                         ORDER BY rr.started_at DESC, rr.id DESC) AS newest \
                 FROM routine_runs rr JOIN sessions s ON s.id = rr.session_id \
                WHERE s.status = 'running' \
                  AND s.origin = 'routine' \
                  AND (rr.routine_id IS NULL OR s.origin_ref = CAST(rr.routine_id AS TEXT)) \
                  AND NOT EXISTS (SELECT 1 FROM routine_runs o \
                                   WHERE o.session_id = rr.session_id AND o.id > rr.id)) \
             SELECT l.sid, l.host_alias, l.tmux_name FROM live l \
               JOIN hosts h ON h.alias = l.host_alias AND h.reachable = 1 AND h.hidden = 0 \
              WHERE l.newest > ?2 \
                AND ((l.state = 'done' AND COALESCE(l.outcome, '') <> 'needs_person') \
                     OR l.state = 'failed') \
                AND l.finished_at IS NOT NULL \
                AND COALESCE(l.idle_since, CASE WHEN l.state = 'failed' THEN l.finished_at END) \
                    <= ?1 - CASE WHEN l.state = 'failed' THEN ?4 ELSE 0 END \
                AND l.last_activity_at <= ?1 - CASE WHEN l.state = 'failed' THEN ?4 ELSE 0 END \
                AND COALESCE(l.claude_status, '') NOT IN ('working', 'blocked') \
                AND NOT EXISTS (SELECT 1 FROM form_requests f \
                                 WHERE f.session_id = l.sid AND f.state = 'pending') \
                AND l.pinned_at IS NULL AND l.safe_kill_state IS NULL AND l.kind <> 'external' \
                AND COALESCE(l.last_touch_at, 0) <= l.run_started \
                AND (l.last_viewed_at IS NULL OR l.last_viewed_at <= l.run_started \
                     OR (l.outcome = 'nothing' AND l.last_viewed_at <= l.finished_at + 3600)) \
                AND NOT EXISTS (SELECT 1 FROM routine_runs o \
                                 WHERE o.session_id = l.sid AND o.state = 'running') \
              ORDER BY l.finished_at ASC, l.run_id ASC LIMIT ?3",
        )?;
        let rows = stmt.query_map(
            rusqlite::params![idle_before, keep, limit, FAILED_RUN_EXTRA_IDLE_SECS],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The failed runs to start again (`retry_once`, M15 G3.8): each is
    /// its routine's newest run, failed (its `finished_at`, else its start;
    /// w06-1) at or after `since` (or
    /// `rate_limited_since` for a run that ended at a rate limit, whose
    /// retry waits for the limit to lift, which can take days), not itself
    /// a retry (`trigger_ref` `retry:<id>`), of a routine that is on and
    /// asks for it. A retry that is skipped or fails is newer than the run
    /// it retried, so a run is retried at most once. Another skip ran
    /// nothing and does not end the wait (review w85-6). A failure a second run
    /// cannot fix is not retried (w06-2): the time cap or budget it hit, a
    /// signed-out login, an account the project forbids, a killed session
    /// (w27-1). Oldest first.
    pub fn routine_runs_to_retry(
        &self,
        since: i64,
        rate_limited_since: i64,
    ) -> Result<Vec<RoutineRunRow>, IpcError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {RUN_COLS_RR} FROM routine_runs rr JOIN routines r ON r.id = rr.routine_id \
             WHERE rr.state = 'failed' \
               AND (COALESCE(rr.finished_at, rr.started_at) >= ?1 \
                    OR (rr.error_code = ?3 AND COALESCE(rr.finished_at, rr.started_at) >= ?2)) \
               AND COALESCE(rr.error_code, '') NOT IN (?4, ?5, ?6, ?7, ?8, ?9, ?10) \
               AND r.enabled = 1 AND r.retry_once = 1 \
               AND (rr.trigger_ref IS NULL OR rr.trigger_ref NOT LIKE 'retry:%') \
               AND NOT EXISTS (SELECT 1 FROM routine_runs n \
                               WHERE n.routine_id = rr.routine_id AND n.id > rr.id \
                                 AND (n.state <> 'skipped' \
                                      OR n.trigger_ref = 'retry:' || rr.id)) \
             ORDER BY rr.id"
        ))?;
        let rows = stmt.query_map(
            rusqlite::params![
                since,
                rate_limited_since,
                crate::service::routines::fix::E_TURN_RATE_LIMIT,
                crate::service::routines::fix::E_RUN_TIME_CAP,
                crate::service::routines::fix::E_RUN_BUDGET,
                crate::service::routines::fix::E_TURN_AUTH,
                crate::ipc_error::codes::E_ACCOUNT_FORBIDDEN,
                // Its question is still open in its session (review w85-1).
                crate::service::routines::fix::E_RUN_WAITING,
                // A person killed its session to stop it (review w27-1).
                crate::service::routines::fix::E_RUN_KILLED,
                // Stopped at its turn after 24 hours (review w27-5).
                crate::service::routines::fix::E_RUN_STALE_HARD,
            ],
            run,
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Point the open runs of session `from` at `to`: a move's target goes
    /// on with the source's turn (review w43-3). Returns how many moved.
    pub fn repoint_open_routine_runs(&self, from: i64, to: i64) -> Result<usize, IpcError> {
        Ok(self.conn.execute(
            "UPDATE routine_runs SET session_id = ?2 WHERE session_id = ?1 AND state = 'running'",
            rusqlite::params![from, to],
        )?)
    }

    /// Record why a run failed, as a code.
    pub fn set_routine_run_error_code(&self, id: i64, code: &str) -> Result<(), IpcError> {
        self.conn.execute(
            "UPDATE routine_runs SET error_code = ?1 WHERE id = ?2",
            rusqlite::params![code, id],
        )?;
        Ok(())
    }

    /// A running run's cost so far.
    pub fn set_routine_run_cost(&self, id: i64, cost_micros: i64) -> Result<(), IpcError> {
        self.conn.execute(
            "UPDATE routine_runs SET cost_micros = ?1 WHERE id = ?2",
            rusqlite::params![cost_micros, id],
        )?;
        Ok(())
    }

    /// Close a run: `done` or `failed`, with why. A run of a routine that
    /// keeps no notebook and tracks no seen items (migration 212) is read
    /// for memory as it closes: there is nothing to read (migration 205's
    /// index holds the pending reads only). Nor is there for a failed run of
    /// one that only tracks seen items: only a done run's are recorded.
    /// A routine whose prompt names `<dashboard-feed` is always left for
    /// the pass, failed runs included: its reply carries the feed, and
    /// [`Store::routine_runs_memory_unread`] selects only unread runs.
    pub fn finish_routine_run(
        &self,
        id: i64,
        state: &str,
        reason: Option<&str>,
        cost_micros: i64,
        now: i64,
    ) -> Result<(), IpcError> {
        self.conn.execute(
            "UPDATE routine_runs SET state = ?1, reason = ?2, cost_micros = ?3, finished_at = ?4, \
               memory_read_at = CASE WHEN (SELECT r.memory IS NULL \
                   AND (r.track_seen = 0 OR ?1 <> 'done') \
                   AND instr(r.prompt, '<dashboard-feed') = 0 \
                 FROM routines r WHERE r.id = routine_runs.routine_id) THEN ?4 END \
             WHERE id = ?5 AND state = 'running'",
            rusqlite::params![state, reason, cost_micros, now, id],
        )?;
        Ok(())
    }

    /// Record what a finished run came to (migration 133, step 8.10).
    /// Refuses a value outside [`ROUTINE_RUN_OUTCOMES`] /
    /// [`ROUTINE_RUN_OUTCOME_SOURCES`], and never lets a weaker source
    /// replace a stronger one's answer (a failed exit stands whatever Jev
    /// says). Answers whether the row changed.
    pub fn set_routine_run_outcome(
        &self,
        id: i64,
        outcome: &str,
        source: &str,
    ) -> Result<bool, IpcError> {
        if !ROUTINE_RUN_OUTCOMES.contains(&outcome) {
            return Err(IpcError::new(
                crate::ipc_error::codes::E_INVALID,
                format!(
                    "a run's outcome is one of {}, not {outcome:?}",
                    ROUTINE_RUN_OUTCOMES.join(", ")
                ),
            ));
        }
        let Some(rank) = ROUTINE_RUN_OUTCOME_SOURCES
            .iter()
            .position(|s| *s == source)
        else {
            return Err(IpcError::new(
                crate::ipc_error::codes::E_INVALID,
                format!(
                    "a run's outcome comes from one of {}, not {source:?}",
                    ROUTINE_RUN_OUTCOME_SOURCES.join(", ")
                ),
            ));
        };
        let n = self.conn.execute(
            "UPDATE routine_runs SET outcome = ?1, outcome_source = ?2 \
             WHERE id = ?3 AND state <> 'running' \
               AND (outcome IS NOT ?1 OR outcome_source IS NOT ?2) \
               AND (CASE outcome_source WHEN 'jev' THEN 0 WHEN 'rule' THEN 1 \
                    WHEN 'exit' THEN 2 ELSE -1 END) <= ?4",
            rusqlite::params![outcome, source, id, rank as i64],
        )?;
        Ok(n > 0)
    }

    /// Finished runs nothing has answered yet, oldest first: what Jev's
    /// routine_run_outcome use case reads once it is on.
    pub fn routine_runs_without_outcome(&self, limit: i64) -> Result<Vec<RoutineRunRow>, IpcError> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {RUN_COLS} FROM routine_runs \
             WHERE state = 'done' AND outcome IS NULL ORDER BY id LIMIT ?1"
        ))?;
        let rows = stmt.query_map([limit], run)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Finished runs nothing has answered yet that finished at `since` or
    /// later, newest first: the runs whose screen Jev can still read.
    pub fn recent_routine_runs_without_outcome(
        &self,
        since: i64,
        limit: i64,
    ) -> Result<Vec<RoutineRunRow>, IpcError> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {RUN_COLS} FROM routine_runs \
             WHERE state = 'done' AND outcome IS NULL AND finished_at >= ?1 \
             ORDER BY finished_at DESC, id DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(rusqlite::params![since, limit], run)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }
}

#[cfg(test)]
mod orphan_tests {
    use super::*;

    /// A cron routine on `host`, in project `pid`, enabled, due at 100.
    fn routine_on(s: &Store, host: &str, pid: i64) -> i64 {
        s.conn
            .execute(
                "INSERT INTO routines (name, trigger, cron, host_alias, project_id, prompt, \
                   next_run_at, created_at, updated_at) \
                 VALUES ('r', 'cron', '0 9 * * *', ?1, ?2, 'go', 100, 1, 1)",
                rusqlite::params![host, pid],
            )
            .unwrap();
        s.conn.last_insert_rowid()
    }

    /// Old closed runs go, but each routine keeps its newest `keep`, and an
    /// open run stays however old it is.
    #[test]
    fn the_run_sweep_keeps_the_newest_per_routine_and_every_open_run() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_host("h1").unwrap();
        let p = project(&s, "one");
        let (busy, quiet) = (routine_on(&s, "h1", p), routine_on(&s, "h1", p));
        let run = |routine_id: i64, state: &str, at: i64| {
            s.insert_routine_run(&NewRoutineRun {
                routine_id,
                trigger: "cron",
                state,
                at,
                ..Default::default()
            })
            .unwrap()
            .id
        };
        let open = run(busy, "running", 10);
        for at in 20..30 {
            run(busy, "done", at);
        }
        let quiet_old = run(quiet, "skipped", 15);
        let recent = run(busy, "failed", 1_000);

        // Older than 500, keep the newest 3 of each routine.
        assert_eq!(s.sweep_routine_runs(500, 3, 100).unwrap(), 8);
        let left: Vec<i64> = s
            .routine_runs(busy, 50)
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect();
        // The newest three (1000, 29, 28) and the open run.
        assert_eq!(left.len(), 4, "{left:?}");
        assert!(left.contains(&recent) && left.contains(&open));
        assert!(
            s.running_routine_runs()
                .unwrap()
                .iter()
                .any(|r| r.id == open),
            "an open run is never swept"
        );
        // A routine with one old run keeps it: it is among its newest 3.
        assert_eq!(s.routine_runs(quiet, 50).unwrap()[0].id, quiet_old);
        // `limit` bounds a call.
        assert_eq!(s.sweep_routine_runs(500, 0, 1).unwrap(), 1);
    }

    fn project(s: &Store, repo: &str) -> i64 {
        s.conn
            .execute(
                "INSERT INTO projects (owner, repo, base_path) VALUES ('me', ?1, '/p/' || ?1)",
                [repo],
            )
            .unwrap();
        s.conn.last_insert_rowid()
    }

    /// Review r02: a routine whose project or host is removed stops with the
    /// reason instead of failing on every fire; a merged host takes its
    /// routines along; and migration 146 stops the ones already orphaned.
    #[test]
    fn a_routine_stops_when_its_project_or_host_goes_and_follows_a_merge() {
        let s = Store::open_in_memory().unwrap();
        for h in ["h1", "h2", "old", "new"] {
            s.upsert_host(h).unwrap();
        }
        let (p1, p2) = (project(&s, "one"), project(&s, "two"));
        let on_project = routine_on(&s, "h1", p1);
        let on_host = routine_on(&s, "h2", p2);
        let merged = routine_on(&s, "old", p2);
        let bystander = routine_on(&s, "h1", p2);
        let off_on_project = routine_on(&s, "h1", p1);
        s.set_routine_enabled(off_on_project, false, None, None)
            .unwrap();

        s.delete_project(p1, &Default::default()).unwrap();
        s.delete_host("h2").unwrap();
        s.merge_host_alias("old", "new").unwrap();

        let r = s.get_routine(on_project).unwrap().unwrap();
        assert!(!r.enabled && r.next_run_at.is_none());
        assert_eq!(r.paused_reason.as_deref(), Some(PAUSED_PROJECT_REMOVED));
        // Review R6: it lets go of the reused id, an off one included.
        assert_eq!(r.project_id, ROUTINE_NO_PROJECT);
        let r = s.get_routine(off_on_project).unwrap().unwrap();
        assert_eq!(r.project_id, ROUTINE_NO_PROJECT);
        assert_eq!(r.paused_reason.as_deref(), Some(PAUSED_PROJECT_REMOVED));
        let r = s.get_routine(on_host).unwrap().unwrap();
        assert!(!r.enabled);
        assert_eq!(r.paused_reason.as_deref(), Some(PAUSED_HOST_REMOVED));
        let r = s.get_routine(merged).unwrap().unwrap();
        assert!(r.enabled);
        assert_eq!(r.host_alias, "new");
        let r = s.get_routine(bystander).unwrap().unwrap();
        assert!(r.enabled && r.paused_reason.is_none());
    }

    #[test]
    fn migration_146_stops_routines_orphaned_before_it() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_host("h1").unwrap();
        let p = project(&s, "one");
        let live = routine_on(&s, "h1", p);
        let local = routine_on(&s, "local", p);
        let no_project = routine_on(&s, "h1", 9_999);
        let no_host = routine_on(&s, "gone", p);
        s.conn
            .execute("DELETE FROM schema_version WHERE version >= 146", [])
            .unwrap();
        s.migrate().unwrap();
        let reason = |id| s.get_routine(id).unwrap().unwrap().paused_reason;
        assert_eq!(reason(live), None);
        assert_eq!(reason(local), None, "local is never removed");
        assert_eq!(reason(no_project).as_deref(), Some(PAUSED_PROJECT_REMOVED));
        assert_eq!(reason(no_host).as_deref(), Some(PAUSED_HOST_REMOVED));
        assert!(!s.get_routine(no_host).unwrap().unwrap().enabled);
    }

    /// The scheduler's every-tick scan of unjudged runs reads its partial
    /// index, not the whole run history.
    #[test]
    fn the_unjudged_runs_scan_uses_its_index() {
        let s = Store::open_in_memory().unwrap();
        let plan: Vec<String> = {
            let mut stmt = s
                .conn
                .prepare(
                    "EXPLAIN QUERY PLAN SELECT id FROM routine_runs \
                     WHERE state = 'done' AND outcome IS NULL AND finished_at >= ?1 \
                     ORDER BY finished_at DESC, id DESC LIMIT ?2",
                )
                .unwrap();
            let rows = stmt
                .query_map(rusqlite::params![0, 10], |r| r.get::<_, String>(3))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            rows
        };
        assert!(
            plan.iter().any(|l| l.contains("routine_runs_unjudged")),
            "{plan:?}"
        );
        assert!(!plan.iter().any(|l| l.contains("TEMP B-TREE")), "{plan:?}");
    }
}

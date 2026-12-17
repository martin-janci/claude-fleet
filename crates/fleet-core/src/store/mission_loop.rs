//! What a mission's loop keeps between ticks (orchestration O4–O6, design
//! 2026-10-07 §5.2, §7): its lease and next wake, the cards of its confirm
//! queue, a person's grants, and the counts its brakes read.
//!
//! The loop's state is the store, never a model: a restart loses nothing,
//! because every tick starts from these rows (§5.2 "Obnova po reštarte").

use super::{now_unix, Store};
use crate::ipc_error::{codes, IpcError};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

/// How long one tick may hold a mission.
pub const MISSION_LEASE_SECS: i64 = 120;
/// Card kinds: what a planner command asks for (§5.5).
pub const CARD_KINDS: [&str; 10] = [
    "create",
    "add_dep",
    "remove_dep",
    "run",
    "retry",
    "cancel",
    "hold",
    "ask",
    "complete",
    "note",
];
/// Card states: `open` waits for a person (or a grant); the rest are final.
pub const CARD_STATES: [&str; 5] = ["open", "applied", "dismissed", "refused", "stale"];
/// Open cards one mission may hold; a planner run past it is refused.
pub const CARDS_OPEN_CAP: i64 = 40;
/// A card's payload, in bytes.
pub const CARD_PAYLOAD_MAX: usize = 4096;
/// The longest a grant runs (seven days).
pub const GRANT_MAX_SECS: i64 = 7 * 24 * 3600;
/// The `expires_at` of a grant that lasts until its mission completes
/// (TASK-293): 9999-12-31, past any clock, and exact in a JS number. Only a
/// finite mission holds one, and only with a budget; it ends when the
/// mission does ([`Store::set_mission_state`] on a final state) or stops
/// being finite ([`Store::update_mission`] revokes it; [`Store::live_mission_grant`]
/// also refuses one on a mission that is not finite).
pub const GRANT_UNTIL_DONE_AT: i64 = 253_402_300_799;

/// One card of a mission's confirm queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CardRow {
    pub id: i64,
    pub mission_id: i64,
    pub decision_id: String,
    /// `planner` | `loop`.
    pub source: String,
    /// One of [`CARD_KINDS`].
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_item_id: Option<i64>,
    /// The command's own fields (title, notes, role, question, options…).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<serde_json::Value>,
    pub state: String,
    /// Why it was refused or what applying it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decided_by: Option<String>,
}

/// A new card.
#[derive(Debug, Clone, Default)]
pub struct NewCard<'a> {
    pub decision_id: &'a str,
    pub source: &'a str,
    pub kind: &'a str,
    pub work_item_id: Option<i64>,
    pub payload: Option<serde_json::Value>,
}

/// One grant a person signed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrantRow {
    pub id: i64,
    pub mission_id: i64,
    pub plan_version: i64,
    pub level: i64,
    pub granted_by: String,
    /// `None`: any host the mission's owner may drive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosts: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_micros: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_parallel: Option<i64>,
    /// The login its runs bill (migration 141): a credential profile on
    /// the run's host; `None` = the host's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    pub created_at: i64,
    /// [`GRANT_UNTIL_DONE_AT`] for a grant that lasts until the mission
    /// completes (`until_done`).
    pub expires_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<i64>,
    /// It lasts until the mission completes, not for some hours: read from
    /// `expires_at`, never stored.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub until_done: bool,
}

/// A new grant.
#[derive(Debug, Clone, Default)]
pub struct NewGrant<'a> {
    pub level: i64,
    pub granted_by: &'a str,
    pub hosts: Option<Vec<String>>,
    pub budget_micros: Option<i64>,
    pub max_parallel: Option<i64>,
    pub profile: Option<String>,
    pub expires_at: i64,
}

/// The attempts a mission's members took, counted for its brakes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MissionTaskCounts {
    /// Every attempt (any role, any state).
    pub total: i64,
    /// Queued or running now.
    pub open: i64,
    /// The newest start or finish of any attempt.
    pub last_activity_at: Option<i64>,
}

const CARD_COLUMNS: &str = "id, orchestration_project_id, decision_id, source, kind, \
     work_item_id, payload, state, note, created_at, decided_at, decided_by";

fn map_card(r: &rusqlite::Row<'_>) -> rusqlite::Result<CardRow> {
    Ok(CardRow {
        id: r.get(0)?,
        mission_id: r.get(1)?,
        decision_id: r.get(2)?,
        source: r.get(3)?,
        kind: r.get(4)?,
        work_item_id: r.get(5)?,
        payload: r
            .get::<_, Option<String>>(6)?
            .and_then(|j| serde_json::from_str(&j).ok()),
        state: r.get(7)?,
        note: r.get(8)?,
        created_at: r.get(9)?,
        decided_at: r.get(10)?,
        decided_by: r.get(11)?,
    })
}

const GRANT_COLUMNS: &str = "id, orchestration_project_id, plan_version, level, granted_by, \
     hosts, budget_micros, max_parallel, created_at, expires_at, revoked_at, profile";

fn map_grant(r: &rusqlite::Row<'_>) -> rusqlite::Result<GrantRow> {
    Ok(GrantRow {
        id: r.get(0)?,
        mission_id: r.get(1)?,
        plan_version: r.get(2)?,
        level: r.get(3)?,
        granted_by: r.get(4)?,
        hosts: r
            .get::<_, Option<String>>(5)?
            .and_then(|j| serde_json::from_str(&j).ok()),
        budget_micros: r.get(6)?,
        max_parallel: r.get(7)?,
        created_at: r.get(8)?,
        expires_at: r.get(9)?,
        revoked_at: r.get(10)?,
        profile: r.get(11)?,
        until_done: r.get::<_, i64>(9)? >= GRANT_UNTIL_DONE_AT,
    })
}

impl Store {
    /// Ask the loop to look at `mission_id` now. A mission that is not
    /// active is left alone: activating it wakes it.
    pub fn wake_mission(&self, mission_id: i64) -> Result<(), IpcError> {
        self.conn.execute(
            "UPDATE orchestration_projects SET next_wake_at = ?1 \
             WHERE id = ?2 AND state = 'active' \
               AND (next_wake_at IS NULL OR next_wake_at > ?1)",
            rusqlite::params![now_unix(), mission_id],
        )?;
        Ok(())
    }

    /// Wake the mission `item_id` belongs to, if any (best-effort callers:
    /// a finished run, a decided proposal).
    pub fn wake_item_mission(&self, item_id: i64) -> Result<(), IpcError> {
        if let Some(m) = self.item_mission(item_id)? {
            self.wake_mission(m)?;
        }
        Ok(())
    }

    /// Wake every mission whose member `session_id` works on — as a run's
    /// worker or through a confirmed link (a best-effort caller: its PR's
    /// checks moved).
    pub fn wake_session_missions(&self, session_id: i64) -> Result<usize, IpcError> {
        Ok(wake_session_missions_in_tx(&self.conn, session_id)?)
    }

    /// Whether `session_id` is a mission's worker (the worker guard's
    /// scope, orchestration §7.2): a session a mission started (its origin
    /// is `mission`: a run's worker or a lane lead), whatever the mission's
    /// state now and whether or not its item is still a member — ending a
    /// mission or taking an item out of it stops no session, so the guard
    /// must not lift while it runs on; or a run of one of a live (active or
    /// paused) mission's members. A `wrapup` row (a person's "Finish task",
    /// design 2026-10-13 D2) makes no session a worker: it is never one of
    /// the mission's runs, here or in the counts below.
    pub fn is_mission_worker(&self, session_id: i64) -> Result<bool, IpcError> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM sessions s WHERE s.id = ?1 AND s.origin = 'mission' \
                 UNION ALL \
                 SELECT 1 FROM tasks t \
                 JOIN work_items i ON i.id = t.work_item_id \
                 JOIN orchestration_projects p ON p.id = i.orchestration_project_id \
                 WHERE t.worker_session_id = ?1 AND p.state IN ('active', 'paused') \
                   AND COALESCE(t.role, '') <> 'wrapup' LIMIT 1",
                [session_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Whether `session_id` has an open run (queued or running) on a member
    /// of mission `mission_id`: what lets a worker read the mission it works
    /// for, and only while it does.
    pub fn is_open_worker_of_mission(
        &self,
        session_id: i64,
        mission_id: i64,
    ) -> Result<bool, IpcError> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM tasks t \
                 JOIN work_items i ON i.id = t.work_item_id \
                 WHERE t.worker_session_id = ?1 AND i.orchestration_project_id = ?2 \
                   AND t.state IN ('queued', 'running') LIMIT 1",
                [session_id, mission_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// The branch `session_id` is on, as the PR probe last read it, else
    /// its worktree's.
    pub fn session_branch(&self, session_id: i64) -> Result<Option<String>, IpcError> {
        Ok(self
            .conn
            .query_row(
                "SELECT COALESCE(s.current_branch, w.branch) FROM sessions s \
                 LEFT JOIN worktrees w ON w.id = s.worktree_id WHERE s.id = ?1",
                [session_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// The active missions whose wake is due at `now`, or that have none
    /// yet (just activated, or the store was restarted), oldest wake first.
    pub fn missions_due(&self, now: i64) -> Result<Vec<i64>, IpcError> {
        let mut stmt = self.conn.prepare(
            "SELECT id FROM orchestration_projects WHERE state = 'active' \
               AND (next_wake_at IS NULL OR next_wake_at <= ?1) \
               AND (lease_until IS NULL OR lease_until < ?1) \
             ORDER BY COALESCE(next_wake_at, 0), id",
        )?;
        let rows = stmt.query_map([now], |r| r.get(0))?;
        Ok(rows.collect::<rusqlite::Result<Vec<i64>>>()?)
    }

    /// Take the mission for one tick, until `now + MISSION_LEASE_SECS`.
    /// `false`: another tick (the hub's or a desktop's on the same store)
    /// holds it. The wake the tick answers is spent: `next_wake_at` goes
    /// back to unset, so a [`Self::wake_mission`] while the tick runs lands
    /// and [`Self::release_mission_lease`] keeps it (review r01/r06). A
    /// lease a crashed tick left expires with the mission still due.
    pub fn take_mission_lease(&self, mission_id: i64, now: i64) -> Result<bool, IpcError> {
        Ok(self.conn.execute(
            "UPDATE orchestration_projects SET lease_until = ?1, next_wake_at = NULL \
             WHERE id = ?2 AND (lease_until IS NULL OR lease_until < ?3)",
            rusqlite::params![now + MISSION_LEASE_SECS, mission_id, now],
        )? == 1)
    }

    /// Give the lease back and say when to look next (`None`: only when
    /// something wakes it). A wake that landed while the tick held the
    /// lease is kept when it is sooner: the tick may have read the mission
    /// before what woke it happened.
    pub fn release_mission_lease(
        &self,
        mission_id: i64,
        next_wake_at: Option<i64>,
        snapshot_at: Option<i64>,
    ) -> Result<(), IpcError> {
        self.conn.execute(
            "UPDATE orchestration_projects SET lease_until = NULL, \
               next_wake_at = CASE WHEN next_wake_at IS NULL THEN ?1 \
                 WHEN ?1 IS NULL THEN next_wake_at \
                 ELSE MIN(next_wake_at, ?1) END, \
               last_snapshot_at = COALESCE(?2, last_snapshot_at) \
             WHERE id = ?3",
            rusqlite::params![next_wake_at, snapshot_at, mission_id],
        )?;
        Ok(())
    }

    /// The attempts at the mission's members, counted. The last activity is
    /// the newest task start or finish, or the last output of an open run's
    /// worker session: a run that works for hours is progress (w05-5). A
    /// headless check has no session, so its start stands.
    pub fn mission_task_counts(&self, mission_id: i64) -> Result<MissionTaskCounts, IpcError> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*), \
               COALESCE(SUM(t.state IN ('queued','running')), 0), \
               MAX(COALESCE(t.finished_at, t.started_at, t.created_at)), \
               (SELECT MAX(s.last_activity_at) FROM sessions s \
                 WHERE s.id IN (SELECT t2.worker_session_id FROM tasks t2 \
                   JOIN work_items i2 ON i2.id = t2.work_item_id \
                  WHERE i2.orchestration_project_id = ?1 \
                    AND t2.state IN ('queued','running') \
                    AND COALESCE(t2.role, '') <> 'wrapup')) \
             FROM tasks t JOIN work_items i ON i.id = t.work_item_id \
             WHERE i.orchestration_project_id = ?1 AND COALESCE(t.role, '') <> 'wrapup'",
            [mission_id],
            |r| {
                let tasks: Option<i64> = r.get(2)?;
                let workers: Option<i64> = r.get(3)?;
                Ok(MissionTaskCounts {
                    total: r.get(0)?,
                    open: r.get(1)?,
                    last_activity_at: tasks.max(workers),
                })
            },
        )?)
    }

    /// When anyone but the loop last made the mission `active` (its start or
    /// a person's resume). The no-progress brake counts from here as well as
    /// from its runs, so a resume gets a full window before it pauses again.
    pub fn mission_resumed_at(&self, mission_id: i64) -> Result<Option<i64>, IpcError> {
        Ok(self.conn.query_row(
            "SELECT MAX(at) FROM orchestration_events \
             WHERE orchestration_project_id = ?1 AND kind = 'state' AND actor <> 'loop' \
               AND json_extract(payload, '$.to') = 'active'",
            [mission_id],
            |r| r.get(0),
        )?)
    }

    /// What the mission has spent, in micro-USD: the usage of every session
    /// that ran an attempt at one of its members, plus its planner's
    /// `claude -p` runs (`aux_usage`, redesign 8.2). A worker whose session
    /// row was deleted (a lane relay, a cancel, Clean up) counts what it had
    /// spent then (`tasks.worker_spent_micros`, migration 227).
    pub fn mission_cost_micros(&self, mission_id: i64) -> Result<i64, IpcError> {
        Ok(self.conn.query_row(
            "SELECT (SELECT COALESCE(SUM(s.usage_cost_micros), 0) FROM sessions s \
                     WHERE s.id IN (SELECT t.worker_session_id FROM tasks t \
                                    JOIN work_items i ON i.id = t.work_item_id \
                                    WHERE i.orchestration_project_id = ?1 \
                                      AND COALESCE(t.role, '') <> 'wrapup')) \
                  + (SELECT COALESCE(SUM(t.worker_spent_micros), 0) FROM tasks t \
                     JOIN work_items i ON i.id = t.work_item_id \
                     WHERE i.orchestration_project_id = ?1 \
                       AND COALESCE(t.role, '') <> 'wrapup') \
                  + (SELECT COALESCE(SUM(cost_micros), 0) FROM aux_usage \
                     WHERE mission_id = ?1)",
            [mission_id],
            |r| r.get(0),
        )?)
    }

    /// What one run costs on average: the usage of the worker sessions of
    /// finished runs over their count, for `mission_id`'s members, or for
    /// every mission's when `None`. `None` until a finished run spent
    /// something. A worker session can carry more than one run, so this is an
    /// estimate, as the phone's spend ask shows it. A finished run whose
    /// worker's row was deleted counts, with what that worker had spent
    /// (migration 227).
    pub fn run_cost_estimate(
        &self,
        mission_id: Option<i64>,
    ) -> Result<Option<(i64, i64)>, IpcError> {
        let (runs, spent): (i64, i64) = self.conn.query_row(
            "WITH done AS ( \
                 SELECT t.id, t.worker_session_id, t.worker_spent_micros FROM tasks t \
                   JOIN work_items i ON i.id = t.work_item_id \
                  WHERE t.finished_at IS NOT NULL \
                    AND (t.worker_session_id IS NOT NULL OR t.worker_spent_micros IS NOT NULL) \
                    AND i.orchestration_project_id IS NOT NULL \
                    AND COALESCE(t.role, '') <> 'wrapup' \
                    AND (?1 IS NULL OR i.orchestration_project_id = ?1)) \
             SELECT (SELECT COUNT(*) FROM done), \
                    (SELECT COALESCE(SUM(s.usage_cost_micros), 0) FROM sessions s \
                      WHERE s.id IN (SELECT worker_session_id FROM done)) \
                    + (SELECT COALESCE(SUM(worker_spent_micros), 0) FROM done)",
            [mission_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        Ok((runs > 0 && spent > 0).then(|| (spent / runs, runs)))
    }

    /// Planner calls logged since `since` (events of kind `planned`).
    pub fn mission_planner_runs_since(&self, mission_id: i64, since: i64) -> Result<i64, IpcError> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM orchestration_events \
             WHERE orchestration_project_id = ?1 AND kind = 'planned' AND at >= ?2",
            rusqlite::params![mission_id, since],
            |r| r.get(0),
        )?)
    }

    /// Whether `mission_id` holds an open card whose decision id is `prefix`
    /// or starts with `prefix:` (a brake's ask, w05-1).
    pub fn open_card_with_decision_prefix(
        &self,
        mission_id: i64,
        prefix: &str,
    ) -> Result<bool, IpcError> {
        Ok(self
            .conn
            .query_row(
                "SELECT 1 FROM orchestration_cards \
                 WHERE orchestration_project_id = ?1 AND state = 'open' \
                   AND (decision_id = ?2 \
                        OR substr(decision_id, 1, length(?2) + 1) = ?2 || ':') \
                 LIMIT 1",
                rusqlite::params![mission_id, prefix],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    /// Add a card. A `decision_id` already carded answers `Ok(None)`: the
    /// planner's command becomes one card however often it repeats it.
    pub fn add_card(&self, mission_id: i64, c: &NewCard<'_>) -> Result<Option<CardRow>, IpcError> {
        if !CARD_KINDS.contains(&c.kind) {
            return Err(IpcError::new(
                codes::E_INVALID,
                format!("card kind {:?}; one of {}", c.kind, CARD_KINDS.join(", ")),
            ));
        }
        // Already carded: the same answer whether or not the mission is at
        // its open-card cap (a repeated ask must not fail the tick).
        let carded = self
            .conn
            .query_row(
                "SELECT 1 FROM orchestration_cards \
                 WHERE orchestration_project_id = ?1 AND decision_id = ?2",
                rusqlite::params![mission_id, c.decision_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if carded {
            return Ok(None);
        }
        let open: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM orchestration_cards \
             WHERE orchestration_project_id = ?1 AND state = 'open'",
            [mission_id],
            |r| r.get(0),
        )?;
        // The loop's own asks and brakes are never refused at the cap
        // (review w28-3): bounded by items, reasons and attempts, and a
        // refused one stalled the tick or left a braked mission paused
        // with no card.
        let loop_ask = c.source == "loop" && c.kind == "ask";
        if open >= CARDS_OPEN_CAP && !loop_ask {
            return Err(IpcError::new(
                codes::E_LIMIT,
                format!("the mission holds {CARDS_OPEN_CAP} open cards; decide some first"),
            ));
        }
        let payload = match &c.payload {
            Some(p) => {
                let t = p.to_string();
                if t.len() > CARD_PAYLOAD_MAX {
                    return Err(IpcError::new(
                        codes::E_LIMIT,
                        format!("a card's payload holds at most {CARD_PAYLOAD_MAX} bytes"),
                    ));
                }
                Some(t)
            }
            None => None,
        };
        let n = self.conn.execute(
            "INSERT OR IGNORE INTO orchestration_cards (orchestration_project_id, decision_id, \
               source, kind, work_item_id, payload, state, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'open', ?7)",
            rusqlite::params![
                mission_id,
                c.decision_id,
                c.source,
                c.kind,
                c.work_item_id,
                payload,
                now_unix()
            ],
        )?;
        if n == 0 {
            return Ok(None);
        }
        self.get_card(self.conn.last_insert_rowid())
    }

    /// Open again the card `decision_id` the loop closed as `stale`, now
    /// that it asks the same again (review w43-5): `add_card` answers
    /// `None` for an id already carded, and a held item released and failed
    /// the same way would otherwise wait with no card. Decided fields are
    /// cleared and `created_at` is now, so it reads as new activity.
    pub fn reopen_stale_card(
        &self,
        mission_id: i64,
        decision_id: &str,
    ) -> Result<Option<CardRow>, IpcError> {
        let id: Option<i64> = self
            .conn
            .query_row(
                "UPDATE orchestration_cards SET state = 'open', decided_by = NULL, \
                   decided_at = NULL, note = NULL, created_at = ?3 \
                 WHERE orchestration_project_id = ?1 AND decision_id = ?2 AND state = 'stale' \
                 RETURNING id",
                rusqlite::params![mission_id, decision_id, now_unix()],
                |r| r.get(0),
            )
            .optional()?;
        match id {
            Some(id) => self.get_card(id),
            None => Ok(None),
        }
    }

    pub fn get_card(&self, id: i64) -> Result<Option<CardRow>, IpcError> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {CARD_COLUMNS} FROM orchestration_cards WHERE id = ?1"),
                [id],
                map_card,
            )
            .optional()?)
    }

    /// A mission's cards: the open ones, then the newest decided, at most
    /// `limit` in all.
    pub fn mission_cards(&self, mission_id: i64, limit: i64) -> Result<Vec<CardRow>, IpcError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {CARD_COLUMNS} FROM orchestration_cards \
             WHERE orchestration_project_id = ?1 \
             ORDER BY state = 'open' DESC, id DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(rusqlite::params![mission_id, limit], map_card)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Close an open card: `applied`, `dismissed`, `refused` or `stale`.
    /// `Ok(false)`: it was not open (decided meanwhile), and nothing changed.
    pub fn decide_card(
        &self,
        id: i64,
        state: &str,
        by: &str,
        note: Option<&str>,
    ) -> Result<bool, IpcError> {
        if state == "open" || !CARD_STATES.contains(&state) {
            return Err(IpcError::new(
                codes::E_INVALID,
                format!("a card is closed as applied, dismissed, refused or stale, not {state}"),
            ));
        }
        let note: Option<String> = note.map(|n| n.chars().take(500).collect());
        Ok(self.conn.execute(
            "UPDATE orchestration_cards SET state = ?1, decided_by = ?2, decided_at = ?3, \
               note = COALESCE(?4, note) \
             WHERE id = ?5 AND state = 'open'",
            rusqlite::params![state, by, now_unix(), note, id],
        )? == 1)
    }

    /// Sign a grant for the mission's current plan.
    pub fn add_grant(&self, mission_id: i64, g: &NewGrant<'_>) -> Result<GrantRow, IpcError> {
        let plan_version: i64 = self
            .conn
            .query_row(
                "SELECT plan_version FROM orchestration_projects WHERE id = ?1",
                [mission_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| IpcError::new(codes::E_NOTFOUND, format!("mission {mission_id}")))?;
        let hosts = g
            .hosts
            .as_ref()
            .map(|h| serde_json::to_string(h).unwrap_or_else(|_| "[]".into()));
        self.conn.execute(
            "INSERT INTO orchestration_grants (orchestration_project_id, plan_version, level, \
               granted_by, hosts, budget_micros, max_parallel, created_at, expires_at, profile) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            rusqlite::params![
                mission_id,
                plan_version,
                g.level,
                g.granted_by,
                hosts,
                g.budget_micros,
                g.max_parallel,
                now_unix(),
                g.expires_at,
                g.profile
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        self.conn
            .query_row(
                &format!("SELECT {GRANT_COLUMNS} FROM orchestration_grants WHERE id = ?1"),
                [id],
                map_grant,
            )
            .map_err(Into::into)
    }

    /// The newest grant that still holds at `now`: not revoked, not
    /// expired, and signed for the plan the mission has now. A grant until
    /// the mission completes holds only while the mission is finite: one
    /// made continuous never ends, so the switch revokes it
    /// ([`Self::update_mission`]) and a switch back needs a new grant.
    pub fn live_mission_grant(
        &self,
        mission_id: i64,
        now: i64,
    ) -> Result<Option<GrantRow>, IpcError> {
        Ok(self
            .conn
            .query_row(
                &format!(
                    "SELECT {GRANT_COLUMNS} FROM orchestration_grants g \
                     WHERE orchestration_project_id = ?1 AND revoked_at IS NULL \
                       AND expires_at > ?2 \
                       AND plan_version = (SELECT plan_version FROM orchestration_projects \
                                           WHERE id = g.orchestration_project_id) \
                       AND (expires_at < ?3 \
                            OR (SELECT mode FROM orchestration_projects \
                                WHERE id = g.orchestration_project_id) = 'finite') \
                     ORDER BY id DESC LIMIT 1"
                ),
                rusqlite::params![mission_id, now, GRANT_UNTIL_DONE_AT],
                map_grant,
            )
            .optional()?)
    }

    /// Whether a new session on `host` falls inside a running mission's
    /// grant at `now` (review 2026-10-17, F2, "Autopilot"): an ACTIVE
    /// mission holds a live grant ([`Self::live_mission_grant`]: not
    /// revoked, not expired — its hours — and signed for the plan it has
    /// now) whose hosts include `host` (or name none), whose budget is not
    /// spent and whose parallel cap has room. The operator guard lets such
    /// a start through without a card at Autopilot only. `host` is `None`
    /// when fleet picks it (a task's start with no host): only a grant that
    /// names no hosts covers that.
    pub fn start_inside_mission_grant(
        &self,
        host: Option<&str>,
        now: i64,
    ) -> Result<bool, IpcError> {
        let ids: Vec<i64> = self
            .conn
            .prepare_cached("SELECT id FROM orchestration_projects WHERE state = 'active'")?
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for id in ids {
            if self.grant_covers_start(id, host, 1, now)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// [`Self::start_inside_mission_grant`] for `sessions` new sessions on
    /// a task of mission `mission_id` (`work_link` start / run / resume):
    /// only that mission's own grant covers them, the mission must be
    /// active, and its parallel cap must have room for every one of them
    /// (all the siblings of a multi-repo start). Another mission's grant
    /// never covers a task that is not its own (review r3).
    pub fn mission_start_inside_grant(
        &self,
        mission_id: i64,
        host: Option<&str>,
        sessions: i64,
        now: i64,
    ) -> Result<bool, IpcError> {
        let active: bool = self
            .conn
            .prepare_cached(
                "SELECT EXISTS (SELECT 1 FROM orchestration_projects \
                 WHERE id = ?1 AND state = 'active')",
            )?
            .query_row([mission_id], |r| r.get(0))?;
        Ok(active && self.grant_covers_start(mission_id, host, sessions, now)?)
    }

    /// Whether mission `id`'s live grant covers `sessions` new sessions on
    /// `host`: its hosts, its budget, its parallel cap. The cap counts the
    /// mission's open tasks plus its members' live linked sessions that run
    /// no task of the mission (a start or resume on a member makes no task
    /// row): the same open count the loop dispatches against, so a finished
    /// run's idle worker or the wrap-up session takes no slot (review 456).
    fn grant_covers_start(
        &self,
        id: i64,
        host: Option<&str>,
        sessions: i64,
        now: i64,
    ) -> Result<bool, IpcError> {
        let Some(g) = self.live_mission_grant(id, now)? else {
            return Ok(false);
        };
        if g.hosts
            .as_ref()
            .is_some_and(|hs| !host.is_some_and(|host| hs.iter().any(|h| h == host)))
        {
            return Ok(false);
        }
        if let Some(budget) = g.budget_micros {
            if self.mission_cost_micros(id)? >= budget {
                return Ok(false);
            }
        }
        if let Some(cap) = g.max_parallel {
            let open =
                self.mission_task_counts(id)?.open + self.mission_untasked_member_sessions(id)?;
            if open + sessions.max(1) > cap {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// The mission work item `item_id` belongs to, if any.
    pub fn work_item_mission(&self, item_id: i64) -> Result<Option<i64>, IpcError> {
        Ok(self
            .conn
            .prepare_cached("SELECT orchestration_project_id FROM work_items WHERE id = ?1")?
            .query_row([item_id], |r| r.get(0))
            .optional()?
            .flatten())
    }

    /// How many live sessions are linked to the mission's members without
    /// being the worker of any of its tasks: a `work_link` start or resume
    /// on a member. A task's worker is on the open-task count while its
    /// task is open and off the cap once it finished (it stays up for
    /// review or tidy); a wrap-up session is a task's worker too. A ghost
    /// row keeps its participant and link until it is reaped, but runs
    /// nothing.
    fn mission_untasked_member_sessions(&self, mission_id: i64) -> Result<i64, IpcError> {
        Ok(self
            .conn
            .prepare_cached(
                "SELECT COUNT(DISTINCT p.session_id) FROM work_links l \
                   JOIN participants p ON p.id = l.participant_id AND p.retired_at IS NULL \
                   JOIN sessions s ON s.id = p.session_id AND s.status != 'ghost' \
                   JOIN work_items i ON i.id = l.item_id \
                 WHERE i.orchestration_project_id = ?1 AND l.ended_at IS NULL \
                   AND l.state = 'confirmed' \
                   AND NOT EXISTS (SELECT 1 FROM tasks t \
                                   JOIN work_items ti ON ti.id = t.work_item_id \
                                   WHERE t.worker_session_id = p.session_id \
                                     AND ti.orchestration_project_id = ?1)",
            )?
            .query_row([mission_id], |r| r.get(0))?)
    }

    /// Revoke every live grant of the mission. Answers how many.
    pub fn revoke_grants(&self, mission_id: i64) -> Result<usize, IpcError> {
        Ok(self.conn.execute(
            "UPDATE orchestration_grants SET revoked_at = ?1 \
             WHERE orchestration_project_id = ?2 AND revoked_at IS NULL",
            rusqlite::params![now_unix(), mission_id],
        )?)
    }

    /// Bump the mission's plan version: a change to what it may do voids the
    /// grants signed for the old plan. A repo added
    /// ([`Self::set_mission_repo`]) calls it. Raising the policy is meant to
    /// as well, but which policy or level changes count as raised is not
    /// decided yet, so `update_mission` does not call it.
    pub fn bump_plan_version(&self, mission_id: i64) -> Result<(), IpcError> {
        self.conn.execute(
            "UPDATE orchestration_projects SET plan_version = plan_version + 1 WHERE id = ?1",
            [mission_id],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;

/// [`Store::wake_session_missions`] on a caller's connection — reconcile's
/// transaction, where a session's `ci_status` is seen to move.
pub(super) fn wake_session_missions_in_tx(
    conn: &rusqlite::Connection,
    session_id: i64,
) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE orchestration_projects SET next_wake_at = ?1 \
         WHERE state = 'active' AND (next_wake_at IS NULL OR next_wake_at > ?1) \
           AND id IN ( \
             SELECT i.orchestration_project_id FROM work_items i \
             WHERE i.orchestration_project_id IS NOT NULL AND i.id IN ( \
               SELECT work_item_id FROM tasks WHERE worker_session_id = ?2 \
               UNION SELECT l.item_id FROM work_links l \
                 JOIN participants p ON p.id = l.participant_id \
                 WHERE p.session_id = ?2 AND l.state = 'confirmed' AND l.ended_at IS NULL))",
        rusqlite::params![now_unix(), session_id],
    )
}

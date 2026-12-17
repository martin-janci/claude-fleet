//! Agent runtime rows (migration 173): the rules a person grants the
//! built-in agents, each rule's poll cursor, the jobs the pollers found and
//! the writes a job proposes. The runtime is `service::agents`; the design
//! is `docs/superpowers/specs/2026-10-11-review-and-support-agents-design.md`.

use super::Store;
use rusqlite::{params, OptionalExtension, Row};

/// The agents a rule may name: the built-in ones, and `fleet`, a catalog
/// `fleet_agent` definition (the rule's `definition`).
pub const AGENT_KINDS: [&str; 3] = ["review", "support", "fleet"];

/// What a rule lets its agent do, least first.
pub const AGENT_LEVELS: [&str; 3] = ["watch", "propose", "act"];

/// `agent_jobs.state` values.
pub const AGENT_JOB_STATES: [&str; 6] = [
    "pending",
    "running",
    "done",
    "failed",
    "skipped",
    "needs_person",
];

/// `agent_actions.state` values.
pub const AGENT_ACTION_STATES: [&str; 6] = [
    "pending", "approved", "rejected", "executed", "failed", "expired",
];

/// Longest `config` JSON a rule carries (the migration's CHECK).
pub const AGENT_CONFIG_MAX_CHARS: usize = 8000;

/// Longest `bindings` JSON a rule carries (migration 185's CHECK).
pub const AGENT_BINDINGS_MAX_CHARS: usize = 8000;

/// Longest `definition` name (migration 185's CHECK).
pub const AGENT_DEFINITION_MAX_CHARS: usize = 100;

/// Longest `scope` text (the migration's CHECK).
pub const AGENT_SCOPE_MAX_CHARS: usize = 300;

/// A person's standing rule for one agent on one scope.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentRuleRow {
    pub id: i64,
    pub agent: String,
    pub scope: String,
    pub level: String,
    pub host_alias: String,
    pub project_id: Option<i64>,
    /// The agent's options, a JSON object.
    pub config: String,
    pub granted_by: String,
    pub granted_at: i64,
    pub expires_at: Option<i64>,
    /// `fleet`: the catalog definition the rule runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<String>,
    /// `fleet`: the store bindings, a JSON array (`[]` otherwise).
    #[serde(default = "no_bindings")]
    pub bindings: String,
}

fn no_bindings() -> String {
    "[]".into()
}

impl AgentRuleRow {
    /// In force at `now`: not expired.
    pub fn active_at(&self, now: i64) -> bool {
        self.expires_at.is_none_or(|e| e > now)
    }
}

/// A rule to write; `(agent, scope)` replaces an existing one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAgentRule {
    pub agent: String,
    pub scope: String,
    pub level: String,
    pub host_alias: String,
    pub project_id: Option<i64>,
    pub config: String,
    pub granted_by: String,
    pub granted_at: i64,
    pub expires_at: Option<i64>,
    /// `fleet` only (and then required).
    pub definition: Option<String>,
    /// A JSON array; `[]` for a built-in agent.
    pub bindings: String,
}

/// Where a rule's poller stopped.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentCursorRow {
    pub rule_id: i64,
    pub polled_at: i64,
    pub cursor: Option<String>,
}

/// One job.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentJobRow {
    pub id: i64,
    pub rule_id: Option<i64>,
    pub agent: String,
    pub subject: String,
    pub trigger: String,
    pub dedup_key: String,
    pub state: String,
    pub attempts: u32,
    pub next_attempt_at: i64,
    pub lease_until: Option<i64>,
    pub error_kind: Option<String>,
    pub error: Option<String>,
    /// The run's JSON answer.
    pub result: Option<String>,
    pub cost_micros: i64,
    pub created_at: i64,
    pub updated_at: i64,
}

/// A job a poller found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewAgentJob {
    pub rule_id: i64,
    pub agent: String,
    pub subject: String,
    pub trigger: String,
    pub dedup_key: String,
    /// Not before this time (a debounce); usually now.
    pub not_before: i64,
}

/// How a run of a job ended, as the store records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentJobEnd {
    /// Finished in a final state (`done`, `failed`, `skipped`,
    /// `needs_person`), with the run's answer and error, if any.
    Final {
        state: &'static str,
        result: Option<String>,
        error_kind: Option<String>,
        error: Option<String>,
    },
    /// Failed, to be tried again at `at`.
    Retry {
        at: i64,
        error_kind: String,
        error: String,
    },
}

/// One write a job proposes.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentActionRow {
    pub id: i64,
    pub job_id: i64,
    pub kind: String,
    /// Exactly what will be sent, a JSON value.
    pub payload: String,
    pub state: String,
    pub decided_by: Option<String>,
    pub decided_at: Option<i64>,
    pub executed_at: Option<i64>,
    pub error: Option<String>,
    pub created_at: i64,
}

const RULE_COLS: &str = "id, agent, scope, level, host_alias, project_id, config, \
                         granted_by, granted_at, expires_at, definition, bindings";
const JOB_COLS: &str = "id, rule_id, agent, subject, trigger, dedup_key, state, attempts, \
                        next_attempt_at, lease_until, error_kind, error, result, cost_micros, \
                        created_at, updated_at";
const ACTION_COLS: &str = "id, job_id, kind, payload, state, decided_by, decided_at, \
                           executed_at, error, created_at";

/// [`ACTION_COLS`] for a query that names `agent_actions` as `a`.
fn action_cols_of_a() -> String {
    ACTION_COLS
        .split(", ")
        .map(|c| format!("a.{}", c.trim()))
        .collect::<Vec<_>>()
        .join(", ")
}

fn rule_row(r: &Row<'_>) -> rusqlite::Result<AgentRuleRow> {
    Ok(AgentRuleRow {
        id: r.get(0)?,
        agent: r.get(1)?,
        scope: r.get(2)?,
        level: r.get(3)?,
        host_alias: r.get(4)?,
        project_id: r.get(5)?,
        config: r.get(6)?,
        granted_by: r.get(7)?,
        granted_at: r.get(8)?,
        expires_at: r.get(9)?,
        definition: r.get(10)?,
        bindings: r.get(11)?,
    })
}

fn job_row(r: &Row<'_>) -> rusqlite::Result<AgentJobRow> {
    Ok(AgentJobRow {
        id: r.get(0)?,
        rule_id: r.get(1)?,
        agent: r.get(2)?,
        subject: r.get(3)?,
        trigger: r.get(4)?,
        dedup_key: r.get(5)?,
        state: r.get(6)?,
        attempts: r.get(7)?,
        next_attempt_at: r.get(8)?,
        lease_until: r.get(9)?,
        error_kind: r.get(10)?,
        error: r.get(11)?,
        result: r.get(12)?,
        cost_micros: r.get(13)?,
        created_at: r.get(14)?,
        updated_at: r.get(15)?,
    })
}

fn action_row(r: &Row<'_>) -> rusqlite::Result<AgentActionRow> {
    Ok(AgentActionRow {
        id: r.get(0)?,
        job_id: r.get(1)?,
        kind: r.get(2)?,
        payload: r.get(3)?,
        state: r.get(4)?,
        decided_by: r.get(5)?,
        decided_at: r.get(6)?,
        executed_at: r.get(7)?,
        error: r.get(8)?,
        created_at: r.get(9)?,
    })
}

fn invalid(msg: String) -> rusqlite::Error {
    rusqlite::Error::InvalidParameterName(msg)
}

/// [`Store::agent_rule_cost_since`]'s statement (`?1` the rule, `?2` since
/// when), named so the 232 upgrade test checks the plan of the statement
/// that is issued (review w07-6).
pub(crate) const AGENT_RULE_COST_SINCE_SQL: &str =
    "SELECT COALESCE(SUM(t.cost_micros), 0) FROM run_trace t \
     JOIN agent_jobs j ON j.id = CAST(substr(t.run_ref, 7) AS INTEGER) \
     WHERE t.at >= ?2 AND t.phase = 'settle' AND t.run_ref LIKE 'agent:%' \
       AND j.rule_id = ?1";

impl Store {
    /// Write a rule, replacing the one with the same `(agent, scope)`.
    /// Returns its id. Refuses an unknown agent or level and over-long or
    /// malformed fields before SQLite's CHECK would.
    pub fn grant_agent_rule(&self, rule: &NewAgentRule) -> Result<i64, rusqlite::Error> {
        if !AGENT_KINDS.contains(&rule.agent.as_str()) {
            return Err(invalid(format!(
                "agent must be one of {}",
                AGENT_KINDS.join(", ")
            )));
        }
        if !AGENT_LEVELS.contains(&rule.level.as_str()) {
            return Err(invalid(format!(
                "level must be one of {}",
                AGENT_LEVELS.join(", ")
            )));
        }
        if rule.scope.is_empty() || rule.scope.chars().count() > AGENT_SCOPE_MAX_CHARS {
            return Err(invalid(format!(
                "scope must be 1-{AGENT_SCOPE_MAX_CHARS} characters"
            )));
        }
        if rule.config.chars().count() > AGENT_CONFIG_MAX_CHARS {
            return Err(invalid(format!(
                "config must be at most {AGENT_CONFIG_MAX_CHARS} characters"
            )));
        }
        if !serde_json::from_str::<serde_json::Value>(&rule.config).is_ok_and(|v| v.is_object()) {
            return Err(invalid("config must be a JSON object".into()));
        }
        match (&rule.definition, rule.agent == "fleet") {
            (Some(d), true) if !d.is_empty() && d.chars().count() <= AGENT_DEFINITION_MAX_CHARS => {
            }
            (None, false) => {}
            _ => {
                return Err(invalid(
                    "a fleet rule names its definition, and only a fleet rule does".into(),
                ))
            }
        }
        if rule.bindings.chars().count() > AGENT_BINDINGS_MAX_CHARS
            || !serde_json::from_str::<serde_json::Value>(&rule.bindings)
                .is_ok_and(|v| v.is_array())
        {
            return Err(invalid(format!(
                "bindings must be a JSON array of at most {AGENT_BINDINGS_MAX_CHARS} characters"
            )));
        }
        self.conn.query_row(
            "INSERT INTO agent_rules \
               (agent, scope, level, host_alias, project_id, config, granted_by, granted_at, \
                expires_at, definition, bindings) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) \
             ON CONFLICT(agent, scope) DO UPDATE SET level = excluded.level, \
               host_alias = excluded.host_alias, project_id = excluded.project_id, \
               config = excluded.config, granted_by = excluded.granted_by, \
               granted_at = excluded.granted_at, expires_at = excluded.expires_at, \
               definition = excluded.definition, bindings = excluded.bindings \
             RETURNING id",
            params![
                rule.agent,
                rule.scope,
                rule.level,
                rule.host_alias,
                rule.project_id,
                rule.config,
                rule.granted_by,
                rule.granted_at,
                rule.expires_at,
                rule.definition,
                rule.bindings
            ],
            |r| r.get(0),
        )
    }

    /// Remove one rule. `true` when there was one. Its cursor goes with it;
    /// its jobs stay, without the rule. Its pending actions end `expired`
    /// (w15-2): nothing would answer for them, and an approval must not
    /// send what the person revoked.
    pub fn revoke_agent_rule(&self, id: i64) -> Result<bool, rusqlite::Error> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE agent_actions SET state = 'expired', decided_by = 'revoked', \
               decided_at = ?2, error = 'the rule was revoked' \
             WHERE state = 'pending' \
               AND job_id IN (SELECT id FROM agent_jobs WHERE rule_id = ?1)",
            params![id, super::now_unix()],
        )?;
        let n = tx.execute("DELETE FROM agent_rules WHERE id = ?1", params![id])?;
        tx.commit()?;
        Ok(n > 0)
    }

    /// End `expired` every pending action whose job lost its rule: a
    /// revoke before #1140 left them `pending` for good, still counted in
    /// Needs you (review 23b w02-6). Every job is inserted with a rule, so
    /// a job without one had its rule revoked (`ON DELETE SET NULL`,
    /// migration 185). Returns how many ended.
    pub fn expire_orphaned_agent_actions(&self) -> Result<usize, rusqlite::Error> {
        self.conn.execute(
            "UPDATE agent_actions SET state = 'expired', decided_by = 'revoked', \
               decided_at = ?1, error = 'the rule was revoked' \
             WHERE state = 'pending' \
               AND job_id IN (SELECT id FROM agent_jobs WHERE rule_id IS NULL)",
            params![super::now_unix()],
        )
    }

    /// Remove every rule (the agents' Pause all). Returns how many went.
    /// Every pending action of a rule ends `expired`, as on a revoke.
    pub fn revoke_all_agent_rules(&self) -> Result<usize, rusqlite::Error> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "UPDATE agent_actions SET state = 'expired', decided_by = 'revoked', \
               decided_at = ?1, error = 'the rule was revoked' \
             WHERE state = 'pending' \
               AND job_id IN (SELECT id FROM agent_jobs WHERE rule_id IS NOT NULL)",
            params![super::now_unix()],
        )?;
        let n = tx.execute("DELETE FROM agent_rules", [])?;
        tx.commit()?;
        Ok(n)
    }

    /// Every rule, expired ones included, by id.
    pub fn list_agent_rules(&self) -> Result<Vec<AgentRuleRow>, rusqlite::Error> {
        let mut stmt = self
            .conn
            .prepare(&format!("SELECT {RULE_COLS} FROM agent_rules ORDER BY id"))?;
        let rows = stmt.query_map([], rule_row)?;
        rows.collect()
    }

    /// One rule by id.
    pub fn agent_rule(&self, id: i64) -> Result<Option<AgentRuleRow>, rusqlite::Error> {
        self.conn
            .query_row(
                &format!("SELECT {RULE_COLS} FROM agent_rules WHERE id = ?1"),
                params![id],
                rule_row,
            )
            .optional()
    }

    /// Where rule `rule_id`'s poller stopped, if it ever ran.
    pub fn agent_cursor(&self, rule_id: i64) -> Result<Option<AgentCursorRow>, rusqlite::Error> {
        self.conn
            .query_row(
                "SELECT rule_id, polled_at, cursor FROM agent_cursors WHERE rule_id = ?1",
                params![rule_id],
                |r| {
                    Ok(AgentCursorRow {
                        rule_id: r.get(0)?,
                        polled_at: r.get(1)?,
                        cursor: r.get(2)?,
                    })
                },
            )
            .optional()
    }

    /// Record a finished poll of rule `rule_id` and every job it found, in
    /// one transaction, so a crash between the two neither loses the jobs
    /// nor polls past them. A job whose `(agent, dedup_key)` exists already
    /// is not written again. Returns how many jobs are new.
    pub fn record_agent_poll(
        &self,
        rule_id: i64,
        polled_at: i64,
        cursor: Option<&str>,
        jobs: &[NewAgentJob],
    ) -> Result<usize, rusqlite::Error> {
        let tx = self.conn.unchecked_transaction()?;
        let mut added = 0;
        for j in jobs {
            added += tx.execute(
                "INSERT INTO agent_jobs \
                   (rule_id, agent, subject, trigger, dedup_key, next_attempt_at, created_at, \
                    updated_at) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7) \
                 ON CONFLICT(agent, dedup_key) DO NOTHING",
                params![
                    j.rule_id,
                    j.agent,
                    j.subject,
                    j.trigger,
                    j.dedup_key,
                    j.not_before.max(polled_at),
                    polled_at
                ],
            )?;
        }
        tx.execute(
            "INSERT INTO agent_cursors (rule_id, polled_at, cursor) VALUES (?1, ?2, ?3) \
             ON CONFLICT(rule_id) DO UPDATE SET polled_at = excluded.polled_at, \
               cursor = excluded.cursor",
            params![rule_id, polled_at, cursor],
        )?;
        tx.commit()?;
        Ok(added)
    }

    /// Stamp a poll attempt that failed: `polled_at` moves, the cursor
    /// stays, so the rule waits its interval before the next try (w72-1).
    pub fn touch_agent_poll(&self, rule_id: i64, polled_at: i64) -> Result<(), rusqlite::Error> {
        self.conn.execute(
            "INSERT INTO agent_cursors (rule_id, polled_at, cursor) VALUES (?1, ?2, NULL) \
             ON CONFLICT(rule_id) DO UPDATE SET polled_at = excluded.polled_at",
            params![rule_id, polled_at],
        )?;
        Ok(())
    }

    /// Put every running job whose lease ran out back to `pending` (its
    /// runner died with the process, or never answered). Returns how many.
    pub fn release_stale_agent_jobs(&self, now: i64) -> Result<usize, rusqlite::Error> {
        self.conn.execute(
            "UPDATE agent_jobs SET state = 'pending', lease_until = NULL, updated_at = ?1 \
             WHERE state = 'running' AND (lease_until IS NULL OR lease_until <= ?1)",
            params![now],
        )
    }

    /// Claim up to `limit` due jobs of the given agents: `pending`, due by
    /// `now`, oldest first, at most one per subject, and none for a subject
    /// that already has a running job. Each comes back `running` with a
    /// lease to `now + lease_secs`.
    pub fn claim_agent_jobs(
        &self,
        agents: &[&str],
        now: i64,
        limit: usize,
        lease_secs: i64,
    ) -> Result<Vec<AgentJobRow>, rusqlite::Error> {
        if agents.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let tx = self.immediate_transaction()?;
        let picked: Vec<i64> = {
            let mut stmt = tx.prepare(
                "SELECT j.id, j.agent, j.subject FROM agent_jobs j \
                 WHERE j.state = 'pending' AND j.next_attempt_at <= ?1 \
                   AND NOT EXISTS (SELECT 1 FROM agent_jobs r WHERE r.state = 'running' \
                                   AND r.agent = j.agent AND r.subject = j.subject) \
                 ORDER BY j.next_attempt_at, j.id",
            )?;
            let mut rows = stmt.query(params![now])?;
            let mut seen = std::collections::HashSet::new();
            let mut out = Vec::new();
            while let Some(r) = rows.next()? {
                let (id, agent, subject): (i64, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
                if !agents.contains(&agent.as_str()) || !seen.insert((agent, subject)) {
                    continue;
                }
                out.push(id);
                if out.len() == limit {
                    break;
                }
            }
            out
        };
        let mut claimed = Vec::with_capacity(picked.len());
        for id in picked {
            tx.execute(
                "UPDATE agent_jobs SET state = 'running', lease_until = ?2, \
                   attempts = attempts + 1, updated_at = ?3 WHERE id = ?1",
                params![id, now + lease_secs, now],
            )?;
            claimed.push(tx.query_row(
                &format!("SELECT {JOB_COLS} FROM agent_jobs WHERE id = ?1"),
                params![id],
                job_row,
            )?);
        }
        tx.commit()?;
        Ok(claimed)
    }

    /// Record how a run of job `id` ended, with what it cost.
    pub fn finish_agent_job(
        &self,
        id: i64,
        end: &AgentJobEnd,
        cost_micros: i64,
        now: i64,
    ) -> Result<(), rusqlite::Error> {
        match end {
            AgentJobEnd::Final {
                state,
                result,
                error_kind,
                error,
            } => {
                if *state == "pending" || *state == "running" || !AGENT_JOB_STATES.contains(state) {
                    return Err(invalid(format!("{state:?} is not a final job state")));
                }
                self.conn.execute(
                    "UPDATE agent_jobs SET state = ?2, result = ?3, error_kind = ?4, \
                       error = ?5, lease_until = NULL, cost_micros = cost_micros + ?6, \
                       updated_at = ?7 WHERE id = ?1",
                    params![id, state, result, error_kind, error, cost_micros, now],
                )?;
            }
            AgentJobEnd::Retry {
                at,
                error_kind,
                error,
            } => {
                // A deferral (a cooldown) did no work, so it gives back the
                // attempt its claim counted: the retry cap and the backoff
                // count real runs only.
                self.conn.execute(
                    "UPDATE agent_jobs SET state = 'pending', next_attempt_at = ?2, \
                       error_kind = ?3, error = ?4, lease_until = NULL, \
                       attempts = CASE WHEN ?3 = 'deferred' THEN MAX(attempts - 1, 0) \
                                  ELSE attempts END, \
                       cost_micros = cost_micros + ?5, updated_at = ?6 WHERE id = ?1",
                    params![id, at, error_kind, error, cost_micros, now],
                )?;
            }
        }
        Ok(())
    }

    /// The newest jobs, of one agent or all.
    pub fn list_agent_jobs(
        &self,
        agent: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AgentJobRow>, rusqlite::Error> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {JOB_COLS} FROM agent_jobs WHERE ?1 IS NULL OR agent = ?1 \
             ORDER BY created_at DESC, id DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![agent, limit as i64], job_row)?;
        rows.collect()
    }

    /// What rule `rule_id`'s jobs spent at `since` or later, in micro-USD.
    ///
    /// Each try's cost on the day it was spent: the `settle` step of the
    /// job's run trace (`service::agents::trace::ended`) carries that try's
    /// cost and when it ended. `agent_jobs.cost_micros` is the job's whole
    /// cost over every try, and its `updated_at` moves on each claim and
    /// deferral, so summing that counted an expensive retried job again on
    /// every day it was touched, and held the instance for good (review
    /// w74-1).
    pub fn agent_rule_cost_since(&self, rule_id: i64, since: i64) -> Result<i64, rusqlite::Error> {
        self.conn
            .query_row(AGENT_RULE_COST_SINCE_SQL, params![rule_id, since], |r| {
                r.get(0)
            })
    }

    /// How many runs of `agent` on `subject` ended (done or needing a
    /// person) since `since`, `except_job` left out: the fleet agents' loop
    /// guard.
    pub fn count_agent_subject_runs(
        &self,
        agent: &str,
        subject: &str,
        since: i64,
        except_job: i64,
    ) -> Result<i64, rusqlite::Error> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM agent_jobs \
             WHERE agent = ?1 AND subject = ?2 AND id <> ?3 AND updated_at >= ?4 \
               AND state IN ('done', 'needs_person')",
            params![agent, subject, except_job, since],
            |r| r.get(0),
        )
    }

    /// When the newest finished run (`done` or `needs_person`) of another
    /// job on `subject` ended: the loop guard's per-subject cooldown.
    pub fn last_agent_subject_run(
        &self,
        agent: &str,
        subject: &str,
        except_job: i64,
    ) -> Result<Option<i64>, rusqlite::Error> {
        self.conn.query_row(
            "SELECT MAX(updated_at) FROM agent_jobs \
             WHERE agent = ?1 AND subject = ?2 AND id <> ?3 AND state IN ('done', 'needs_person')",
            params![agent, subject, except_job],
            |r| r.get(0),
        )
    }

    /// When the newest finished run (`done` or `needs_person`) of another
    /// job of rule `rule_id` on `subject` ended: a fleet agent's cooldown,
    /// per instance.
    pub fn last_agent_rule_subject_run(
        &self,
        agent: &str,
        rule_id: i64,
        subject: &str,
        except_job: i64,
    ) -> Result<Option<i64>, rusqlite::Error> {
        // `agent, subject` first: the `agent_jobs_subject` index.
        self.conn.query_row(
            "SELECT MAX(updated_at) FROM agent_jobs \
             WHERE agent = ?1 AND subject = ?2 AND rule_id = ?3 AND id <> ?4 \
               AND state IN ('done', 'needs_person')",
            params![agent, subject, rule_id, except_job],
            |r| r.get(0),
        )
    }

    /// Whether a later job of rule `rule_id` on `subject` than `job_id` is
    /// still pending: the newer trigger that supersedes a job waiting out a
    /// fleet agent's cooldown.
    pub fn newer_pending_agent_rule_job(
        &self,
        agent: &str,
        rule_id: i64,
        subject: &str,
        job_id: i64,
    ) -> Result<bool, rusqlite::Error> {
        // `agent, subject` first: the `agent_jobs_subject` index.
        self.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM agent_jobs \
             WHERE agent = ?1 AND subject = ?2 AND rule_id = ?3 AND id > ?4 \
               AND state = 'pending')",
            params![agent, subject, rule_id, job_id],
            |r| r.get(0),
        )
    }

    /// One job by id.
    pub fn agent_job(&self, id: i64) -> Result<Option<AgentJobRow>, rusqlite::Error> {
        self.conn
            .query_row(
                &format!("SELECT {JOB_COLS} FROM agent_jobs WHERE id = ?1"),
                params![id],
                job_row,
            )
            .optional()
    }

    /// Rule `rule_id`'s jobs counted by state: `(state, count)`, by state.
    pub fn agent_job_counts(&self, rule_id: i64) -> Result<Vec<(String, i64)>, rusqlite::Error> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT state, COUNT(*) FROM agent_jobs WHERE rule_id = ?1 \
             GROUP BY state ORDER BY state",
        )?;
        let rows = stmt.query_map(params![rule_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect()
    }

    /// Rule `rule_id`'s newest job in `state`.
    pub fn newest_agent_job_in(
        &self,
        rule_id: i64,
        state: &str,
    ) -> Result<Option<AgentJobRow>, rusqlite::Error> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {JOB_COLS} FROM agent_jobs WHERE rule_id = ?1 AND state = ?2 \
                     ORDER BY updated_at DESC, id DESC LIMIT 1"
                ),
                params![rule_id, state],
                job_row,
            )
            .optional()
    }

    /// Rule `rule_id`'s pending job that runs first: the earliest
    /// `next_attempt_at`.
    pub fn next_pending_agent_job(
        &self,
        rule_id: i64,
    ) -> Result<Option<AgentJobRow>, rusqlite::Error> {
        self.conn
            .query_row(
                &format!(
                    "SELECT {JOB_COLS} FROM agent_jobs WHERE rule_id = ?1 AND state = 'pending' \
                     ORDER BY next_attempt_at, id LIMIT 1"
                ),
                params![rule_id],
                job_row,
            )
            .optional()
    }

    /// The actions job `job_id` proposed, oldest first.
    pub fn agent_actions_of_job(
        &self,
        job_id: i64,
    ) -> Result<Vec<AgentActionRow>, rusqlite::Error> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {ACTION_COLS} FROM agent_actions WHERE job_id = ?1 ORDER BY id"
        ))?;
        let rows = stmt.query_map(params![job_id], action_row)?;
        rows.collect()
    }

    /// Queue a write job `job_id` proposes. `payload` must be JSON.
    pub fn insert_agent_action(
        &self,
        job_id: i64,
        kind: &str,
        payload: &str,
        now: i64,
    ) -> Result<i64, rusqlite::Error> {
        self.conn.query_row(
            "INSERT INTO agent_actions (job_id, kind, payload, created_at) \
             VALUES (?1, ?2, ?3, ?4) RETURNING id",
            params![job_id, kind, payload, now],
            |r| r.get(0),
        )
    }

    /// Queue a write already answered: `approved` by the rule itself (an
    /// `act` rule), with `decided_by` saying so. `payload` must be JSON.
    pub fn insert_approved_agent_action(
        &self,
        job_id: i64,
        kind: &str,
        payload: &str,
        decided_by: &str,
        now: i64,
    ) -> Result<i64, rusqlite::Error> {
        self.conn.query_row(
            "INSERT INTO agent_actions (job_id, kind, payload, state, decided_by, decided_at, \
               created_at) \
             VALUES (?1, ?2, ?3, 'approved', ?4, ?5, ?5) RETURNING id",
            params![job_id, kind, payload, decided_by, now],
            |r| r.get(0),
        )
    }

    /// Approved actions waiting for their executor, oldest first, each with
    /// the agent whose job proposed it.
    pub fn approved_agent_actions(
        &self,
        limit: usize,
    ) -> Result<Vec<(String, AgentActionRow)>, rusqlite::Error> {
        let cols = action_cols_of_a();
        let mut stmt = self.conn.prepare(&format!(
            "SELECT j.agent, {cols} FROM agent_actions a JOIN agent_jobs j ON j.id = a.job_id \
             WHERE a.state = 'approved' AND a.executed_at IS NULL \
             ORDER BY a.decided_at, a.id LIMIT ?1"
        ))?;
        let rows = stmt.query_map(params![limit as i64], |r| {
            let agent: String = r.get(0)?;
            Ok((
                agent,
                AgentActionRow {
                    id: r.get(1)?,
                    job_id: r.get(2)?,
                    kind: r.get(3)?,
                    payload: r.get(4)?,
                    state: r.get(5)?,
                    decided_by: r.get(6)?,
                    decided_at: r.get(7)?,
                    executed_at: r.get(8)?,
                    error: r.get(9)?,
                    created_at: r.get(10)?,
                },
            ))
        })?;
        rows.collect()
    }

    /// Claim an approved action for its executor: stamps `executed_at`
    /// while it is still `approved` and unclaimed. `false` when another pass
    /// (or another process on this store) has it already. A claimed action
    /// is never handed out again, so an executor's side effect (a review
    /// posted, a ticket moved) happens at most once, even across a crash.
    pub fn claim_agent_action(&self, id: i64, now: i64) -> Result<bool, rusqlite::Error> {
        Ok(self.conn.execute(
            "UPDATE agent_actions SET executed_at = ?2 \
             WHERE id = ?1 AND state = 'approved' AND executed_at IS NULL",
            params![id, now],
        )? == 1)
    }

    /// Fail the actions claimed before `before` that never got an answer:
    /// the process carrying them out stopped mid-way, so whether they ran is
    /// unknown. Said so, rather than run again. Returns how many.
    pub fn fail_abandoned_agent_actions(&self, before: i64) -> Result<usize, rusqlite::Error> {
        self.conn.execute(
            "UPDATE agent_actions SET state = 'failed', \
               error = 'stopped while it was being carried out; check whether it ran' \
             WHERE state = 'approved' AND executed_at IS NOT NULL AND executed_at < ?1",
            params![before],
        )
    }

    /// Record what the executor did with an approved action: `executed`,
    /// `failed` or `expired`, with why when it did not run.
    pub fn finish_agent_action(
        &self,
        id: i64,
        state: &str,
        error: Option<&str>,
        now: i64,
    ) -> Result<(), rusqlite::Error> {
        if !["executed", "failed", "expired"].contains(&state) {
            return Err(invalid(format!("{state:?} is not an executor's answer")));
        }
        self.conn.execute(
            "UPDATE agent_actions SET state = ?2, error = ?3, executed_at = ?4 \
             WHERE id = ?1 AND state = 'approved'",
            params![id, state, error, now],
        )?;
        Ok(())
    }

    /// The newest actions, in one state or all.
    pub fn list_agent_actions(
        &self,
        state: Option<&str>,
        limit: usize,
    ) -> Result<Vec<AgentActionRow>, rusqlite::Error> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {ACTION_COLS} FROM agent_actions WHERE ?1 IS NULL OR state = ?1 \
             ORDER BY created_at DESC, id DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![state, limit as i64], action_row)?;
        rows.collect()
    }

    /// How many actions are in `state`, uncapped: `status` lists at most
    /// [`crate::service::agents::admin::STATUS_PENDING_MAX`] pending ones,
    /// and the Inbox badge counts this.
    pub fn count_agent_actions(&self, state: &str) -> Result<u64, rusqlite::Error> {
        self.conn.query_row(
            "SELECT COUNT(*) FROM agent_actions WHERE state = ?1",
            params![state],
            |r| r.get::<_, i64>(0).map(|n| n as u64),
        )
    }

    /// The actions a person approved that were carried out (`executed`,
    /// with what they made in `error`) or failed since `since`, newest
    /// first: what the Inbox shows after Approve. A rule's own (`act`)
    /// actions are left out.
    pub fn recent_decided_agent_actions(
        &self,
        since: i64,
        limit: usize,
    ) -> Result<Vec<AgentActionRow>, rusqlite::Error> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {ACTION_COLS} FROM agent_actions \
             WHERE state IN ('executed', 'failed') AND executed_at >= ?1 \
               AND decided_by IS NOT NULL AND decided_by NOT LIKE 'rule:%' \
             ORDER BY executed_at DESC, id DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![since, limit as i64], action_row)?;
        rows.collect()
    }

    /// A person's answer to a pending action: `approved` or `rejected`.
    /// Only a `pending` action changes; the answer is the row as it is
    /// afterwards, or `None` when no action has that id.
    pub fn decide_agent_action(
        &self,
        id: i64,
        approve: bool,
        decided_by: &str,
        now: i64,
    ) -> Result<Option<AgentActionRow>, rusqlite::Error> {
        self.conn.execute(
            "UPDATE agent_actions SET state = ?2, decided_by = ?3, decided_at = ?4 \
             WHERE id = ?1 AND state = 'pending'",
            params![
                id,
                if approve { "approved" } else { "rejected" },
                decided_by,
                now
            ],
        )?;
        self.conn
            .query_row(
                &format!("SELECT {ACTION_COLS} FROM agent_actions WHERE id = ?1"),
                params![id],
                action_row,
            )
            .optional()
    }

    /// The actions still waiting for a person that rule `rule_id`'s jobs
    /// proposed, of `kind`, oldest first: what a new proposal of the same
    /// write is checked against, so a rule that runs on a schedule does not
    /// queue the same write again every run.
    pub fn pending_agent_actions_of_rule(
        &self,
        rule_id: i64,
        kind: &str,
    ) -> Result<Vec<AgentActionRow>, rusqlite::Error> {
        let cols = action_cols_of_a();
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {cols} FROM agent_actions a JOIN agent_jobs j ON j.id = a.job_id \
             WHERE j.rule_id = ?1 AND a.kind = ?2 AND a.state = 'pending' ORDER BY a.id"
        ))?;
        let rows = stmt.query_map(params![rule_id, kind], action_row)?;
        rows.collect()
    }

    /// Retire a pending action a newer proposal of the same write replaced:
    /// `expired`, with `why`. `false` when a person answered it first.
    pub fn supersede_agent_action(
        &self,
        id: i64,
        why: &str,
        now: i64,
    ) -> Result<bool, rusqlite::Error> {
        let n = self.conn.execute(
            "UPDATE agent_actions SET state = 'expired', error = ?2, decided_by = 'superseded', \
               decided_at = ?3 WHERE id = ?1 AND state = 'pending'",
            params![id, why, now],
        )?;
        Ok(n > 0)
    }

    /// Retire the fleet-own proposals (`work_task`, `fix_session`,
    /// `setting`, `session_recover`) still pending since before `cutoff`:
    /// `expired`, decided by `timed out`. They are about the fleet as it
    /// was when proposed, so a card nobody answered for a day leaves the
    /// Inbox instead of acting on a stale picture once approved. Other
    /// kinds (a PR review, a tracker comment) wait for their person as
    /// before. The number expired.
    pub fn expire_stale_fleet_actions(
        &self,
        cutoff: i64,
        now: i64,
    ) -> Result<usize, rusqlite::Error> {
        self.conn.execute(
            "UPDATE agent_actions SET state = 'expired', decided_by = 'timed out', \
               decided_at = ?2, \
               error = 'nobody answered it in time; the fleet has moved on since' \
             WHERE state = 'pending' AND created_at < ?1 \
               AND kind IN ('work_task', 'fix_session', 'setting', 'session_recover')",
            params![cutoff, now],
        )
    }

    /// Retention: delete up to `limit` actions that reached an end state
    /// (`rejected`, `executed`, `failed`, `expired`) and were created before
    /// `cutoff`; the number deleted. A `pending` action still waits for a
    /// person and an `approved` one for its run, so neither is ever swept.
    /// The job row stays: its `UNIQUE(agent, dedup_key)` is what stops the
    /// job from running again.
    pub fn sweep_agent_actions(
        &self,
        cutoff: i64,
        limit: usize,
    ) -> Result<usize, crate::ipc_error::IpcError> {
        Ok(self.conn.execute(
            "DELETE FROM agent_actions WHERE id IN \
               (SELECT id FROM agent_actions \
                WHERE state IN ('rejected', 'executed', 'failed', 'expired') \
                  AND created_at < ?1 ORDER BY id LIMIT ?2)",
            params![cutoff, limit as i64],
        )?)
    }

    /// Where each of actions `ids` came from: its job's rule, agent and
    /// subject, keyed by the action's id. An id with no row is left out.
    pub fn agent_action_origins(&self, ids: &[i64]) -> Result<Vec<ActionOrigin>, rusqlite::Error> {
        let mut stmt = self.conn.prepare(
            "SELECT a.id, j.rule_id, j.agent, j.subject FROM agent_actions a \
             JOIN agent_jobs j ON j.id = a.job_id WHERE a.id = ?1",
        )?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(o) = stmt
                .query_row(params![id], |r| {
                    Ok(ActionOrigin {
                        action_id: r.get(0)?,
                        rule_id: r.get(1)?,
                        agent: r.get(2)?,
                        subject: r.get(3)?,
                    })
                })
                .optional()?
            {
                out.push(o);
            }
        }
        Ok(out)
    }
}

/// Where an action came from (`Store::agent_action_origins`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionOrigin {
    pub action_id: i64,
    pub rule_id: Option<i64>,
    pub agent: String,
    pub subject: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(agent: &str, scope: &str) -> NewAgentRule {
        NewAgentRule {
            agent: agent.into(),
            scope: scope.into(),
            level: "watch".into(),
            host_alias: "local".into(),
            project_id: None,
            config: "{}".into(),
            granted_by: "console".into(),
            granted_at: 100,
            expires_at: None,
            definition: None,
            bindings: "[]".into(),
        }
    }

    fn job(rule_id: i64, subject: &str, key: &str) -> NewAgentJob {
        NewAgentJob {
            rule_id,
            agent: "review".into(),
            subject: subject.into(),
            trigger: "opened".into(),
            dedup_key: key.into(),
            not_before: 0,
        }
    }

    #[test]
    fn a_grant_on_the_same_scope_replaces_the_rule() {
        let s = Store::open_in_memory().unwrap();
        let id = s.grant_agent_rule(&rule("review", "gh:o/r")).unwrap();
        let mut again = rule("review", "gh:o/r");
        again.level = "act".into();
        assert_eq!(s.grant_agent_rule(&again).unwrap(), id);
        s.grant_agent_rule(&rule("support", "jira:1:L2S")).unwrap();
        let rules = s.list_agent_rules().unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].level, "act");
        assert!(s.revoke_agent_rule(id).unwrap());
        assert!(!s.revoke_agent_rule(id).unwrap());
        assert_eq!(s.revoke_all_agent_rules().unwrap(), 1);
    }

    #[test]
    fn a_grant_refuses_bad_fields() {
        let s = Store::open_in_memory().unwrap();
        assert!(s.grant_agent_rule(&rule("deploy", "x")).is_err());
        let mut r = rule("review", "gh:o/r");
        r.level = "auto".into();
        assert!(s.grant_agent_rule(&r).is_err());
        let mut r = rule("review", "");
        assert!(s.grant_agent_rule(&r).is_err());
        r.scope = "gh:o/r".into();
        r.config = "[1]".into();
        assert!(s.grant_agent_rule(&r).is_err());
        r.config = "{".into();
        assert!(s.grant_agent_rule(&r).is_err());
        assert!(s.list_agent_rules().unwrap().is_empty());
    }

    #[test]
    fn a_fleet_rule_names_its_definition_and_keeps_its_bindings() {
        let s = Store::open_in_memory().unwrap();
        let mut r = rule("fleet", "l2-prod");
        assert!(s.grant_agent_rule(&r).is_err(), "no definition");
        r.definition = Some("l2-support".into());
        r.bindings = r#"[{"role":"memory","namespace":"rule"}]"#.into();
        let id = s.grant_agent_rule(&r).unwrap();
        let mut staging = r.clone();
        staging.scope = "l2-staging".into();
        assert_ne!(s.grant_agent_rule(&staging).unwrap(), id, "two instances");
        let row = s.agent_rule(id).unwrap().unwrap();
        assert_eq!(row.definition.as_deref(), Some("l2-support"));
        assert_eq!(row.bindings, r.bindings);
        let mut bad = rule("review", "gh:o/r");
        bad.definition = Some("l2-support".into());
        assert!(s.grant_agent_rule(&bad).is_err(), "a built-in names none");
        let mut bad = r.clone();
        bad.bindings = "{}".into();
        assert!(s.grant_agent_rule(&bad).is_err(), "bindings is an array");
        assert_eq!(
            s.agent_rule(s.grant_agent_rule(&rule("review", "gh:o/r")).unwrap())
                .unwrap()
                .unwrap()
                .bindings,
            "[]"
        );
    }

    #[test]
    fn a_poll_writes_each_job_once_and_moves_the_cursor() {
        let s = Store::open_in_memory().unwrap();
        let rid = s.grant_agent_rule(&rule("review", "gh:o/r")).unwrap();
        let jobs = [
            job(rid, "gh:o/r#1", "gh:o/r#1@a"),
            job(rid, "gh:o/r#2", "gh:o/r#2@b"),
        ];
        assert_eq!(
            s.record_agent_poll(rid, 1000, Some("c1"), &jobs).unwrap(),
            2
        );
        assert_eq!(
            s.record_agent_poll(rid, 1300, Some("c2"), &jobs).unwrap(),
            0
        );
        let c = s.agent_cursor(rid).unwrap().unwrap();
        assert_eq!((c.polled_at, c.cursor.as_deref()), (1300, Some("c2")));
        assert_eq!(s.list_agent_jobs(Some("review"), 10).unwrap().len(), 2);
        assert!(s.list_agent_jobs(Some("support"), 10).unwrap().is_empty());
    }

    #[test]
    fn a_claim_takes_one_job_per_subject_and_a_lease_runs_out() {
        let s = Store::open_in_memory().unwrap();
        let rid = s.grant_agent_rule(&rule("review", "gh:o/r")).unwrap();
        let mut later = job(rid, "gh:o/r#3", "gh:o/r#3@c");
        later.not_before = 5000;
        s.record_agent_poll(
            rid,
            1000,
            None,
            &[
                job(rid, "gh:o/r#1", "gh:o/r#1@a"),
                job(rid, "gh:o/r#1", "gh:o/r#1@b"),
                job(rid, "gh:o/r#2", "gh:o/r#2@a"),
                later,
            ],
        )
        .unwrap();
        assert!(s
            .claim_agent_jobs(&["support"], 2000, 10, 60)
            .unwrap()
            .is_empty());
        let got = s.claim_agent_jobs(&["review"], 2000, 10, 60).unwrap();
        let keys: Vec<_> = got.iter().map(|j| j.dedup_key.as_str()).collect();
        assert_eq!(
            keys,
            ["gh:o/r#1@a", "gh:o/r#2@a"],
            "one per subject, not yet due skipped"
        );
        assert!(got.iter().all(|j| j.state == "running" && j.attempts == 1));
        assert!(
            s.claim_agent_jobs(&["review"], 2000, 10, 60)
                .unwrap()
                .is_empty(),
            "a subject with a running job waits"
        );
        assert_eq!(s.release_stale_agent_jobs(2059).unwrap(), 0);
        assert_eq!(s.release_stale_agent_jobs(2060).unwrap(), 2);
        assert_eq!(
            s.claim_agent_jobs(&["review"], 2060, 1, 60).unwrap().len(),
            1
        );
    }

    /// w74-1: a try's cost counts on the day it was spent, not again on
    /// each later day the job is claimed or deferred.
    #[test]
    fn a_rules_day_spend_counts_each_try_on_its_own_day() {
        let s = Store::open_in_memory().unwrap();
        let rid = s.grant_agent_rule(&rule("review", "gh:o/r")).unwrap();
        s.record_agent_poll(rid, 1000, None, &[job(rid, "gh:o/r#1", "k1")])
            .unwrap();
        let settle = |s: &Store, id: i64, at: i64, cost: i64| {
            let r = format!("agent:{id}");
            s.insert_run_trace(&crate::store::NewRunTrace {
                run_ref: &r,
                attempt: 1,
                parent_ref: None,
                at,
                phase: "settle",
                kind: "error",
                actor: "hub",
                summary: "Failed",
                data: None,
                duration_ms: None,
                cost_micros: Some(cost),
                decision_id: None,
            })
            .unwrap();
        };
        let day2 = 100_000;
        let j = &s.claim_agent_jobs(&["review"], 1000, 1, 60).unwrap()[0];
        s.finish_agent_job(
            j.id,
            &AgentJobEnd::Retry {
                at: day2,
                error_kind: "transient".into(),
                error: "max_turns".into(),
            },
            5_400_000,
            1010,
        )
        .unwrap();
        settle(&s, j.id, 1010, 5_400_000);
        assert_eq!(s.agent_rule_cost_since(rid, 0).unwrap(), 5_400_000);
        // Day 2: the job is claimed again and deferred; nothing was spent.
        let j = &s.claim_agent_jobs(&["review"], day2, 1, 60).unwrap()[0];
        s.finish_agent_job(
            j.id,
            &AgentJobEnd::Retry {
                at: day2 + 60,
                error_kind: "deferred".into(),
                error: "budget".into(),
            },
            0,
            day2 + 5,
        )
        .unwrap();
        assert_eq!(s.agent_rule_cost_since(rid, day2).unwrap(), 0);
        settle(&s, j.id, day2 + 100, 700_000);
        assert_eq!(s.agent_rule_cost_since(rid, day2).unwrap(), 700_000);
        assert_eq!(s.agent_rule_cost_since(rid + 1, 0).unwrap(), 0);
    }

    #[test]
    fn a_deferral_does_not_use_up_an_attempt() {
        let s = Store::open_in_memory().unwrap();
        let rid = s.grant_agent_rule(&rule("review", "gh:o/r")).unwrap();
        s.record_agent_poll(rid, 1000, None, &[job(rid, "gh:o/r#1", "k1")])
            .unwrap();
        for at in [1100, 1200] {
            let j = &s.claim_agent_jobs(&["review"], at - 100, 1, 60).unwrap()[0];
            assert_eq!(j.attempts, 1, "each deferral gave its attempt back");
            s.finish_agent_job(
                j.id,
                &AgentJobEnd::Retry {
                    at,
                    error_kind: "deferred".into(),
                    error: "cooldown".into(),
                },
                0,
                at - 100,
            )
            .unwrap();
        }
        let j = &s.claim_agent_jobs(&["review"], 1200, 1, 60).unwrap()[0];
        assert_eq!(j.attempts, 1, "the first real run is attempt 1");
        s.finish_agent_job(
            j.id,
            &AgentJobEnd::Retry {
                at: 1300,
                error_kind: "transient".into(),
                error: "timeout".into(),
            },
            0,
            1210,
        )
        .unwrap();
        let j = &s.claim_agent_jobs(&["review"], 1300, 1, 60).unwrap()[0];
        assert_eq!(j.attempts, 2, "a real failure still counts");
    }

    #[test]
    fn a_finished_job_keeps_its_answer_and_a_retry_waits() {
        let s = Store::open_in_memory().unwrap();
        let rid = s.grant_agent_rule(&rule("review", "gh:o/r")).unwrap();
        s.record_agent_poll(rid, 1000, None, &[job(rid, "gh:o/r#1", "k1")])
            .unwrap();
        let j = &s.claim_agent_jobs(&["review"], 1000, 1, 60).unwrap()[0];
        s.finish_agent_job(
            j.id,
            &AgentJobEnd::Retry {
                at: 1120,
                error_kind: "transient".into(),
                error: "timeout".into(),
            },
            5,
            1010,
        )
        .unwrap();
        assert!(s
            .claim_agent_jobs(&["review"], 1100, 1, 60)
            .unwrap()
            .is_empty());
        let j = &s.claim_agent_jobs(&["review"], 1120, 1, 60).unwrap()[0];
        assert_eq!(j.attempts, 2);
        s.finish_agent_job(
            j.id,
            &AgentJobEnd::Final {
                state: "done",
                result: Some(r#"{"verdict":"APPROVE"}"#.into()),
                error_kind: None,
                error: None,
            },
            7,
            1130,
        )
        .unwrap();
        let done = s.agent_job(j.id).unwrap().unwrap();
        assert_eq!(
            s.last_agent_subject_run("review", "gh:o/r#1", 0).unwrap(),
            Some(1130)
        );
        assert_eq!(
            s.last_agent_subject_run("review", "gh:o/r#1", j.id)
                .unwrap(),
            None
        );
        assert_eq!(done.state, "done");
        assert_eq!(done.cost_micros, 12);
        assert_eq!(done.error, None);
        let bad = AgentJobEnd::Final {
            state: "running",
            result: None,
            error_kind: None,
            error: None,
        };
        assert!(s.finish_agent_job(j.id, &bad, 0, 0).is_err());
    }

    /// Review 23b w02-6: a pending action whose rule was revoked before
    /// revokes expired them (its job's `rule_id` went NULL) ends `expired`;
    /// one whose rule is still there stays pending.
    #[test]
    fn a_pending_action_of_a_rule_revoked_long_ago_expires() {
        let s = Store::open_in_memory().unwrap();
        let gone = s.grant_agent_rule(&rule("review", "gh:o/r")).unwrap();
        let kept = s.grant_agent_rule(&rule("review", "gh:o/q")).unwrap();
        s.record_agent_poll(gone, 1000, None, &[job(gone, "gh:o/r#1", "k1")])
            .unwrap();
        s.record_agent_poll(kept, 1000, None, &[job(kept, "gh:o/q#1", "k2")])
            .unwrap();
        let jobs = s.list_agent_jobs(None, 10).unwrap();
        let job_of = |rid: i64| jobs.iter().find(|j| j.rule_id == Some(rid)).unwrap().id;
        let orphan = s
            .insert_agent_action(job_of(gone), "post_review", "{}", 10)
            .unwrap();
        let live = s
            .insert_agent_action(job_of(kept), "post_review", "{}", 10)
            .unwrap();
        // The pre-#1140 revoke: the rule went, its actions stayed pending.
        s.conn_ref()
            .execute("DELETE FROM agent_rules WHERE id = ?1", params![gone])
            .unwrap();
        assert_eq!(s.expire_orphaned_agent_actions().unwrap(), 1);
        assert_eq!(s.expire_orphaned_agent_actions().unwrap(), 0);
        let state = |id: i64| {
            s.conn_ref()
                .query_row(
                    "SELECT state, decided_by FROM agent_actions WHERE id = ?1",
                    params![id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?)),
                )
                .unwrap()
        };
        assert_eq!(state(orphan), ("expired".into(), Some("revoked".into())));
        assert_eq!(state(live).0, "pending");
    }

    #[test]
    fn the_sweep_takes_only_old_actions_that_ended() {
        let s = Store::open_in_memory().unwrap();
        let rid = s.grant_agent_rule(&rule("review", "gh:o/r")).unwrap();
        s.record_agent_poll(rid, 1000, None, &[job(rid, "gh:o/r#1", "k1")])
            .unwrap();
        let jid = s.list_agent_jobs(None, 1).unwrap()[0].id;
        let add = |at: i64| s.insert_agent_action(jid, "post_review", "{}", at).unwrap();
        // Old: one of each end state, one still pending, one approved and
        // waiting for its run.
        let (executed, failed, rejected, expired) = (add(10), add(11), add(12), add(13));
        let (pending, approved) = (add(14), add(15));
        s.decide_agent_action(executed, true, "p", 20).unwrap();
        s.finish_agent_action(executed, "executed", None, 21)
            .unwrap();
        s.decide_agent_action(failed, true, "p", 20).unwrap();
        s.finish_agent_action(failed, "failed", Some("422"), 21)
            .unwrap();
        s.decide_agent_action(rejected, false, "p", 20).unwrap();
        assert!(s.supersede_agent_action(expired, "newer", 20).unwrap());
        s.decide_agent_action(approved, true, "p", 20).unwrap();
        // Recent, and ended.
        let recent = add(900);
        s.decide_agent_action(recent, false, "p", 901).unwrap();

        // `limit` bounds a call.
        assert_eq!(s.sweep_agent_actions(500, 1).unwrap(), 1);
        assert_eq!(s.sweep_agent_actions(500, 100).unwrap(), 3);
        assert_eq!(s.sweep_agent_actions(500, 100).unwrap(), 0);
        let left: Vec<i64> = s
            .agent_actions_of_job(jid)
            .unwrap()
            .iter()
            .map(|a| a.id)
            .collect();
        assert_eq!(left, [pending, approved, recent]);
        assert_eq!(
            s.list_agent_jobs(None, 10).unwrap().len(),
            1,
            "the job stays"
        );
    }

    #[test]
    fn a_fleet_own_proposal_nobody_answered_expires_after_its_ttl() {
        let s = Store::open_in_memory().unwrap();
        let rid = s.grant_agent_rule(&rule("review", "gh:o/r")).unwrap();
        s.record_agent_poll(rid, 1000, None, &[job(rid, "gh:o/r#1", "k1")])
            .unwrap();
        let jid = s.list_agent_jobs(None, 1).unwrap()[0].id;
        let add = |kind: &str, at: i64| s.insert_agent_action(jid, kind, "{}", at).unwrap();
        let old_recover = add("session_recover", 10);
        let old_setting = add("setting", 11);
        let old_review = add("post_review", 12);
        let fresh_task = add("work_task", 900);
        let answered = add("fix_session", 13);
        s.decide_agent_action(answered, true, "p", 20).unwrap();

        assert_eq!(s.expire_stale_fleet_actions(500, 1000).unwrap(), 2);
        let state = |id: i64| {
            s.agent_actions_of_job(jid)
                .unwrap()
                .into_iter()
                .find(|a| a.id == id)
                .unwrap()
        };
        let r = state(old_recover);
        assert_eq!(r.state, "expired");
        assert_eq!(r.decided_by.as_deref(), Some("timed out"));
        assert_eq!(state(old_setting).state, "expired");
        assert_eq!(state(old_review).state, "pending", "not a fleet-own kind");
        assert_eq!(state(fresh_task).state, "pending", "within its TTL");
        assert_eq!(state(answered).state, "approved", "a person answered it");
        assert_eq!(s.expire_stale_fleet_actions(500, 1001).unwrap(), 0);
    }

    #[test]
    fn an_action_is_decided_once() {
        let s = Store::open_in_memory().unwrap();
        let rid = s.grant_agent_rule(&rule("review", "gh:o/r")).unwrap();
        s.record_agent_poll(rid, 1000, None, &[job(rid, "gh:o/r#1", "k1")])
            .unwrap();
        let jid = s.list_agent_jobs(None, 1).unwrap()[0].id;
        let aid = s
            .insert_agent_action(jid, "post_review", r#"{"event":"COMMENT"}"#, 1000)
            .unwrap();
        assert_eq!(s.list_agent_actions(Some("pending"), 10).unwrap().len(), 1);
        let a = s
            .decide_agent_action(aid, true, "phone", 1100)
            .unwrap()
            .unwrap();
        assert_eq!(
            (a.state.as_str(), a.decided_by.as_deref()),
            ("approved", Some("phone"))
        );
        let a = s
            .decide_agent_action(aid, false, "laptop", 1200)
            .unwrap()
            .unwrap();
        assert_eq!(a.state, "approved", "a second answer changes nothing");
        assert_eq!(s.decide_agent_action(aid + 9, true, "x", 0).unwrap(), None);
        assert!(s.insert_agent_action(jid, "x", "not json", 0).is_err());
        let auto = s
            .insert_approved_agent_action(jid, "post_review", "{}", "rule:act", 1300)
            .unwrap();
        let due = s.approved_agent_actions(10).unwrap();
        assert_eq!(
            due.iter()
                .map(|(a, r)| (a.as_str(), r.id))
                .collect::<Vec<_>>(),
            [("review", aid), ("review", auto)]
        );
        assert!(s.claim_agent_action(aid, 1350).unwrap());
        assert!(!s.claim_agent_action(aid, 1351).unwrap(), "claimed once");
        assert_eq!(
            s.approved_agent_actions(10).unwrap().len(),
            1,
            "a claimed action is not handed out again"
        );
        s.finish_agent_action(aid, "executed", None, 1400).unwrap();
        s.finish_agent_action(auto, "failed", Some("422"), 1400)
            .unwrap();
        assert!(s.approved_agent_actions(10).unwrap().is_empty());
        assert!(s.finish_agent_action(aid, "approved", None, 0).is_err());
        let failed = &s.list_agent_actions(Some("failed"), 1).unwrap()[0];
        assert_eq!(
            (failed.error.as_deref(), failed.executed_at),
            (Some("422"), Some(1400))
        );
    }

    #[test]
    fn only_a_claim_older_than_the_cutoff_is_failed_as_abandoned() {
        let s = Store::open_in_memory().unwrap();
        let rid = s.grant_agent_rule(&rule("review", "gh:o/r")).unwrap();
        s.record_agent_poll(rid, 1000, None, &[job(rid, "gh:o/r#1", "k1")])
            .unwrap();
        let jid = s.list_agent_jobs(None, 1).unwrap()[0].id;
        let claimed = s
            .insert_approved_agent_action(jid, "post_review", "{}", "rule:act", 1000)
            .unwrap();
        let waiting = s
            .insert_approved_agent_action(jid, "post_review", "{}", "rule:act", 1000)
            .unwrap();
        assert!(s.claim_agent_action(claimed, 2000).unwrap());
        let state = |id: i64| {
            let a = s
                .list_agent_actions(None, 10)
                .unwrap()
                .into_iter()
                .find(|a| a.id == id)
                .unwrap();
            (a.state, a.error)
        };

        assert_eq!(s.fail_abandoned_agent_actions(2000).unwrap(), 0);
        assert_eq!(
            state(claimed),
            ("approved".into(), None),
            "claimed at the cutoff"
        );
        assert_eq!(s.fail_abandoned_agent_actions(2001).unwrap(), 1);
        let (st, err) = state(claimed);
        assert_eq!(st, "failed");
        assert!(err.unwrap().contains("check whether it ran"));
        assert_eq!(
            state(waiting),
            ("approved".into(), None),
            "an unclaimed action is never abandoned"
        );
        assert_eq!(s.fail_abandoned_agent_actions(i64::MAX).unwrap(), 0);
        assert_eq!(state(waiting).0, "approved");
    }
}

//! What a finished routine run came to (Orbit Fleet redesign step 8.10,
//! N6 in the AI plan): did work, nothing to do, failed, or needs a person.
//! `state` says only whether the run ran; this says whether anyone should
//! look at it, so a morning sweep that found nothing stays out of the Inbox.
//!
//! Three sources answer, the strongest standing
//! ([`ROUTINE_RUN_OUTCOME_SOURCES`](crate::store::ROUTINE_RUN_OUTCOME_SOURCES)):
//!
//! - **exit**: the run failed (an error ending its turn, its session lost or
//!   removed, a budget, no turn in 6 hours). Always `failed`, and nothing
//!   replaces it.
//! - **rule**: a fact on the session when the turn ended. An open question
//!   or a wedged REPL is `needs_person`; a pull request is `did_work`.
//! - **jev**: the rest (a turn that ended with neither), read from the pane
//!   tail by the routine_run_outcome use case, which shares J2's reading
//!   (step 5.11) and is off until its setting is
//!   (`service::decide::routine_run_outcome`). Until it answers the run has
//!   no outcome and shows as it does today.
//!
//! A `nothing` answer marks the run's session seen, so its finished turn
//! does not land in the Inbox as unread (`done_unread`, step 2.3).

use crate::ipc_error::IpcError;
use crate::service::attention::{needs_attention, Reason};
use crate::store::{RoutineRunRow, SessionRow, Store};

/// What a run came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunOutcome {
    DidWork,
    Nothing,
    Failed,
    NeedsPerson,
}

impl RunOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            RunOutcome::DidWork => "did_work",
            RunOutcome::Nothing => "nothing",
            RunOutcome::Failed => "failed",
            RunOutcome::NeedsPerson => "needs_person",
        }
    }

    pub fn parse(s: &str) -> Option<RunOutcome> {
        [
            RunOutcome::DidWork,
            RunOutcome::Nothing,
            RunOutcome::Failed,
            RunOutcome::NeedsPerson,
        ]
        .into_iter()
        .find(|o| o.as_str() == s)
    }
}

/// Who answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutcomeSource {
    Exit,
    Rule,
    Jev,
}

impl OutcomeSource {
    pub fn as_str(self) -> &'static str {
        match self {
            OutcomeSource::Exit => "exit",
            OutcomeSource::Rule => "rule",
            OutcomeSource::Jev => "jev",
        }
    }
}

/// The answer the run's own facts give, without Jev: `None` when they say
/// nothing (a done run whose turn just ended), which is Jev's to read.
/// `row` is the run's session, if it still exists.
pub fn rule_outcome(
    run: &RoutineRunRow,
    row: Option<&SessionRow>,
) -> Option<(RunOutcome, OutcomeSource)> {
    match run.state.as_str() {
        "failed" => return Some((RunOutcome::Failed, OutcomeSource::Exit)),
        "done" => {}
        // Running has no outcome yet; skipped never ran.
        _ => return None,
    }
    let row = row?;
    if let Some(a) = needs_attention(row) {
        if matches!(a.reason, Reason::Waiting | Reason::Stuck) {
            return Some((RunOutcome::NeedsPerson, OutcomeSource::Rule));
        }
    }
    // J2's answer, when it has one (step 5.11): a turn that ended asking,
    // or wedged, waits on a person whatever the hooks missed. Only Jev
    // writes `turn_outcome`, so the run says Jev, not a rule (review r15).
    if matches!(row.turn_outcome.as_deref(), Some("asked" | "stuck")) {
        return Some((RunOutcome::NeedsPerson, OutcomeSource::Jev));
    }
    // A routine's session is its own (one per run), so a pull request on it
    // is this run's work. `on_close` clears a PR that was open before the
    // run began ([`pr_is_this_runs`]).
    if row.pr_url.is_some() {
        return Some((RunOutcome::DidWork, OutcomeSource::Rule));
    }
    None
}

/// Whether the pull request at `url` is new to `run`: fleet had not seen it
/// before the run started, or this run's own session is the one that
/// opened it. A PR first seen earlier, on another session, was already
/// open when the run began.
pub fn pr_is_this_runs(s: &Store, run: &RoutineRunRow, url: &str) -> Result<bool, IpcError> {
    Ok(match s.pull_request_by_url(url)? {
        None => true,
        Some(pr) => {
            (pr.session_id.is_some() && pr.session_id == run.session_id)
                || pr.first_seen_at >= run.started_at
        }
    })
}

/// Record `outcome` from `source` for `run`, unless a stronger source
/// already answered. A `nothing` that lands marks the run's session seen,
/// so it stays out of the Inbox; an exit or rule answer that replaces
/// Jev's marks Jev's decision run. Answers whether the run changed.
pub fn record(
    s: &Store,
    run: &RoutineRunRow,
    outcome: RunOutcome,
    source: OutcomeSource,
    now: i64,
) -> Result<bool, IpcError> {
    record_with(s, run, outcome, source, None, now)
}

/// [`record`], naming the Jev decision that answered, for the run's trace.
pub fn record_with(
    s: &Store,
    run: &RoutineRunRow,
    outcome: RunOutcome,
    source: OutcomeSource,
    decision_id: Option<i64>,
    now: i64,
) -> Result<bool, IpcError> {
    let changed = s.set_routine_run_outcome(run.id, outcome.as_str(), source.as_str())?;
    if changed {
        super::trace::write_one(
            s,
            run.id,
            super::trace::outcome_step(outcome.as_str(), source.as_str(), decision_id, now),
        );
    }
    // The exit or a rule replaced Jev's answer: that is its follow-up.
    if changed
        && source != OutcomeSource::Jev
        && run.outcome_source.as_deref() == Some(OutcomeSource::Jev.as_str())
    {
        crate::service::decide::routine_run_outcome::record_rule(s, run.id, outcome.as_str(), now)?;
    }
    if changed && outcome == RunOutcome::Nothing {
        if let Some(sid) = run.session_id {
            s.touch_session_viewed(sid, now)?;
        }
    }
    Ok(changed)
}

/// Apply [`rule_outcome`] to a run that just closed (the scheduler's
/// settle pass calls it after each close).
pub fn on_close(s: &Store, run_id: i64, now: i64) -> Result<(), IpcError> {
    let Some(run) = s.get_routine_run(run_id)? else {
        return Ok(());
    };
    let mut row = super::run_session(s, &run)?;
    // The run's session sits in the project's shared checkout, and `gh pr
    // view` there answers for whatever branch it is on: a PR an earlier
    // session (an earlier run, a person's branch) opened is not this run's
    // work, so the rule leaves it to Jev (w22-4).
    if let Some(r) = row.as_mut() {
        if let Some(url) = r.pr_url.as_deref() {
            if !pr_is_this_runs(s, &run, url)? {
                r.pr_url = None;
            }
        }
    }
    if let Some((o, src)) = rule_outcome(&run, row.as_ref()) {
        record(s, &run, o, src, now)?;
    }
    Ok(())
}

//! `stuck_triage`: what would get a session past a screen nobody's rules
//! know (autofix rounds 2026-12-16, r07-1).
//!
//! J2 (`turn_outcome`) may read the end of a turn as `stuck`: an error, a
//! crash or a prompt Claude cannot leave by itself. When no pane rule knows
//! that screen (`sessions.stuck_kind` is empty), autofix had nothing to
//! offer: the session showed as stuck in the Inbox and the person had to
//! open the pane and guess. This adapter asks the decision model ONE more
//! closed question about the same screen tail J2 just read — what gets it
//! moving:
//!
//! * `enter` — the screen waits on Enter (a prompt with a default, a
//!   "press Enter to continue");
//! * `recreate` — the REPL is dead or wedged: restart the session on its
//!   own conversation (the `oom` fix's restart);
//! * `wait` — it recovers by itself (a retry countdown);
//! * `needs_person` — only a person can answer (a choice, a login, a
//!   decision);
//! * `unsure`.
//!
//! **Nothing is typed by the model.** The answer is a word from that list.
//! In `assist` autofix's `stuck.ai` finding turns `recreate` into a fix
//! (the rest are words: the prepared screen hides an unsent draft, so
//! `enter` is advice) that ALWAYS waits for a person (`NeedsApproval`, never
//! `auto`), refused at apply time when the session moved on (a new turn, a
//! hook spoke, a rule now knows the screen) or is Control's own. `shadow`
//! only records. Off by default, like every Jev use case.
//!
//! **What is sent.** The tail J2 prepared ([`super::turn_outcome::prepare_tail`]:
//! ANSI-stripped, chrome and code left out, at most 40 lines / 2,000
//! characters) through the envelope's redaction: Claude's own text, so the
//! org's reply-text consent (D48) is needed on top of D31's
//! ([`super::Feature::sends_reply_text`]).
//!
//! **One run per turn**, subject `session_turn` `<session id>:<turn_seq>`
//! (the same subject J2 uses, so Runs links it to the session). A follow-up
//! is written by autofix: a fix from this answer that cleared the finding
//! marks the run `confirmed`; one that ran and left the screen stuck marks
//! it `corrected` to `needs_person`.

use super::start_project::decided;
use super::turn_outcome::{prepare_tail, subject_id, SUBJECT_KIND};
use super::{decide, gate_at, DecideCtx, DecideRequest, Feature, JevRequest, Mode, Question};
use crate::ipc_error::{lock, IpcError};
use crate::store::{DecisionRunRow, Store};
use serde_json::{json, Value};

/// The question's version: bump it when the question below changes.
pub const QUESTION_VERSION: &str = "stuck_triage.v1";
/// Below this confidence an answer is recorded, not proposed.
pub const MIN_CONFIDENCE: f64 = 0.6;
/// The option that says nothing.
pub const UNSURE: &str = "unsure";
/// The words a run may answer.
pub const ANSWERS: &[&str] = &["enter", "recreate", "wait", "needs_person", UNSURE];
/// The answers autofix turns into a fix (a person still presses it).
pub const ACTIONABLE: &[&str] = &["recreate"];

/// The instruction, read literally.
pub const INSTRUCTIONS: &str = concat!(
    "state.screen is the end of a terminal screen of Claude Code, an AI coding assistant, \
     that has stopped making progress: it ended its turn on an error, a crash or a prompt it \
     cannot leave by itself. Code is replaced by [code: ...] placeholders. Decide the one \
     step that would get it moving again, using only the screen. Choose enter when the screen \
     waits for Enter alone (a prompt with a highlighted default, or press Enter to continue) \
     and pressing it does nothing a person must decide; recreate when Claude Code itself \
     crashed, exited or is wedged and only a restart on the same conversation helps; wait \
     when it shows it will retry or recover by itself; needs_person when a person must \
     choose, type, sign in or decide something. Choose unsure when the screen does not show \
     which.",
    super::quoted_data!()
);

/// PURE: the question: one Choice over [`ANSWERS`].
pub fn question() -> Question {
    let criteria: [(&str, &str); 5] = [
        (
            "enter",
            "The screen waits for Enter alone, and Enter answers nothing a person must decide.",
        ),
        (
            "recreate",
            "Claude Code crashed, exited or is wedged; a restart on the same conversation helps.",
        ),
        ("wait", "The screen shows it retries or recovers by itself."),
        (
            "needs_person",
            "A person must choose, type, sign in or decide something.",
        ),
        (UNSURE, "The screen does not show which step would help."),
    ];
    Question::Choice {
        instructions: Value::String(INSTRUCTIONS.into()),
        criteria: criteria
            .into_iter()
            .map(|(k, v)| (k.to_string(), Some(Value::String(v.into()))))
            .collect(),
    }
}

/// PURE: the request for a prepared screen tail.
pub fn question_for(screen: &str) -> JevRequest {
    JevRequest {
        state: json!({ "screen": screen }),
        question: question(),
        order_salt: None,
    }
}

/// What [`ask`] did.
#[derive(Debug, Clone, PartialEq)]
pub enum Triaged {
    /// Not asked: the gate refused, the turn was triaged already, or the
    /// screen was empty. Nothing recorded.
    Skipped,
    /// Asked and recorded (shadow, a fallback, `unsure`, under the floor).
    Recorded,
    /// Assist: a usable answer autofix proposes.
    Proposed { answer: String, run_id: Option<i64> },
}

/// Ask what would get `session_id`'s turn `turn_seq` moving, from the raw
/// pane `tail` J2 just read as stuck. Never an error: every failure is a
/// recorded fallback or nothing. The store lock is held only briefly,
/// never across the call.
pub async fn ask(
    ctx: &DecideCtx,
    session_id: i64,
    turn_seq: i64,
    org_id: Option<i64>,
    tail: &str,
) -> Triaged {
    let now = ctx.now();
    let subject = subject_id(session_id, turn_seq);
    let screen = prepare_tail(tail);
    if screen.trim().is_empty() {
        return Triaged::Skipped;
    }
    {
        let Ok(s) = lock(&ctx.store) else {
            return Triaged::Skipped;
        };
        if gate_at(&s, Feature::StuckTriage, org_id, now).is_err() {
            return Triaged::Skipped;
        }
        match s.decision_runs_for_subjects(
            Feature::StuckTriage.as_str(),
            SUBJECT_KIND,
            &subject,
            None,
        ) {
            Ok(runs) if runs.iter().any(|r| r.subject_id == subject && decided(r)) => {
                return Triaged::Skipped;
            }
            Ok(_) => {}
            Err(e) => {
                tracing::warn!("[decide] stuck_triage not asked: {}", e.message);
                return Triaged::Skipped;
            }
        }
    }
    let out = decide(
        ctx,
        DecideRequest {
            feature: Feature::StuckTriage,
            subject_kind: SUBJECT_KIND.into(),
            subject_id: subject,
            org_id,
            request: question_for(&screen),
            // The rules read nothing they could act on here: a person.
            baseline: Some("needs_person".to_string()),
            question_version: QUESTION_VERSION.into(),
            min_confidence: Some(MIN_CONFIDENCE),
        },
    )
    .await;
    match out.proposal() {
        Some(a) if ACTIONABLE.contains(&a.value.as_str()) => Triaged::Proposed {
            answer: a.value.clone(),
            run_id: out.run_id,
        },
        _ => Triaged::Recorded,
    }
}

/// An assist answer about one turn, as autofix reads it.
#[derive(Debug, Clone, PartialEq)]
pub struct Triage {
    pub session_id: i64,
    pub turn_seq: i64,
    pub answer: String,
    pub confidence: Option<f64>,
    pub run_id: i64,
}

/// PURE: the usable assist answer among `runs` about `subject`: called,
/// no fallback, a word of [`ANSWERS`] other than `unsure`.
pub fn usable(runs: &[DecisionRunRow], subject: &str) -> Option<DecisionRunRow> {
    runs.iter()
        .filter(|r| {
            r.subject_id == subject
                && r.mode == Mode::Assist.as_str()
                && r.called
                && r.fallback.is_none()
                && r.answer
                    .as_deref()
                    .is_some_and(|a| a != UNSURE && ANSWERS.contains(&a))
        })
        .max_by_key(|r| r.id)
        .cloned()
}

/// The usable assist answer about `session_id`'s turn `turn_seq`, if any.
pub fn answer_for(s: &Store, session_id: i64, turn_seq: i64) -> Result<Option<Triage>, IpcError> {
    let subject = subject_id(session_id, turn_seq);
    let runs =
        s.decision_runs_for_subjects(Feature::StuckTriage.as_str(), SUBJECT_KIND, &subject, None)?;
    Ok(usable(&runs, &subject).map(|r| Triage {
        session_id,
        turn_seq,
        answer: r.answer.unwrap_or_default(),
        confidence: r.confidence,
        run_id: r.id,
    }))
}

/// How long after a restart the next turn still grades it.
pub const FOLLOW_UP_MAX_SECS: i64 = 24 * 60 * 60;

/// The follow-up on the runs whose restart a person applied, read from
/// the session's NEXT turn (J2's outcome for `turn_seq`): stuck again is
/// `corrected` to `needs_person`, anything else `confirmed`. A restart
/// clears the stuck read itself, so the apply's own re-scan cannot say
/// (r16-1). A run already followed up is left alone.
pub fn follow_up(
    s: &Store,
    session_id: i64,
    turn_seq: i64,
    outcome: &str,
    now: i64,
) -> Result<(), IpcError> {
    let rows = s.tried_autofix_findings_of("stuck.ai", &format!("session:{session_id}"))?;
    for r in rows {
        // Only a restart that ran: a refusal gives its stamp and try back,
        // a failed one is no read of the answer, and an old one is not
        // this turn's to judge (r18-2).
        if r.attempts == 0
            || r.state == "apply_failed"
            || r.last_attempt_at
                .is_none_or(|t| now - t > FOLLOW_UP_MAX_SECS)
        {
            continue;
        }
        let Ok(body) = crate::service::autofix::apply::body_of(&r) else {
            continue;
        };
        if let Some(crate::service::autofix::FixPlan::AiRecreate {
            turn_seq: read,
            run_id,
            ..
        }) = body.fix.map(|f| f.plan)
        {
            if read < turn_seq {
                record_fix(s, run_id, outcome != "stuck", now)?;
            }
        }
    }
    Ok(())
}

/// Autofix's follow-up on run `run_id`: the fix from it cleared the
/// finding (`confirmed`), or ran and the screen stayed stuck (`corrected`
/// to `needs_person`). A run already followed up is left alone.
pub fn record_fix(s: &Store, run_id: i64, cleared: bool, now: i64) -> Result<bool, IpcError> {
    if cleared {
        s.set_decision_followup(run_id, "confirmed", None, now)
    } else {
        s.set_decision_followup(run_id, "corrected", Some("needs_person"), now)
    }
}

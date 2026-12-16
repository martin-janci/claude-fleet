//! `stuck_triage` over a scripted backend: off by default, both consents,
//! one run per turn, only the closed words are proposed, and autofix reads
//! the usable assist answer (never a shadow one).

use super::stuck_triage::*;
use super::*;
use crate::store::{DecisionRunFilter, DecisionRunRow};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicUsize, Ordering};

const KEY: &str = "tsk_test_0123456789abcdefghijklmnopqrstuv";

/// A screen no pane rule knows, stuck on a prompt with a default.
const STUCK: &str = "⏺ Running the migration…\n\n  Database is locked. Retry? [Y/n]\n\n» \n";

#[derive(Default)]
struct Fake {
    script: Mutex<VecDeque<Result<JevResponse, BackendError>>>,
    calls: AtomicUsize,
    seen: Mutex<Vec<JevRequest>>,
}

impl Fake {
    fn answering(answers: Vec<Result<JevResponse, BackendError>>) -> Arc<Fake> {
        Arc::new(Fake {
            script: Mutex::new(answers.into()),
            ..Default::default()
        })
    }
    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait::async_trait]
impl DecisionBackend for Fake {
    fn provider(&self) -> &'static str {
        PROVIDER_JEV
    }
    async fn ask(
        &self,
        _key: &Secret,
        _model: &str,
        req: &JevRequest,
        _timeout: Duration,
    ) -> Result<JevResponse, BackendError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen.lock().unwrap().push(req.clone());
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Err(BackendError::Transport("script ran out".into())))
    }
}

fn says(choice: &str, confidence: f64) -> Result<JevResponse, BackendError> {
    let other = if choice == UNSURE { "enter" } else { UNSURE };
    Ok(serde_json::from_value(serde_json::json!({
        "model": "jev-1.13.0",
        "answers": { "q": {
            "type": "choice",
            "choice": choice,
            "probabilities": { choice: confidence, other: 1.0 - confidence },
            "confidence": confidence,
        }},
        "usage": { "input_tokens": 120, "output_tokens": 2 },
    }))
    .unwrap())
}

struct World {
    store: Arc<Mutex<Store>>,
    org: i64,
    session: i64,
}

fn world() -> World {
    let s = Store::open_in_memory().unwrap();
    let org = s.add_org("Acme", None, false).unwrap().id;
    s.upsert_host("hosta").unwrap();
    s.set_host_org("hosta", Some(org)).unwrap();
    let session = s
        .upsert_session("w", "hosta", None, None, 1, 1, "running", None)
        .unwrap();
    World {
        store: Arc::new(Mutex::new(s)),
        org,
        session,
    }
}

impl World {
    fn ctx(&self, fake: &Arc<Fake>) -> DecideCtx {
        DecideCtx::new(Arc::clone(&self.store), fake.clone())
    }
    fn on(&self, mode: &str, replies: bool) {
        let s = self.store.lock().unwrap();
        settings::set(&s, settings::DECIDE_JEV_ENABLED, "true").unwrap();
        settings::set(&s, settings::DECIDE_JEV_STUCK_TRIAGE, mode).unwrap();
        s.set_org_jev_allowed(self.org, true).unwrap();
        s.set_org_jev_reply_allowed(self.org, replies).unwrap();
        s.set_decision_credential(Some(&Secret::new(KEY)), None)
            .unwrap();
    }
    fn runs(&self) -> Vec<DecisionRunRow> {
        self.store
            .lock()
            .unwrap()
            .list_decision_runs(&DecisionRunFilter::default())
            .unwrap()
    }
    async fn ask(&self, fake: &Arc<Fake>, turn: i64) -> Triaged {
        ask(&self.ctx(fake), self.session, turn, Some(self.org), STUCK).await
    }
    fn answer(&self, turn: i64) -> Option<Triage> {
        answer_for(&self.store.lock().unwrap(), self.session, turn).unwrap()
    }
}

#[tokio::test]
async fn off_by_default_nothing_is_asked() {
    let w = world();
    let fake = Fake::answering(vec![says("enter", 0.9)]);
    assert_eq!(w.ask(&fake, 1).await, Triaged::Skipped);
    assert_eq!(fake.calls(), 0);
    assert!(w.runs().is_empty());
    assert_eq!(
        settings::get_string(&w.store.lock().unwrap(), settings::DECIDE_JEV_STUCK_TRIAGE),
        "off"
    );
}

/// The screen is Claude's own text: D31 alone is not enough (D48).
#[tokio::test]
async fn it_needs_the_reply_text_consent_too() {
    let w = world();
    w.on("assist", false);
    let fake = Fake::answering(vec![says("enter", 0.9)]);
    assert_eq!(w.ask(&fake, 1).await, Triaged::Skipped);
    assert_eq!(fake.calls(), 0);
    assert!(Feature::StuckTriage.sends_reply_text());
    assert!(REPLY_TEXT_USES.contains("stuck-screen triage"));
}

#[tokio::test]
async fn assist_proposes_a_closed_word_once_per_turn() {
    let w = world();
    w.on("assist", true);
    let fake = Fake::answering(vec![says("recreate", 0.9), says("enter", 0.9)]);
    match w.ask(&fake, 1).await {
        Triaged::Proposed { answer, run_id } => {
            assert_eq!(answer, "recreate");
            assert!(run_id.is_some());
        }
        other => panic!("{other:?}"),
    }
    // The same turn is never asked again.
    assert_eq!(w.ask(&fake, 1).await, Triaged::Skipped);
    assert_eq!(fake.calls(), 1);
    let t = w.answer(1).unwrap();
    assert_eq!((t.answer.as_str(), t.turn_seq), ("recreate", 1));
    assert!(w.answer(2).is_none(), "another turn has no answer");
    // Enter (and wait) are words on the finding, not a proposal (r13-1),
    // yet autofix still reads them.
    assert_eq!(w.ask(&fake, 2).await, Triaged::Recorded);
    assert_eq!(w.answer(2).unwrap().answer, "enter");
    // What was sent: the prepared screen, and the closed options only.
    let seen = fake.seen.lock().unwrap();
    let state = seen[0].state.to_string();
    assert!(state.contains("Database is locked"), "{state}");
    let Question::Choice { criteria, .. } = &seen[0].question else {
        panic!("a choice");
    };
    let mut keys: Vec<&str> = criteria.keys().map(String::as_str).collect();
    keys.sort_unstable();
    let mut want = ANSWERS.to_vec();
    want.sort_unstable();
    assert_eq!(keys, want);
}

#[tokio::test]
async fn shadow_unsure_and_weak_answers_propose_nothing() {
    let w = world();
    w.on("shadow", true);
    let fake = Fake::answering(vec![says("enter", 0.95)]);
    assert_eq!(w.ask(&fake, 1).await, Triaged::Recorded);
    assert!(w.answer(1).is_none(), "a shadow answer is never autofix's");

    let w = world();
    w.on("assist", true);
    let fake = Fake::answering(vec![says(UNSURE, 0.9), says("recreate", 0.3)]);
    assert_eq!(w.ask(&fake, 1).await, Triaged::Recorded);
    assert!(w.answer(1).is_none());
    assert_eq!(w.ask(&fake, 2).await, Triaged::Recorded, "under the floor");
    assert!(w.answer(2).is_none());
}

#[tokio::test]
async fn a_fix_from_the_answer_is_followed_up() {
    let w = world();
    w.on("assist", true);
    let fake = Fake::answering(vec![says("recreate", 0.9)]);
    w.ask(&fake, 1).await;
    let t = w.answer(1).unwrap();
    let s = w.store.lock().unwrap();
    assert!(record_fix(&s, t.run_id, true, 100).unwrap());
    let run = s
        .list_decision_runs(&DecisionRunFilter::default())
        .unwrap()
        .into_iter()
        .find(|r| r.id == t.run_id)
        .unwrap();
    assert_eq!(run.followup.as_deref(), Some("confirmed"));
}

/// r16-1 / r18-2: a restart is graded by the session's next turn, and
/// only one that ran.
#[tokio::test]
async fn only_a_restart_that_ran_is_graded_by_the_next_turn() {
    use crate::service::autofix::{
        sync::sync, sync::Scope, Finding, FindingBody, Fix, FixPlan, Safety, Severity,
    };
    let w = world();
    w.on("assist", true);
    let fake = Fake::answering(vec![says("recreate", 0.9)]);
    w.ask(&fake, 1).await;
    let t = w.answer(1).unwrap();
    let s = w.store.lock().unwrap();
    let id = sync(
        &s,
        &[Finding {
            kind: "stuck.ai".into(),
            subject: format!("session:{}", w.session),
            host_alias: Some("hosta".into()),
            severity: Severity::Degraded,
            body: FindingBody {
                title: "t".into(),
                explanation: "e".into(),
                evidence: vec![],
                fix: Some(Fix {
                    summary: "s".into(),
                    changes: vec![],
                    safety: Safety::NeedsApproval,
                    reversible: false,
                    auto: false,
                    plan: FixPlan::AiRecreate {
                        session_id: w.session,
                        turn_seq: 1,
                        run_id: t.run_id,
                    },
                }),
                action: None,
            },
        }],
        Scope::All,
        10,
    )
    .unwrap()
    .opened[0];
    let followup = |s: &Store| {
        s.list_decision_runs(&DecisionRunFilter::default())
            .unwrap()
            .into_iter()
            .find(|r| r.id == t.run_id)
            .unwrap()
            .followup
    };
    // Refused: the try and its stamp go back; the next turn grades nothing.
    s.mark_autofix_attempt(id, 20).unwrap();
    s.refuse_autofix_attempt_keeping(id, "open", None, Some(None), "moved on")
        .unwrap();
    follow_up(&s, w.session, 2, "done", 30).unwrap();
    assert_eq!(followup(&s), None);
    // Ran, and the turn after it is stuck again: corrected.
    s.mark_autofix_attempt(id, 40).unwrap();
    follow_up(&s, w.session, 1, "done", 50).unwrap();
    assert_eq!(
        followup(&s),
        None,
        "the turn the answer read grades nothing"
    );
    follow_up(&s, w.session, 2, "stuck", 50).unwrap();
    assert_eq!(followup(&s).as_deref(), Some("corrected"));
}

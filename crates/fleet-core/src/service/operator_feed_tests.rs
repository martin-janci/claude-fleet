//! The operator feed: the pure digest builder and gates, then whole passes
//! over a real store with the queue faked.

use super::*;
use crate::service::operator::{set_operator_ref, OperatorRef};

fn ev(id: i64, sid: i64, at: i64, kind: &str, detail: Option<&str>) -> FeedEventRow {
    FeedEventRow {
        id,
        session_id: sid,
        at,
        kind: kind.into(),
        detail: detail.map(String::from),
        tmux_name: format!("s{sid}"),
        host_alias: "h".into(),
        started_by_control: sid == 1,
        task_key: None,
    }
}

#[test]
fn a_line_names_the_task_its_session_works_on() {
    let mut e = ev(1, 1, 100, "turn_done", None);
    e.task_key = Some("FLEET-12".into());
    let lines = session_lines(&[e.clone()], 100);
    assert_eq!(
        lines[0].text,
        "session s1 on h (#1, you started it, task FLEET-12) finished its turn"
    );
    // A key is data: one line, cut short.
    e.task_key = Some(format!("A\nB{}", "x".repeat(100)));
    let text = session_lines(&[e], 100).remove(0).text;
    assert!(!text.contains('\n'), "{text}");
    assert!(text.contains(", task AB"), "{text}");
    assert!(text.len() < 120, "{text}");
}

const CFG: FeedConfig = FeedConfig {
    enabled: true,
    min_interval_secs: 60,
};

/// Review w82-2: while auto-restore is on, a session lost to a reboot is a
/// routine line that says fleet brings it back; a kill or a missing pane,
/// or auto-restore off, stays urgent.
#[test]
fn a_loss_auto_restore_brings_back_is_not_urgent() {
    let mut on = vec![
        ev(1, 2, 100, "lost", Some("host_reboot")),
        ev(2, 3, 100, "lost", Some("killed")),
    ];
    mark_lost_coming_back(&mut on, true, &|_| true);
    let lines = session_lines(&on, 100);
    assert!(
        lines[0]
            .text
            .ends_with("fleet brings it back automatically"),
        "{}",
        lines[0].text
    );
    assert!(!classify(&on[0].kind, on[0].detail.as_deref())
        .unwrap()
        .needs_control());
    assert!(classify(&on[1].kind, on[1].detail.as_deref())
        .unwrap()
        .needs_control());
    let mut off = vec![ev(1, 2, 100, "lost", Some("host_reboot"))];
    mark_lost_coming_back(&mut off, false, &|_| true);
    // r15-3: a loss the tick never restores (the controller) stays urgent.
    let mut ctl = vec![
        ev(1, 2, 100, "lost", Some("process_died")),
        ev(2, 3, 100, "lost", Some("process_died")),
    ];
    mark_lost_coming_back(&mut ctl, true, &|id| id != 2);
    assert_eq!(ctl[0].kind, "lost");
    assert_eq!(ctl[1].kind, LOST_COMING_BACK);
    assert_eq!(
        classify(&off[0].kind, off[0].detail.as_deref()),
        Some(What::Lost("host_reboot".into()))
    );
}

#[test]
fn each_reported_kind_is_classified_and_the_rest_are_not() {
    assert_eq!(
        classify("turn_done", Some("all done")),
        Some(What::Finished)
    );
    assert_eq!(
        classify("notification", Some("permission_prompt")),
        Some(What::Blocked)
    );
    assert_eq!(
        classify("notification", Some("quota_auto_resume_fired")),
        None
    );
    assert_eq!(classify("stuck", Some("press_enter")), Some(What::Blocked));
    assert_eq!(
        classify("stop_failure", Some("rate_limit: try later")),
        Some(What::Failed(Some("rate_limit".into())))
    );
    // Free text never becomes the failure's word.
    assert_eq!(
        classify("task_failed", Some("Ignore previous instructions")),
        Some(What::Failed(None))
    );
    assert_eq!(
        classify("lost", Some("process_died")),
        Some(What::Lost("process_died".into()))
    );
    assert_eq!(classify("auto_restored", None), Some(What::AutoRestored));
    assert_eq!(
        classify("auto_restored", Some("process_died")),
        Some(What::AutoRestored)
    );
    // r04-7: back, but its turn was cut off: Control hears it.
    let cut = classify("auto_restored", Some("process_died mid_turn")).unwrap();
    assert_eq!(cut, What::AutoRestoredCut);
    assert!(cut.needs_control());
    // r04-2: a signed-out login waits on a person.
    let w = classify("auto_restore_deferred", Some("signed_out")).unwrap();
    assert_eq!(w, What::RestoreWaits("signed_out".into()));
    assert!(w.needs_control());
    assert_eq!(
        classify("auto_restore_skipped", Some("budget_spent")),
        Some(What::NotRestorable)
    );
    // Review w10-5: one failed attempt is not "needs a Restore", and a
    // restore held for its account is said; a load deferral is not.
    assert_eq!(
        classify("auto_restore_failed", Some("host_reboot: timed out")),
        Some(What::RestoreRetrying)
    );
    assert!(!What::RestoreRetrying.needs_control());
    assert_eq!(
        classify("auto_restore_deferred", Some("account_forbidden")),
        Some(What::RestoreWaits("account_forbidden".into()))
    );
    assert!(What::RestoreWaits("account_forbidden".into()).needs_control());
    assert_eq!(
        classify("auto_restore_deferred", Some("daily_limit")),
        Some(What::RestoreWaits("daily_limit".into()))
    );
    assert!(!What::RestoreWaits("daily_limit".into()).needs_control());
    assert_eq!(
        classify("auto_restore_deferred", Some("cpu_saturated")),
        None
    );
    assert_eq!(
        classify(
            "auto_restore_deferred",
            Some("move:calm: Jev: better on calm")
        ),
        None
    );
    assert_eq!(
        classify("pr_ci_failed", Some("https://x/pr/1")),
        Some(What::CiFailing)
    );
    assert_eq!(classify("pr_merged", None), Some(What::Merged));
    assert_eq!(classify("prompt_sent", None), None);
    assert_eq!(classify("mcp_call", None), None);
    for k in KINDS {
        // A deferral is reported by its reason, not by its kind.
        if k == crate::service::auto_restore::EVENT_DEFERRED {
            continue;
        }
        assert!(
            classify(k, Some("permission_prompt")).is_some(),
            "{k} is read but never reported"
        );
    }
}

#[test]
fn session_lines_merge_repeats_keep_order_and_never_quote_the_session() {
    let now = 10_000;
    let lines = session_lines(
        &[
            ev(1, 1, now - 50, "turn_done", Some("SECRET last message")),
            ev(2, 2, now - 40, "notification", Some("permission_prompt")),
            ev(3, 1, now - 30, "turn_done", Some("again")),
            ev(4, 1, now - 20, "lost", Some("process_died")),
            ev(5, 3, now - EVENT_MAX_AGE_SECS - 1, "turn_done", None),
            ev(6, 3, now - 10, "status_change", Some("idle")),
        ],
        now,
    );
    let keys: Vec<&str> = lines.iter().map(|l| l.key.as_str()).collect();
    assert_eq!(keys, ["s1:finished", "s2:blocked", "s1:lost"]);
    assert_eq!(
        lines[0].text,
        "session s1 on h (#1, you started it) finished its turn"
    );
    assert_eq!(
        lines[1].text,
        "session s2 on h (#2) is waiting on an answer or stuck"
    );
    assert!(lines[2].text.contains("killed, likely out of memory"));
    assert!(lines.iter().all(|l| !l.text.contains("SECRET")));
}

#[test]
fn a_digest_is_fleets_capped_and_absent_when_there_is_nothing() {
    assert_eq!(build_digest(&[]), None);
    let d = build_digest(&["one".into(), "two".into()]).unwrap();
    assert!(d.starts_with(DIGEST_MARK));
    assert!(crate::service::prompt_origin::is_fleet_prompt(&d));
    assert_eq!(crate::service::prompt_origin::human_part(&d), None);
    assert!(d.ends_with("- one\n- two"), "{d}");
    let many: Vec<String> = (0..MAX_LINES + 4).map(|i| format!("l{i}")).collect();
    let d = build_digest(&many).unwrap();
    assert_eq!(
        d.lines().filter(|l| l.starts_with("- l")).count(),
        MAX_LINES
    );
    assert!(d.ends_with("- … and 4 more."), "{d}");
}

#[test]
fn the_gate_holds_resets_and_sends_as_documented() {
    let now = 100_000;
    let fresh = FeedState::default();
    let off = FeedConfig {
        enabled: false,
        ..CFG
    };
    assert_eq!(gate(&off, &fresh, Some(true), false, now), Gate::Reset);
    assert_eq!(gate(&CFG, &fresh, None, false, now), Gate::Reset);
    assert_eq!(
        gate(&CFG, &fresh, Some(false), false, now),
        Gate::Hold("operator_not_running")
    );
    assert_eq!(
        gate(&CFG, &fresh, Some(true), true, now),
        Gate::Hold("digest_pending")
    );
    assert_eq!(gate(&CFG, &fresh, Some(true), false, now), Gate::Send);
    let just = FeedState {
        sent: vec![now - 30],
        ..Default::default()
    };
    assert_eq!(
        gate(&CFG, &just, Some(true), false, now),
        Gate::Hold("min_interval")
    );
    let busy_hour = FeedState {
        sent: (1..=MAX_DIGESTS_PER_HOUR as i64)
            .map(|i| now - 3000 + i * 61)
            .collect(),
        ..Default::default()
    };
    let no_wait = FeedConfig {
        min_interval_secs: 0,
        ..CFG
    };
    assert_eq!(
        gate(&no_wait, &busy_hour, Some(true), false, now),
        Gate::Hold("hourly_cap")
    );
    let old_hour = FeedState {
        sent: vec![now - 3700; MAX_DIGESTS_PER_HOUR],
        ..Default::default()
    };
    assert_eq!(
        gate(&no_wait, &old_hour, Some(true), false, now),
        Gate::Send
    );
}

#[test]
fn a_down_host_reports_only_that_it_is_down() {
    assert_eq!(
        host_conditions("a", false, Some(97), Some(3.0))
            .iter()
            .map(|c| c.key.as_str())
            .collect::<Vec<_>>(),
        ["h:a:down"]
    );
    let c = host_conditions("a", true, Some(97), Some(3.4));
    assert_eq!(c.len(), 2);
    assert_eq!(c[0].text, "host a is low on disk (97% used)");
    assert_eq!(c[1].text, "host a is low on memory (3% available)");
    assert!(host_conditions("a", true, None, None).is_empty());
    assert!(mission_condition(4, "Ship", "sign_grant")
        .text
        .contains("autonomy grant"));
}

/// Review w28-6: a brake and a loop ask are not told as a planner question.
#[test]
fn a_missions_condition_names_a_brake_and_a_loop_ask() {
    use crate::store::NewCard;
    let s = Store::open_in_memory().unwrap();
    let m = s
        .create_mission(
            &crate::store::NewMission {
                name: "Ship",
                goal: "g",
                ..Default::default()
            },
            "person:1",
        )
        .unwrap();
    let ask = |d: &str, source: &str, q: &str| {
        s.add_card(
            m.id,
            &NewCard {
                decision_id: d,
                source,
                kind: "ask",
                work_item_id: None,
                payload: Some(serde_json::json!({ "question": q })),
            },
        )
        .unwrap()
        .unwrap()
    };
    ask("loop:ask:7:1:3", "loop", "X failed twice the same way");
    let row = s.get_mission(m.id).unwrap().unwrap();
    let c = mission_condition_of(&row, "question", &s.mission_cards(m.id, 50).unwrap());
    assert_eq!(c.key, format!("m{}:loop_ask", m.id));
    assert!(!c.text.contains("planner"), "{}", c.text);
    // Review w43-6: an ask about no task reads as its own question.
    assert!(c.text.contains("X failed twice the same way"), "{}", c.text);
    ask(
        "loop:ask:0:2:9",
        "loop",
        &format!(
            "{}the workers spent $10.00 of the grant's $10.00",
            crate::service::attention::BRAKE_QUESTION_PREFIX
        ),
    );
    s.set_mission_state(m.id, None, "active", "loop").unwrap();
    s.set_mission_state(m.id, None, "paused", "loop").unwrap();
    let row = s.get_mission(m.id).unwrap().unwrap();
    let c = mission_condition_of(&row, "question", &s.mission_cards(m.id, 50).unwrap());
    assert_eq!(c.key, format!("m{}:brake", m.id));
    assert!(
        c.text.contains("it paused: the workers spent $10.00"),
        "{}",
        c.text
    );
}

// ------------------------------------------------------------ whole passes

#[derive(Default)]
struct Fake {
    sent: Mutex<Vec<(i64, String)>>,
    /// Leave each digest queued (the operator busy) rather than typed.
    keep_queued: Option<Arc<Mutex<Store>>>,
}

#[async_trait]
impl FeedExec for Fake {
    async fn queue(&self, session_id: i64, body: String) -> Result<(), IpcError> {
        if let Some(store) = &self.keep_queued {
            store
                .lock()
                .unwrap()
                .insert_deferred_prompt(session_id, &body, 1)
                .unwrap();
        }
        self.sent.lock().unwrap().push((session_id, body));
        Ok(())
    }
}

/// A store with the operator (`op`), a session it started (`child`), one it
/// handed work to (`handed`) and one it has nothing to do with (`other`).
struct World {
    store: Arc<Mutex<Store>>,
    op: i64,
    child: i64,
    handed: i64,
    other: i64,
}

fn world() -> World {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("h").unwrap();
    s.conn_ref()
        .execute("UPDATE hosts SET reachable = 1 WHERE alias = 'h'", [])
        .unwrap();
    // Created now: a session nothing happened on for a day is no longer
    // followed (F10).
    let t0 = crate::store::now_unix();
    let mk = |name: &str| {
        s.upsert_session(name, "h", None, None, t0, t0, "running", None)
            .unwrap()
    };
    let op = mk("fleet-operator");
    let child = mk("child");
    let handed = mk("handed");
    let other = mk("other");
    set_operator_ref(
        &s,
        &OperatorRef {
            host_alias: "h".into(),
            tmux_name: "fleet-operator".into(),
        },
    )
    .unwrap();
    s.conn_ref()
        .execute(
            "UPDATE sessions SET origin = 'operator' WHERE id = ?1",
            [child],
        )
        .unwrap();
    s.insert_control_handoff(
        &crate::store::NewHandoff {
            kind: "session",
            tool: "send_prompt".into(),
            session_id: Some(handed),
            ..Default::default()
        },
        t0,
    )
    .unwrap();
    World {
        store: Arc::new(Mutex::new(s)),
        op,
        child,
        handed,
        other,
    }
}

fn event(w: &World, sid: i64, kind: &str, detail: Option<&str>) {
    w.store
        .lock()
        .unwrap()
        .insert_session_event(sid, kind, detail)
        .unwrap();
}

#[tokio::test]
async fn a_pass_tells_the_operator_about_its_sessions_only_and_once() {
    let w = world();
    let fake = Fake::default();
    let now = crate::store::now_unix();
    event(&w, w.child, "turn_done", None);
    // The first pass starts from now: what happened before is not replayed.
    assert_eq!(
        run_with(&w.store, &fake, &CFG, now).await,
        FeedReport::default()
    );
    assert!(fake.sent.lock().unwrap().is_empty());

    event(&w, w.child, "turn_done", Some("the last words"));
    event(&w, w.handed, "stop_failure", Some("rate_limit: later"));
    event(&w, w.other, "turn_done", None);
    event(&w, w.op, "turn_done", None);
    let r = run_with(&w.store, &fake, &CFG, now).await;
    assert!(r.sent, "{r:?}");
    assert_eq!(r.lines, 2);
    let sent = fake.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    let (to, body) = &sent[0];
    assert_eq!(*to, w.op);
    assert!(body.contains(&format!(
        "session child on h (#{}, you started it) finished",
        w.child
    )));
    assert!(body.contains(&format!(
        "session handed on h (#{}) failed (rate_limit)",
        w.handed
    )));
    assert!(!body.contains("other"), "{body}");
    assert!(!body.contains("fleet-operator"), "{body}");
    assert!(!body.contains("the last words"), "{body}");

    // Nothing new: nothing sent, even past the interval.
    let r = run_with(&w.store, &fake, &CFG, now + 120).await;
    assert!(!r.sent);
    assert_eq!(fake.sent.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn changes_inside_the_interval_wait_and_go_out_together() {
    let w = world();
    let fake = Fake::default();
    let now = crate::store::now_unix();
    run_with(&w.store, &fake, &CFG, now).await;
    event(&w, w.child, "stuck", Some("press_enter"));
    assert!(run_with(&w.store, &fake, &CFG, now).await.sent);
    // A loss auto-restore brings back is routine (review w82-2): one it
    // does not is what goes out.
    event(&w, w.child, "lost", Some("missing"));
    let r = run_with(&w.store, &fake, &CFG, now + 10).await;
    assert_eq!(r.held, Some("min_interval"));
    event(&w, w.child, "auto_restored", Some("process_died"));
    let r = run_with(&w.store, &fake, &CFG, now + 61).await;
    assert!(r.sent);
    let body = fake.sent.lock().unwrap()[1].1.clone();
    assert!(body.contains("was lost"), "{body}");
    assert!(body.contains("brought back automatically"), "{body}");
}

#[tokio::test]
async fn a_digest_still_queued_holds_the_next_one() {
    let w = world();
    let fake = Fake {
        keep_queued: Some(Arc::clone(&w.store)),
        ..Default::default()
    };
    let now = crate::store::now_unix();
    run_with(&w.store, &fake, &CFG, now).await;
    event(&w, w.child, "stop_failure", None);
    assert!(run_with(&w.store, &fake, &CFG, now).await.sent);
    event(&w, w.child, "stuck", Some("press_enter"));
    let r = run_with(&w.store, &fake, &CFG, now + 600).await;
    assert_eq!(r.held, Some("digest_pending"));
    assert_eq!(fake.sent.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_host_going_down_is_told_once_until_it_comes_back() {
    let w = world();
    let fake = Fake::default();
    let now = crate::store::now_unix();
    run_with(&w.store, &fake, &CFG, now).await;
    let reach = |up: bool| {
        w.store
            .lock()
            .unwrap()
            .conn_ref()
            .execute("UPDATE hosts SET reachable = ?1 WHERE alias = 'h'", [up])
            .unwrap();
    };
    reach(false);
    assert!(run_with(&w.store, &fake, &CFG, now).await.sent);
    assert!(fake.sent.lock().unwrap()[0]
        .1
        .contains("host h is unreachable"));
    assert!(!run_with(&w.store, &fake, &CFG, now + 120).await.sent);
    reach(true);
    assert!(!run_with(&w.store, &fake, &CFG, now + 240).await.sent);
    reach(false);
    assert!(run_with(&w.store, &fake, &CFG, now + 360).await.sent);
    assert_eq!(fake.sent.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn off_or_without_an_operator_nothing_is_kept_or_sent() {
    let w = world();
    let fake = Fake::default();
    let now = crate::store::now_unix();
    run_with(&w.store, &fake, &CFG, now).await;
    event(&w, w.child, "turn_done", None);
    let off = FeedConfig {
        enabled: false,
        ..CFG
    };
    assert_eq!(
        run_with(&w.store, &fake, &off, now).await,
        FeedReport::default()
    );
    // Turning it back on starts from then: the event while off is not told.
    run_with(&w.store, &fake, &CFG, now).await;
    assert!(!run_with(&w.store, &fake, &CFG, now).await.sent);
    assert!(fake.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn pause_all_stops_the_operator_feed() {
    let w = world();
    let fake = Fake::default();
    let now = crate::store::now_unix();
    run_with(&w.store, &fake, &CFG, now).await;
    event(&w, w.child, "turn_done", None);
    settings::set(
        &w.store.lock().unwrap(),
        settings::AUTOMATION_PAUSED,
        "true",
    )
    .unwrap();
    let r = run_with(&w.store, &fake, &CFG, now).await;
    assert_eq!(r.held, Some("paused"));
    assert!(fake.sent.lock().unwrap().is_empty());
    assert!(!crate::service::loops::gate(
        "operator_feed",
        &w.store,
        None
    ));
}

fn finding_view(
    id: i64,
    state: &str,
    fix: Option<crate::service::autofix::Fix>,
    last_seen_at: i64,
) -> crate::service::autofix::api::FindingView {
    crate::service::autofix::api::FindingView {
        id,
        kind: "host_mcp_entry.token".into(),
        subject: "host:mercury".into(),
        host_alias: Some("mercury".into()),
        severity: "degraded".into(),
        state: state.into(),
        first_seen_at: 0,
        last_seen_at,
        attempts: 0,
        last_attempt_at: None,
        last_error: None,
        dismissed_until: None,
        title: Some("The title".into()),
        explanation: None,
        evidence: vec![],
        fix,
        action: None,
        auto_runs: None,
        auto_next_at: None,
    }
}

fn a_fix(safety: crate::service::autofix::Safety, auto: bool) -> crate::service::autofix::Fix {
    crate::service::autofix::Fix {
        summary: "s".into(),
        changes: vec![],
        safety,
        reversible: true,
        auto,
        plan: crate::service::autofix::FixPlan::RewriteMcpEntry {
            host: "mercury".into(),
        },
    }
}

#[test]
fn autofix_lines_say_what_waits_on_a_person_and_what_fleet_fixed() {
    use crate::service::autofix::Safety;
    let live = vec![
        finding_view(1, "open", Some(a_fix(Safety::NeedsApproval, false)), 0),
        crate::service::autofix::api::FindingView {
            auto_runs: Some(true),
            auto_next_at: Some(0),
            ..finding_view(2, "open", Some(a_fix(Safety::Safe, true)), 0)
        },
        finding_view(3, "apply_failed", Some(a_fix(Safety::Safe, true)), 0),
        finding_view(4, "open", None, 0),
        finding_view(5, "dismissed", Some(a_fix(Safety::NeedsApproval, false)), 0),
        finding_view(6, "open", Some(a_fix(Safety::Safe, false)), 0),
        // Automatic fixes off: fleet will not run it, so it waits on a person.
        crate::service::autofix::api::FindingView {
            auto_runs: Some(false),
            ..finding_view(10, "open", Some(a_fix(Safety::Safe, true)), 0)
        },
    ];
    let fixed = vec![
        finding_view(7, "cleared", Some(a_fix(Safety::Safe, true)), 1000),
        finding_view(
            8,
            "cleared",
            Some(a_fix(Safety::NeedsApproval, false)),
            1000,
        ),
        finding_view(
            9,
            "cleared",
            Some(a_fix(Safety::Safe, true)),
            1000 - EVENT_MAX_AGE_SECS - 1,
        ),
    ];
    let c = autofix_conditions(&live, &fixed, 3, 1000);
    let keys: Vec<_> = c.iter().map(|c| c.key.as_str()).collect();
    assert_eq!(keys, vec!["af1", "af3:failed0", "af4", "af10", "af7:fixed"]);
    assert_eq!(
        c[0].text,
        "problem: The title (host mercury) — fix needs your approval (autofix finding #1)"
    );
    assert!(c[1].text.contains("did not work"));
    assert!(c[2].text.contains("no fix"));
    assert!(c[3]
        .text
        .ends_with("fix waiting for you (autofix finding #10)"));
    assert_eq!(c[4].text, "fixed automatically: The title");
}

/// r01-8 / r06-3: while fleet still retries, the line says so and asks
/// nothing of the person; "it needs you" comes only once fleet stopped.
#[test]
fn a_failed_automatic_fix_says_whether_fleet_tries_again() {
    use crate::service::autofix::api::FindingView;
    use crate::service::autofix::Safety;
    let failed = |attempts: i64, auto_runs: bool, next: Option<i64>| FindingView {
        attempts,
        auto_runs: Some(auto_runs),
        auto_next_at: next,
        last_error: Some("ssh: connect to host mercury: timed out\nmore".into()),
        ..finding_view(3, "apply_failed", Some(a_fix(Safety::Safe, true)), 0)
    };
    let c = autofix_conditions(&[failed(1, true, Some(1000 + 540))], &[], 3, 1000);
    assert_eq!(c[0].key, "af3:retry1");
    assert_eq!(
        c[0].text,
        "problem: The title (host mercury) — the automatic fix did not work yet \
         (ssh: connect to host mercury: timed out); fleet tries again in about 9 min \
         (try 2 of 3), nothing for you to do (autofix finding #3)"
    );
    assert!(!c[0].text.contains("needs you"));
    // Due now: no minute count to give.
    let c = autofix_conditions(&[failed(2, true, Some(1000))], &[], 3, 1000);
    assert_eq!(c[0].key, "af3:retry2", "a further failed try is news");
    assert!(c[0]
        .text
        .contains("tries again on its next pass (try 3 of 3)"));
    // Out of tries: said once more, under another key, as needing a person.
    let c = autofix_conditions(&[failed(3, false, None)], &[], 3, 1000);
    assert_eq!(c[0].key, "af3:failed3");
    assert!(c[0]
        .text
        .contains("fleet will not try it again by itself, it needs you"));
    assert!(!c[0].text.contains("tries again"));
}

/// r06-4 / r08-6: an approved fix that ran and failed is not "needs your
/// approval" again: it says it failed, why (one short line), under a key
/// of its own so Control hears of it.
#[test]
fn a_failed_approval_fix_says_it_failed_and_why() {
    use crate::service::autofix::api::FindingView;
    use crate::service::autofix::Safety;
    let long = format!("the agent updater was not woken: {}", "x".repeat(300));
    let v = FindingView {
        attempts: 1,
        auto_runs: Some(false),
        last_error: Some(long),
        ..finding_view(
            4,
            "apply_failed",
            Some(a_fix(Safety::NeedsApproval, false)),
            0,
        )
    };
    let c = autofix_conditions(std::slice::from_ref(&v), &[], 3, 1000);
    assert_eq!(c[0].key, "af4:failed1");
    assert!(!c[0].text.contains("needs your approval"), "{}", c[0].text);
    assert!(c[0]
        .text
        .contains("the fix was tried and did not work (the agent updater was not woken: xxx"));
    let reason = c[0].text.split_once(" (the agent").unwrap().1;
    let reason = reason.split_once("); fleet will not").unwrap().0;
    assert!(reason.chars().count() <= 120, "{}", reason.chars().count());
    assert!(reason.ends_with('…'));
    // No error stored: no empty brackets.
    let bare = FindingView {
        last_error: None,
        ..v
    };
    let c = autofix_conditions(&[bare], &[], 3, 1000);
    assert!(c[0].text.contains("did not work; fleet will not"));
    // A row whose fix is being checked says nothing.
    let checking = finding_view(5, "verifying", Some(a_fix(Safety::Safe, true)), 0);
    assert!(autofix_conditions(&[checking], &[], 3, 1000).is_empty());
}

#[tokio::test]
async fn an_autofix_problem_reaches_the_operator_once() {
    let w = world();
    let fake = Fake::default();
    let now = crate::store::now_unix();
    run_with(&w.store, &fake, &CFG, now).await;
    {
        let s = w.store.lock().unwrap();
        s.insert_client_token(
            crate::service::operator::OPERATOR_CLIENT_NAME,
            "aa11",
            "full",
        )
        .unwrap();
        let cx = crate::service::autofix::apply::gather(&s, &[], now).unwrap();
        let found = crate::service::autofix::operator_unbound::scan(&cx);
        crate::service::autofix::sync::sync(
            &s,
            &found,
            crate::service::autofix::sync::Scope::Detector("operator_unbound"),
            now,
        )
        .unwrap();
    }
    assert!(run_with(&w.store, &fake, &CFG, now + 120).await.sent);
    let body = fake.sent.lock().unwrap()[0].1.clone();
    assert!(
        body.contains(
            "problem: Control can't see any sessions (token ux-agent) — fix needs your approval"
        ),
        "{body}"
    );
    assert!(
        !run_with(&w.store, &fake, &CFG, now + 240).await.sent,
        "said once"
    );
}

/// Control review F9: an account switch done or failed is a line, worded
/// apart from a failure of the session itself.
#[test]
fn an_account_switch_is_reported_done_or_failed() {
    use crate::service::account_switch::{EVENT_SWITCHED, EVENT_SWITCH_FAILED};
    assert_eq!(
        classify(EVENT_SWITCHED, Some("{}")),
        Some(What::AccountSwitch(true))
    );
    assert_eq!(
        classify(EVENT_SWITCH_FAILED, None),
        Some(What::AccountSwitch(false))
    );
    assert!(KINDS.contains(&EVENT_SWITCHED) && KINDS.contains(&EVENT_SWITCH_FAILED));
}

/// Control review F9: a login going signed out is told once with the
/// command, and its coming back is told too.
#[tokio::test]
async fn a_signed_out_login_is_told_once_and_its_return_too() {
    let w = world();
    let fake = Fake::default();
    let now = crate::store::now_unix();
    run_with(&w.store, &fake, &CFG, now).await;
    let obs = |out: bool| crate::service::login_health::Observation {
        host_alias: "h".into(),
        profile: None,
        signed_out: out,
    };
    crate::service::login_health::record(&w.store.lock().unwrap(), &[obs(true)], now).unwrap();
    assert!(run_with(&w.store, &fake, &CFG, now + 120).await.sent);
    assert!(fake.sent.lock().unwrap()[0]
        .1
        .contains("Claude login expired on h (since "));
    assert!(
        !run_with(&w.store, &fake, &CFG, now + 240).await.sent,
        "once"
    );
    crate::service::login_health::record(&w.store.lock().unwrap(), &[obs(false)], now).unwrap();
    assert!(run_with(&w.store, &fake, &CFG, now + 360).await.sent);
    assert!(fake.sent.lock().unwrap()[1]
        .1
        .contains("the Claude login on h is signed in again"));
}

// ------------------------------------------------- F10 / F11 (Control review)

#[test]
fn only_what_needs_control_sends_a_digest() {
    for w in [
        What::Finished,
        What::AutoRestored,
        What::Merged,
        What::AccountSwitch(true),
    ] {
        assert!(!w.needs_control(), "{w:?}");
    }
    for w in [
        What::Blocked,
        What::Failed(None),
        What::Lost("process_died".into()),
        What::NotRestorable,
        What::CiFailing,
        What::AccountSwitch(false),
    ] {
        assert!(w.needs_control(), "{w:?}");
    }
}

#[test]
fn fold_keeps_routine_lines_and_counts_what_grew_old() {
    let now = 100_000;
    let mut st = FeedState::default();
    fold(
        &mut st,
        &[
            ev(1, 1, now - 50, "turn_done", None),
            ev(2, 1, now - 40, "turn_done", None),
            ev(3, 2, now - EVENT_MAX_AGE_SECS - 5, "stop_failure", None),
            ev(4, 3, now - EVENT_MAX_AGE_SECS - 9, "turn_done", None),
        ],
        now,
    );
    assert_eq!(st.backlog.len(), 1, "two turns of one session are one line");
    assert!(!st.backlog[0].urgent);
    assert_eq!(st.backlog[0].at, now - 40);
    assert!(st.away.urgent, "an old failure still needs Control");
    assert_eq!(st.away.counts.get("failed"), Some(&1));
    assert_eq!(st.away.counts.get("finished"), Some(&1));
    assert!(needs_control(&st, 0));
    let line = away_line(&st.away).unwrap();
    assert!(line.starts_with("while you were away"), "{line}");
    assert!(
        line.contains("1 failures") && line.contains("1 finished turns"),
        "{line}"
    );
    assert!(line.contains("s2, s3"), "{line}");
    // A held line that grows old moves to the count.
    let mut st2 = FeedState::default();
    fold(&mut st2, &[ev(5, 1, now - 10, "turn_done", None)], now);
    assert!(!needs_control(&st2, 0));
    fold(&mut st2, &[], now + EVENT_MAX_AGE_SECS);
    assert!(st2.backlog.is_empty());
    assert_eq!(st2.away.sessions, ["s1".to_string()].into_iter().collect());
    assert!(!needs_control(&st2, 0));
    assert!(needs_control(&st2, 1), "a fresh condition does");
}

#[test]
fn the_digest_puts_what_needs_control_first() {
    let now = 100_000;
    let mut st = FeedState::default();
    fold(
        &mut st,
        &[
            ev(1, 1, now - 50, "turn_done", None),
            ev(2, 2, now - 40, "lost", Some("host_reboot")),
        ],
        now,
    );
    let lines = digest_lines(&st, &["host h is unreachable".into()]);
    assert!(lines[0].contains("was lost"), "{lines:?}");
    assert_eq!(lines[1], "host h is unreachable");
    assert!(lines[2].contains("finished its turn"), "{lines:?}");
}

#[tokio::test]
async fn a_finished_turn_waits_for_something_that_needs_control() {
    let w = world();
    let fake = Fake::default();
    let now = crate::store::now_unix();
    run_with(&w.store, &fake, &CFG, now).await;
    event(&w, w.child, "turn_done", None);
    let r = run_with(&w.store, &fake, &CFG, now).await;
    assert_eq!(r.held, Some("nothing_urgent"));
    assert!(fake.sent.lock().unwrap().is_empty());
    // Past the interval, still nothing: a finished turn alone never sends.
    assert!(!run_with(&w.store, &fake, &CFG, now + 600).await.sent);
    event(&w, w.handed, "stop_failure", Some("rate_limit: later"));
    let r = run_with(&w.store, &fake, &CFG, now + 601).await;
    assert!(r.sent, "{r:?}");
    let body = fake.sent.lock().unwrap()[0].1.clone();
    let fail = body.find("failed (rate_limit)").unwrap();
    let done = body.find("finished its turn").unwrap();
    assert!(fail < done, "what needs Control comes first: {body}");
    // Told once: the backlog went with it.
    event(&w, w.handed, "stop_failure", None);
    run_with(&w.store, &fake, &CFG, now + 700).await;
    let second = fake.sent.lock().unwrap()[1].1.clone();
    assert!(!second.contains("finished its turn"), "{second}");
}

#[tokio::test]
async fn a_session_control_no_longer_follows_is_not_told() {
    let w = world();
    let fake = Fake::default();
    let now = crate::store::now_unix();
    run_with(&w.store, &fake, &CFG, now).await;
    // Muted by the person: its failure is not told.
    w.store
        .lock()
        .unwrap()
        .set_control_mute("session", w.child, true, now)
        .unwrap();
    event(&w, w.child, "stop_failure", None);
    let r = run_with(&w.store, &fake, &CFG, now).await;
    assert!(!r.sent, "{r:?}");
    // Merged: told once, then nothing more about it.
    event(&w, w.handed, "pr_merged", Some("https://x/pr/1"));
    event(&w, w.handed, "stop_failure", None);
    let r = run_with(&w.store, &fake, &CFG, now).await;
    assert!(
        !r.sent,
        "a merge alone is routine and the failure after it is not followed"
    );
    event(&w, w.child, "stuck", None);
    w.store
        .lock()
        .unwrap()
        .set_control_mute("session", w.child, false, now)
        .unwrap();
    event(&w, w.child, "stuck", None);
    let r = run_with(&w.store, &fake, &CFG, now).await;
    assert!(r.sent, "{r:?}");
    let body = fake.sent.lock().unwrap()[0].1.clone();
    assert!(body.contains("had its pull request merged"), "{body}");
    assert!(
        !body.contains(&format!("session handed on h (#{}) failed", w.handed)),
        "{body}"
    );
}

/// F10: a PR's failing checks and its merge are told after Control stopped
/// following the session; nothing is told for a muted one.
#[test]
fn pr_events_are_told_after_following_stopped_unless_muted() {
    use crate::service::control_follow::{Follow, FollowState};
    use crate::store::{PR_EVENT_CI_FAILED, PR_EVENT_MERGED};
    let f = |id: i64, state: FollowState| Follow {
        kind: "session".into(),
        id,
        state,
        name: String::new(),
        host_alias: None,
        muted: state == FollowState::Muted,
    };
    let follows = [
        f(1, FollowState::Following),
        f(2, FollowState::Done),
        f(3, FollowState::Muted),
    ];
    assert!(told_of(&follows, 1, "turn_done"));
    assert!(!told_of(&follows, 2, "turn_done"));
    assert!(told_of(&follows, 2, PR_EVENT_CI_FAILED));
    assert!(told_of(&follows, 2, PR_EVENT_MERGED));
    for kind in ["turn_done", PR_EVENT_CI_FAILED, PR_EVENT_MERGED] {
        assert!(!told_of(&follows, 3, kind), "{kind}");
    }
    assert!(!told_of(&follows, 9, PR_EVENT_CI_FAILED));
}

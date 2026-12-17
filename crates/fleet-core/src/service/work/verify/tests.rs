//! Typed done_when and Verified / Unverified (orchestration O3).

use super::*;
use crate::mcp::auth::{Caller, ClientRef, TokenMode};
use crate::service::work::missions::{self, MissionInput};
use crate::store::TaskReport;

fn person(store: &Mutex<Store>, id: i64) -> ViewScope {
    Caller {
        api: None,
        host_alias: None,
        client: Some(ClientRef {
            id: 7,
            name: "phone".into(),
            trusted: false,
            org_id: None,
            person_id: Some(id),
        }),
        mode: TokenMode::Full,
        pane: None,
        is_personal_owner: false,
        is_fleet_admin: false,
    }
    .view_scope(&lock(store).unwrap())
    .unwrap()
}

fn fixture() -> (Mutex<Store>, ViewScope, i64) {
    let st = Mutex::new(Store::open_in_memory().unwrap());
    let item = lock(&st)
        .unwrap()
        .create_local_work_item(None, "queue")
        .unwrap()
        .id;
    (st, ViewScope::internal(), item)
}

fn set(st: &Mutex<Store>, me: &ViewScope, item: i64, lines: &[&str]) -> VerifyOutcome {
    set_done_when(
        &WorkLinkArgs {
            action: "done_when".into(),
            item_id: Some(item),
            done_when: Some(lines.iter().map(|l| l.to_string()).collect()),
            ..Default::default()
        },
        st,
        me,
    )
    .unwrap()
}

fn check_of<'a>(v: &'a Verification, line: &str) -> &'a CondCheck {
    v.checks.iter().find(|c| c.line == line).unwrap()
}

/// A finished run of `item` in `role` that reported `outcome`.
fn run(st: &Mutex<Store>, item: i64, role: &str, outcome: &str, tests: &[&str]) {
    let s = lock(st).unwrap();
    let t = s
        .insert_task(None, None, "go", &format!("n-{role}-{outcome}"))
        .unwrap();
    s.set_task_run(t.id, item, 1, role).unwrap();
    let t = s.get_task(t.id).unwrap().unwrap();
    let report = TaskReport {
        summary: format!("{role} {outcome}"),
        outcome: outcome.into(),
        tests_run: tests.iter().map(|x| x.to_string()).collect(),
        ..Default::default()
    };
    crate::service::tasks::complete_task_reported(&s, &t, "", Some(&report)).unwrap();
}

/// A run of `item` in `role` that ended without its report: `done` (the
/// marker without the block) or `failed` (it stopped twice unmarked).
fn unreported_run(st: &Mutex<Store>, item: i64, role: &str, failed: bool) -> i64 {
    let s = lock(st).unwrap();
    let t = s
        .insert_task(None, None, "go", &format!("n-{role}-quiet-{failed}"))
        .unwrap();
    s.set_task_run(t.id, item, 1, role).unwrap();
    let t = s.get_task(t.id).unwrap().unwrap();
    if failed {
        crate::service::tasks::fail_task(&s, t.id, "the worker stopped 2 times").unwrap();
    } else {
        crate::service::tasks::complete_task_reported(&s, &t, "", None).unwrap();
    }
    t.id
}

/// A review or test run that stopped without its report, in any state,
/// says nothing of the work: the line runs again once (no `by`), then waits
/// on that run (`by`), which the loop asks a person about. It never fails
/// the item, so the implementation is not redone.
#[test]
fn a_check_run_without_its_report_runs_again_then_waits_on_a_person() {
    for line in ["review", "test", "test:cargo test"] {
        let role = if line == "review" { "review" } else { "test" };
        let (st, me, item) = fixture();
        set(&st, &me, item, &[line]);
        run(&st, item, "implement", "done", &[]);
        unreported_run(&st, item, role, true);
        let v = now_check(&st, item, 0);
        let c = check_of(&v, line);
        assert_eq!(
            (c.state.as_str(), c.by.is_none()),
            ("pending", true),
            "{line}: {}",
            c.detail
        );
        assert_eq!(v.state, "unverified");
        let second = unreported_run(&st, item, role, false);
        let v = now_check(&st, item, 0);
        let c = check_of(&v, line);
        assert_eq!(c.state, "pending", "{line}: {}", c.detail);
        assert_eq!(c.by, Some(format!("task:{second}")), "{line}");
        assert!(c.detail.contains("without its report"), "{}", c.detail);
    }
}

/// Review w01-4: a review or test run a person cancelled is never started
/// again on its own; the line waits on it (`by`), so the loop asks.
#[test]
fn a_cancelled_check_run_waits_on_a_person_and_is_not_rerun() {
    for line in ["review", "test", "test:cargo test"] {
        let role = if line == "review" { "review" } else { "test" };
        let (st, me, item) = fixture();
        set(&st, &me, item, &[line]);
        run(&st, item, "implement", "done", &[]);
        let id = {
            let s = lock(&st).unwrap();
            let t = s.insert_task(None, None, "go", "n-cancelled").unwrap();
            s.set_task_run(t.id, item, 1, role).unwrap();
            crate::service::tasks::cancel_task(&s, t.id, "cancelled by Ada · desktop").unwrap();
            t.id
        };
        let v = now_check(&st, item, 0);
        let c = check_of(&v, line);
        assert_eq!(c.state, "pending", "{line}: {}", c.detail);
        assert_eq!(c.by, Some(format!("task:{id}")), "{line}: not rerun");
        assert!(c.detail.contains("cancelled"), "{}", c.detail);
    }
}

#[test]
fn lines_are_typed_by_prefix_and_free_text_is_a_persons() {
    assert_eq!(parse_cond("ci"), Cond::Ci(None));
    assert_eq!(parse_cond("CI: test "), Cond::Ci(Some("test".into())));
    assert_eq!(parse_cond("review"), Cond::Review);
    assert_eq!(
        parse_cond("test:cargo test"),
        Cond::Test(Some("cargo test".into()))
    );
    assert_eq!(parse_cond("person"), Cond::Person);
    assert_eq!(parse_cond("the demo works on a phone"), Cond::Person);
}

#[test]
fn an_item_is_verified_only_when_every_line_passed() {
    let (st, me, item) = fixture();
    let out = set(&st, &me, item, &["review", "test:cargo test", "person"]);
    let v = out.verification.unwrap();
    assert_eq!(v.state, "unverified");
    assert!(v.checks.iter().all(|c| c.state == "pending"));
    // The worker's own claim is no review.
    run(&st, item, "implement", "done", &["cargo test"]);
    let v = now_check(&st, item, 0);
    assert_eq!(check_of(&v, "review").state, "pending");
    run(&st, item, "review", "done", &[]);
    run(&st, item, "test", "done", &["cargo test --workspace"]);
    let v = now_check(&st, item, 0);
    assert_eq!(check_of(&v, "review").state, "pass");
    assert_eq!(check_of(&v, "test:cargo test").state, "pass");
    assert_eq!(v.state, "unverified", "the person has not checked theirs");
    let out = verify(
        &WorkLinkArgs {
            action: "verify".into(),
            item_id: Some(item),
            line: Some("person".into()),
            ok: Some(true),
            ..Default::default()
        },
        &st,
        &me,
    )
    .unwrap();
    assert_eq!(out.verification.unwrap().state, "verified");
}

/// The item's verification at `now`, under one lock (the store's mutex is
/// not reentrant).
fn now_check(st: &Mutex<Store>, id: i64, now: i64) -> Verification {
    let s = lock(st).unwrap();
    let item = s.get_work_item(id).unwrap().unwrap();
    verification(&s, &item, now).unwrap().unwrap()
}

#[test]
fn a_reviewer_who_asks_for_changes_fails_the_item() {
    let (st, me, item) = fixture();
    set(&st, &me, item, &["review", "test:npm test"]);
    run(&st, item, "review", "partial", &[]);
    run(&st, item, "test", "done", &["cargo test"]);
    let v = now_check(&st, item, 0);
    assert_eq!(check_of(&v, "review").state, "fail");
    assert_eq!(
        check_of(&v, "test:npm test").state,
        "pending",
        "it ran something else"
    );
    assert_eq!(v.state, "failed");
}

#[test]
fn ci_reads_a_fresh_reading_on_the_checkouts_own_commit() {
    let (st, me, item) = fixture();
    set(&st, &me, item, &["ci", "ci:lint"]);
    let w = {
        let s = lock(&st).unwrap();
        s.upsert_host("h").unwrap();
        let w = s
            .upsert_session("w", "h", None, None, 1, 1, "running", None)
            .unwrap();
        let t = s.insert_task(None, Some(w), "go", "nci").unwrap();
        s.set_task_run(t.id, item, 1, "implement").unwrap();
        w
    };
    let reading = |json: &str, at: i64| {
        lock(&st)
            .unwrap()
            .conn_ref()
            .execute(
                "UPDATE sessions SET pr_evidence = ?1, pr_checked_at = ?2 WHERE id = ?3",
                rusqlite::params![json, at, w],
            )
            .unwrap();
    };
    let now = 10_000;
    let states = || {
        let v = now_check(&st, item, now);
        (
            check_of(&v, "ci").state.clone(),
            check_of(&v, "ci:lint").state.clone(),
        )
    };
    assert_eq!(states(), ("pending".into(), "pending".into()));
    reading(
        r#"{"head_oid":"a","local_head":"a","checks":{"total":3}}"#,
        now,
    );
    assert_eq!(states(), ("pass".into(), "pass".into()));
    reading(
        r#"{"head_oid":"a","local_head":"a","checks":{"total":3,"failing":[{"name":"lint"}],"failing_total":1}}"#,
        now,
    );
    assert_eq!(states(), ("fail".into(), "fail".into()));
    reading(
        r#"{"head_oid":"a","local_head":"a","checks":{"total":3,"failing":[{"name":"e2e"}],"failing_total":1}}"#,
        now,
    );
    assert_eq!(states(), ("fail".into(), "pass".into()));
    reading(
        r#"{"head_oid":"a","local_head":"b","checks":{"total":3}}"#,
        now,
    );
    assert_eq!(
        states(),
        ("pending".into(), "pending".into()),
        "another commit"
    );
    reading(
        r#"{"head_oid":"a","local_head":"a","checks":{"total":3}}"#,
        1,
    );
    assert_eq!(
        states(),
        ("pending".into(), "pending".into()),
        "an old reading"
    );
}

#[test]
fn only_a_person_records_a_check_and_only_of_a_real_line() {
    let (st, me, item) = fixture();
    set(&st, &me, item, &["person"]);
    let args = |line: &str| WorkLinkArgs {
        action: "verify".into(),
        item_id: Some(item),
        line: Some(line.into()),
        ok: Some(true),
        ..Default::default()
    };
    assert_eq!(
        verify(&args("ci"), &st, &me).unwrap_err().code,
        codes::E_INVALID
    );
    let host = Caller {
        api: None,
        host_alias: Some("h".into()),
        client: None,
        mode: TokenMode::Full,
        pane: None,
        is_personal_owner: false,
        is_fleet_admin: false,
    }
    .view_scope(&lock(&st).unwrap())
    .unwrap();
    assert_eq!(
        verify(&args("person"), &st, &host).unwrap_err().code,
        codes::E_FORBIDDEN
    );
}

#[test]
fn a_missions_lines_decide_its_root_and_show_on_the_graph() {
    let st = Mutex::new(Store::open_in_memory().unwrap());
    let ana = lock(&st).unwrap().create_person("ana", None).unwrap().id;
    let me = person(&st, ana);
    let m = missions::save(
        &WorkLinkArgs {
            action: "mission_save".into(),
            mission: Some(MissionInput {
                name: Some("m".into()),
                goal: Some("g".into()),
                done_when: Some(vec!["person".into()]),
                ..Default::default()
            }),
            ..Default::default()
        },
        &st,
        &me,
    )
    .unwrap();
    let root = m.root_item_id.unwrap();
    let d = missions::mission(&st, &me, m.id, None).unwrap();
    let node = d.graph.nodes.iter().find(|n| n.item_id == root).unwrap();
    assert_eq!(node.verification.as_ref().unwrap().state, "unverified");
    // Another person cannot set lines on an item they cannot see.
    let bo = lock(&st).unwrap().create_person("bo", None).unwrap().id;
    let bo = person(&st, bo);
    let e = set_done_when(
        &WorkLinkArgs {
            action: "done_when".into(),
            item_id: Some(root),
            done_when: Some(vec!["review".into()]),
            ..Default::default()
        },
        &st,
        &bo,
    )
    .unwrap_err();
    assert_eq!(e.code, codes::E_NOTFOUND);
}

#[test]
fn a_review_or_test_before_the_latest_implementation_is_pending() {
    let (st, me, item) = fixture();
    set(&st, &me, item, &["review", "test"]);
    run(&st, item, "implement", "done", &[]);
    run(&st, item, "review", "changes_requested", &[]);
    run(&st, item, "test", "done", &[]);
    let v = now_check(&st, item, 0);
    assert_eq!(check_of(&v, "review").state, "fail");
    assert_eq!(check_of(&v, "test").state, "pass");
    // The retry rewrote the work: neither old verdict holds for it.
    run(&st, item, "implement", "done", &[]);
    let v = now_check(&st, item, 0);
    assert_eq!(check_of(&v, "review").state, "pending");
    assert_eq!(check_of(&v, "test").state, "pending");
    assert_eq!(v.state, "unverified");
    run(&st, item, "review", "done", &[]);
    let v = now_check(&st, item, 0);
    assert_eq!(check_of(&v, "review").state, "pass");
}

/// Review w28-5: a person's Met on a test line holds for the work it was
/// made on, not for a later reimplementation.
#[test]
fn a_persons_check_of_a_test_line_does_not_outlive_a_new_implementation() {
    let (st, me, item) = fixture();
    set(&st, &me, item, &["review", "test"]);
    run(&st, item, "implement", "done", &[]);
    let now = crate::store::now_unix();
    {
        let s = lock(&st).unwrap();
        s.conn_ref()
            .execute("UPDATE tasks SET created_at = ?1", [now - 100])
            .unwrap();
        s.record_verification(item, "test", true, "person:1", Some("ran them locally"))
            .unwrap();
    }
    assert_eq!(check_of(&now_check(&st, item, 0), "test").state, "pass");
    run(&st, item, "implement", "done", &[]);
    {
        let s = lock(&st).unwrap();
        s.conn_ref()
            .execute(
                "UPDATE tasks SET created_at = ?1 WHERE created_at <> ?2",
                [now + 100, now - 100],
            )
            .unwrap();
    }
    let v = now_check(&st, item, 0);
    assert_eq!(check_of(&v, "test").state, "pending", "{v:?}");
    assert_ne!(v.state, "verified");
}

/// Review w43-4: a person's `fail` of a line only a person checks does
/// not fail the next attempt unseen: after a new implementation the line
/// waits for them again. Their `pass` holds.
#[test]
fn a_persons_fail_of_a_free_line_waits_again_after_a_new_implementation() {
    let (st, me, item) = fixture();
    let fails = "the dialog looks right";
    let passes = "the copy reads well";
    set(&st, &me, item, &[fails, passes]);
    run(&st, item, "implement", "done", &[]);
    let now = crate::store::now_unix();
    {
        let s = lock(&st).unwrap();
        s.conn_ref()
            .execute("UPDATE tasks SET created_at = ?1", [now - 100])
            .unwrap();
        s.record_verification(item, fails, false, "person:1", Some("button misaligned"))
            .unwrap();
        s.record_verification(item, passes, true, "person:1", None)
            .unwrap();
    }
    assert_eq!(check_of(&now_check(&st, item, 0), fails).state, "fail");
    run(&st, item, "implement", "done", &[]);
    {
        let s = lock(&st).unwrap();
        s.conn_ref()
            .execute(
                "UPDATE tasks SET created_at = ?1 WHERE created_at <> ?2",
                [now + 100, now - 100],
            )
            .unwrap();
    }
    let v = now_check(&st, item, 0);
    let c = check_of(&v, fails);
    assert_eq!(c.state, "pending", "{v:?}");
    assert!(c.detail.contains("work changed"), "{}", c.detail);
    assert_eq!(check_of(&v, passes).state, "pass");
}

#[test]
fn two_test_lines_answered_by_two_runs_both_pass() {
    let (st, me, item) = fixture();
    set(&st, &me, item, &["test:cargo test", "test:pnpm test"]);
    run(&st, item, "implement", "done", &[]);
    run(&st, item, "test", "done", &["cargo test --workspace"]);
    let v = now_check(&st, item, 0);
    assert_eq!(check_of(&v, "test:cargo test").state, "pass");
    let pnpm = check_of(&v, "test:pnpm test");
    assert_eq!(pnpm.state, "pending");
    assert!(
        pnpm.by.is_none(),
        "no `by`, so the loop starts a run for it instead of waiting forever"
    );
    // The second run answers only the line still waiting; the first
    // line keeps the verdict of the run that ran it.
    run(&st, item, "test", "done", &["pnpm test"]);
    let v = now_check(&st, item, 0);
    assert_eq!(check_of(&v, "test:cargo test").state, "pass");
    assert_eq!(check_of(&v, "test:pnpm test").state, "pass");
    assert_eq!(v.state, "verified");
}

#[test]
fn a_test_command_no_run_reports_fails_instead_of_waiting_forever() {
    let (st, me, item) = fixture();
    set(&st, &me, item, &["test:pnpm test"]);
    run(&st, item, "test", "done", &["cargo test"]);
    let v = now_check(&st, item, 0);
    assert_eq!(check_of(&v, "test:pnpm test").state, "pending");
    run(&st, item, "test", "done", &["echo done"]);
    let v = now_check(&st, item, 0);
    let c = check_of(&v, "test:pnpm test");
    assert_eq!(c.state, "fail", "{}", c.detail);
    assert!(c.by.is_some());
    assert_eq!(v.state, "failed");
}

#[test]
fn a_failed_test_run_fails_the_command_it_ran() {
    let (st, me, item) = fixture();
    set(&st, &me, item, &["test:cargo test", "test:pnpm test"]);
    run(&st, item, "test", "done", &["pnpm test"]);
    run(&st, item, "test", "failed", &["cargo test"]);
    let v = now_check(&st, item, 0);
    assert_eq!(check_of(&v, "test:cargo test").state, "fail");
    assert_eq!(check_of(&v, "test:pnpm test").state, "pass");
}

/// Mission improvements M5: with a lane's tests at its end, one passing run
/// of a lane-mate that ran the command answers this task's line; a failing
/// one does not, nor does one with the tests after each task.
#[test]
fn a_lanes_passing_test_run_answers_its_other_tasks_when_tests_run_at_its_end() {
    let (st, me, a) = fixture();
    let (m, b) = {
        let s = lock(&st).unwrap();
        let b = s.create_local_work_item(None, "worker").unwrap().id;
        let m = s
            .create_mission(
                &crate::store::NewMission {
                    name: "m",
                    goal: "g",
                    ..Default::default()
                },
                "t",
            )
            .unwrap()
            .id;
        let policy = crate::store::MissionPolicy {
            execution: "lane".into(),
            lane_test_at: "lane".into(),
            ..Default::default()
        };
        s.update_mission(
            m,
            None,
            &crate::store::MissionPatch {
                policy: Some(policy),
                ..Default::default()
            },
            "t",
        )
        .unwrap();
        for i in [a, b] {
            s.set_mission_item(m, i, true, "t").unwrap();
            s.set_item_lane(m, i, Some("api"), None, "t").unwrap();
        }
        (m, b)
    };
    for i in [a, b] {
        set(&st, &me, i, &["test:cargo test"]);
        run(&st, i, "implement", "done", &[]);
    }
    assert_eq!(
        check_of(&now_check(&st, a, 0), "test:cargo test").state,
        "pending"
    );
    run(&st, b, "test", "failed", &["cargo test"]);
    assert_eq!(
        check_of(&now_check(&st, a, 0), "test:cargo test").state,
        "pending",
        "a failure stays its own task's"
    );
    run(&st, b, "test", "done", &["cargo test --workspace"]);
    assert_eq!(
        check_of(&now_check(&st, a, 0), "test:cargo test").state,
        "pass"
    );
    // Tests after each task: every task needs its own run.
    {
        let s = lock(&st).unwrap();
        s.update_mission(
            m,
            None,
            &crate::store::MissionPatch {
                policy: Some(crate::store::MissionPolicy {
                    execution: "lane".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
            "t",
        )
        .unwrap();
    }
    assert_eq!(
        check_of(&now_check(&st, a, 0), "test:cargo test").state,
        "pending"
    );
}

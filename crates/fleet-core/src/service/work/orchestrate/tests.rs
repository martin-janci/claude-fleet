//! The mission loop: autonomy, grants, cards, a person's steps and one
//! tick (orchestration O4–O8).

use super::*;
use crate::mcp::auth::{Caller, ClientRef, TokenMode};
use crate::net::https::FakeTransport;
use crate::service::work::missions::{self, MissionInput};
use crate::store::{TaskReport, TreeEntry};

struct Fx {
    deps: Deps,
    me: ViewScope,
    m: MissionRow,
    root: i64,
}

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

fn host(store: &Mutex<Store>) -> ViewScope {
    Caller {
        api: None,
        host_alias: Some("h".into()),
        client: None,
        mode: TokenMode::Full,
        pane: None,
        is_personal_owner: false,
        is_fleet_admin: false,
    }
    .view_scope(&lock(store).unwrap())
    .unwrap()
}

fn by_id(action: &str, id: i64) -> WorkLinkArgs {
    WorkLinkArgs {
        action: action.into(),
        mission_id: Some(id),
        ..Default::default()
    }
}

/// An active level-2 mission of ana's, with its root.
fn fixture() -> Fx {
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let ana = lock(&store).unwrap().create_person("ana", None).unwrap().id;
    let me = person(&store, ana);
    let m = missions::save(
        &WorkLinkArgs {
            action: "mission_save".into(),
            mission: Some(MissionInput {
                name: Some("m".into()),
                goal: Some("g".into()),
                level: Some(2),
                ..Default::default()
            }),
            ..Default::default()
        },
        &store,
        &me,
    )
    .unwrap();
    let m = missions::set_state(
        &WorkLinkArgs {
            status: Some("active".into()),
            ..by_id("mission_state", m.id)
        },
        &store,
        &me,
    )
    .unwrap();
    let root = m.root_item_id.unwrap();
    let deps = Deps {
        store,
        ssh: Arc::new(crate::ssh::SshClient::new()),
        reg: CancellationRegistry::new(),
        net: TrackerNet::fake(Arc::new(FakeTransport::new())),
    };
    Fx { deps, me, m, root }
}

fn member(fx: &Fx, title: &str) -> i64 {
    let s = lock(&fx.deps.store).unwrap();
    let made = s
        .propose_tree(
            fx.root,
            &[TreeEntry {
                title: title.into(),
                ..Default::default()
            }],
            "t",
        )
        .unwrap();
    s.accept_proposals(&[made[0].id]).unwrap();
    made[0].id
}

fn mission_now(fx: &Fx) -> MissionRow {
    lock(&fx.deps.store)
        .unwrap()
        .get_mission(fx.m.id)
        .unwrap()
        .unwrap()
}

#[test]
fn autonomy_is_the_least_of_ceiling_level_and_grant() {
    let fx = fixture();
    let s = lock(&fx.deps.store).unwrap();
    let a = autonomy(&s, &fx.m, 0).unwrap();
    assert_eq!((a.asked, a.ceiling, a.effective), (2, 1, 1));
    s.set_setting(settings::ORCHESTRATOR_MAX_LEVEL, "3")
        .unwrap();
    let a = autonomy(&s, &fx.m, 0).unwrap();
    assert_eq!(a.effective, 1);
    assert!(a.why.contains("without a grant"), "{}", a.why);
    drop(s);
    grant(
        &WorkLinkArgs {
            level: Some(3),
            hours: Some(2),
            ..by_id("mission_grant", fx.m.id)
        },
        &fx.deps.store,
        &fx.me,
    )
    .unwrap();
    let m = mission_now(&fx);
    let s = lock(&fx.deps.store).unwrap();
    assert_eq!(
        (m.level, autonomy(&s, &m, now_unix()).unwrap().effective),
        (2, 3),
        "the L3 grant lifts the ask while it holds; the mission's own is kept"
    );
    s.set_setting(settings::ORCHESTRATOR_ENABLED, "false")
        .unwrap();
    let a = autonomy(&s, &fx.m, now_unix()).unwrap();
    assert_eq!((a.effective, a.enabled), (0, false));
}

#[test]
fn only_a_person_signs_a_grant_and_revoking_ends_it() {
    let fx = fixture();
    let args = |level: i64, hours: u32| WorkLinkArgs {
        level: Some(level),
        hours: Some(hours),
        ..by_id("mission_grant", fx.m.id)
    };
    let h = host(&fx.deps.store);
    assert_eq!(
        grant(&args(2, 1), &fx.deps.store, &h).unwrap_err().code,
        codes::E_FORBIDDEN
    );
    assert_eq!(
        grant(&args(4, 1), &fx.deps.store, &fx.me).unwrap_err().code,
        codes::E_INVALID
    );
    assert_eq!(
        grant(&args(2, 24 * 8), &fx.deps.store, &fx.me)
            .unwrap_err()
            .code,
        codes::E_INVALID
    );
    let g = grant(&args(2, 1), &fx.deps.store, &fx.me).unwrap();
    assert_eq!(g.level, 2);
    assert_eq!(
        revoke(&by_id("mission_revoke", fx.m.id), &fx.deps.store, &fx.me).unwrap(),
        1
    );
    let s = lock(&fx.deps.store).unwrap();
    assert!(s.live_mission_grant(fx.m.id, now_unix()).unwrap().is_none());
}

/// TASK-293: a mission made in the room asks L0 and the loop runs at the
/// least of the ask, the ceiling and the grant, so an L2 grant on it never
/// started a run. A grant lifts the ask to its level while it holds, and
/// the mission drops back to its own ask when it ends (review r8).
#[test]
fn a_grant_lifts_a_lower_ask_while_it_holds() {
    let fx = fixture();
    let s = lock(&fx.deps.store).unwrap();
    s.set_setting(settings::ORCHESTRATOR_MAX_LEVEL, "2")
        .unwrap();
    s.update_mission(
        fx.m.id,
        None,
        &crate::store::MissionPatch {
            level: Some(0),
            ..Default::default()
        },
        "ana",
    )
    .unwrap();
    drop(s);
    let m = mission_now(&fx);
    assert_eq!(
        autonomy(&lock(&fx.deps.store).unwrap(), &m, now_unix())
            .unwrap()
            .effective,
        0
    );
    grant(
        &WorkLinkArgs {
            level: Some(2),
            ..by_id("mission_grant", fx.m.id)
        },
        &fx.deps.store,
        &fx.me,
    )
    .unwrap();
    let m = mission_now(&fx);
    let s = lock(&fx.deps.store).unwrap();
    assert_eq!(m.level, 0, "the mission's own ask is kept");
    let a = autonomy(&s, &m, now_unix()).unwrap();
    assert!(a.effective >= AUTO_LEVEL, "{a:?}");
    assert_eq!(a.asked, 0);
    let e = &s.mission_events(fx.m.id, None, 1).unwrap()[0];
    assert_eq!(e.kind, "grant");
    assert_eq!(e.payload.as_ref().unwrap()["lifted_from"], 0);
    drop(s);
    // A lower grant runs at its own level.
    grant(
        &WorkLinkArgs {
            level: Some(1),
            ..by_id("mission_grant", fx.m.id)
        },
        &fx.deps.store,
        &fx.me,
    )
    .unwrap();
    let s = lock(&fx.deps.store).unwrap();
    assert_eq!(autonomy(&s, &m, now_unix()).unwrap().effective, 1);
    drop(s);
    // Review r8: once the grant ends the mission is back at its own L0, so
    // the loop asks no planner and checks no merge on its own.
    revoke(&by_id("mission_revoke", fx.m.id), &fx.deps.store, &fx.me).unwrap();
    let s = lock(&fx.deps.store).unwrap();
    let m = s.get_mission(fx.m.id).unwrap().unwrap();
    assert_eq!(
        (m.level, autonomy(&s, &m, now_unix()).unwrap().effective),
        (0, 0)
    );
}

/// TASK-293: a finite mission's grant may last until it completes, bounded
/// by its budget alone.
#[test]
fn a_grant_until_done_needs_a_budget_and_ends_with_the_finite_mission() {
    let fx = fixture();
    let args = |hours: Option<u32>, cents: Option<i64>| WorkLinkArgs {
        level: Some(2),
        hours,
        budget_cents: cents,
        until_done: Some(true),
        ..by_id("mission_grant", fx.m.id)
    };
    // Review w47-3: a budget past the ceiling (dollars sent as micro-USD)
    // is refused, where it once wrapped to a negative budget.
    for bad in [
        args(None, None),
        args(Some(2), Some(500)),
        args(None, Some(1_000_000_000_000_000)),
        args(None, Some(super::GRANT_MAX_BUDGET_CENTS + 1)),
    ] {
        assert_eq!(
            grant(&bad, &fx.deps.store, &fx.me).unwrap_err().code,
            codes::E_INVALID
        );
    }
    let g = grant(&args(None, Some(500)), &fx.deps.store, &fx.me).unwrap();
    assert!(g.until_done);
    assert_eq!(
        (g.expires_at, g.budget_micros),
        (GRANT_UNTIL_DONE_AT, Some(5_000_000))
    );
    let s = lock(&fx.deps.store).unwrap();
    let in_a_month = now_unix() + 30 * 86_400;
    assert!(s.live_mission_grant(fx.m.id, in_a_month).unwrap().is_some());
    let e = &s.mission_events(fx.m.id, None, 1).unwrap()[0];
    assert_eq!(e.payload.as_ref().unwrap()["until_done"], true);
    // Made continuous, it never completes: the grant stops holding.
    s.update_mission(
        fx.m.id,
        None,
        &crate::store::MissionPatch {
            mode: Some("continuous".into()),
            ..Default::default()
        },
        "ana",
    )
    .unwrap();
    assert!(s.live_mission_grant(fx.m.id, now_unix()).unwrap().is_none());
    drop(s);
    assert_eq!(
        grant(&args(None, Some(500)), &fx.deps.store, &fx.me)
            .unwrap_err()
            .code,
        codes::E_INVALID,
        "a continuous mission's grant runs some hours"
    );
    let s = lock(&fx.deps.store).unwrap();
    s.update_mission(
        fx.m.id,
        None,
        &crate::store::MissionPatch {
            mode: Some("finite".into()),
            ..Default::default()
        },
        "ana",
    )
    .unwrap();
    // Made finite again, the old grant stays revoked: no level or budget
    // comes back without a new signature.
    assert!(s.live_mission_grant(fx.m.id, now_unix()).unwrap().is_none());
    drop(s);
    grant(&args(None, Some(500)), &fx.deps.store, &fx.me).unwrap();
    let s = lock(&fx.deps.store).unwrap();
    assert!(s.live_mission_grant(fx.m.id, now_unix()).unwrap().is_some());
    // It ends with the mission: reopened, it has none.
    s.set_mission_state(fx.m.id, None, "completed", "ana")
        .unwrap();
    s.set_mission_state(fx.m.id, None, "paused", "ana").unwrap();
    assert!(s.live_mission_grant(fx.m.id, now_unix()).unwrap().is_none());
}

#[test]
fn pause_all_pauses_what_the_caller_may_change_and_revokes_its_grants() {
    let fx = fixture();
    grant(
        &WorkLinkArgs {
            level: Some(2),
            ..by_id("mission_grant", fx.m.id)
        },
        &fx.deps.store,
        &fx.me,
    )
    .unwrap();
    let bo = lock(&fx.deps.store)
        .unwrap()
        .create_person("bo", None)
        .unwrap()
        .id;
    let bo = person(&fx.deps.store, bo);
    assert!(pause_all(&fx.deps.store, &bo).unwrap().is_empty());
    assert_eq!(pause_all(&fx.deps.store, &fx.me).unwrap(), vec![fx.m.id]);
    assert_eq!(mission_now(&fx).state, "paused");
    let s = lock(&fx.deps.store).unwrap();
    assert!(s.live_mission_grant(fx.m.id, now_unix()).unwrap().is_none());
    drop(s);
    // w05-3: a mission a brake already paused loses its grant too.
    grant(
        &WorkLinkArgs {
            level: Some(2),
            ..by_id("mission_grant", fx.m.id)
        },
        &fx.deps.store,
        &fx.me,
    )
    .unwrap();
    assert!(lock(&fx.deps.store)
        .unwrap()
        .live_mission_grant(fx.m.id, now_unix())
        .unwrap()
        .is_some());
    assert!(pause_all(&fx.deps.store, &fx.me).unwrap().is_empty());
    assert!(lock(&fx.deps.store)
        .unwrap()
        .live_mission_grant(fx.m.id, now_unix())
        .unwrap()
        .is_none());
}

/// w05-3: an hours grant ends with the mission as an until-done grant does,
/// so a cancelled mission reopened and resumed runs nothing on it.
#[test]
fn an_hours_grant_ends_with_the_mission() {
    let fx = fixture();
    grant(
        &WorkLinkArgs {
            level: Some(2),
            hours: Some(8),
            ..by_id("mission_grant", fx.m.id)
        },
        &fx.deps.store,
        &fx.me,
    )
    .unwrap();
    let s = lock(&fx.deps.store).unwrap();
    assert!(s.live_mission_grant(fx.m.id, now_unix()).unwrap().is_some());
    s.set_mission_state(fx.m.id, None, "cancelled", "ana")
        .unwrap();
    s.set_mission_state(fx.m.id, None, "paused", "ana").unwrap();
    assert!(s.live_mission_grant(fx.m.id, now_unix()).unwrap().is_none());
}

#[tokio::test]
async fn a_person_closes_an_implemented_item_and_the_mission_completes() {
    let fx = fixture();
    let item = member(&fx, "one");
    {
        let s = lock(&fx.deps.store).unwrap();
        let t = s.insert_task(None, None, "go", "n-1").unwrap();
        s.set_task_run(t.id, item, 1, "implement").unwrap();
        let t = s.get_task(t.id).unwrap().unwrap();
        let report = TaskReport {
            summary: "did it".into(),
            outcome: "done".into(),
            ..Default::default()
        };
        crate::service::tasks::complete_task_reported(&s, &t, "", Some(&report)).unwrap();
        s.set_task_evidence(t.id, &evidence(2, 3)).unwrap();
    }
    let plan = {
        let m = mission_now(&fx);
        let s = lock(&fx.deps.store).unwrap();
        plan_for(&s, &m).unwrap().unwrap()
    };
    let key = format!("close:{item}");
    assert!(
        plan.steps.iter().any(|s| s.key() == key),
        "{:?}",
        plan.steps
    );
    // A step that is not next is refused.
    let e = start(
        &WorkLinkArgs {
            step: Some("run:999".into()),
            ..by_id("mission_start", fx.m.id)
        },
        &fx.deps,
        &fx.me,
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, codes::E_INVALID_STATE);
    let out = start(
        &WorkLinkArgs {
            step: Some(key),
            ..by_id("mission_start", fx.m.id)
        },
        &fx.deps,
        &fx.me,
    )
    .await
    .unwrap();
    assert!(out.results[0].ok, "{:?}", out.results);
    let steps = {
        let m = mission_now(&fx);
        let s = lock(&fx.deps.store).unwrap();
        plan_for(&s, &m).unwrap().unwrap().steps
    };
    assert!(steps.iter().any(|s| s.kind == "complete"), "{steps:?}");
    let out = start(&by_id("mission_start", fx.m.id), &fx.deps, &fx.me)
        .await
        .unwrap();
    assert!(out.results.iter().all(|r| r.ok), "{:?}", out.results);
    assert_eq!(mission_now(&fx).state, "completed");
}

fn evidence(commits: u32, files: u32) -> crate::store::TaskEvidence {
    crate::store::TaskEvidence {
        at: 1,
        commits_total: commits,
        files_total: files,
        ..Default::default()
    }
}

/// The completion gate's run evidence (mission #4): an implement run that
/// reports done but committed nothing and changed no file is not closed by
/// the loop. It asks a person, naming what is missing, until a person
/// overrides it with a reason.
#[tokio::test]
async fn the_loop_does_not_close_an_implement_item_with_no_run_evidence() {
    let fx = granted();
    let item = member(&fx, "one");
    {
        let s = lock(&fx.deps.store).unwrap();
        let t = s.insert_task(None, None, "go", "n-1").unwrap();
        s.set_task_run(t.id, item, 1, "implement").unwrap();
        let t = s.get_task(t.id).unwrap().unwrap();
        let report = TaskReport {
            summary: "did it".into(),
            outcome: "done".into(),
            ..Default::default()
        };
        crate::service::tasks::complete_task_reported(&s, &t, "", Some(&report)).unwrap();
        s.set_task_evidence(t.id, &evidence(0, 0)).unwrap();
    }
    let steps = {
        let m = mission_now(&fx);
        let s = lock(&fx.deps.store).unwrap();
        plan_for(&s, &m).unwrap().unwrap().steps
    };
    assert!(!steps.iter().any(|st| st.kind == "close"), "{steps:?}");
    let ask = steps
        .iter()
        .find(|st| st.kind == "ask" && st.item_id == Some(item))
        .unwrap_or_else(|| panic!("{steps:?}"));
    assert!(ask.reason.contains("no run evidence"), "{}", ask.reason);
    assert!(
        ask.context
            .as_deref()
            .is_some_and(|c| c.contains("committed nothing")),
        "{ask:?}"
    );
    // A stale plan's close is refused for the loop.
    let close = Step {
        kind: "close".into(),
        item_id: Some(item),
        role: None,
        reason: "stale".into(),
        context: None,
        auto: true,
    };
    let r = apply_step(
        &fx.deps,
        &fx.m,
        &close,
        &Actor::Loop,
        &ViewScope::internal(),
    )
    .await;
    assert!(!r.ok);
    assert!(r.detail.contains("no run evidence"), "{}", r.detail);
    assert_ne!(
        lock(&fx.deps.store)
            .unwrap()
            .get_work_item(item)
            .unwrap()
            .unwrap()
            .status_category,
        "done"
    );
    // A person's override, with a reason, lets the close through.
    crate::service::work::verify::verify(
        &WorkLinkArgs {
            action: "verify".into(),
            item_id: Some(item),
            line: Some(crate::service::work::gate::EVIDENCE_LINE.into()),
            ok: Some(true),
            note: Some("the fix was a host config change".into()),
            ..Default::default()
        },
        &fx.deps.store,
        &fx.me,
    )
    .unwrap();
    let steps = {
        let m = mission_now(&fx);
        let s = lock(&fx.deps.store).unwrap();
        plan_for(&s, &m).unwrap().unwrap().steps
    };
    assert!(
        steps
            .iter()
            .any(|st| st.kind == "close" && st.item_id == Some(item)),
        "{steps:?}"
    );
    let r = apply_step(
        &fx.deps,
        &fx.m,
        &close,
        &Actor::Loop,
        &ViewScope::internal(),
    )
    .await;
    assert!(r.ok, "{}", r.detail);
}

/// The loop applies the planner's cards one by one, each perhaps after an
/// SSH start; a card a person dismissed meanwhile stays dismissed and is
/// never applied, and one being decided by a person is left to them.
#[tokio::test]
async fn the_loop_never_applies_a_card_a_person_decided_meanwhile() {
    let fx = fixture();
    let (one, two, three) = (member(&fx, "one"), member(&fx, "two"), member(&fx, "three"));
    let hold = |n: &str, item: i64| {
        lock(&fx.deps.store)
            .unwrap()
            .add_card(
                fx.m.id,
                &NewCard {
                    decision_id: n,
                    source: "planner",
                    kind: "hold",
                    work_item_id: Some(item),
                    payload: None,
                },
            )
            .unwrap()
            .unwrap()
    };
    let cards = vec![hold("t:1", one), hold("t:2", two), hold("t:3", three)];
    let dismiss = WorkLinkArgs {
        action: "card_decide".into(),
        card_id: Some(cards[1].id),
        ok: Some(false),
        ..Default::default()
    };
    decide_card(&dismiss, &fx.deps, &fx.me).await.unwrap();
    // A person is mid-decision on the third.
    let _theirs = CardClaim::take(&fx.deps, cards[2].id).unwrap();
    let m = mission_now(&fx);
    let shown = loop_apply_cards(&fx.deps, &m, cards, AUTO_LEVEL, true)
        .await
        .unwrap();
    let states: Vec<&str> = shown.iter().map(|c| c.state.as_str()).collect();
    assert_eq!(states, ["applied", "dismissed", "open"]);
    let held = |item: i64| {
        lock(&fx.deps.store)
            .unwrap()
            .get_work_item(item)
            .unwrap()
            .unwrap()
            .held_at
            .is_some()
    };
    assert!(held(one));
    assert!(!held(two), "a dismissed card is never applied");
    assert!(!held(three), "a card a person is deciding is theirs");
}

#[tokio::test]
async fn a_card_is_decided_once_and_never_by_an_agent() {
    let fx = fixture();
    let item = member(&fx, "one");
    let card = lock(&fx.deps.store)
        .unwrap()
        .add_card(
            fx.m.id,
            &NewCard {
                decision_id: "t:1",
                source: "planner",
                kind: "hold",
                work_item_id: Some(item),
                payload: None,
            },
        )
        .unwrap()
        .unwrap();
    let args = |ok: bool| WorkLinkArgs {
        action: "card_decide".into(),
        card_id: Some(card.id),
        ok: Some(ok),
        ..Default::default()
    };
    let h = host(&fx.deps.store);
    assert_eq!(
        decide_card(&args(true), &fx.deps, &h)
            .await
            .unwrap_err()
            .code,
        codes::E_FORBIDDEN
    );
    let c = decide_card(&args(true), &fx.deps, &fx.me).await.unwrap();
    assert_eq!(c.state, "applied");
    assert!(lock(&fx.deps.store)
        .unwrap()
        .get_work_item(item)
        .unwrap()
        .unwrap()
        .held_at
        .is_some());
    assert_eq!(
        decide_card(&args(false), &fx.deps, &fx.me)
            .await
            .unwrap_err()
            .code,
        codes::E_INVALID_STATE
    );
}

/// Review w86-1: a `cancel` card holds its item, so the cancelled run
/// (an attempt that failed) is not retried on the next tick.
#[tokio::test]
async fn a_cancel_card_holds_its_item() {
    let fx = fixture();
    let item = member(&fx, "one");
    let card = lock(&fx.deps.store)
        .unwrap()
        .add_card(
            fx.m.id,
            &NewCard {
                decision_id: "t:1",
                source: "planner",
                kind: "cancel",
                work_item_id: Some(item),
                payload: None,
            },
        )
        .unwrap()
        .unwrap();
    let args = WorkLinkArgs {
        action: "card_decide".into(),
        card_id: Some(card.id),
        ok: Some(true),
        ..Default::default()
    };
    let c = decide_card(&args, &fx.deps, &fx.me).await.unwrap();
    assert_eq!(c.state, "applied", "{c:?}");
    assert!(lock(&fx.deps.store)
        .unwrap()
        .get_work_item(item)
        .unwrap()
        .unwrap()
        .held_at
        .is_some());
    let steps = {
        let m = mission_now(&fx);
        let s = lock(&fx.deps.store).unwrap();
        plan_for(&s, &m)
            .unwrap()
            .map(|p| p.steps)
            .unwrap_or_default()
    };
    assert!(
        !steps
            .iter()
            .any(|st| st.item_id == Some(item) && matches!(st.kind.as_str(), "run" | "retry")),
        "{steps:?}"
    );
}

/// Review w86-5: Apply on a `complete` card of a paused mission says the
/// mission is paused, not that its tasks are unfinished.
#[tokio::test]
async fn a_complete_card_on_a_paused_mission_names_the_pause() {
    let fx = fixture();
    let card = {
        let s = lock(&fx.deps.store).unwrap();
        s.set_mission_state(fx.m.id, None, "paused", "ana").unwrap();
        s.add_card(
            fx.m.id,
            &NewCard {
                decision_id: "t:1",
                source: "planner",
                kind: "complete",
                work_item_id: None,
                payload: None,
            },
        )
        .unwrap()
        .unwrap()
    };
    let args = WorkLinkArgs {
        action: "card_decide".into(),
        card_id: Some(card.id),
        ok: Some(true),
        ..Default::default()
    };
    let c = decide_card(&args, &fx.deps, &fx.me).await.unwrap();
    assert_eq!(c.state, "refused");
    let note = c.note.unwrap_or_default();
    assert!(note.contains("is paused"), "{note}");
}

#[tokio::test]
async fn a_tick_takes_the_lease_and_sets_the_next_wake() {
    let fx = fixture();
    let now = now_unix();
    {
        let s = lock(&fx.deps.store).unwrap();
        assert_eq!(s.missions_due(now).unwrap(), vec![fx.m.id]);
    }
    // No host for the planner: the tick says so in the log and goes on.
    tick_once(&fx.deps, now).await;
    let m = mission_now(&fx);
    assert!(
        m.next_wake_at.is_some_and(|w| w > now),
        "{:?}",
        m.next_wake_at
    );
    let s = lock(&fx.deps.store).unwrap();
    assert!(s.missions_due(now).unwrap().is_empty());
    // A finished task wakes it again.
    s.wake_mission(fx.m.id).unwrap();
    assert_eq!(s.missions_due(now_unix() + 1).unwrap(), vec![fx.m.id]);
}

/// Redesign 8.2: a planner run adds a cost row with its origin, and the
/// budget brake counts it with the workers' spend.
#[test]
fn a_planner_run_adds_a_cost_row_the_budget_brake_counts() {
    let fx = fixture();
    let raw = r#"{"type":"result","subtype":"success","is_error":false,"result":"[]","total_cost_usd":0.0125,"usage":{"input_tokens":900,"output_tokens":40}}"#;
    let (answer, usage) = planner::planner_answer(raw.to_string());
    assert_eq!(answer, "[]", "the model's text, out of the envelope");
    let s = lock(&fx.deps.store).unwrap();
    assert_eq!(s.mission_cost_micros(fx.m.id).unwrap(), 0);
    book_planner_run(&s, &fx.m, "h", "sonnet", usage.as_ref(), 100);
    let rows = s.mission_aux_usage(fx.m.id).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (
            rows[0].origin.as_str(),
            rows[0].host_alias.as_str(),
            rows[0].model.as_str()
        ),
        ("planner", "h", "sonnet")
    );
    assert_eq!(
        (rows[0].input_tokens, rows[0].output_tokens),
        (Some(900), Some(40))
    );
    assert_eq!(rows[0].cost_micros, 12_500);
    assert_eq!(s.mission_cost_micros(fx.m.id).unwrap(), 12_500);
    // A reply with no envelope is still a run: booked at 0.
    let (answer, usage) = planner::planner_answer("[]".to_string());
    assert_eq!((answer.as_str(), usage.is_none()), ("[]", true));
    book_planner_run(&s, &fx.m, "h", "sonnet", None, 101);
    assert_eq!(s.mission_aux_usage(fx.m.id).unwrap().len(), 2);
    assert_eq!(s.mission_cost_micros(fx.m.id).unwrap(), 12_500);
}

/// Redesign 8.1: Pause all stops the mission loop before it takes a lease.
#[tokio::test]
async fn pause_all_stops_the_mission_tick() {
    let fx = fixture();
    let now = now_unix();
    settings::set(
        &lock(&fx.deps.store).unwrap(),
        settings::AUTOMATION_PAUSED,
        "true",
    )
    .unwrap();
    tick_once(&fx.deps, now).await;
    let m = mission_now(&fx);
    assert_eq!(m.next_wake_at, fx.m.next_wake_at, "the tick did nothing");
    let s = lock(&fx.deps.store).unwrap();
    assert_eq!(s.missions_due(now).unwrap(), vec![fx.m.id], "still due");
}

/// Review r06 F5: a step the loop planned before Pause all was pressed is
/// refused when its turn comes, before any run starts.
#[tokio::test]
async fn a_loop_step_planned_before_pause_all_does_not_start() {
    let fx = fixture();
    let item = member(&fx, "one");
    settings::set(
        &lock(&fx.deps.store).unwrap(),
        settings::AUTOMATION_PAUSED,
        "true",
    )
    .unwrap();
    let step = Step {
        kind: "run".into(),
        item_id: Some(item),
        role: Some("implement".into()),
        reason: "ready".into(),
        context: None,
        auto: true,
    };
    let r = apply_step(&fx.deps, &fx.m, &step, &Actor::Loop, &ViewScope::internal()).await;
    assert!(!r.ok);
    assert!(r.detail.contains("stood down"), "{}", r.detail);
    let s = lock(&fx.deps.store).unwrap();
    assert_eq!(s.mission_task_counts(fx.m.id).unwrap().open, 0);
}

/// [`fixture`] with the loop allowed to act: a level-2 grant under a
/// level-3 ceiling.
fn granted() -> Fx {
    let fx = fixture();
    lock(&fx.deps.store)
        .unwrap()
        .set_setting(settings::ORCHESTRATOR_MAX_LEVEL, "3")
        .unwrap();
    grant(
        &WorkLinkArgs {
            level: Some(2),
            hours: Some(2),
            ..by_id("mission_grant", fx.m.id)
        },
        &fx.deps.store,
        &fx.me,
    )
    .unwrap();
    fx
}

fn loop_run(item: i64) -> Step {
    Step {
        kind: "run".into(),
        item_id: Some(item),
        role: Some("implement".into()),
        reason: "the planner said so".into(),
        context: None,
        auto: true,
    }
}

/// A planner card the loop applies holds to the parallel limit, as the
/// steps `plan_steps` counts slots for do.
#[tokio::test]
async fn a_loop_run_past_the_parallel_limit_is_refused() {
    let fx = granted();
    let (a, b, c) = (member(&fx, "a"), member(&fx, "b"), member(&fx, "c"));
    {
        let s = lock(&fx.deps.store).unwrap();
        for item in [a, b] {
            crate::service::work::run::record_headless_run(&s, "x", item, 1, "implement").unwrap();
        }
        assert_eq!(s.mission_task_counts(fx.m.id).unwrap().open, 2);
    }
    let r = apply_step(
        &fx.deps,
        &fx.m,
        &loop_run(c),
        &Actor::Loop,
        &ViewScope::internal(),
    )
    .await;
    assert!(!r.ok);
    assert!(r.detail.contains("2 at once"), "{}", r.detail);
    let s = lock(&fx.deps.store).unwrap();
    assert_eq!(s.mission_task_counts(fx.m.id).unwrap().open, 2);
}

/// A hold stops the loop: a held item whose attempt failed is neither
/// retried nor run by a planner card.
#[tokio::test]
async fn a_held_item_is_not_retried_or_run_by_the_loop() {
    let fx = granted();
    let item = member(&fx, "one");
    {
        let s = lock(&fx.deps.store).unwrap();
        let t =
            crate::service::work::run::record_headless_run(&s, "x", item, 1, "implement").unwrap();
        crate::service::tasks::fail_task(&s, t.id, "boom").unwrap();
        s.set_item_hold(item, true, "ana").unwrap();
        let m = s.get_mission(fx.m.id).unwrap().unwrap();
        let a = autonomy(&s, &m, now_unix()).unwrap();
        let steps = steps_for(&s, &m, &a).unwrap();
        assert!(
            !steps.iter().any(|st| st.item_id == Some(item)
                && matches!(st.kind.as_str(), "run" | "retry" | "review" | "close")),
            "{steps:?}"
        );
    }
    let r = apply_step(
        &fx.deps,
        &fx.m,
        &loop_run(item),
        &Actor::Loop,
        &ViewScope::internal(),
    )
    .await;
    assert!(!r.ok);
    assert!(r.detail.contains("holds"), "{}", r.detail);
}

/// Review w08-1: the tick plans an `ask`, never a retry, for an item whose
/// retries are spent or that failed twice the same way, and that ask is
/// what calls the planner. Its retry must pass the loop's gate; a run of
/// an item behind an unfinished dependency must not.
#[test]
fn the_loop_takes_a_planner_retry_of_an_item_the_tick_only_asks_about() {
    let fx = granted();
    let (item, other, blocked) = (member(&fx, "one"), member(&fx, "two"), member(&fx, "three"));
    let s = lock(&fx.deps.store).unwrap();
    for _ in 0..2 {
        let t =
            crate::service::work::run::record_headless_run(&s, "x", item, 1, "implement").unwrap();
        crate::service::tasks::fail_task(&s, t.id, "boom").unwrap();
    }
    s.add_item_dep(blocked, other, "planner", "t").unwrap();
    let m = s.get_mission(fx.m.id).unwrap().unwrap();
    let a = autonomy(&s, &m, now_unix()).unwrap();
    let steps = steps_for(&s, &m, &a).unwrap();
    assert!(
        steps
            .iter()
            .any(|st| st.item_id == Some(item) && st.kind == "ask"),
        "{steps:?}"
    );
    assert!(
        !steps
            .iter()
            .any(|st| st.item_id == Some(item) && st.kind == "retry"),
        "{steps:?}"
    );
    loop_may_run(&s, &m, item).expect("the planner's answer to the ask");
    let e = loop_may_run(&s, &m, blocked).unwrap_err();
    assert_eq!(e.code, codes::E_INVALID_STATE);
    // The tick's own plan is not changed by the gate's reading.
    assert_eq!(steps_for(&s, &m, &a).unwrap(), steps);
}

/// Review w22-3: a done_when line a person failed plans an `ask`, and the
/// planner's retry of it passes the loop's gate.
#[test]
fn the_loop_takes_a_planner_retry_of_an_item_a_person_failed() {
    let fx = granted();
    let item = member(&fx, "one");
    let s = lock(&fx.deps.store).unwrap();
    let line = "the dialog looks right".to_string();
    s.set_item_done_when(item, std::slice::from_ref(&line), "t")
        .unwrap();
    let t = s.insert_task(None, None, "go", "n-1").unwrap();
    s.set_task_run(t.id, item, 1, "implement").unwrap();
    let t = s.get_task(t.id).unwrap().unwrap();
    let report = TaskReport {
        summary: "did it".into(),
        outcome: "done".into(),
        ..Default::default()
    };
    crate::service::tasks::complete_task_reported(&s, &t, "", Some(&report)).unwrap();
    s.record_verification(
        item,
        &line,
        false,
        "person:1",
        Some("the button is cut off"),
    )
    .unwrap();
    let m = s.get_mission(fx.m.id).unwrap().unwrap();
    let a = autonomy(&s, &m, now_unix()).unwrap();
    let steps = steps_for(&s, &m, &a).unwrap();
    assert!(
        steps
            .iter()
            .any(|st| st.item_id == Some(item) && st.kind == "ask"),
        "{steps:?}"
    );
    loop_may_run(&s, &m, item).expect("the planner's retry of a person's failure");
}

/// Review w28-1: an item ask with the same words asks again for a new
/// attempt once the earlier card was answered, and only once per attempt.
#[test]
fn an_item_ask_asks_again_for_a_new_attempt_that_failed_the_same_way() {
    let fx = granted();
    let item = member(&fx, "one");
    let s = lock(&fx.deps.store).unwrap();
    let fail = |s: &Store| {
        let t =
            crate::service::work::run::record_headless_run(s, "x", item, 1, "implement").unwrap();
        crate::service::tasks::fail_task(s, t.id, "boom").unwrap();
    };
    fail(&s);
    let ask = Step {
        kind: "ask".into(),
        item_id: Some(item),
        role: None,
        reason: "X failed twice the same way".into(),
        context: None,
        auto: false,
    };
    let first = ask_card(&s, fx.m.id, &ask).unwrap().expect("a card");
    assert!(ask_card(&s, fx.m.id, &ask).unwrap().is_none(), "still open");
    s.decide_card(first.id, "applied", "fleet", None).unwrap();
    assert!(
        ask_card(&s, fx.m.id, &ask).unwrap().is_none(),
        "the same attempt asks once"
    );
    fail(&s);
    let again = ask_card(&s, fx.m.id, &ask).unwrap().expect("a new card");
    assert_ne!(again.id, first.id);
    // Review w28-2: while the plan still asks it, the card stays open; once
    // it no longer does (the retry ran), it is closed as stale.
    let state = |id: i64| {
        s.mission_cards(fx.m.id, 50)
            .unwrap()
            .into_iter()
            .find(|c| c.id == id)
            .unwrap()
            .state
    };
    close_stale_asks(&s, fx.m.id, std::slice::from_ref(&ask));
    assert_eq!(state(again.id), "open");
    close_stale_asks(&s, fx.m.id, &[]);
    assert_eq!(state(again.id), "stale");
}

#[test]
fn a_continuous_mission_wakes_on_its_timer() {
    let mut m = fixture().m;
    let idle = MissionTaskCounts::default();
    assert_eq!(next_wake(&m, &idle, 100), 100 + IDLE_RECHECK_SECS);
    m.mode = "continuous".into();
    m.policy.wake_every_secs = Some(600);
    assert_eq!(next_wake(&m, &idle, 100), 700);
    let busy = MissionTaskCounts {
        open: 1,
        ..Default::default()
    };
    assert_eq!(next_wake(&m, &busy, 100), 100 + RUNNING_RECHECK_SECS);
}

/// Redesign 2.2 (migration 124): a run's session is the mission's, whoever
/// took the step.
#[test]
fn a_runs_start_is_recorded_as_the_missions() {
    let fx = fixture();
    let item = member(&fx, "a");
    let s = lock(&fx.deps.store).unwrap();
    for actor in [Actor::Loop, Actor::Person("fleet".into())] {
        let start = start_for(&s, &fx.m, item, &actor, None).unwrap();
        assert_eq!(
            start.origin,
            Some(crate::store::SessionOrigin::mission(fx.m.id)),
            "{actor:?}"
        );
    }
}

/// Redesign 8.7: a grant names its login, and the loop holds a run whose
/// account is past `accounts.pause_at` (the plan's check: the loop skips an
/// account over its threshold), saying so once.
#[test]
fn the_loop_holds_runs_on_an_account_over_the_line() {
    let fx = fixture();
    let item = member(&fx, "a");
    let g = grant(
        &WorkLinkArgs {
            level: Some(2),
            hosts: Some(vec!["mac".into()]),
            profile: Some(" work ".into()),
            ..by_id("mission_grant", fx.m.id)
        },
        &fx.deps.store,
        &fx.me,
    )
    .unwrap();
    assert_eq!(g.profile.as_deref(), Some("work"));
    assert_eq!(
        grant(
            &WorkLinkArgs {
                level: Some(2),
                profile: Some("../x".into()),
                ..by_id("mission_grant", fx.m.id)
            },
            &fx.deps.store,
            &fx.me,
        )
        .unwrap_err()
        .code,
        codes::E_INVALID
    );
    let s = lock(&fx.deps.store).unwrap();
    let g = s.live_mission_grant(fx.m.id, now_unix()).unwrap().unwrap();
    assert_eq!(g.profile.as_deref(), Some("work"), "read back");
    let start = start_for(&s, &fx.m, item, &Actor::Loop, Some(&g)).unwrap();
    assert_eq!(start.profile.as_deref(), Some("work"), "the run bills it");
    let now = 5_000;
    crate::service::account_limits::seed_usage(&s, "mac", Some("work"), "work", 91.0, now);
    let run = Step {
        kind: "run".into(),
        item_id: Some(item),
        role: Some("implement".into()),
        reason: String::new(),
        context: None,
        auto: true,
    };
    let ask = Step {
        kind: "ask".into(),
        auto: false,
        ..run.clone()
    };
    let limit_events = |s: &Store| {
        s.mission_events(fx.m.id, None, 50)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == "account_limit")
            .count()
    };
    for _ in 0..2 {
        let mut steps = vec![run.clone(), ask.clone()];
        hold_runs_over_limit(&s, &fx.m, Some(&g), &mut steps, now).unwrap();
        assert_eq!(steps, vec![ask.clone()], "the run waits, the ask stays");
    }
    assert_eq!(limit_events(&s), 1, "said once");
    let e = &s.mission_events(fx.m.id, None, 1).unwrap()[0];
    let why = e.payload.as_ref().unwrap()["why"].as_str().unwrap();
    assert!(
        why.contains("profile work on mac") && why.contains("91%"),
        "{why}"
    );
    // Review r01: another event in between does not start a new episode.
    event(&s, fx.m.id, "card", "me", None, serde_json::json!({}));
    let mut steps = vec![run.clone()];
    hold_runs_over_limit(&s, &fx.m, Some(&g), &mut steps, now).unwrap();
    assert_eq!(limit_events(&s), 1, "one held episode, said once");
    // A run that went ends the episode: the next hold is said again.
    event(
        &s,
        fx.m.id,
        "step",
        "loop",
        Some(item),
        serde_json::json!({ "step": "run" }),
    );
    let mut steps = vec![run.clone()];
    hold_runs_over_limit(&s, &fx.m, Some(&g), &mut steps, now).unwrap();
    assert_eq!(limit_events(&s), 2, "a new episode");
    // Under the line again: the run goes.
    crate::service::account_limits::seed_usage(&s, "mac", Some("work"), "work", 30.0, now);
    let mut steps = vec![run.clone()];
    hold_runs_over_limit(&s, &fx.m, Some(&g), &mut steps, now).unwrap();
    assert_eq!(steps, vec![run]);
}

/// Review r05 F5: the over-limit hold checks the host the start will land
/// on. A mission with no repos and an item with no project starts where a
/// start rule says (`tickets::seen_place`), not where nothing is known: the
/// rule's host at 95% holds the run.
#[test]
fn the_hold_checks_the_host_a_start_rule_picks() {
    let fx = fixture();
    let item = member(&fx, "a");
    let s = lock(&fx.deps.store).unwrap();
    let key = s.get_work_item(item).unwrap().unwrap().key.unwrap();
    let pid = s.upsert_project("o", "r", "/repo").unwrap();
    let now = 5_000;
    s.insert_start_rule(None, None, &key, pid, Some("mac"), "active", 0, now)
        .unwrap();
    crate::service::account_limits::seed_usage(&s, "mac", None, "acc-mac", 95.0, now);
    let start = start_for(&s, &fx.m, item, &Actor::Loop, None).unwrap();
    assert_eq!((start.project_id, start.host_alias), (None, None));
    let run = Step {
        kind: "run".into(),
        item_id: Some(item),
        role: Some("implement".into()),
        reason: String::new(),
        context: None,
        auto: true,
    };
    let mut steps = vec![run];
    hold_runs_over_limit(&s, &fx.m, None, &mut steps, now).unwrap();
    assert!(steps.is_empty(), "held: {steps:?}");
    let e = &s.mission_events(fx.m.id, None, 1).unwrap()[0];
    let why = e.payload.as_ref().unwrap()["why"].as_str().unwrap();
    assert!(why.contains("mac's own login"), "{why}");
}

/// Review w01-3: the hold judges the login a start rule names (the start
/// bills `rule.profile` on the rule's host), not the host's own.
#[test]
fn the_hold_judges_the_login_a_start_rule_names() {
    let fx = fixture();
    let item = member(&fx, "a");
    let s = lock(&fx.deps.store).unwrap();
    let key = s.get_work_item(item).unwrap().unwrap().key.unwrap();
    let pid = s.upsert_project("o", "r", "/repo").unwrap();
    let now = 5_000;
    let rule = s
        .insert_start_rule(None, None, &key, pid, Some("mac"), "active", 0, now)
        .unwrap();
    s.update_start_rule(
        rule.id,
        &key,
        pid,
        Some("mac"),
        &crate::store::StartRuleLaunch {
            profile: Some("work".into()),
            ..Default::default()
        },
        now,
    )
    .unwrap();
    let run = Step {
        kind: "run".into(),
        item_id: Some(item),
        role: Some("implement".into()),
        reason: String::new(),
        context: None,
        auto: true,
    };
    // (a) mac's own login is past the line, the rule's `work` is not: the
    // start runs under `work`, so nothing is held.
    crate::service::account_limits::seed_usage(&s, "mac", None, "acc-mac", 95.0, now);
    crate::service::account_limits::seed_usage(&s, "mac", Some("work"), "acc-work", 20.0, now);
    let mut steps = vec![run.clone()];
    hold_runs_over_limit(&s, &fx.m, None, &mut steps, now).unwrap();
    assert_eq!(steps, vec![run.clone()], "the rule's login has headroom");
    // (b) The reverse: `work` is past the line, mac's own is fine: held,
    // naming the rule's login.
    crate::service::account_limits::seed_usage(&s, "mac", None, "acc-mac", 10.0, now);
    crate::service::account_limits::seed_usage(&s, "mac", Some("work"), "acc-work", 97.0, now);
    let mut steps = vec![run.clone()];
    hold_runs_over_limit(&s, &fx.m, None, &mut steps, now).unwrap();
    assert!(steps.is_empty(), "held: {steps:?}");
    let e = &s.mission_events(fx.m.id, None, 1).unwrap()[0];
    let why = e.payload.as_ref().unwrap()["why"].as_str().unwrap();
    assert!(why.contains("work"), "{why}");
    // ... and a rule's login the project forbids is held with that reason.
    crate::service::account_limits::seed_usage(&s, "mac", Some("work"), "acc-work", 20.0, now);
    s.set_account_forbidden_projects("acc-work", &[pid])
        .unwrap();
    let mut steps = vec![run.clone()];
    hold_runs_over_limit(&s, &fx.m, None, &mut steps, now).unwrap();
    assert!(steps.is_empty(), "held: {steps:?}");
}

/// Review w09-5: a run whose login the project forbids waits with the
/// reason (the start would refuse it on every pass), unless the start
/// would step off it onto an allowed login on the host.
#[test]
fn the_hold_names_a_forbidden_login_the_start_would_keep() {
    let fx = fixture();
    let item = member(&fx, "a");
    let s = lock(&fx.deps.store).unwrap();
    let key = s.get_work_item(item).unwrap().unwrap().key.unwrap();
    let pid = s.upsert_project("o", "r", "/repo").unwrap();
    let now = 5_000;
    s.insert_start_rule(None, None, &key, pid, Some("mac"), "active", 0, now)
        .unwrap();
    crate::service::account_limits::seed_usage(&s, "mac", None, "acc-mac", 10.0, now);
    s.set_account_forbidden_projects("acc-mac", &[pid]).unwrap();
    let run = Step {
        kind: "run".into(),
        item_id: Some(item),
        role: Some("implement".into()),
        reason: String::new(),
        context: None,
        auto: true,
    };
    let mut steps = vec![run.clone()];
    hold_runs_over_limit(&s, &fx.m, None, &mut steps, now).unwrap();
    assert!(steps.is_empty(), "held: {steps:?}");
    let e = &s.mission_events(fx.m.id, None, 1).unwrap()[0];
    assert_eq!(e.kind, "account_limit");
    let why = e.payload.as_ref().unwrap()["why"].as_str().unwrap();
    assert!(why.contains("forbidden"), "{why}");
    // An allowed login on the host: the start steps onto it, the run goes.
    crate::service::account_limits::seed_usage(&s, "mac", Some("work"), "acc-work", 10.0, now);
    let mut steps = vec![run.clone()];
    hold_runs_over_limit(&s, &fx.m, None, &mut steps, now).unwrap();
    assert_eq!(steps, vec![run]);
}

/// A mission with two repos and an item with no project of its own: the
/// start carries the allow-list, so wherever the start picks a project
/// (a start rule, the last same-prefix ticket) it stays inside it.
#[test]
fn a_start_without_a_project_carries_the_missions_repos() {
    let fx = fixture();
    let item = member(&fx, "a");
    let s = lock(&fx.deps.store).unwrap();
    let web = s.upsert_project("o", "web", "/web").unwrap();
    let api = s.upsert_project("o", "api", "/api").unwrap();
    s.set_mission_repo(fx.m.id, web, None, true, "fleet")
        .unwrap();
    let m = s
        .set_mission_repo(fx.m.id, api, None, true, "fleet")
        .unwrap();
    let start = start_for(&s, &m, item, &Actor::Loop, None).unwrap();
    assert_eq!(start.project_id, None);
    let mut allowed = start.allowed_projects.clone();
    allowed.sort();
    assert_eq!(allowed, vec![web, api]);
    let none = start_for(&s, &fx.m, item, &Actor::Loop, None).unwrap();
    assert!(none.allowed_projects.is_empty(), "no repos: no list");
}

/// Review round 15, F19: what makes a mission due rests partly on agents'
/// own reports, so completing it is a person's act at every level. The
/// loop's step is not its own to take, the planner's card is not applied by
/// the loop, and the loop is refused if it tries; a person still can.
#[tokio::test]
async fn the_loop_never_completes_a_mission() {
    for level in 0..=3 {
        assert!(
            !loop_applies_card("complete", level),
            "the planner's complete card waits for a person at L{level}"
        );
        assert!(!loop_applies_card("ask", level));
    }
    assert!(loop_applies_card("run", AUTO_LEVEL));
    let fx = fixture();
    let step = Step {
        kind: "complete".into(),
        item_id: Some(fx.root),
        role: None,
        reason: "every task is done".into(),
        context: None,
        auto: true,
    };
    let m = mission_now(&fx);
    let r = apply_step(&fx.deps, &m, &step, &Actor::Loop, &ViewScope::internal()).await;
    assert!(!r.ok, "{}", r.detail);
    assert!(r.detail.contains("a person completes"), "{}", r.detail);
    assert_eq!(mission_now(&fx).state, "active");
    let r = apply_step(
        &fx.deps,
        &m,
        &step,
        &Actor::Person("person:1".into()),
        &fx.me,
    )
    .await;
    assert!(r.ok, "{}", r.detail);
    assert_eq!(mission_now(&fx).state, "completed");
}

/// TASK-295: red CI on a mission's pull request holds a person's complete
/// step too; only the mission's own Complete takes the override.
#[tokio::test]
async fn red_ci_holds_the_complete_step() {
    let fx = fixture();
    let item = member(&fx, "one");
    let ana = fx.me.person.unwrap();
    {
        let s = lock(&fx.deps.store).unwrap();
        missions::test_mission_pr(&s, item, ana, 476, "MERGED", "failing");
    }
    let step = Step {
        kind: "complete".into(),
        item_id: Some(fx.root),
        role: None,
        reason: "every task is done".into(),
        context: None,
        auto: false,
    };
    let m = mission_now(&fx);
    let r = apply_step(
        &fx.deps,
        &m,
        &step,
        &Actor::Person(format!("person:{ana}")),
        &fx.me,
    )
    .await;
    assert!(!r.ok);
    assert!(
        r.detail.contains("CI is failing on acme/pay#476"),
        "{}",
        r.detail
    );
    assert_eq!(mission_now(&fx).state, "active");
}

/// Review w86-4: a grant's budget counts the mission's whole spend, so one
/// at or under what was spent already is refused, not braked a tick later.
#[test]
fn a_grant_budget_under_the_spend_so_far_is_refused() {
    let fx = fixture();
    let item = member(&fx, "a");
    {
        let s = lock(&fx.deps.store).unwrap();
        s.upsert_host("h").unwrap();
        let sid = s
            .upsert_session("w1", "h", None, None, 0, 0, "running", None)
            .unwrap();
        s.conn_ref()
            .execute(
                "UPDATE sessions SET usage_cost_micros = 30000000 WHERE id = ?1",
                [sid],
            )
            .unwrap();
        s.conn_ref()
            .execute(
                "INSERT INTO tasks (worker_session_id, state, created_at, finished_at, nonce, \
                                    work_item_id) VALUES (?1, 'done', 1, 2, 'w1', ?2)",
                rusqlite::params![sid, item],
            )
            .unwrap();
    }
    let args = |cents: i64| WorkLinkArgs {
        level: Some(2),
        hours: Some(8),
        budget_cents: Some(cents),
        ..by_id("mission_grant", fx.m.id)
    };
    let e = grant(&args(500), &fx.deps.store, &fx.me).unwrap_err();
    assert_eq!(e.code, codes::E_INVALID);
    assert!(e.message.contains("$30.00"), "{}", e.message);
    assert!(grant(&args(3_500), &fx.deps.store, &fx.me).is_ok());
}

/// Contract 14: the missions list carries each mission's spend and its
/// grant's budget, and the plan an average run's cost for the run cards.
#[test]
fn a_mission_lists_its_spend_and_estimates_a_run_from_finished_ones() {
    let fx = fixture();
    let item = member(&fx, "a");
    {
        let s = lock(&fx.deps.store).unwrap();
        assert_eq!(run_estimate(&s, fx.m.id).unwrap(), None, "no history yet");
        s.upsert_host("h").unwrap();
        for (n, cost, finished) in [
            ("w1", 2_000_000, Some(10)),
            ("w2", 4_000_000, Some(20)),
            ("w3", 9_000_000, None),
        ] {
            let sid = s
                .upsert_session(n, "h", None, None, 0, 0, "running", None)
                .unwrap();
            s.conn_ref()
                .execute(
                    "UPDATE sessions SET usage_cost_micros = ?2 WHERE id = ?1",
                    rusqlite::params![sid, cost],
                )
                .unwrap();
            s.conn_ref()
                .execute(
                    "INSERT INTO tasks (worker_session_id, state, created_at, finished_at, nonce, \
                                        work_item_id) VALUES (?1, 'done', 1, ?2, ?3, ?4)",
                    rusqlite::params![sid, finished, n, item],
                )
                .unwrap();
        }
        let e = run_estimate(&s, fx.m.id).unwrap().unwrap();
        assert_eq!(
            (e.micros, e.runs, e.basis.as_str()),
            (3_000_000, 2, "mission"),
            "the two finished runs; the open one is not counted"
        );
        s.add_grant(
            fx.m.id,
            &crate::store::NewGrant {
                level: 2,
                granted_by: "me",
                hosts: None,
                budget_micros: Some(40_000_000),
                max_parallel: None,
                profile: None,
                expires_at: now_unix() + 3600,
            },
        )
        .unwrap();
    }
    let listed = missions::missions(&fx.deps.store, &fx.me).unwrap();
    let m = listed.iter().find(|m| m.id == fx.m.id).unwrap();
    assert_eq!(m.cost_micros, Some(15_000_000), "every worker's spend");
    assert_eq!(m.budget_micros, Some(40_000_000));
    let json = serde_json::to_value(m).unwrap();
    assert_eq!(json["cost_micros"], 15_000_000);
    // A plain store read leaves both out of the wire.
    let raw = serde_json::to_value(mission_now(&fx)).unwrap();
    assert!(raw.get("cost_micros").is_none(), "{raw}");
}

/// Review r01: two planner runs in one second card their answers apart (the
/// ids do not collide), and a mission has one planner call at a time.
#[test]
fn two_planner_runs_in_one_second_keep_both_answers_and_run_one_at_a_time() {
    let fx = fixture();
    let item = member(&fx, "a");
    let cmds = vec![Command::Run {
        item_id: item,
        role: None,
    }];
    let first = card_commands(&fx.deps, &fx.m, &cmds, 1_000).unwrap();
    let second = card_commands(&fx.deps, &fx.m, &cmds, 1_000).unwrap();
    assert_eq!(
        (first.len(), second.len()),
        (1, 1),
        "neither run's card is dropped"
    );
    assert_ne!(first[0].decision_id, second[0].decision_id);

    let slot = PlannerSlot::take(&fx.deps, &fx.m).unwrap();
    assert_eq!(
        PlannerSlot::take(&fx.deps, &fx.m).err().map(|e| e.code),
        Some(codes::E_EXISTS.to_string()),
        "a second call waits for the first"
    );
    drop(slot);
    assert!(
        PlannerSlot::take(&fx.deps, &fx.m).is_ok(),
        "the slot is given back"
    );
}

/// Two decisions on one card at once: the second hears it is being decided
/// instead of applying the card a second time, and the claim is released
/// with the first.
#[test]
fn a_card_is_claimed_while_it_is_decided() {
    let fx = fixture();
    let first = CardClaim::take(&fx.deps, 987_654).expect("free");
    let second = CardClaim::take(&fx.deps, 987_654).expect_err("held");
    assert_eq!(second.code, codes::E_INVALID_STATE);
    // Another store's card with the same id is its own: tests (and any
    // second store in one process) never refuse each other's decisions.
    let other = fixture();
    assert!(
        CardClaim::take(&other.deps, 987_654).is_ok(),
        "another store"
    );
    drop(first);
    assert!(
        CardClaim::take(&fx.deps, 987_654).is_ok(),
        "released with the first"
    );
}

/// Control review F5: a run no longer takes the grant's first host; it goes
/// where placement finds the most headroom inside the grant, on the login
/// with it, and keeps the grant's first host when nothing there qualifies.
#[test]
fn a_run_goes_to_the_best_host_inside_its_grant() {
    let fx = fixture();
    let item = member(&fx, "a");
    let g = grant(
        &WorkLinkArgs {
            level: Some(2),
            hosts: Some(vec!["mac".into(), "htz".into()]),
            ..by_id("mission_grant", fx.m.id)
        },
        &fx.deps.store,
        &fx.me,
    )
    .unwrap();
    let s = lock(&fx.deps.store).unwrap();
    let now = now_unix();
    let seed = crate::service::account_limits::seed_usage;
    seed(&s, "mac", None, "acct-mac", 80.0, now);
    seed(&s, "htz", None, "acct-htz", 70.0, now);
    seed(&s, "htz", Some("spare"), "acct-spare", 5.0, now);
    crate::service::account_limits::ready_host(&s, "mac");
    crate::service::account_limits::ready_host(&s, "htz");
    // No project yet: the host is placement's, but the login is left to
    // the start, which picks on that host once the project is resolved
    // (review w16-1: a login picked with no forbids is never billed).
    let start = start_for(&s, &fx.m, item, &Actor::Loop, Some(&g)).unwrap();
    assert_eq!(start.host_alias.as_deref(), Some("htz"));
    assert_eq!(start.profile, None, "no project: the start picks the login");
    // With its project known, the run goes on the login with headroom.
    let project = s.upsert_project("o", "r", "/src/r").unwrap();
    s.conn_ref()
        .execute(
            "UPDATE work_items SET project_id = ?1 WHERE id = ?2",
            rusqlite::params![project, item],
        )
        .unwrap();
    let start = start_for(&s, &fx.m, item, &Actor::Loop, Some(&g)).unwrap();
    assert_eq!(start.host_alias.as_deref(), Some("htz"));
    assert_eq!(
        start.profile.as_deref(),
        Some("spare"),
        "the login with headroom"
    );
    // Every login in the grant over the line: the first host, as before.
    seed(&s, "mac", None, "acct-mac", 95.0, now);
    seed(&s, "htz", None, "acct-htz", 95.0, now);
    seed(&s, "htz", Some("spare"), "acct-spare", 99.0, now);
    let start = start_for(&s, &fx.m, item, &Actor::Loop, Some(&g)).unwrap();
    assert_eq!(start.host_alias.as_deref(), Some("mac"));
    assert_eq!(start.profile, None);
}

/// Review w06-3: a retry goes to the host of the earlier work under the
/// grant's login only when that host has the login; else it stays where
/// the grant's login is, not at `/login` under an empty profile.
#[test]
fn a_retry_follows_the_earlier_work_only_to_a_host_with_the_grants_login() {
    let fx = fixture();
    let item = member(&fx, "a");
    let g = grant(
        &WorkLinkArgs {
            level: Some(2),
            hosts: Some(vec!["mac".into(), "htz".into()]),
            profile: Some("work".into()),
            ..by_id("mission_grant", fx.m.id)
        },
        &fx.deps.store,
        &fx.me,
    )
    .unwrap();
    let s = lock(&fx.deps.store).unwrap();
    let now = now_unix();
    let seed = crate::service::account_limits::seed_usage;
    seed(&s, "mac", Some("work"), "acct-work", 10.0, now);
    seed(&s, "htz", None, "acct-htz", 10.0, now);
    crate::service::account_limits::ready_host(&s, "mac");
    crate::service::account_limits::ready_host(&s, "htz");
    // The first run was on htz, in a checkout of its own.
    let pid = s.upsert_project("o", "r", "/src/r").unwrap();
    let wt = s
        .upsert_worktree_on(
            "htz",
            pid,
            "task-a",
            "/src/r/.worktrees/task-a",
            Some("task-a"),
        )
        .unwrap();
    let worker = s
        .upsert_session(
            "dev-task-a",
            "htz",
            Some(pid),
            Some(wt),
            1,
            1,
            "running",
            None,
        )
        .unwrap();
    crate::service::work::run::record_run(&s, worker, "do it", item, 1, "implement").unwrap();
    let start = start_for(&s, &fx.m, item, &Actor::Loop, Some(&g)).unwrap();
    assert_eq!(
        start.host_alias.as_deref(),
        Some("mac"),
        "htz has no `work`"
    );
    assert_eq!(start.profile.as_deref(), Some("work"));
    seed(&s, "htz", Some("work"), "acct-work", 10.0, now);
    let start = start_for(&s, &fx.m, item, &Actor::Loop, Some(&g)).unwrap();
    assert_eq!(
        start.host_alias.as_deref(),
        Some("htz"),
        "where the work is"
    );
    assert_eq!(start.profile.as_deref(), Some("work"));
}

/// Accounts review: the planner reads the mission (and, with
/// `planner_reads`, its repository), so it never runs on a login whose
/// account the mission's project forbids; with no other login it refuses
/// and names the forbid, and no limit wait is recorded. The release note
/// and triage drafts take their login from the same chooser.
#[test]
fn the_planner_never_takes_a_login_the_missions_project_forbids() {
    let fx = fixture();
    let m = planned_on_mac(&fx);
    let s = lock(&fx.deps.store).unwrap();
    let now = now_unix();
    crate::service::account_limits::seed_usage(&s, "mac", None, "own", 10.0, now);
    crate::service::account_limits::seed_usage(&s, "mac", Some("work"), "work", 20.0, now);
    let project = s.upsert_project("acme", "api", "/srv/acme/api").unwrap();
    s.conn_ref()
        .execute(
            "UPDATE work_items SET project_id = ?1 WHERE id = ?2",
            rusqlite::params![project, fx.root],
        )
        .unwrap();
    let own = limit::Login {
        host: "mac".into(),
        profile: None,
    };
    let work = limit::Login {
        host: "mac".into(),
        profile: Some("work".into()),
    };
    assert_eq!(limit::choose(&s, &m, None, now).unwrap(), Ok(own.clone()));
    assert_eq!(limit::draft_login(&s, &m, now).unwrap(), own);
    s.set_account_forbidden_projects("own", &[project]).unwrap();
    assert_eq!(limit::mission_forbidden(&s, &m, None).unwrap(), vec!["own"]);
    assert_eq!(limit::candidates(&s, &m, None).unwrap(), vec![work.clone()]);
    assert_eq!(limit::choose(&s, &m, None, now).unwrap(), Ok(work.clone()));
    assert_eq!(limit::draft_login(&s, &m, now).unwrap(), work);
    s.set_account_forbidden_projects("work", &[project])
        .unwrap();
    let e = limit::choose(&s, &m, None, now).unwrap_err();
    assert_eq!(e.code, codes::E_ACCOUNT_FORBIDDEN, "{e:?}");
    assert!(e.message.contains("mac's own login"), "{}", e.message);
    assert_eq!(
        limit::draft_login(&s, &m, now).unwrap_err().code,
        codes::E_ACCOUNT_FORBIDDEN
    );
    assert!(!limit::waiting(&s, m.id).unwrap(), "no usage-limit wait");
}

/// Review w09-1: a block that comes through the org the planner's host is
/// filed under (a host-qualified rule) holds for the planner and its
/// drafts, as it does for a session start on that host.
#[test]
fn the_planner_never_takes_a_login_the_hosts_org_forbids() {
    let fx = fixture();
    let m = planned_on_mac(&fx);
    let s = lock(&fx.deps.store).unwrap();
    let now = now_unix();
    crate::service::account_limits::seed_usage(&s, "mac", None, "own", 10.0, now);
    crate::service::account_limits::seed_usage(&s, "mac", Some("work"), "work", 20.0, now);
    let project = s.upsert_project("acme", "api", "/srv/acme/api").unwrap();
    s.conn_ref()
        .execute(
            "UPDATE work_items SET project_id = ?1 WHERE id = ?2",
            rusqlite::params![project, fx.root],
        )
        .unwrap();
    let org = s.add_org("Client", None, false).unwrap().id;
    s.add_org_rule(crate::store::OrgRuleRow {
        id: 0,
        org_id: org,
        owner: None,
        repo: None,
        path_prefix: None,
        host_alias: Some("mac".into()),
    })
    .unwrap();
    s.set_account_blocks("own", None, Some(&[org])).unwrap();
    let work = limit::Login {
        host: "mac".into(),
        profile: Some("work".into()),
    };
    assert!(limit::mission_forbidden(&s, &m, None).unwrap().is_empty());
    assert_eq!(
        limit::mission_forbidden(&s, &m, Some("mac")).unwrap(),
        vec!["own"]
    );
    assert_eq!(limit::candidates(&s, &m, None).unwrap(), vec![work.clone()]);
    assert_eq!(limit::choose(&s, &m, None, now).unwrap(), Ok(work.clone()));
    assert_eq!(limit::draft_login(&s, &m, now).unwrap(), work);
}

/// Review w09-7: when every login is past the pause line a draft still
/// runs "as a person asked for it now", but never on a login whose account
/// spent its daily limit.
#[test]
fn a_draft_passes_over_a_login_whose_daily_limit_is_spent() {
    let fx = fixture();
    let m = planned_on_mac(&fx);
    let s = lock(&fx.deps.store).unwrap();
    let now = now_unix();
    crate::service::account_limits::seed_usage(&s, "mac", None, "own", 10.0, now);
    crate::service::account_limits::seed_usage(&s, "mac", Some("work"), "work", 97.0, now);
    crate::service::account_limits::seed_daily_spend(&s, "own", 1.0, 2.0, now);
    let work = limit::Login {
        host: "mac".into(),
        profile: Some("work".into()),
    };
    assert!(limit::choose(&s, &m, None, now).unwrap().is_err(), "a wait");
    assert_eq!(limit::draft_login(&s, &m, now).unwrap(), work);
    crate::service::account_limits::seed_daily_spend(&s, "work", 1.0, 2.0, now);
    assert_eq!(
        limit::draft_login(&s, &m, now).unwrap_err().code,
        codes::E_ACCOUNT_LIMIT
    );
}

/// The fixture's mission with its planner on `mac`.
fn planned_on_mac(fx: &Fx) -> MissionRow {
    let mut m = fx.m.clone();
    m.policy.planner_host = Some("mac".into());
    m
}

/// TASK-291: the planner passes over a login at `accounts.pause_at` for the
/// host's next login with headroom, and with none left the mission waits
/// until the earliest reset rather than asking into the limit.
#[test]
fn the_planner_takes_a_login_with_headroom_or_waits_for_the_reset() {
    let fx = fixture();
    let m = planned_on_mac(&fx);
    let s = lock(&fx.deps.store).unwrap();
    let now = now_unix();
    crate::service::account_limits::seed_usage(&s, "mac", None, "own", 95.0, now);
    crate::service::account_limits::seed_usage(&s, "mac", Some("work"), "work", 10.0, now);
    let own = limit::Login {
        host: "mac".into(),
        profile: None,
    };
    let work = limit::Login {
        host: "mac".into(),
        profile: Some("work".into()),
    };
    assert_eq!(
        limit::candidates(&s, &m, None).unwrap(),
        vec![own.clone(), work.clone()],
        "the host's own login first, then its profiles"
    );
    assert_eq!(limit::choose(&s, &m, None, now).unwrap(), Ok(work.clone()));
    crate::service::account_limits::seed_usage(&s, "mac", Some("work"), "work", 97.0, now);
    let wait = limit::choose(&s, &m, None, now).unwrap().unwrap_err();
    assert_eq!(wait.login, None, "the mission's wait, not one login's");
    assert_eq!(wait.resets_at, now + 3_600, "the readings' reset");
    assert!(wait.reset_known);
    assert!(
        wait.why.contains("every login") && wait.why.contains("mac's own login"),
        "{}",
        wait.why
    );
}

/// TASK-291: a run that answered with Claude's limit words is a wait on that
/// login until the reset the answer names, the loop does not ask the
/// planner again before it, and asks again once it passed.
#[test]
fn a_limit_answer_is_a_wait_and_the_loop_asks_again_after_the_reset() {
    let fx = fixture();
    let m = planned_on_mac(&fx);
    let s = lock(&fx.deps.store).unwrap();
    s.insert_host("mac", None).unwrap();
    let now = now_unix();
    let own = limit::Login {
        host: "mac".into(),
        profile: None,
    };
    let hit = crate::service::claude_print::usage_limit(&format!(
        "Claude AI usage limit reached|{}",
        now + 600
    ))
    .unwrap();
    // Before: the mission has never been planned, so it wants the planner.
    let counts = s.mission_task_counts(m.id).unwrap();
    assert!(planner_wanted(&s, &m, &[], &counts, None, now)
        .unwrap()
        .is_some());
    event(&s, m.id, "planned", "loop", None, serde_json::json!({}));
    let wait = limit::answered(&s, &own, &hit, now);
    assert_eq!((wait.resets_at, wait.reset_known), (now + 600, true));
    limit::record(&s, m.id, &wait);
    assert!(limit::waiting(&s, m.id).unwrap());
    assert_eq!(limit::wake_at(&s, m.id, now).unwrap(), Some(now + 600));
    let e = &s.mission_events(m.id, None, 1).unwrap()[0];
    assert_eq!(e.kind, "limit_wait", "not refused");
    assert_eq!(e.payload.as_ref().unwrap()["login"]["host"], "mac");
    // Waiting: the only login is in its wait, so nothing is asked.
    assert_eq!(
        planner_wanted(&s, &m, &[], &counts, None, now).unwrap(),
        None
    );
    let all = limit::choose(&s, &m, None, now).unwrap().unwrap_err();
    assert_eq!(all.resets_at, now + 600);
    // Past the reset: asked again.
    assert_eq!(
        planner_wanted(&s, &m, &[], &counts, None, now + 601).unwrap(),
        Some("the usage limit it waited on is over")
    );
    // A run after it ends the wait.
    event(&s, m.id, "planned", "loop", None, serde_json::json!({}));
    assert!(!limit::waiting(&s, m.id).unwrap());
    assert_eq!(limit::wake_at(&s, m.id, now).unwrap(), None);
}

/// w05-2: an ask that was made and failed (the host dropped, no answer) is
/// asked again after a backoff that doubles per failure in a row, not never.
#[test]
fn a_failed_planner_ask_is_asked_again_after_a_backoff() {
    let fx = fixture();
    let m = planned_on_mac(&fx);
    let s = lock(&fx.deps.store).unwrap();
    s.insert_host("mac", None).unwrap();
    let now = now_unix();
    let counts = s.mission_task_counts(m.id).unwrap();
    let fail = || {
        event(&s, m.id, "planned", "loop", None, serde_json::json!({}));
        event(
            &s,
            m.id,
            limit::PLANNER_FAILED_EVENT,
            "loop",
            None,
            serde_json::json!({ "why": "the planner on mac gave no answer" }),
        );
    };
    fail();
    assert_eq!(
        limit::Words::read(&s, m.id).unwrap().failed().map(|f| f.1),
        Some(1)
    );
    assert_eq!(
        planner_wanted(&s, &m, &[], &counts, None, now).unwrap(),
        None,
        "not straight away"
    );
    assert_eq!(
        planner_wanted(&s, &m, &[], &counts, None, now + 601).unwrap(),
        Some("the planner's last call failed")
    );
    fail();
    assert_eq!(
        planner_wanted(&s, &m, &[], &counts, None, now + 601).unwrap(),
        None,
        "the second failure waits twice as long"
    );
    assert!(planner_wanted(&s, &m, &[], &counts, None, now + 1201)
        .unwrap()
        .is_some());
    // An ask that answered ends the run of failures.
    event(&s, m.id, "planned", "loop", None, serde_json::json!({}));
    assert_eq!(limit::Words::read(&s, m.id).unwrap().failed(), None);
    assert_eq!(limit::planner_retry_after(1), 600);
    assert_eq!(limit::planner_retry_after(40), 6 * 3600);
}

/// TASK-291: a limit nobody says the reset of (Claude's words carry no time,
/// the account has no reading) is waited out for the guess, said as such.
#[test]
fn a_limit_with_no_known_reset_waits_the_guess() {
    let fx = fixture();
    let s = lock(&fx.deps.store).unwrap();
    let now = now_unix();
    let login = limit::Login {
        host: "mac".into(),
        profile: Some("work".into()),
    };
    let hit = crate::service::claude_print::usage_limit(
        "You've hit your limit · resets 3pm (Europe/Bratislava)",
    )
    .unwrap();
    let wait = limit::answered(&s, &login, &hit, now);
    assert_eq!(wait.resets_at, now + limit::LIMIT_WAIT_GUESS_SECS);
    assert!(!wait.reset_known);
    assert_eq!(
        wait.why,
        "profile work on mac is at its usage limit (resets 3pm (Europe/Bratislava))"
    );
    assert_eq!(wait.said.as_deref(), Some("resets 3pm (Europe/Bratislava)"));
}

/// Review r8: a login fleet holds signed out is no candidate, the host's
/// own and the grant's as much as the rest, and a login this ask found
/// signed out is passed over for the next one.
#[test]
fn the_planner_passes_over_signed_out_logins() {
    let fx = fixture();
    let m = planned_on_mac(&fx);
    let s = lock(&fx.deps.store).unwrap();
    let now = now_unix();
    crate::service::account_limits::seed_usage(&s, "mac", None, "own", 10.0, now);
    crate::service::account_limits::seed_usage(&s, "mac", Some("a"), "acct-a", 10.0, now);
    crate::service::account_limits::seed_usage(&s, "mac", Some("b"), "acct-b", 10.0, now);
    let at = |p: Option<&str>| limit::Login {
        host: "mac".into(),
        profile: p.map(str::to_string),
    };
    let signed_out = |p: Option<&str>| crate::store::SignedOutLogin {
        profile: p.map(str::to_string),
        since: now,
        checked_at: now,
    };
    s.set_host_signed_out_logins("mac", &[signed_out(None), signed_out(Some("a"))])
        .unwrap();
    let g = s
        .add_grant(
            m.id,
            &NewGrant {
                level: 2,
                granted_by: "ana",
                hosts: None,
                budget_micros: None,
                max_parallel: None,
                profile: Some("a".into()),
                expires_at: now + 3600,
            },
        )
        .unwrap();
    assert_eq!(
        limit::candidates(&s, &m, Some(&g)).unwrap(),
        vec![at(Some("b"))],
        "the grant's and the host's own login are signed out"
    );
    s.set_host_signed_out_logins("mac", &[]).unwrap();
    assert_eq!(
        limit::candidates(&s, &m, Some(&g)).unwrap(),
        vec![at(Some("a")), at(None), at(Some("b"))]
    );
    let words = limit::Words::read(&s, m.id).unwrap();
    assert_eq!(
        limit::choose_in(&s, &m, Some(&g), now, &words, &[at(Some("a"))]).unwrap(),
        Ok(at(None)),
        "a login this ask found signed out is passed over"
    );
}

/// Review r9: with every login the planner may use held signed out (and
/// none at a limit), the ask is refused with the login to sign in again,
/// not taken for a usage-limit wait, and no wait is recorded.
#[tokio::test]
async fn a_planner_whose_logins_are_all_signed_out_says_sign_in_again() {
    let fx = fixture();
    let m = planned_on_mac(&fx);
    let now = now_unix();
    {
        let s = lock(&fx.deps.store).unwrap();
        s.insert_host("mac", None).unwrap();
        s.set_host_signed_out_logins(
            "mac",
            &[crate::store::SignedOutLogin {
                profile: None,
                since: now,
                checked_at: now,
            }],
        )
        .unwrap();
        assert!(limit::candidates(&s, &m, None).unwrap().is_empty());
        let e = limit::choose(&s, &m, None, now).unwrap_err();
        assert_eq!(e.code, codes::E_CLAUDE_CLI, "{e:?}");
        assert!(
            e.message.contains("mac's own login is signed out") && e.message.contains("/login"),
            "{}",
            e.message
        );
    }
    let e = run_planner(&fx.deps, &m, "test", &Actor::Loop)
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_CLAUDE_CLI, "{e:?}");
    {
        let s = lock(&fx.deps.store).unwrap();
        assert!(!limit::waiting(&s, m.id).unwrap(), "no usage-limit wait");
        assert!(limit::open_waits(&s, m.id, now).unwrap().is_empty());
    }
    // Review r10: the loop's refusal is said on the log once, and the loop
    // does not ask again while every login is signed out.
    run_planner(&fx.deps, &m, "test", &Actor::Loop)
        .await
        .unwrap_err();
    let s = lock(&fx.deps.store).unwrap();
    let said = s
        .mission_events_of_kinds(m.id, &[limit::SIGNED_OUT_EVENT], 10)
        .unwrap();
    assert_eq!(said.len(), 1, "once per change: {said:?}");
    let why = said[0].payload.as_ref().unwrap()["why"].as_str().unwrap();
    assert!(why.contains("/login"), "{why}");
    let counts = s.mission_task_counts(m.id).unwrap();
    assert_eq!(
        planner_wanted(&s, &m, &[], &counts, None, now).unwrap(),
        None,
        "backs off while signed out"
    );
    // Signed in again: the planner is wanted once more.
    s.set_host_signed_out_logins("mac", &[]).unwrap();
    assert!(planner_wanted(&s, &m, &[], &counts, None, now)
        .unwrap()
        .is_some());
}

/// A fake `ssh` whose planner answers on mac's own login with `own` (one
/// line) and on the `work` profile with an empty command array.
#[cfg(unix)]
fn planner_ssh(dir: &std::path::Path, own: &str) -> Arc<crate::ssh::SshClient> {
    use crate::tmux::fake_exec::{write_exec, PROBE_GUARD};
    let bin = write_exec(
        dir,
        "ssh",
        &format!(
            "#!/bin/sh\n{PROBE_GUARD}case \"$*\" in *'-O '*) exit 0;; esac\n\
             echo {tag}run\n\
             case \"$*\" in *claude-profiles*) echo '[]';; *) echo {own};; esac\n",
            tag = planner::PLANNER_TAG,
            own = crate::shell::quote(own),
        ),
    );
    Arc::new(crate::ssh::SshClient::with_ssh_binary(bin))
}

/// Review r9 (TASK-291, r8): run_planner itself passes a signed-out login
/// and a login at its limit over for the next one, takes that one's
/// answer, and an answer after a wait clears it.
#[cfg(unix)]
#[tokio::test]
async fn run_planner_answers_on_the_next_login() {
    let dir = tempfile::tempdir().unwrap();
    let mut fx = fixture();
    let m = planned_on_mac(&fx);
    let now = now_unix();
    {
        let s = lock(&fx.deps.store).unwrap();
        crate::service::account_limits::seed_usage(&s, "mac", None, "own", 10.0, now);
        crate::service::account_limits::seed_usage(&s, "mac", Some("work"), "work", 10.0, now);
    }
    let own = limit::Login {
        host: "mac".into(),
        profile: None,
    };
    let work = limit::Login {
        host: "mac".into(),
        profile: Some("work".into()),
    };
    // The host's own login is signed out: the work profile answers.
    fx.deps.ssh = planner_ssh(dir.path(), "Login expired · Please run /login");
    let out = run_planner(&fx.deps, &m, "test", &Actor::Loop)
        .await
        .unwrap();
    assert_eq!((out.refused.as_deref(), out.waiting.as_ref()), (None, None));
    {
        let s = lock(&fx.deps.store).unwrap();
        assert!(!limit::waiting(&s, m.id).unwrap());
    }
    // The host's own login is at its limit: a wait on it, cleared by the
    // work profile's answer, and the mission is not left waiting.
    let sub = tempfile::tempdir().unwrap();
    fx.deps.ssh = planner_ssh(
        sub.path(),
        &format!("Claude AI usage limit reached|{}", now + 600),
    );
    let out = run_planner(&fx.deps, &m, "test", &Actor::Loop)
        .await
        .unwrap();
    assert_eq!((out.refused.as_deref(), out.waiting.as_ref()), (None, None));
    let s = lock(&fx.deps.store).unwrap();
    let words = limit::Words::read(&s, m.id).unwrap();
    assert!(
        !words.waiting(),
        "the work profile's answer cleared the wait"
    );
    assert_eq!(words.newest_wait(), None);
    let newest = &s
        .mission_events_of_kinds(m.id, &[limit::LIMIT_CLEARED_EVENT, "limit_wait"], 1)
        .unwrap()[0];
    assert_eq!(newest.kind, limit::LIMIT_CLEARED_EVENT);
    assert_eq!(newest.payload.as_ref().unwrap()["profile"], "work");
    let waits = limit::open_waits(&s, m.id, now).unwrap();
    assert_eq!(waits.len(), 1);
    assert_eq!(waits[0].login.as_ref(), Some(&own), "{waits:?}");
    assert_ne!(waits[0].login.as_ref(), Some(&work));
}

/// Review r8: an answer from a later login of the same ask clears its wait,
/// so the mission is not left waiting (no early wake, no second ask).
#[test]
fn an_answer_after_a_wait_clears_it() {
    let fx = fixture();
    let m = planned_on_mac(&fx);
    let s = lock(&fx.deps.store).unwrap();
    let now = now_unix();
    let own = limit::Login {
        host: "mac".into(),
        profile: None,
    };
    let hit = crate::service::claude_print::usage_limit(&format!(
        "Claude AI usage limit reached|{}",
        now + 600
    ))
    .unwrap();
    event(&s, m.id, "planned", "loop", None, serde_json::json!({}));
    limit::record(&s, m.id, &limit::answered(&s, &own, &hit, now));
    assert!(limit::waiting(&s, m.id).unwrap());
    let work = limit::Login {
        host: "mac".into(),
        profile: Some("work".into()),
    };
    limit::cleared(&s, m.id, &work);
    assert!(!limit::waiting(&s, m.id).unwrap());
    assert_eq!(limit::wake_at(&s, m.id, now).unwrap(), None);
    assert_eq!(
        limit::open_waits(&s, m.id, now).unwrap().len(),
        1,
        "the login's own wait still holds for the next ask"
    );
    // A busy log does not hide the planner's words.
    for _ in 0..250 {
        event(&s, m.id, "step", "loop", None, serde_json::json!({}));
    }
    limit::record(&s, m.id, &limit::answered(&s, &own, &hit, now));
    for _ in 0..250 {
        event(&s, m.id, "step", "loop", None, serde_json::json!({}));
    }
    assert!(limit::waiting(&s, m.id).unwrap());
}

/// Review r8: a reset further out than Claude's weekly limit (an answer the
/// prompt's text steered) is not taken as the limit's own.
#[test]
fn a_far_reset_is_not_believed() {
    let fx = fixture();
    let s = lock(&fx.deps.store).unwrap();
    let now = now_unix();
    let login = limit::Login {
        host: "mac".into(),
        profile: Some("work".into()),
    };
    let hit =
        crate::service::claude_print::usage_limit("Claude AI usage limit reached|99999999999")
            .unwrap();
    let wait = limit::answered(&s, &login, &hit, now);
    assert_eq!(
        (wait.resets_at, wait.reset_known),
        (now + limit::LIMIT_WAIT_GUESS_SECS, false)
    );
}

/// Review R6: disabling a mission's owner revokes its live grants in the
/// same transaction, and the loop then pauses it instead of starting runs.
#[tokio::test]
async fn a_disabled_owners_mission_loses_its_grant_and_is_paused() {
    let fx = fixture();
    member(&fx, "a");
    let now = now_unix();
    let ana = {
        let s = lock(&fx.deps.store).unwrap();
        s.add_grant(
            fx.m.id,
            &crate::store::NewGrant {
                level: 2,
                granted_by: "ana",
                hosts: None,
                budget_micros: Some(40_000_000),
                max_parallel: None,
                profile: None,
                expires_at: now + 3600,
            },
        )
        .unwrap();
        assert_eq!(
            s.live_automation_of(fx.m.owner_person_id.unwrap())
                .unwrap()
                .1,
            1
        );
        fx.m.owner_person_id.unwrap()
    };
    lock(&fx.deps.store).unwrap().disable_person(ana).unwrap();
    {
        let s = lock(&fx.deps.store).unwrap();
        assert!(s.live_mission_grant(fx.m.id, now).unwrap().is_none());
        assert_eq!(s.live_automation_of(ana).unwrap(), (0, 0));
    }
    tick_mission(&fx.deps, fx.m.id, now).await.unwrap();
    assert_eq!(mission_now(&fx).state, "paused");
    let braked: i64 = lock(&fx.deps.store)
        .unwrap()
        .conn_for_test()
        .query_row(
            "SELECT COUNT(*) FROM orchestration_events \
             WHERE orchestration_project_id = ?1 AND kind = 'owner_disabled'",
            [fx.m.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(braked, 1);
}

/// Mission #6 (2026-10-20): a run stuck open for over an hour braked the
/// mission, and every resume braked it again on the same stale run before
/// the tick tried a step. A person's resume restarts the window.
#[tokio::test]
async fn a_persons_resume_restarts_the_no_progress_window() {
    let fx = fixture();
    let item = member(&fx, "a");
    let now = now_unix();
    let stale = now - 2 * fx.m.policy.no_progress_secs as i64;
    {
        let s = lock(&fx.deps.store).unwrap();
        crate::service::work::run::record_headless_run(&s, "x", item, 1, "implement").unwrap();
        let c = s.conn_for_test();
        c.execute("UPDATE tasks SET created_at = ?1, started_at = ?1", [stale])
            .unwrap();
        c.execute(
            "UPDATE orchestration_events SET at = ?1 WHERE kind = 'state'",
            [stale],
        )
        .unwrap();
    }
    let braked = || {
        lock(&fx.deps.store)
            .unwrap()
            .conn_for_test()
            .query_row(
                "SELECT COUNT(*) FROM orchestration_events \
                 WHERE orchestration_project_id = ?1 AND kind = 'no_progress'",
                [fx.m.id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
    };
    let open_asks = || {
        lock(&fx.deps.store)
            .unwrap()
            .mission_cards(fx.m.id, 50)
            .unwrap()
            .into_iter()
            .filter(|c| c.kind == "ask" && c.state == "open")
            .collect::<Vec<_>>()
    };
    tick_mission(&fx.deps, fx.m.id, now).await.unwrap();
    assert_eq!(mission_now(&fx).state, "paused", "the stale run brakes it");
    assert_eq!(braked(), 1);
    let first = open_asks();
    assert_eq!(first.len(), 1, "the brake asks a person");
    // The person answers the card, then resumes.
    assert!(lock(&fx.deps.store)
        .unwrap()
        .decide_card(first[0].id, "dismissed", "me", None)
        .unwrap());

    missions::set_state(
        &WorkLinkArgs {
            status: Some("active".into()),
            ..by_id("mission_state", fx.m.id)
        },
        &fx.deps.store,
        &fx.me,
    )
    .unwrap();
    tick_mission(&fx.deps, fx.m.id, now_unix()).await.unwrap();
    assert_eq!(mission_now(&fx).state, "active", "the resume gets a window");
    assert_eq!(braked(), 1);

    // The window still closes: an hour on with nothing moving brakes again.
    let later = now_unix() + fx.m.policy.no_progress_secs as i64 + 1;
    tick_mission(&fx.deps, fx.m.id, later).await.unwrap();
    assert_eq!(mission_now(&fx).state, "paused");
    assert_eq!(braked(), 2);
    // w05-1: the second brake, in the same words, asks again.
    assert_eq!(open_asks().len(), 1, "the second brake raises its own card");
}

/// w05-5: a run whose worker keeps producing output is progress, though it
/// started more than the no-progress window ago.
#[tokio::test]
async fn a_working_run_is_not_braked_for_no_progress() {
    let fx = fixture();
    let item = member(&fx, "a");
    let now = now_unix();
    let stale = now - 2 * fx.m.policy.no_progress_secs as i64;
    {
        let s = lock(&fx.deps.store).unwrap();
        crate::service::work::run::record_headless_run(&s, "x", item, 1, "implement").unwrap();
        s.upsert_host("h").unwrap();
        let sid = s
            .upsert_session("worker", "h", None, None, stale, now - 30, "running", None)
            .unwrap();
        let c = s.conn_for_test();
        c.execute(
            "UPDATE tasks SET created_at = ?1, started_at = ?1, worker_session_id = ?2",
            rusqlite::params![stale, sid],
        )
        .unwrap();
        c.execute(
            "UPDATE orchestration_events SET at = ?1 WHERE kind = 'state'",
            [stale],
        )
        .unwrap();
    }
    tick_mission(&fx.deps, fx.m.id, now).await.unwrap();
    assert_eq!(
        mission_now(&fx).state,
        "active",
        "its worker is still at it"
    );

    // The worker goes quiet too: now nothing moves.
    lock(&fx.deps.store)
        .unwrap()
        .conn_for_test()
        .execute("UPDATE sessions SET last_activity_at = ?1", [stale])
        .unwrap();
    tick_mission(&fx.deps, fx.m.id, now + 1).await.unwrap();
    assert_eq!(mission_now(&fx).state, "paused");
}

/// Lanes design L1: the planner reads a repository only when
/// `orchestrator.planner_reads` is on, and then the mission's own.
#[test]
fn the_planner_reads_the_missions_repo_only_when_asked() {
    let fx = fixture();
    let s = lock(&fx.deps.store).unwrap();
    let pid = s.upsert_project("o", "r", "/repo").unwrap();
    s.set_mission_repo(fx.m.id, pid, None, true, "t").unwrap();
    let m = s.get_mission(fx.m.id).unwrap().unwrap();
    assert_eq!(
        planner_reads_project(&s, &m).unwrap(),
        None,
        "off by default"
    );
    s.set_setting(settings::ORCHESTRATOR_PLANNER_READS, "true")
        .unwrap();
    assert_eq!(planner_reads_project(&s, &m).unwrap(), Some(pid));
    let bare = MissionRow { repos: vec![], ..m };
    assert_eq!(
        planner_reads_project(&s, &bare).unwrap(),
        None,
        "no repo to read"
    );
}

/// Give mission `id` `policy`: a policy changes while the mission is paused.
fn set_policy(s: &Store, id: i64, policy: crate::store::MissionPolicy) {
    s.set_mission_state(id, None, "paused", "t").unwrap();
    let patch = crate::store::MissionPatch {
        policy: Some(policy),
        ..Default::default()
    };
    s.update_mission(id, None, &patch, "t").unwrap();
    s.set_mission_state(id, None, "active", "t").unwrap();
}

/// The items the loop would start a run on now, in order.
fn run_items(s: &Store, id: i64) -> Vec<i64> {
    let m = s.get_mission(id).unwrap().unwrap();
    let a = autonomy(s, &m, now_unix()).unwrap();
    steps_for(s, &m, &a)
        .unwrap()
        .into_iter()
        .filter(|st| st.kind == "run")
        .filter_map(|st| st.item_id)
        .collect()
}

/// Lanes design L3: in lane execution the loop offers one implement run per
/// lane; a task in no lane still runs on its own.
#[test]
fn lane_execution_offers_one_run_per_lane() {
    let fx = fixture();
    let (a, b, c) = (member(&fx, "a"), member(&fx, "b"), member(&fx, "c"));
    let s = lock(&fx.deps.store).unwrap();
    set_policy(
        &s,
        fx.m.id,
        crate::store::MissionPolicy {
            execution: "lane".into(),
            max_parallel: 8,
            ..Default::default()
        },
    );
    s.set_item_lane(fx.m.id, a, Some("backend"), None, "t")
        .unwrap();
    s.set_item_lane(fx.m.id, b, Some("backend"), None, "t")
        .unwrap();
    let runs = run_items(&s, fx.m.id);
    assert_eq!(runs, vec![a, c], "b waits for its lane; c is in none");
}

/// Lanes design L5: two tasks whose touches meet do not start together;
/// a task that names none is not held.
#[test]
fn tasks_that_change_the_same_files_do_not_start_together() {
    let fx = fixture();
    let (a, b, c) = (member(&fx, "a"), member(&fx, "b"), member(&fx, "c"));
    let s = lock(&fx.deps.store).unwrap();
    s.set_item_touches(a, &["src/store/**".to_string()])
        .unwrap();
    s.set_item_touches(b, &["src/store/mod.rs".to_string()])
        .unwrap();
    set_policy(
        &s,
        fx.m.id,
        crate::store::MissionPolicy {
            max_parallel: 8,
            ..Default::default()
        },
    );
    let runs = run_items(&s, fx.m.id);
    assert_eq!(runs, vec![a, c], "b waits for a; c says nothing");
}

/// The causes the loop would book for `id` now (M3).
fn wait_causes(s: &Store, id: i64) -> Vec<&'static str> {
    let m = s.get_mission(id).unwrap().unwrap();
    let a = autonomy(s, &m, now_unix()).unwrap();
    steps_and_waits(s, &m, &a).unwrap().1.into_iter().collect()
}

/// Mission improvements M3: each gate that holds back a ready task names
/// its cause: the slots, a lane, overlapping files.
#[test]
fn a_ready_task_held_back_names_why() {
    let fx = fixture();
    let (a, b, c) = (member(&fx, "a"), member(&fx, "b"), member(&fx, "c"));
    let s = lock(&fx.deps.store).unwrap();
    set_policy(
        &s,
        fx.m.id,
        crate::store::MissionPolicy {
            max_parallel: 8,
            ..Default::default()
        },
    );
    assert!(wait_causes(&s, fx.m.id).is_empty(), "every ready task runs");
    set_policy(
        &s,
        fx.m.id,
        crate::store::MissionPolicy {
            max_parallel: 1,
            ..Default::default()
        },
    );
    assert_eq!(wait_causes(&s, fx.m.id), vec!["slot"]);
    s.set_item_touches(a, &["src/store/**".to_string()])
        .unwrap();
    s.set_item_touches(b, &["src/store/mod.rs".to_string()])
        .unwrap();
    set_policy(
        &s,
        fx.m.id,
        crate::store::MissionPolicy {
            max_parallel: 8,
            ..Default::default()
        },
    );
    assert_eq!(wait_causes(&s, fx.m.id), vec!["touches"]);
    s.set_item_touches(b, &[]).unwrap();
    set_policy(
        &s,
        fx.m.id,
        crate::store::MissionPolicy {
            execution: "lane".into(),
            max_parallel: 8,
            ..Default::default()
        },
    );
    s.set_item_lane(fx.m.id, b, Some("backend"), None, "t")
        .unwrap();
    s.set_item_lane(fx.m.id, c, Some("backend"), None, "t")
        .unwrap();
    assert_eq!(wait_causes(&s, fx.m.id), vec!["lane"]);
}

/// M3: a tick with ready runs and no grant to take them books a grant
/// wait; a person's pause books the person until the resume.
#[tokio::test]
async fn a_tick_books_its_waits_and_a_pause_waits_on_a_person() {
    let fx = fixture();
    member(&fx, "a");
    let now = now_unix();
    tick_mission(&fx.deps, fx.m.id, now).await.unwrap();
    tick_mission(&fx.deps, fx.m.id, now + 60).await.unwrap();
    let s = lock(&fx.deps.store).unwrap();
    let w = s.mission_waits(fx.m.id, now + 60).unwrap();
    assert_eq!(w.get("grant"), Some(&60), "{w:?}");
    s.set_mission_state(fx.m.id, None, "paused", "ana").unwrap();
    let paused_at = now_unix();
    s.set_mission_state(fx.m.id, None, "active", "ana").unwrap();
    s.account_mission_waits(fx.m.id, paused_at + 30, &[])
        .unwrap();
    let w = s.mission_waits(fx.m.id, paused_at + 30).unwrap();
    assert!(!w.contains_key("brake"), "{w:?}");
    // The pause and the resume came within a second of each other: the
    // person's wait is that, not the 30 s after the resume.
    assert!(w.get("person").copied().unwrap_or(0) <= 1, "{w:?}");
}

/// Review w19-2: `work { missions, waiting: true }` answers only the
/// missions that wait on a person, with the same `waiting_on` the full list
/// carries.
#[test]
fn the_waiting_list_holds_only_missions_that_wait_on_a_person() {
    let fx = fixture();
    let full = missions::missions(&fx.deps.store, &fx.me).unwrap();
    let waiting = missions::waiting_missions(&fx.deps.store, &fx.me).unwrap();
    // Active at level 2 with no grant: it waits for one to be signed.
    assert_eq!(waiting.len(), 1);
    assert_eq!(waiting[0].id, fx.m.id);
    let in_full = full.iter().find(|m| m.id == fx.m.id).unwrap();
    assert!(in_full.waiting_on.is_some());
    assert_eq!(waiting[0].waiting_on, in_full.waiting_on);
    lock(&fx.deps.store)
        .unwrap()
        .add_grant(
            fx.m.id,
            &crate::store::NewGrant {
                level: 2,
                granted_by: "me",
                hosts: None,
                budget_micros: None,
                max_parallel: None,
                profile: None,
                expires_at: now_unix() + 3600,
            },
        )
        .unwrap();
    assert!(missions::waiting_missions(&fx.deps.store, &fx.me)
        .unwrap()
        .is_empty());
}

/// w69-3: a person's cancel of a member's implement run holds the item, so
/// the loop does not start a retry beside the worker still running; a
/// cancelled review leaves no hold.
#[test]
fn cancelling_a_members_implement_run_holds_its_item() {
    let fx = fixture();
    let (one, two) = (member(&fx, "one"), member(&fx, "two"));
    let s = lock(&fx.deps.store).unwrap();
    s.upsert_host("h").unwrap();
    let task = |name: &str, item: i64, role: &str| -> i64 {
        let sid = s
            .upsert_session(name, "h", None, None, 0, 0, "running", None)
            .unwrap();
        s.conn_ref()
            .execute(
                "INSERT INTO tasks (worker_session_id, state, created_at, nonce, work_item_id, role) \
                 VALUES (?1, 'running', 1, ?2, ?3, ?4)",
                rusqlite::params![sid, name, item, role],
            )
            .unwrap();
        s.conn_ref().last_insert_rowid()
    };
    let held = |item: i64| s.get_work_item(item).unwrap().unwrap().held_at.is_some();
    let impl_run = task("w1", one, "implement");
    crate::service::tasks::cancel_task_by_person(&s, impl_run, "x", "ana").unwrap();
    assert!(held(one), "the implement run's item is on hold");
    let review = task("w2", two, "review");
    crate::service::tasks::cancel_task_by_person(&s, review, "x", "ana").unwrap();
    assert!(!held(two), "a cancelled review holds nothing");
}

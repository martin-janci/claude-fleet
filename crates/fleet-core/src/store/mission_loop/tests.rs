//! A mission loop's lease, wakes, cards and grants (orchestration O4–O6).

use super::*;
use crate::store::NewMission;

fn mission(s: &Store) -> i64 {
    s.create_mission(
        &NewMission {
            name: "m",
            goal: "g",
            ..Default::default()
        },
        "fleet",
    )
    .unwrap()
    .id
}

#[test]
fn only_an_active_mission_wakes_and_one_tick_holds_it() {
    let s = Store::open_in_memory().unwrap();
    let m = mission(&s);
    let now = now_unix();
    assert!(
        s.missions_due(now).unwrap().is_empty(),
        "a draft is not due"
    );
    s.set_mission_state(m, None, "active", "fleet").unwrap();
    assert_eq!(s.missions_due(now).unwrap(), vec![m], "no wake yet is due");
    assert!(s.take_mission_lease(m, now).unwrap());
    assert!(!s.take_mission_lease(m, now).unwrap(), "held");
    assert!(s.missions_due(now).unwrap().is_empty());
    s.release_mission_lease(m, Some(now + 600), Some(now))
        .unwrap();
    assert!(
        s.missions_due(now).unwrap().is_empty(),
        "not due before its wake"
    );
    s.wake_mission(m).unwrap();
    assert_eq!(s.missions_due(now_unix()).unwrap(), vec![m]);
    // A lease left by a crashed tick expires.
    assert!(s.take_mission_lease(m, now).unwrap());
    assert!(s
        .take_mission_lease(m, now + MISSION_LEASE_SECS + 1)
        .unwrap());
}

#[test]
fn a_repeated_decision_at_the_cap_is_still_one_card_not_an_error() {
    let s = Store::open_in_memory().unwrap();
    let m = mission(&s);
    let card = |d: String| NewCard {
        decision_id: Box::leak(d.into_boxed_str()),
        source: "planner",
        kind: "ask",
        ..Default::default()
    };
    for i in 0..CARDS_OPEN_CAP {
        s.add_card(m, &card(format!("d{i}"))).unwrap().unwrap();
    }
    assert_eq!(s.add_card(m, &card("d0".into())).unwrap(), None);
    assert_eq!(
        s.add_card(m, &card("new".into())).unwrap_err().code,
        codes::E_LIMIT
    );
    // Review w28-3: the loop's own ask (an item's, a brake's) is never
    // refused at the cap.
    let ask = NewCard {
        decision_id: "loop:ask:0:1",
        source: "loop",
        kind: "ask",
        ..Default::default()
    };
    assert!(s.add_card(m, &ask).unwrap().is_some());
}

#[test]
fn a_decision_is_one_card_and_a_card_closes_once() {
    let s = Store::open_in_memory().unwrap();
    let m = mission(&s);
    let c = NewCard {
        decision_id: "d1",
        source: "planner",
        kind: "ask",
        payload: Some(serde_json::json!({ "question": "which db?" })),
        ..Default::default()
    };
    let card = s.add_card(m, &c).unwrap().unwrap();
    assert_eq!(s.add_card(m, &c).unwrap(), None, "the same decision again");
    assert_eq!(
        s.add_card(
            m,
            &NewCard {
                kind: "deploy",
                decision_id: "d2",
                ..c.clone()
            }
        )
        .unwrap_err()
        .code,
        codes::E_INVALID
    );
    assert!(s
        .decide_card(card.id, "dismissed", "person:1", None)
        .unwrap());
    assert!(!s.decide_card(card.id, "applied", "person:1", None).unwrap());
    let cards = s.mission_cards(m, 10).unwrap();
    assert_eq!(cards[0].state, "dismissed");
    assert_eq!(cards[0].payload.as_ref().unwrap()["question"], "which db?");
}

/// Review w43-5: a loop ask closed `stale` opens again when the loop asks
/// it again; a card a person decided does not.
#[test]
fn a_stale_card_reopens_and_a_decided_one_does_not() {
    let s = Store::open_in_memory().unwrap();
    let m = mission(&s);
    let c = NewCard {
        decision_id: "loop:ask:7:1:3",
        source: "loop",
        kind: "ask",
        payload: Some(serde_json::json!({ "question": "X failed twice" })),
        ..Default::default()
    };
    let card = s.add_card(m, &c).unwrap().unwrap();
    assert!(s
        .decide_card(card.id, "stale", "loop", Some("gone"))
        .unwrap());
    assert_eq!(s.add_card(m, &c).unwrap(), None);
    let again = s.reopen_stale_card(m, c.decision_id).unwrap().unwrap();
    assert_eq!((again.id, again.state.as_str()), (card.id, "open"));
    assert!(s
        .decide_card(card.id, "dismissed", "person:1", None)
        .unwrap());
    assert_eq!(s.reopen_stale_card(m, c.decision_id).unwrap(), None);
}

#[test]
fn a_grant_holds_until_it_expires_is_revoked_or_the_plan_changes() {
    let s = Store::open_in_memory().unwrap();
    let m = mission(&s);
    let now = now_unix();
    assert_eq!(s.live_mission_grant(m, now).unwrap(), None);
    let g = s
        .add_grant(
            m,
            &NewGrant {
                level: 2,
                granted_by: "person:1",
                hosts: Some(vec!["h".into()]),
                budget_micros: Some(5_000_000),
                expires_at: now + 3600,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(s.live_mission_grant(m, now).unwrap().unwrap().id, g.id);
    assert_eq!(
        s.live_mission_grant(m, now + 3601).unwrap(),
        None,
        "expired"
    );
    s.bump_plan_version(m).unwrap();
    assert_eq!(
        s.live_mission_grant(m, now).unwrap(),
        None,
        "signed for the old plan"
    );
    let g2 = s
        .add_grant(
            m,
            &NewGrant {
                level: 1,
                granted_by: "person:1",
                expires_at: now + 60,
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(s.live_mission_grant(m, now).unwrap().unwrap().id, g2.id);
    assert_eq!(
        s.revoke_grants(m).unwrap(),
        2,
        "the void one is revoked too"
    );
    assert_eq!(s.live_mission_grant(m, now).unwrap(), None);
}

#[test]
fn counts_and_cost_cover_the_members_attempts() {
    let s = Store::open_in_memory().unwrap();
    let m = mission(&s);
    s.upsert_host("h").unwrap();
    let w = s
        .upsert_session("w", "h", None, None, 1, 1, "running", None)
        .unwrap();
    let item = s.create_local_work_item(None, "a").unwrap().id;
    s.set_mission_item(m, item, true, "fleet").unwrap();
    let t = s.insert_task(None, Some(w), "go", "n").unwrap();
    s.set_task_run(t.id, item, 1, "implement").unwrap();
    s.conn_ref()
        .execute(
            "UPDATE sessions SET usage_cost_micros = 1500000 WHERE id = ?1",
            [w],
        )
        .unwrap();
    let c = s.mission_task_counts(m).unwrap();
    assert_eq!((c.total, c.open), (1, 1));
    assert_eq!(s.mission_cost_micros(m).unwrap(), 1_500_000);
}

/// Review R5: a worker's session row is deleted when it is killed and
/// reaped (a lane relay, the loop's cancel, Clean up), and 101's trigger
/// NULLs the task's worker id. The mission's spend keeps what it had
/// spent, once for a lead that ran several tasks, and the run estimate
/// keeps its runs.
#[test]
fn a_reaped_workers_spend_stays_with_its_mission() {
    let s = Store::open_in_memory().unwrap();
    let m = mission(&s);
    s.upsert_host("h").unwrap();
    let lead = s
        .upsert_session("lead", "h", None, None, 1, 1, "running", None)
        .unwrap();
    let a = s.create_local_work_item(None, "a").unwrap().id;
    let b = s.create_local_work_item(None, "b").unwrap().id;
    s.set_mission_item(m, a, true, "fleet").unwrap();
    s.set_mission_item(m, b, true, "fleet").unwrap();
    let t1 = s.insert_task(None, Some(lead), "a", "n").unwrap();
    s.set_task_run(t1.id, a, 1, "implement").unwrap();
    let t2 = s.insert_task(None, Some(lead), "b", "n").unwrap();
    s.set_task_run(t2.id, b, 1, "implement").unwrap();
    s.conn_ref()
        .execute(
            "UPDATE sessions SET usage_cost_micros = 4000000 WHERE id = ?1",
            [lead],
        )
        .unwrap();
    s.conn_ref()
        .execute("UPDATE tasks SET finished_at = 100", [])
        .unwrap();
    assert_eq!(s.mission_cost_micros(m).unwrap(), 4_000_000);
    assert_eq!(s.run_cost_estimate(Some(m)).unwrap(), Some((2_000_000, 2)));
    s.delete_session(lead).unwrap();
    assert_eq!(s.mission_cost_micros(m).unwrap(), 4_000_000);
    assert_eq!(s.run_cost_estimate(Some(m)).unwrap(), Some((2_000_000, 2)));
    // The next session takes the id; it is no worker of the mission and
    // its spend is not the mission's.
    let next = s
        .upsert_session("next", "h", None, None, 1, 1, "running", None)
        .unwrap();
    assert_eq!(next, lead, "the id is reused");
    s.conn_ref()
        .execute(
            "UPDATE sessions SET usage_cost_micros = 9000000 WHERE id = ?1",
            [next],
        )
        .unwrap();
    assert_eq!(s.mission_cost_micros(m).unwrap(), 4_000_000);
    s.delete_session(next).unwrap();
    assert_eq!(s.mission_cost_micros(m).unwrap(), 4_000_000);
}

/// Review of #1118: a reaped lead's spend stays with its mission when the
/// lead's newest task is outside it (a dispatched task with no item, or a
/// run of another mission's item); each mission keeps what it counted live.
#[test]
fn a_reaped_workers_later_task_outside_the_mission_keeps_the_missions_spend() {
    let s = Store::open_in_memory().unwrap();
    let m = mission(&s);
    let other = mission(&s);
    s.upsert_host("h").unwrap();
    let lead = s
        .upsert_session("lead", "h", None, None, 1, 1, "running", None)
        .unwrap();
    let a = s.create_local_work_item(None, "a").unwrap().id;
    let b = s.create_local_work_item(None, "b").unwrap().id;
    s.set_mission_item(m, a, true, "fleet").unwrap();
    s.set_mission_item(other, b, true, "fleet").unwrap();
    let t1 = s.insert_task(None, Some(lead), "a", "n").unwrap();
    s.set_task_run(t1.id, a, 1, "implement").unwrap();
    let t2 = s.insert_task(None, Some(lead), "b", "n").unwrap();
    s.set_task_run(t2.id, b, 1, "implement").unwrap();
    // A dispatched task with no item, newest of all.
    s.insert_task(None, Some(lead), "chore", "n").unwrap();
    s.conn_ref()
        .execute(
            "UPDATE sessions SET usage_cost_micros = 4000000 WHERE id = ?1",
            [lead],
        )
        .unwrap();
    assert_eq!(s.mission_cost_micros(m).unwrap(), 4_000_000);
    assert_eq!(s.mission_cost_micros(other).unwrap(), 4_000_000);
    s.delete_session(lead).unwrap();
    assert_eq!(s.mission_cost_micros(m).unwrap(), 4_000_000);
    assert_eq!(s.mission_cost_micros(other).unwrap(), 4_000_000);
}

/// A person's "Finish task" on a member (a `wrapup` row, design 2026-10-13
/// D2) is not one of the mission's runs: it spends no attempt, takes no
/// slot, adds no cost and makes its session no mission worker.
#[test]
fn a_wrapup_on_a_member_is_not_a_mission_run() {
    let s = Store::open_in_memory().unwrap();
    let m = mission(&s);
    s.set_mission_state(m, None, "active", "fleet").unwrap();
    s.upsert_host("h").unwrap();
    let p = s
        .upsert_session("p", "h", None, None, 1, 1, "running", None)
        .unwrap();
    let item = s.create_local_work_item(None, "a").unwrap().id;
    s.set_mission_item(m, item, true, "fleet").unwrap();
    let t = s.insert_task(None, Some(p), "finish", "n").unwrap();
    s.set_task_run(t.id, item, 1, "wrapup").unwrap();
    s.conn_ref()
        .execute(
            "UPDATE sessions SET usage_cost_micros = 1500000 WHERE id = ?1",
            [p],
        )
        .unwrap();
    let c = s.mission_task_counts(m).unwrap();
    assert_eq!((c.total, c.open), (0, 0));
    assert_eq!(s.mission_cost_micros(m).unwrap(), 0);
    assert!(!s.is_mission_worker(p).unwrap());
    assert_eq!(s.run_cost_estimate(Some(m)).unwrap(), None);
}

/// Ending a mission, or taking its item out, stops no session: a worker
/// the mission started stays one, so the guard does not lift mid-turn. A
/// person's own run on a member is a worker only while the mission is live.
#[test]
fn a_missions_own_worker_stays_one_after_the_mission_ends_or_drops_its_item() {
    let s = Store::open_in_memory().unwrap();
    let m = mission(&s);
    s.set_mission_state(m, None, "active", "fleet").unwrap();
    s.upsert_host("h").unwrap();
    let w = s
        .upsert_session("w", "h", None, None, 1, 1, "running", None)
        .unwrap();
    s.set_session_origin(w, &crate::store::SessionOrigin::mission(m))
        .unwrap();
    let own = s
        .upsert_session("own", "h", None, None, 1, 1, "running", None)
        .unwrap();
    let item = s.create_local_work_item(None, "a").unwrap().id;
    s.set_mission_item(m, item, true, "fleet").unwrap();
    for sid in [w, own] {
        let t = s.insert_task(None, Some(sid), "go", "n").unwrap();
        s.set_task_run(t.id, item, 1, "implement").unwrap();
    }
    assert!(s.is_mission_worker(w).unwrap());
    assert!(s.is_mission_worker(own).unwrap());
    s.set_mission_item(m, item, false, "fleet").unwrap();
    assert!(s.is_mission_worker(w).unwrap(), "item taken out");
    assert!(!s.is_mission_worker(own).unwrap());
    s.set_mission_item(m, item, true, "fleet").unwrap();
    s.set_mission_state(m, None, "cancelled", "fleet").unwrap();
    assert!(s.is_mission_worker(w).unwrap(), "mission cancelled");
    assert!(!s.is_mission_worker(own).unwrap());
}

/// An active mission, its next wake an hour away.
fn sleeping(s: &Store) -> i64 {
    let m = mission(s);
    s.set_mission_state(m, None, "active", "fleet").unwrap();
    let now = now_unix();
    assert!(s.take_mission_lease(m, now).unwrap());
    s.release_mission_lease(m, Some(now + 3600), Some(now))
        .unwrap();
    assert!(s.missions_due(now).unwrap().is_empty());
    m
}

#[test]
fn resuming_a_paused_mission_wakes_it() {
    let s = Store::open_in_memory().unwrap();
    let m = sleeping(&s);
    s.set_mission_state(m, None, "paused", "fleet").unwrap();
    s.set_mission_state(m, None, "active", "fleet").unwrap();
    assert_eq!(
        s.missions_due(now_unix()).unwrap(),
        vec![m],
        "a resumed mission does not sleep out the wake its brake set"
    );
}

#[test]
fn a_members_session_wakes_its_mission_and_another_does_not() {
    let s = Store::open_in_memory().unwrap();
    let m = sleeping(&s);
    s.upsert_host("h").unwrap();
    let w = s
        .upsert_session("w", "h", None, None, 1, 1, "running", None)
        .unwrap();
    let other = s
        .upsert_session("o", "h", None, None, 1, 1, "running", None)
        .unwrap();
    let item = s.create_local_work_item(None, "a").unwrap().id;
    s.set_mission_item(m, item, true, "fleet").unwrap();
    let t = s.insert_task(None, Some(w), "go", "n").unwrap();
    s.set_task_run(t.id, item, 1, "implement").unwrap();

    assert_eq!(s.wake_session_missions(other).unwrap(), 0);
    assert!(s.missions_due(now_unix()).unwrap().is_empty());
    assert_eq!(s.wake_session_missions(w).unwrap(), 1);
    assert_eq!(s.missions_due(now_unix()).unwrap(), vec![m]);
}

#[test]
fn a_members_status_moving_on_the_tracker_wakes_its_mission() {
    let s = Store::open_in_memory().unwrap();
    let m = sleeping(&s);
    let t = s
        .add_tracker("jira", "Acme", "https://acme.atlassian.net")
        .unwrap()
        .id;
    let write = |status: (&str, &str)| crate::store::TrackerItemWrite {
        external_id: "1".into(),
        key: Some("ABC-1".into()),
        title: "a".into(),
        status_name: status.0.into(),
        status_category: status.1.into(),
        ..Default::default()
    };
    let item = s
        .upsert_tracker_item(t, &write(("To Do", "todo")))
        .unwrap()
        .id;
    s.set_mission_item(m, item, true, "fleet").unwrap();
    // A re-read that changes nothing leaves it asleep.
    s.upsert_tracker_item(t, &write(("To Do", "todo"))).unwrap();
    assert!(s.missions_due(now_unix()).unwrap().is_empty());
    s.upsert_tracker_item(t, &write(("Done", "done"))).unwrap();
    assert_eq!(s.missions_due(now_unix()).unwrap(), vec![m]);
}

/// Review r01/r06: a wake that lands while a tick holds the lease survives
/// the tick's release, which would otherwise put the mission back to sleep
/// on what the tick read before the wake.
#[test]
fn a_wake_during_a_tick_survives_the_release() {
    let s = Store::open_in_memory().unwrap();
    let m = sleeping(&s);
    let now = now_unix();
    s.wake_mission(m).unwrap();
    assert!(s.take_mission_lease(m, now).unwrap());
    // Mid-tick: a run finishes.
    s.wake_mission(m).unwrap();
    s.release_mission_lease(m, Some(now + 3600), Some(now))
        .unwrap();
    assert_eq!(s.missions_due(now_unix()).unwrap(), vec![m], "still woken");
    // A tick with no wake in between sleeps until its own time.
    assert!(s.take_mission_lease(m, now).unwrap());
    s.release_mission_lease(m, Some(now + 3600), Some(now))
        .unwrap();
    assert!(s.missions_due(now_unix()).unwrap().is_empty());
}

/// Review 2026-10-17, F2: Autopilot starts a session without a card only
/// inside an active mission's live grant — its hosts, hours and budget.
#[test]
fn a_start_is_inside_a_grant_only_on_its_hosts_while_it_holds() {
    let s = Store::open_in_memory().unwrap();
    let m = mission(&s);
    let now = now_unix();
    s.add_grant(
        m,
        &NewGrant {
            level: 2,
            granted_by: "person:1",
            hosts: Some(vec!["h".into()]),
            budget_micros: Some(5_000_000),
            expires_at: now + 3600,
            ..Default::default()
        },
    )
    .unwrap();
    assert!(
        !s.start_inside_mission_grant(Some("h"), now).unwrap(),
        "a mission that is not running grants nothing"
    );
    s.set_mission_state(m, None, "active", "fleet").unwrap();
    assert!(s.start_inside_mission_grant(Some("h"), now).unwrap());
    assert!(
        !s.start_inside_mission_grant(Some("other"), now).unwrap(),
        "not its host"
    );
    assert!(
        !s.start_inside_mission_grant(None, now).unwrap(),
        "a start fleet places may land outside the grant's hosts"
    );
    assert!(
        !s.start_inside_mission_grant(Some("h"), now + 3601).unwrap(),
        "expired"
    );
    s.conn
        .execute(
            "INSERT INTO aux_usage (origin, host_alias, model, mission_id, cost_micros, at) \
             VALUES ('planner', 'h', 'm', ?1, 5000000, 1)",
            [m],
        )
        .unwrap();
    assert!(
        !s.start_inside_mission_grant(Some("h"), now).unwrap(),
        "budget spent"
    );
}

/// A task's start with no host (fleet places it) is inside a grant only when
/// the grant names no hosts.
#[test]
fn a_hostless_start_is_inside_only_a_grant_naming_no_hosts() {
    let s = Store::open_in_memory().unwrap();
    let m = mission(&s);
    let now = now_unix();
    s.add_grant(
        m,
        &NewGrant {
            level: 3,
            granted_by: "person:1",
            hosts: None,
            expires_at: now + 3600,
            ..Default::default()
        },
    )
    .unwrap();
    s.set_mission_state(m, None, "active", "fleet").unwrap();
    assert!(s.start_inside_mission_grant(None, now).unwrap());
    assert!(s.start_inside_mission_grant(Some("any"), now).unwrap());
}

/// Review r3: a `work_link` start on a task is inside a grant only when the
/// task belongs to the granting mission, and every session it starts fits
/// the mission's parallel cap.
#[test]
fn a_task_start_is_inside_only_its_own_missions_grant() {
    let s = Store::open_in_memory().unwrap();
    let granting = mission(&s);
    let other = mission(&s);
    let now = now_unix();
    s.add_grant(
        granting,
        &NewGrant {
            level: 3,
            granted_by: "person:1",
            hosts: None,
            max_parallel: Some(2),
            expires_at: now + 3600,
            ..Default::default()
        },
    )
    .unwrap();
    s.set_mission_state(granting, None, "active", "fleet")
        .unwrap();
    s.set_mission_state(other, None, "active", "fleet").unwrap();
    let item = |key: &str, m: Option<i64>| -> i64 {
        s.conn
            .execute(
                "INSERT INTO work_items (source, key, title, origin, created_at, updated_at, \
                 orchestration_project_id) VALUES ('local', ?1, ?1, 'person', 1, 1, ?2)",
                rusqlite::params![key, m],
            )
            .unwrap();
        s.conn.last_insert_rowid()
    };
    let member = item("M-1", Some(granting));
    let foreign = item("O-1", Some(other));
    let plain = item("P-1", None);
    assert_eq!(s.work_item_mission(member).unwrap(), Some(granting));
    assert_eq!(s.work_item_mission(foreign).unwrap(), Some(other));
    assert_eq!(s.work_item_mission(plain).unwrap(), None);
    assert!(s
        .mission_start_inside_grant(granting, None, 1, now)
        .unwrap());
    assert!(s
        .mission_start_inside_grant(granting, None, 2, now)
        .unwrap());
    assert!(
        !s.mission_start_inside_grant(granting, None, 3, now)
            .unwrap(),
        "three siblings do not fit a cap of two"
    );
    assert!(
        !s.mission_start_inside_grant(other, None, 1, now).unwrap(),
        "another mission's grant does not cover this one's task"
    );
    // The new-session form still asks whether any grant covers the host.
    assert!(s.start_inside_mission_grant(None, now).unwrap());
}

/// Review 456: the parallel cap counts what runs for the mission — its open
/// tasks and the live sessions a `work_link` start put on a member — and
/// not a finished run's idle worker, the wrap-up session or a ghost row,
/// whose links stay open until something retires them.
#[test]
fn the_parallel_cap_counts_open_work_not_finished_workers_or_ghosts() {
    let s = Store::open_in_memory().unwrap();
    let m = mission(&s);
    let now = now_unix();
    s.add_grant(
        m,
        &NewGrant {
            level: 3,
            granted_by: "person:1",
            hosts: None,
            max_parallel: Some(2),
            expires_at: now + 3600,
            ..Default::default()
        },
    )
    .unwrap();
    s.set_mission_state(m, None, "active", "fleet").unwrap();
    s.conn
        .execute(
            "INSERT INTO work_items (source, key, title, origin, created_at, updated_at, \
             orchestration_project_id) VALUES ('local', 'M-1', 'M-1', 'person', 1, 1, ?1)",
            [m],
        )
        .unwrap();
    let member = s.conn.last_insert_rowid();
    s.upsert_host("h").unwrap();
    let linked = |name: &str| -> i64 {
        let id = s
            .upsert_session(name, "h", None, None, 1, 1, "running", None)
            .unwrap();
        s.link_session_work(id, crate::store::WorkTarget::Item(member), "manual")
            .unwrap();
        id
    };
    let task = |worker: i64, state: &str, role: Option<&str>| {
        s.conn
            .execute(
                "INSERT INTO tasks (worker_session_id, prompt, state, created_at, nonce, \
                 work_item_id, role) VALUES (?1, 'p', ?2, 1, ?3, ?4, ?5)",
                rusqlite::params![worker, state, format!("n{worker}"), member, role],
            )
            .unwrap();
    };
    let finished = linked("finished");
    task(finished, "done", None);
    let wrapup = linked("wrapup");
    task(wrapup, "running", Some("wrapup"));
    let ghost = linked("ghost");
    s.conn
        .execute(
            "UPDATE sessions SET status = 'ghost' WHERE id = ?1",
            [ghost],
        )
        .unwrap();
    assert!(
        s.mission_start_inside_grant(m, None, 2, now).unwrap(),
        "nothing runs for the mission: both slots are free"
    );
    let _started = linked("started");
    assert!(s.mission_start_inside_grant(m, None, 1, now).unwrap());
    assert!(
        !s.mission_start_inside_grant(m, None, 2, now).unwrap(),
        "a work_link start on a member takes a slot"
    );
    let worker = linked("worker");
    task(worker, "running", None);
    assert!(
        !s.mission_start_inside_grant(m, None, 1, now).unwrap(),
        "an open task and the started session fill the cap, counted once each"
    );
}

/// Review w29-16: a repo added widens what a mission may do, so the grant
/// signed before it no longer covers a start; a role change or a removal
/// leaves the grant standing.
#[test]
fn adding_a_repo_voids_the_grant_signed_for_the_old_plan() {
    let s = Store::open_in_memory().unwrap();
    let m = mission(&s);
    let api = s.upsert_project("acme", "api", "/src/api").unwrap();
    let web = s.upsert_project("acme", "web", "/src/web").unwrap();
    s.set_mission_repo(m, api, None, true, "fleet").unwrap();
    s.set_mission_state(m, None, "active", "fleet").unwrap();
    let now = now_unix();
    let grant = NewGrant {
        level: 2,
        granted_by: "person:1",
        hosts: Some(vec!["h".into()]),
        expires_at: now + 3600,
        ..Default::default()
    };
    s.add_grant(m, &grant).unwrap();
    assert!(s.start_inside_mission_grant(Some("h"), now).unwrap());

    s.set_mission_repo(m, api, Some("backend"), true, "fleet")
        .unwrap();
    s.set_mission_repo(m, web, None, false, "fleet").unwrap();
    assert!(
        s.start_inside_mission_grant(Some("h"), now).unwrap(),
        "a role change, or removing a repo it never had, changes no plan"
    );

    let before = s.get_mission(m).unwrap().unwrap().plan_version;
    s.set_mission_repo(m, web, None, true, "fleet").unwrap();
    assert_eq!(s.get_mission(m).unwrap().unwrap().plan_version, before + 1);
    assert_eq!(s.live_mission_grant(m, now).unwrap(), None);
    assert!(
        !s.start_inside_mission_grant(Some("h"), now).unwrap(),
        "the grant was signed for the plan without acme/web"
    );

    s.add_grant(m, &grant).unwrap();
    assert!(
        s.start_inside_mission_grant(Some("h"), now).unwrap(),
        "a grant signed for the new plan covers it again"
    );
}

/// Review w16-1: a moved lead with a finished and an open task on one
/// mission. The open task follows it to the target row, which takes the
/// source's whole spend; the source's delete writes that spend onto the
/// finished task too. The move drops that copy for the mission the open
/// task is on, so its spend is not doubled; a mission only the finished
/// task served keeps its copy.
#[test]
fn a_moved_leads_spend_is_counted_once_by_its_mission() {
    let s = Store::open_in_memory().unwrap();
    let m = mission(&s);
    let other = mission(&s);
    s.upsert_host("h").unwrap();
    let lead = s
        .upsert_session("lead", "h", None, None, 1, 1, "running", None)
        .unwrap();
    let target = s
        .upsert_session("lead-2", "h", None, None, 1, 1, "running", None)
        .unwrap();
    let [a, b, c] = ["a", "b", "c"].map(|t| s.create_local_work_item(None, t).unwrap().id);
    s.set_mission_item(m, a, true, "fleet").unwrap();
    s.set_mission_item(m, b, true, "fleet").unwrap();
    s.set_mission_item(other, c, true, "fleet").unwrap();
    let done_m = s.insert_task(None, Some(lead), "a", "n").unwrap();
    s.set_task_run(done_m.id, a, 1, "implement").unwrap();
    let done_other = s.insert_task(None, Some(lead), "c", "n").unwrap();
    s.set_task_run(done_other.id, c, 1, "implement").unwrap();
    let open = s.insert_task(None, Some(lead), "b", "n").unwrap();
    s.set_task_run(open.id, b, 1, "implement").unwrap();
    s.conn_ref()
        .execute(
            "UPDATE tasks SET state = 'done', finished_at = 100 WHERE id IN (?1, ?2)",
            [done_m.id, done_other.id],
        )
        .unwrap();
    s.conn_ref()
        .execute(
            "UPDATE sessions SET usage_cost_micros = 40000000 WHERE id = ?1",
            [lead],
        )
        .unwrap();
    assert_eq!(s.mission_cost_micros(m).unwrap(), 40_000_000);
    // The move: re-point the open task, read what stays, kill, carry.
    let (work, _) = s.repoint_open_tasks(lead, target).unwrap();
    assert_eq!(work, vec![open.id]);
    let left = s.worker_task_ids(lead).unwrap();
    assert_eq!(left, vec![done_m.id, done_other.id]);
    s.delete_session(lead).unwrap();
    s.conn_ref()
        .execute(
            "UPDATE sessions SET usage_cost_micros = 40000000 WHERE id = ?1",
            [target],
        )
        .unwrap();
    assert_eq!(s.mission_cost_micros(m).unwrap(), 80_000_000, "doubled");
    assert_eq!(s.drop_moved_worker_spend(&left, &work).unwrap(), 1);
    assert_eq!(s.mission_cost_micros(m).unwrap(), 40_000_000);
    assert_eq!(s.mission_cost_micros(other).unwrap(), 40_000_000);
}

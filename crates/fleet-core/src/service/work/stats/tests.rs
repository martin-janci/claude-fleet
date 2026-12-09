//! `work { action: stats }`: the board's tasks counted (persona dashboards).

use super::*;
use crate::service::orgs::OrgScope;
use crate::service::work::view::{tree, TreeArgs};
use crate::store::{BucketRow, NewBucket, TrackerConfig, TrackerItemWrite};

struct W {
    st: Mutex<Store>,
    org_a: i64,
    items: Vec<i64>,
}

fn vs(scope: &OrgScope) -> ViewScope {
    ViewScope::internal().with_org(scope.clone())
}

/// Org A's tracker with five tickets: two to do, one in progress, one in
/// review, one done; two assigned to Ana.
fn world() -> W {
    let s = Store::open_in_memory().unwrap();
    let a = s.add_org("Acme", None, false).unwrap();
    let t = s
        .add_tracker("jira", "Jira", "https://acme.atlassian.net")
        .unwrap();
    s.set_tracker_org(t.id, Some(a.id)).unwrap();
    s.set_tracker_probe(
        t.id,
        None,
        &TrackerConfig {
            key_prefixes: vec!["TK".into()],
            ..Default::default()
        },
    )
    .unwrap();
    let rows = [
        ("TK-1", "To Do", "todo", Some("Ana")),
        ("TK-2", "To Do", "todo", None),
        ("TK-3", "In Progress", "in_progress", Some("Ana")),
        ("TK-4", "In Review", "in_progress", Some("Ben")),
        ("TK-5", "Done", "done", Some("Ben")),
    ];
    let items = rows
        .iter()
        .enumerate()
        .map(|(i, (key, name, cat, who))| {
            s.upsert_tracker_item(
                t.id,
                &TrackerItemWrite {
                    external_id: format!("{i}"),
                    key: Some((*key).into()),
                    title: format!("{key} title"),
                    status_name: (*name).into(),
                    status_category: (*cat).into(),
                    containers: vec!["TP".into()],
                    assignees: who.map(|w| vec![w.to_string()]).unwrap_or_default(),
                    ..Default::default()
                },
            )
            .unwrap()
            .id
        })
        .collect();
    W {
        st: Mutex::new(s),
        org_a: a.id,
        items,
    }
}

fn filters(by: &str) -> WorkTreeFilters {
    WorkTreeFilters {
        group_by: Some(by.into()),
        archived: Some(true),
        ..Default::default()
    }
}

#[test]
fn stats_agree_with_the_board() {
    let w = world();
    let f = filters("org");
    let st = stats(&w.st, &vs(&OrgScope::All), Some(&f), None).unwrap();
    let page = tree(
        &w.st,
        &vs(&OrgScope::All),
        &TreeArgs {
            filters: f,
            limit: Some(200),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(st.total, page.total);
    let mut by_stage = StageCounts::default();
    for t in &page.tasks {
        by_stage.add(&t.stage);
    }
    assert_eq!(st.stages, by_stage, "the board's stages, counted");
    assert_eq!(st.stages.done, 1);
    assert_eq!(st.stages.in_review, 1);
    assert_eq!(st.pct_done, 20);
}

#[test]
fn stats_group_by_person_largest_first_and_none_last_among_equals() {
    let w = world();
    let st = stats(&w.st, &vs(&OrgScope::All), Some(&filters("person")), None).unwrap();
    assert_eq!(st.group_by, "person");
    let labels: Vec<(&str, u32)> = st
        .groups
        .iter()
        .map(|g| (g.group.label.as_str(), g.total))
        .collect();
    assert_eq!(labels, vec![("Ana", 2), ("Ben", 2), ("No assignee", 1)]);
    let ben = &st.groups[1];
    assert_eq!(ben.stages.done, 1);
    assert_eq!(ben.pct_done, 50);
}

#[test]
fn a_sprint_group_carries_its_health_and_scope_change() {
    let w = world();
    let sprint = {
        let s = w.st.lock().unwrap();
        let id = s
            .create_bucket(&NewBucket {
                kind: "sprint",
                name: "Sprint 42",
                org_id: Some(w.org_a),
                owner_person_id: None,
                starts_at: Some(0),
                ends_at: Some(i64::MAX / 2),
                goal: Some("Checkout"),
            })
            .unwrap()
            .id;
        for item in &w.items[..3] {
            s.add_bucket_item(id, *item).unwrap();
        }
        id
    };
    let st = stats(&w.st, &vs(&OrgScope::All), Some(&filters("sprint")), None).unwrap();
    let g = st
        .groups
        .iter()
        .find(|g| g.group.id == format!("sprint:{sprint}"))
        .unwrap();
    assert_eq!(g.total, 3);
    let h = g.bucket.as_ref().unwrap();
    assert_eq!(h.bucket_id, sprint);
    assert_eq!(h.goal.as_deref(), Some("Checkout"));
    assert_eq!(h.added_after_start, 3, "added after a start at 0");
    assert!(h.pct_time_elapsed.is_some());
    let none = st.groups.iter().find(|g| g.group.id == "none").unwrap();
    assert!(none.bucket.is_none());
}

#[test]
fn another_orgs_client_counts_nothing_it_cannot_open() {
    let w = world();
    let other = w.st.lock().unwrap().add_org("Beta", None, false).unwrap();
    let st = stats(
        &w.st,
        &vs(&OrgScope::Org {
            org: other.id,
            sees_unassigned: false,
        }),
        Some(&filters("org")),
        None,
    )
    .unwrap();
    assert_eq!(st.total, 0);
    assert!(st.groups.is_empty());
}

fn bucket(starts: Option<i64>, ends: Option<i64>) -> BucketRow {
    serde_json::from_value(serde_json::json!({
        "id": 1, "kind": "sprint", "name": "S", "state": "active",
        "starts_at": starts, "ends_at": ends,
        "created_at": 0, "updated_at": 0, "version": 1
    }))
    .unwrap()
}

#[test]
fn health_reads_time_gone_and_scope_change_from_dates() {
    let b = bucket(Some(100), Some(200));
    let members = [(50, None), (150, None), (60, Some(170))];
    let h = health_of(&b, &members, 150);
    assert_eq!(h.pct_time_elapsed, Some(50));
    assert_eq!(h.added_after_start, 1);
    assert_eq!(h.removed_after_start, 1);
    assert_eq!(health_of(&b, &members, 10_000).pct_time_elapsed, Some(100));
    assert_eq!(
        health_of(&bucket(None, Some(200)), &[], 150).pct_time_elapsed,
        None
    );
}

/// A real task of the test world, as `burnup_of` reads it: only its item
/// and its stage matter.
fn task(item_id: Option<i64>, stage: &str) -> WorkTask {
    let w = world();
    let (tasks, _) = view::matching_tasks(&w.st, &vs(&OrgScope::All), &filters("group")).unwrap();
    let mut t = tasks.into_iter().next().expect("the world has tasks");
    t.item_id = item_id;
    t.stage = stage.into();
    t
}

#[test]
fn a_burnup_counts_each_day_from_the_status_history() {
    const D: i64 = 86_400;
    let now = 100 * D + 3600; // an hour into day 100
                              // Item 1 was there all along and finished on day 99; item 2 came on day
                              // 99 and is still open; item 3 has no history (older than the log) and
                              // is done now; item 4 arrives later today, after `now`.
    let mut logs = std::collections::HashMap::new();
    logs.insert(
        1,
        vec![
            (90 * D, "todo".to_string()),
            (99 * D + 10, "done".to_string()),
        ],
    );
    logs.insert(2, vec![(99 * D + 5, "todo".to_string())]);
    logs.insert(4, vec![(now + 60, "todo".to_string())]);
    let tasks = [
        task(Some(1), "done"),
        task(Some(2), "backlog"),
        task(Some(3), "done"),
        task(Some(4), "backlog"),
    ];
    let b = burnup_of(&tasks, &logs, 3, now);
    let got: Vec<(i64, u32, u32)> = b.iter().map(|d| (d.day / D, d.total, d.done)).collect();
    assert_eq!(got, [(98, 2, 1), (99, 3, 2), (100, 3, 2)]);
}

#[test]
fn stats_with_since_carry_a_burnup_from_the_real_log_and_refuse_a_long_one() {
    let w = world();
    let mut f = filters("group");
    f.archived = Some(true);
    let now = crate::store::now_unix();
    let st = stats(&w.st, &vs(&OrgScope::All), Some(&f), Some(now - 6 * 86_400)).unwrap();
    let b = st.burnup.expect("a burn-up with days");
    assert_eq!(b.len(), 7);
    // Every ticket was written today, so today counts all five, one done.
    let today = b.last().unwrap();
    assert_eq!((today.total, today.done), (st.total, st.stages.done));
    assert!(b.windows(2).all(|p| p[1].day - p[0].day == 86_400));
    // Without since there is none; a window past the cap is refused.
    assert!(stats(&w.st, &vs(&OrgScope::All), Some(&f), None)
        .unwrap()
        .burnup
        .is_none());
    let long_ago = now - i64::from(BURNUP_MAX_DAYS) * 86_400;
    let e = stats(&w.st, &vs(&OrgScope::All), Some(&f), Some(long_ago)).unwrap_err();
    assert_eq!(e.code, crate::ipc_error::codes::E_INVALID);
    assert_eq!(burnup_days(now, now), Some(1));
    assert_eq!(burnup_days(now + 2 * 86_400, now), None);
}

/// Review w74-2: a session that worked on two tasks counts in each task's
/// cost, but once in the group's and the total's. A lane lead's shares are
/// per task and add up.
#[test]
fn a_session_on_two_tasks_counts_once_in_the_totals() {
    let mut a = task(Some(1), "done");
    let mut b = task(Some(2), "backlog");
    a.spend_parts = [((7, None), 40), ((9, Some(1)), 5)].into_iter().collect();
    b.spend_parts = [((7, None), 40), ((9, Some(2)), 3)].into_iter().collect();
    a.cost_micros = 45;
    b.cost_micros = 43;
    let st = stats_of(&[a, b], "group", 0);
    assert_eq!(st.cost_micros, 48);
    assert_eq!(st.groups.iter().map(|g| g.cost_micros).sum::<i64>(), 48);
}

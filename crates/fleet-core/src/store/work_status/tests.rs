//! `Store::set_item_status`: a person's status for local work, refused for a
//! tracker's ticket (design 2026-09-28 §2).

use super::*;
use crate::store::TrackerItemWrite;

fn store() -> Store {
    Store::open_in_memory().unwrap()
}

/// A new local work item, with no session link — enough to carry a status.
fn name_local_item(s: &Store, title: &str) -> i64 {
    s.create_local_work_item(None, title).unwrap().id
}

/// One tracker item under a fresh tracker, keyed `key`.
fn seed_tracker_item(s: &Store, key: &str) -> i64 {
    let t = s
        .add_tracker("jira", key, "https://acme.atlassian.net")
        .unwrap();
    s.upsert_tracker_item(
        t.id,
        &TrackerItemWrite {
            external_id: "1".into(),
            key: Some(key.into()),
            title: format!("{key} ticket"),
            status_name: "To Do".into(),
            status_category: "todo".into(),
            ..Default::default()
        },
    )
    .unwrap()
    .id
}

#[test]
fn a_person_can_set_a_local_items_status() {
    let s = store();
    let id = name_local_item(&s, "auth refactor");
    let row = s.set_item_status(id, "in_progress").unwrap().unwrap();
    assert_eq!(row.status_category, "in_progress");
    assert_eq!(row.status_set_by.as_deref(), Some("person"));
    assert!(row.status_set_at.is_some());
}

#[test]
fn a_tracker_items_status_belongs_to_its_tracker() {
    let s = store();
    let id = seed_tracker_item(&s, "ABC-1");
    let e = s.set_item_status(id, "done").unwrap_err();
    assert_eq!(e.code, codes::E_INVALID);
    assert!(
        e.message.contains("ABC-1"),
        "the refusal must name the ticket: {}",
        e.message
    );
}

#[test]
fn only_the_three_categories_are_accepted() {
    let s = store();
    let id = name_local_item(&s, "x");
    for bad in ["blocked", "review", "", "DONE"] {
        let e = s.set_item_status(id, bad).unwrap_err();
        assert_eq!(e.code, codes::E_INVALID, "accepted {bad:?}");
    }
}

#[test]
fn an_unknown_id_is_not_an_error() {
    let s = store();
    assert!(s.set_item_status(9_999, "done").unwrap().is_none());
}

/// A tracker item with no key still gets named in its refusal — by title,
/// since `key.unwrap_or_else(|| title)` has no keyed fallback to lean on.
#[test]
fn a_keyless_tracker_items_refusal_names_it_by_title() {
    let s = store();
    let t = s
        .add_tracker("jira", "Acme", "https://acme.atlassian.net")
        .unwrap();
    let item = s
        .upsert_tracker_item(
            t.id,
            &TrackerItemWrite {
                external_id: "1".into(),
                key: None,
                title: "untitled ticket".into(),
                status_name: "To Do".into(),
                status_category: "todo".into(),
                ..Default::default()
            },
        )
        .unwrap()
        .id;
    let e = s.set_item_status(item, "done").unwrap_err();
    assert_eq!(e.code, codes::E_INVALID);
    assert!(
        e.message.contains("untitled ticket"),
        "the refusal must name the ticket by title: {}",
        e.message
    );
}

#[test]
fn a_merged_pr_stamps_a_local_item_done() {
    let s = store();
    let id = name_local_item(&s, "auth refactor");
    assert!(s.stamp_derived_done(id).unwrap());
    let row = s.get_work_item(id).unwrap().unwrap();
    assert_eq!(row.status_category, "done");
    assert_eq!(row.status_set_by.as_deref(), Some("derived"));
}

#[test]
fn a_persons_status_outranks_the_stamp() {
    let s = store();
    let id = name_local_item(&s, "auth refactor");
    s.set_item_status(id, "in_progress").unwrap();
    assert!(
        !s.stamp_derived_done(id).unwrap(),
        "the stamp must not write"
    );
    let row = s.get_work_item(id).unwrap().unwrap();
    assert_eq!(row.status_category, "in_progress");
    assert_eq!(row.status_set_by.as_deref(), Some("person"));
}

#[test]
fn the_stamp_never_touches_a_tracker_item() {
    let s = store();
    let id = seed_tracker_item(&s, "ABC-1");
    assert!(!s.stamp_derived_done(id).unwrap());
}

#[test]
fn stamping_twice_writes_once() {
    let s = store();
    let id = name_local_item(&s, "x");
    assert!(s.stamp_derived_done(id).unwrap());
    assert!(!s.stamp_derived_done(id).unwrap(), "already done, no event");
}

/// A session with local work and a merged PR: the stamp follows the PRIMARY
/// confirmed link and nothing else. `set_pr_signals` — the write that
/// records the merged fact, and the site the background pass reaches — is
/// what drives it here; no tidy pass is involved (see
/// `service::work::tidy::tests::a_merged_pr_stamps_done_in_the_background_with_auto_tidy_off`
/// for the same claim against the real GC tick).
#[test]
fn a_merged_pr_stamps_the_sessions_primary_work_only() {
    let s = store();
    s.upsert_host("h").unwrap();
    let sid = s
        .upsert_session("dev", "h", None, None, 1, 1, "running", None)
        .unwrap();
    // The primary link (the first one a session gets), then a secondary
    // confirmed link to other local work: the stamp follows the work the
    // session is ON, not everything it is attached to. (An epic that IS the
    // primary link is stamped like anything else — this narrows the reach,
    // it does not make the stamp selective about what kind of item it is.)
    let (primary, _) = s
        .name_session_work(sid, Some("PRIM-1"), "the work")
        .unwrap();
    let (secondary, _) = s.name_session_work(sid, Some("SEC-1"), "an epic").unwrap();

    let merged = serde_json::json!({ "state": "MERGED" }).to_string();
    assert_eq!(
        s.set_pr_signals("h", "dev", Some(&merged)).unwrap(),
        Some(sid)
    );

    let p = s.get_work_item(primary.id).unwrap().unwrap();
    assert_eq!(p.status_category, "done");
    assert_eq!(p.status_set_by.as_deref(), Some("derived"));
    let sec = s.get_work_item(secondary.id).unwrap().unwrap();
    assert_eq!(
        sec.status_category, "todo",
        "a secondary link is not the PR's work"
    );
    assert_eq!(sec.status_set_by, None);
}

/// An OPEN PR stamps nothing, and a merged one stamps at most once — the
/// probe calls `set_pr_signals` on every pass.
#[test]
fn only_a_merged_pr_stamps_and_only_once() {
    let s = store();
    s.upsert_host("h").unwrap();
    let sid = s
        .upsert_session("dev", "h", None, None, 1, 1, "running", None)
        .unwrap();
    let (item, _) = s.name_session_work(sid, None, "the work").unwrap();
    let open = serde_json::json!({ "state": "OPEN" }).to_string();
    s.set_pr_signals("h", "dev", Some(&open)).unwrap();
    assert_eq!(
        s.get_work_item(item.id).unwrap().unwrap().status_category,
        "todo"
    );
    let merged = serde_json::json!({ "state": "MERGED" }).to_string();
    s.set_pr_signals("h", "dev", Some(&merged)).unwrap();
    let first = s.get_work_item(item.id).unwrap().unwrap();
    assert_eq!(first.status_category, "done");
    // Same signals again: the UPDATE matches nothing, so the stamp (and its
    // `status_changed_at`) stands where it was.
    s.set_pr_signals("h", "dev", Some(&merged)).unwrap();
    let second = s.get_work_item(item.id).unwrap().unwrap();
    assert_eq!(second.status_set_at, first.status_set_at);
    assert_eq!(second.status_changed_at, first.status_changed_at);
}

/// A bare `ref_key` link has no item to stamp, and a session with no link
/// at all is not an error.
#[test]
fn a_merged_pr_with_no_linked_item_stamps_nothing() {
    let s = store();
    s.upsert_host("h").unwrap();
    let sid = s
        .upsert_session("dev", "h", None, None, 1, 1, "running", None)
        .unwrap();
    assert_eq!(s.stamp_derived_done_for_session(sid).unwrap(), 0);
    s.link_session_work(sid, crate::store::WorkTarget::Key("BARE-1"), "manual")
        .unwrap();
    assert_eq!(s.stamp_derived_done_for_session(sid).unwrap(), 0);
}

/// The hazard the `n > 0` gate closes, and the worst shape this feature has:
/// a STALE merged signal must never stamp work the session was pointed at
/// LATER. A session sits on its merged branch; its work A is stamped; a
/// person then names work B on the same session, which demotes A's link
/// (`take_primary`) and makes B the primary. The next probe reads the SAME
/// signals — unchanged, so `set_pr_signals` writes nothing — and B must stay
/// `todo`. Stamping it would put a permanent, unattended, false `done` on
/// the one field this branch exists to make trustworthy.
#[test]
fn a_stale_merged_signal_never_stamps_newly_named_work() {
    let s = store();
    s.upsert_host("h").unwrap();
    let sid = s
        .upsert_session("dev", "h", None, None, 1, 1, "running", None)
        .unwrap();
    let (a, _) = s.name_session_work(sid, Some("A-1"), "work A").unwrap();
    let merged = serde_json::json!({ "head": "feat/a", "state": "MERGED" }).to_string();
    assert_eq!(
        s.set_pr_signals("h", "dev", Some(&merged)).unwrap(),
        Some(sid),
        "the first probe changes the stored value"
    );
    assert_eq!(
        s.get_work_item(a.id).unwrap().unwrap().status_category,
        "done"
    );

    // A person points the session at different work: `link_session_work`'s
    // `take_primary` demotes A's link and B becomes the primary.
    let b = s.create_local_work_item(Some("B-1"), "work B").unwrap();
    let b_link = s
        .link_session_work(sid, crate::store::WorkTarget::Item(b.id), "manual")
        .unwrap();
    assert!(b_link.is_primary, "linking work takes the primary link");

    // The same probe answer again, on the same unchanged branch.
    assert_eq!(
        s.set_pr_signals("h", "dev", Some(&merged)).unwrap(),
        None,
        "nothing changed, so nothing new is known"
    );
    let row = s.get_work_item(b.id).unwrap().unwrap();
    assert_eq!(
        row.status_category, "todo",
        "a merged signal already accounted for must not deliver work named after it"
    );
    assert_eq!(row.status_set_by, None);

    // Review w84-1: opening Tidy-up reads the same stored signal, and must
    // not stamp B either.
    let tidy = s.tidy_sessions().unwrap();
    assert!(tidy.iter().any(|t| t.row.id == sid && t.pr_merged));
    let row = s.get_work_item(b.id).unwrap().unwrap();
    assert_eq!(row.status_category, "todo", "a tidy read stamps nothing");
    assert_eq!(row.status_set_by, None);
}

/// What the caller's second call is for (`service::sessions::reconcile`,
/// after `resolve_session`): the signal can change before the link the stamp
/// needs exists, and `set_pr_signals` runs before the resolver that creates
/// it. The first write knows the merge and finds nothing to stamp; calling
/// the shared method again once the link is confirmed writes what the first
/// could not see.
#[test]
fn the_stamp_can_be_made_again_once_the_link_is_confirmed() {
    let s = store();
    s.upsert_host("h").unwrap();
    let sid = s
        .upsert_session("dev", "h", None, None, 1, 1, "running", None)
        .unwrap();
    let merged = serde_json::json!({ "state": "MERGED" }).to_string();
    assert_eq!(
        s.set_pr_signals("h", "dev", Some(&merged)).unwrap(),
        Some(sid)
    );
    // No link yet: the merge is known, there is nothing to deliver.
    let item = s
        .create_local_work_item(Some("LATE-1"), "late work")
        .unwrap();
    assert_eq!(item.status_category, "todo");
    s.link_session_work(sid, crate::store::WorkTarget::Item(item.id), "manual")
        .unwrap();
    assert_eq!(s.stamp_derived_done_for_session(sid).unwrap(), 1);
    let row = s.get_work_item(item.id).unwrap().unwrap();
    assert_eq!(row.status_category, "done");
    assert_eq!(row.status_set_by.as_deref(), Some("derived"));
}

/// Migration 170: every status change leaves a row, written by the
/// triggers, so a dashboard can rebuild a burn-up later; a write that keeps
/// the status adds none.
#[test]
fn every_status_change_is_logged_by_the_triggers() {
    let s = store();
    let item = s.create_local_work_item(Some("LOG-1"), "logged").unwrap();
    s.set_item_status(item.id, "in_progress").unwrap();
    s.set_item_status(item.id, "in_progress").unwrap();
    s.set_item_status(item.id, "done").unwrap();
    let log = s.status_log(item.id).unwrap();
    let cats: Vec<&str> = log.iter().map(|r| r.category.as_str()).collect();
    assert_eq!(cats, vec!["todo", "in_progress", "done"]);
    assert_eq!(log[2].set_by.as_deref(), Some("person"));
    assert!(log.windows(2).all(|w| w[0].at <= w[1].at));
}

/// Keep open (CF-5) is not a status: the item stays nobody's, so a working
/// session still lifts it and a merged PR still stamps it.
#[test]
fn keeping_an_item_open_leaves_its_status_alone() {
    let s = store();
    let id = name_local_item(&s, "parked");
    assert!(s.work_close_dismissals().unwrap().is_empty());
    let row = s.keep_item_open(id).unwrap().unwrap();
    assert_eq!(row.status_category, "todo");
    assert_eq!(row.status_set_by, None);
    let marks = s.work_close_dismissals().unwrap();
    assert_eq!(marks.len(), 1);
    assert_eq!(marks[0].0, id);
    // Asked again: one row, not two.
    s.keep_item_open(id).unwrap();
    assert_eq!(s.work_close_dismissals().unwrap().len(), 1);
    assert!(
        s.stamp_derived_done(id).unwrap(),
        "a merged PR still closes it"
    );
}

#[test]
fn keep_open_is_for_local_work_only() {
    let s = store();
    let id = seed_tracker_item(&s, "ABC-1");
    let e = s.keep_item_open(id).unwrap_err();
    assert_eq!(e.code, codes::E_INVALID);
    assert!(e.message.contains("ABC-1"), "{}", e.message);
    assert!(s.keep_item_open(9_999).unwrap().is_none());
}

/// Review w74-3: an item created before the status log began (its first
/// row is a change, not its creation) reads as there and not done from its
/// `created_at`, so a burn-up does not count its first move as new scope.
/// An item whose history starts at its creation gets nothing added.
#[test]
fn an_item_older_than_its_log_starts_its_history_at_creation() {
    let s = store();
    let old = s.create_local_work_item(None, "old").unwrap().id;
    let new = s.create_local_work_item(None, "new").unwrap().id;
    // As before migration 170: no creation row, created long ago, and the
    // first logged row a later move.
    s.conn_ref()
        .execute_batch(&format!(
            "DELETE FROM work_status_log WHERE item_id = {old};
             UPDATE work_items SET created_at = 100 WHERE id = {old};
             INSERT INTO work_status_log(item_id, at, category) VALUES ({old}, 500, 'in_progress');"
        ))
        .unwrap();
    let logs = s.status_logs(&[old, new]).unwrap();
    assert_eq!(
        logs[&old],
        vec![(100, "todo".to_string()), (500, "in_progress".to_string())]
    );
    assert_eq!(logs[&new].len(), 1, "its creation row only");
}

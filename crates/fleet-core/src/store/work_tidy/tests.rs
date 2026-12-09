//! Migration 050's writers and readers: archive / un-archive on a touch,
//! snooze and never, what the tidy planner reads, and reopened work.

use super::*;
use crate::store::{TrackerItemWrite, WorkTarget};

fn seed(s: &Store, name: &str) -> i64 {
    s.upsert_host("h").unwrap();
    s.upsert_session(name, "h", None, None, 1, 1, "running", None)
        .unwrap()
}

fn archived(s: &Store, sid: i64) -> Option<i64> {
    s.get_session_by_id(sid)
        .unwrap()
        .unwrap()
        .work
        .and_then(|w| w.archived_at)
}

#[test]
fn archive_is_ui_only_and_the_next_prompt_or_attach_unarchives() {
    let s = Store::open_in_memory().unwrap();
    let sid = seed(&s, "dev");
    // Nothing to collapse an unlinked session into.
    assert_eq!(
        s.archive_session_work(sid).unwrap_err().code,
        codes::E_INVALID
    );
    s.link_session_work(sid, WorkTarget::Key("ABC-1"), "manual")
        .unwrap();
    assert_eq!(s.archive_session_work(sid).unwrap(), 1);
    let first = archived(&s, sid).expect("archived");
    // Idempotent: the first stamp stays.
    assert_eq!(s.archive_session_work(sid).unwrap(), 0);
    assert_eq!(archived(&s, sid), Some(first));
    let row = s.get_session_by_id(sid).unwrap().unwrap();
    assert_eq!(row.status, "running", "tmux keeps running: the row is live");

    // A prompt (UserPromptSubmit) un-archives and stamps the touch.
    s.conn
        .execute(
            "UPDATE sessions SET claude_session_id = 'c1' WHERE id = ?1",
            [sid],
        )
        .unwrap();
    s.record_prompt_submit_hook_for_row(sid).unwrap();
    assert_eq!(archived(&s, sid), None);
    let touched = s
        .tidy_sessions()
        .unwrap()
        .into_iter()
        .find(|t| t.row.id == sid)
        .unwrap();
    assert!(touched.last_touch_at.is_some());

    // An attach (touch) un-archives too.
    s.archive_session_work(sid).unwrap();
    assert!(s.touch_session(sid).unwrap());
    assert_eq!(archived(&s, sid), None);
    assert!(!s.touch_session(sid + 99).unwrap(), "no such row");
    // One click.
    s.archive_session_work(sid).unwrap();
    assert_eq!(s.unarchive_session_work(sid).unwrap(), 1);
    assert_eq!(archived(&s, sid), None);
}

/// 2026-09-28: a `stale_working` row stayed in "needs you" until its next
/// hook; archiving it did not help. An attach is a person looking — the
/// reason has done its job.
#[test]
fn an_attach_acknowledges_a_stale_working_stamp() {
    let (s, bus) = crate::store::test_support::store_with_recorder();
    let sid = seed(&s, "dev");
    s.conn
        .execute(
            "UPDATE sessions SET claude_status = 'idle', stale_working_at = 500, \
                 stale_demoted_at = 500 WHERE id = ?1",
            [sid],
        )
        .unwrap();
    let before = s.get_session_by_id(sid).unwrap().unwrap();
    assert_eq!(
        crate::service::attention::needs_attention(&before).map(|a| a.reason),
        Some(crate::service::attention::Reason::StaleWorking)
    );
    bus.take();

    assert!(s.touch_session(sid).unwrap());
    let after = s.get_session_by_id(sid).unwrap().unwrap();
    assert_eq!(after.stale_working_at, None);
    assert_eq!(crate::service::attention::needs_attention(&after), None);
    assert!(
        after.row_version > before.row_version,
        "the cleared stamp is a visible change (065's trigger bumps it)"
    );
    assert!(
        after.stale_demoted_at.is_some(),
        "an attach ends the reason, not the demotion's veto"
    );
    assert!(
        bus.take().contains(&format!("session:updated:{sid}")),
        "the cleared stamp must reach the clients"
    );

    // Nothing stamped, nothing archived: a touch announces nothing.
    assert!(s.touch_session(sid).unwrap());
    assert!(bus.take().is_empty());
}

#[test]
fn snooze_and_never_are_per_link_and_idempotent() {
    let s = Store::open_in_memory().unwrap();
    let sid = seed(&s, "dev");
    assert_eq!(
        s.snooze_tidy(sid, None, 99).unwrap_err().code,
        codes::E_NOTFOUND,
        "no linked work"
    );
    let l = s
        .link_session_work(sid, WorkTarget::Key("ABC-1"), "manual")
        .unwrap();
    assert_eq!(s.snooze_tidy(sid, None, 500).unwrap(), l.id);
    assert_eq!(s.snooze_tidy(sid, Some(l.id), 900).unwrap(), l.id);
    assert_eq!(
        s.snooze_tidy(sid, Some(l.id + 7), 900).unwrap_err().code,
        codes::E_NOTFOUND
    );
    assert_eq!(s.never_tidy(sid, None).unwrap(), l.id);
    assert_eq!(s.never_tidy(sid, None).unwrap(), l.id);
    let t = s
        .tidy_sessions()
        .unwrap()
        .into_iter()
        .find(|t| t.row.id == sid)
        .unwrap();
    let link = t.link.unwrap();
    assert_eq!((link.snoozed_until, link.never), (Some(900), true));
    assert_eq!((t.snoozed_until, t.never), (Some(900), true));
}

/// A flag written to a secondary confirmed link (accepted by `tidy_link`)
/// reaches the planner through the session's own flags, so it is honoured
/// although the primary carries none.
#[test]
fn a_secondary_links_snooze_or_never_reaches_the_planner() {
    let s = Store::open_in_memory().unwrap();
    let sid = seed(&s, "dev");
    s.link_session_work(sid, WorkTarget::Key("ABC-1"), "manual")
        .unwrap();
    s.link_session_work(sid, WorkTarget::Key("ABC-2"), "manual")
        .unwrap();
    // The newest link is the primary; the first one is secondary now.
    let links = s.session_work_links(sid).unwrap();
    let pick = |p: bool| links.iter().find(|l| l.is_primary == p).unwrap().id;
    let (primary, secondary) = (pick(true), pick(false));
    assert_eq!(s.snooze_tidy(sid, Some(secondary), 700).unwrap(), secondary);
    let read = |s: &Store| {
        s.tidy_sessions()
            .unwrap()
            .into_iter()
            .find(|t| t.row.id == sid)
            .unwrap()
    };
    let t = read(&s);
    let link = t.link.clone().unwrap();
    assert_eq!(link.link_id, primary, "the planner's link is the primary");
    assert_eq!((link.snoozed_until, link.never), (None, false));
    assert_eq!((t.snoozed_until, t.never), (Some(700), false));
    assert_eq!(s.never_tidy(sid, Some(secondary)).unwrap(), secondary);
    assert!(read(&s).never);
    // Ending the flagged link ends its flag.
    s.unlink_session_work(sid, secondary).unwrap();
    let t = read(&s);
    assert_eq!((t.snoozed_until, t.never), (None, false));
}

#[test]
fn tidy_sessions_reads_status_pr_tasks_and_protections() {
    let s = Store::open_in_memory().unwrap();
    let a = seed(&s, "a");
    let b = seed(&s, "b");
    let t = tracker(&s);
    let done = s
        .upsert_tracker_item(t, &write("1", "ABC-1", ("Done", "done")))
        .unwrap();
    let wip = s
        .upsert_tracker_item(t, &write("2", "ABC-2", ("In Progress", "in_progress")))
        .unwrap();
    s.link_session_work(a, WorkTarget::Item(done.id), "manual")
        .unwrap();
    // b's primary is done, but a second live link is in progress.
    s.link_session_work(b, WorkTarget::Item(wip.id), "manual")
        .unwrap();
    s.link_session_work(b, WorkTarget::Item(done.id), "manual")
        .unwrap();
    s.conn
        .execute(
            "UPDATE sessions SET pr_signals = '{\"head\":\"x\",\"state\":\"MERGED\"}', \
             current_branch = 'abc-1-login' WHERE id = ?1",
            [a],
        )
        .unwrap();
    s.insert_task(Some(a), Some(b), "p", "n").unwrap();
    let all = s.tidy_sessions().unwrap();
    let get = |id: i64| all.iter().find(|t| t.row.id == id).unwrap();
    let ta = get(a);
    assert_eq!(
        ta.link.as_ref().unwrap().status_category.as_deref(),
        Some("done")
    );
    assert!(ta.pr_merged);
    assert!(!ta.in_progress);
    assert_eq!(ta.branch.as_deref(), Some("abc-1-login"));
    assert!(ta.open_tasks, "the requester of an open task");
    let tb = get(b);
    assert!(tb.in_progress, "any live link in progress protects");
    assert!(!tb.pr_merged);
    assert!(tb.open_tasks, "the worker of an open task");
}

/// A merged-PR signal stamps the linked local item `done` where it CHANGES
/// (`Store::set_pr_signals`), once — see `Store::stamp_derived_done`. A
/// `tidy_sessions` read never stamps (review w84-1): a stored MERGED signal
/// outlives the merge for as long as the session sits on its branch, so a
/// read would mark work named on the session after the merge `done`.
#[test]
fn a_merged_pr_stamps_its_linked_local_item_done() {
    let s = Store::open_in_memory().unwrap();
    let sid = seed(&s, "dev");
    let item = s.create_local_work_item(None, "auth refactor").unwrap();
    s.link_session_work(sid, WorkTarget::Item(item.id), "manual")
        .unwrap();
    s.conn
        .execute(
            "UPDATE sessions SET pr_signals = '{\"head\":\"x\",\"state\":\"MERGED\"}' \
             WHERE id = ?1",
            [sid],
        )
        .unwrap();
    let all = s.tidy_sessions().unwrap();
    assert!(all.iter().any(|t| t.row.id == sid && t.pr_merged));
    let row = s.get_work_item(item.id).unwrap().unwrap();
    assert_eq!(row.status_category, "todo", "a read stamps nothing");
    // The signal arriving stamps it.
    s.conn
        .execute("UPDATE sessions SET pr_signals = NULL WHERE id = ?1", [sid])
        .unwrap();
    s.set_pr_signals("h", "dev", Some(r#"{"head":"x","state":"MERGED"}"#))
        .unwrap();
    let row = s.get_work_item(item.id).unwrap().unwrap();
    assert_eq!(row.status_category, "done");
    assert_eq!(row.status_set_by.as_deref(), Some("derived"));
}

fn tracker(s: &Store) -> i64 {
    let t = s
        .add_tracker("jira", "Acme", "https://acme.atlassian.net")
        .unwrap();
    s.set_tracker_probe(
        t.id,
        None,
        &crate::store::TrackerConfig {
            key_prefixes: vec!["ABC".into()],
            ..Default::default()
        },
    )
    .unwrap();
    t.id
}

fn write(ext: &str, key: &str, status: (&str, &str)) -> TrackerItemWrite {
    TrackerItemWrite {
        external_id: ext.into(),
        key: Some(key.into()),
        title: format!("{key} title"),
        status_name: status.0.into(),
        status_category: status.1.into(),
        updated_ext: Some(100),
        ..Default::default()
    }
}

#[test]
fn a_reopen_is_the_transition_out_of_done_with_a_journal_row() {
    let s = Store::open_in_memory().unwrap();
    let sid = seed(&s, "dev");
    let t = tracker(&s);
    let item = s
        .upsert_tracker_item(t, &write("1", "ABC-1", ("In Progress", "in_progress")))
        .unwrap();
    s.link_session_work(sid, WorkTarget::Item(item.id), "manual")
        .unwrap();
    s.conn
        .execute(
            "UPDATE sessions SET claude_session_id = 'c-past' WHERE id = ?1",
            [sid],
        )
        .unwrap();
    s.conn
        .execute(
            "INSERT INTO conversations (session_id, claude_session_id, started_at, start_source) \
             VALUES (?1, 'c-past', 1, 'startup')",
            [sid],
        )
        .unwrap();
    // Done, then the session ends: past work.
    s.upsert_tracker_item(t, &write("1", "ABC-1", ("Done", "done")))
        .unwrap();
    s.delete_session(sid).unwrap();
    assert!(
        s.reopened_work().unwrap().is_empty(),
        "done is not reopened"
    );

    // Jira moves it back: a reopen, listed, journalled on the past conversation.
    s.upsert_tracker_item(t, &write("1", "ABC-1", ("In Progress", "in_progress")))
        .unwrap();
    let listed = s.reopened_work().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].key.as_deref(), Some("ABC-1"));
    assert_eq!(listed[0].past_sessions, 1);
    assert_eq!(listed[0].last_host.as_deref(), Some("h"));
    let journal = s
        .journal_for_conversations(&["c-past".to_string()])
        .unwrap();
    let row = journal
        .iter()
        .find(|j| j.kind == "reopened")
        .expect("a reopened journal row");
    assert!(row.body.as_deref().unwrap().contains("Done → In Progress"));
    assert!(row.meta.as_deref().unwrap().contains("\"reopened\":true"));

    // A second sync with the same state is no new event.
    s.upsert_tracker_item(t, &write("1", "ABC-1", ("In Progress", "in_progress")))
        .unwrap();
    let n = s
        .journal_for_conversations(&["c-past".to_string()])
        .unwrap()
        .iter()
        .filter(|j| j.kind == "reopened")
        .count();
    assert_eq!(n, 1);

    // Dismissed: gone; reopened again later: back.
    assert!(s.dismiss_reopened(item.id).unwrap());
    assert!(s.reopened_work().unwrap().is_empty());
    assert!(!s.dismiss_reopened(item.id).unwrap());
    assert_eq!(
        s.dismiss_reopened(item.id + 50).unwrap_err().code,
        codes::E_NOTFOUND
    );
    s.upsert_tracker_item(t, &write("1", "ABC-1", ("Done", "done")))
        .unwrap();
    s.upsert_tracker_item(t, &write("1", "ABC-1", ("To Do", "todo")))
        .unwrap();
    assert_eq!(s.reopened_work().unwrap().len(), 1);

    // Resumed: a session links to it after the reopen, and it drops out.
    let again = seed(&s, "again");
    s.link_session_work(again, WorkTarget::Item(item.id), "manual")
        .unwrap();
    assert!(s.reopened_work().unwrap().is_empty());
    // Done again settles it.
    s.upsert_tracker_item(t, &write("1", "ABC-1", ("Done", "done")))
        .unwrap();
    let stamp: Option<i64> = s
        .conn
        .query_row(
            "SELECT reopened_at FROM work_items WHERE id = ?1",
            [item.id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stamp, None);
}

/// TASK-263: an ended link is archived, un-archived and removed by id — the
/// forms the control API takes for a link whose session is gone. A live
/// link is never touched by any of them, nor is an unknown id an error.
#[test]
fn ended_links_are_archived_and_removed_by_id_and_live_ones_are_not() {
    let s = Store::open_in_memory().unwrap();
    let gone = seed(&s, "gone");
    let live = seed(&s, "live");
    s.link_session_work(gone, WorkTarget::Key("ABC-1"), "manual")
        .unwrap();
    s.link_session_work(live, WorkTarget::Key("ABC-1"), "manual")
        .unwrap();
    let live_link = s.session_work_links(live).unwrap()[0].id;
    s.delete_session(gone).unwrap();
    let ended = s.ended_work_links_for_key("ABC-1").unwrap();
    assert_eq!(ended.len(), 1);
    let id = ended[0].id;
    assert_eq!(s.work_link_archived_at(id).unwrap(), None);

    assert_eq!(
        s.archive_ended_links(&[id, live_link, 9_999], true)
            .unwrap(),
        1
    );
    let at = s.work_link_archived_at(id).unwrap().expect("stamped");
    assert_eq!(
        s.work_link_archived_at(live_link).unwrap(),
        None,
        "a live link is archived through its session"
    );
    assert_eq!(s.archive_ended_links(&[id], true).unwrap(), 0, "idempotent");
    assert_eq!(
        s.work_link_archived_at(id).unwrap(),
        Some(at),
        "first stamp kept"
    );
    assert_eq!(s.archive_ended_links(&[id], false).unwrap(), 1);
    assert_eq!(s.work_link_archived_at(id).unwrap(), None);
    assert_eq!(s.archive_ended_links(&[], true).unwrap(), 0);

    assert_eq!(s.remove_ended_links(&[id, live_link, 9_999]).unwrap(), 1);
    assert!(s.ended_work_links_for_key("ABC-1").unwrap().is_empty());
    assert!(
        s.get_work_link(live_link).unwrap().is_some(),
        "live link stays"
    );
    assert_eq!(s.remove_ended_links(&[id]).unwrap(), 0, "gone is gone");
    assert_eq!(s.work_link_archived_at(9_999).unwrap(), None);
}

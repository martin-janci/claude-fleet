//! Control's login chosen by hand: what the clients list, what a choice
//! does to a live Control, and that fleet then leaves it alone.

use super::*;
use crate::service::account_limits::{ready_host, seed_usage};
use crate::store::SessionRow;

const NOW: i64 = 1_000_000;

/// `mac` with Control on its own login at the limit and `work` at 10%.
fn fleet() -> (Store, i64) {
    let s = Store::open_in_memory().unwrap();
    seed_usage(&s, "mac", None, "acct-out", 100.0, NOW);
    seed_usage(&s, "mac", Some("work"), "acct-work", 10.0, NOW);
    s.conn_for_test()
        .execute(
            "UPDATE hosts SET reachable = 1, last_pinged_at = 1, claude_version = '2.1' WHERE alias = 'mac'",
            [],
        )
        .unwrap();
    let id = s
        .upsert_session(
            crate::service::operator::OPERATOR_TMUX_NAME,
            "mac",
            None,
            None,
            1,
            1,
            "running",
            Some("acct-out"),
        )
        .unwrap();
    s.conn_for_test()
        .execute(
            "UPDATE sessions SET claude_status = 'idle' WHERE id = ?1",
            [id],
        )
        .unwrap();
    // As a real Control's row: under its own system project, which only
    // its current host has a session of (review w12-1).
    let project = s
        .upsert_system_project(
            crate::service::operator::OPERATOR_OWNER,
            crate::service::operator::OPERATOR_REPO,
            "/tmp/fleet-operator",
        )
        .unwrap();
    s.conn_for_test()
        .execute(
            "UPDATE sessions SET project_id = ?1 WHERE id = ?2",
            [project, id],
        )
        .unwrap();
    crate::service::operator::set_operator_ref(
        &s,
        &crate::service::operator::OperatorRef {
            host_alias: "mac".into(),
            tmux_name: crate::service::operator::OPERATOR_TMUX_NAME.into(),
        },
    )
    .unwrap();
    (s, id)
}

#[derive(Default)]
struct FakeExec {
    calls: Mutex<Vec<String>>,
    row: Mutex<Option<SessionRow>>,
    /// The restart fails (an SSH blip, a relaunch already in flight).
    restart_fails: bool,
}

#[async_trait::async_trait]
impl SwitchExec for FakeExec {
    async fn restart(&self, host: &str, tmux: &str, profile: &str) -> Result<i64, IpcError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("restart {host} {tmux} {profile}"));
        if self.restart_fails {
            return Err(IpcError::new(codes::E_SSH, "fake"));
        }
        Ok(1)
    }
    async fn move_to(
        &self,
        host: &str,
        profile: Option<&str>,
        from: &str,
    ) -> Result<SessionRow, IpcError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("move {from} -> {host} {}", profile.unwrap_or("")));
        self.row
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| IpcError::new(codes::E_SSH, "fake"))
    }
    async fn queue_note(&self, id: i64, body: String) -> Result<(), IpcError> {
        self.calls.lock().unwrap().push(format!("note {id} {body}"));
        Ok(())
    }
}

#[test]
fn the_list_offers_logins_with_headroom_and_says_why_not_the_rest() {
    let (s, _) = fleet();
    let v = list_with(&s, false, NOW).unwrap();
    assert_eq!(v.pinned, None, "Automatic by default");
    assert_eq!(v.current.as_ref().unwrap().host_alias, "mac");
    assert!(v
        .choices
        .iter()
        .any(|c| c.host_alias == "mac" && c.profile.as_deref() == Some("work")));
    assert!(
        !v.choices
            .iter()
            .any(|c| c.host_alias == "mac" && c.profile.is_none()),
        "the spent login is not offered"
    );
}

#[tokio::test]
async fn choosing_a_login_on_controls_host_resumes_it_there_and_keeps_it() {
    let (s, _) = fleet();
    let store = Mutex::new(s);
    let exec = FakeExec::default();
    let done = set_with(&store, &exec, "mac", Some("work"), false, NOW)
        .await
        .unwrap();
    assert_eq!(done, Applied::Restarted);
    let calls = exec.calls.lock().unwrap().clone();
    assert_eq!(calls[0], "restart mac fleet-operator work");
    assert!(
        calls[1].starts_with("note 1 [fleet] The person chose"),
        "{}",
        calls[1]
    );
    let s = store.lock().unwrap();
    assert_eq!(
        pinned(&s),
        Some(PinnedLogin {
            host_alias: "mac".into(),
            profile: Some("work".into())
        })
    );
}

const PIN_MAC_HOME: &str = r#"{"host_alias":"mac","profile":"home"}"#;

/// Reviews w01-3, w12-3, w19-5: a choice that could not be applied is not
/// the choice. The pin a person had before stays, and the hub does not
/// report Control on a login it is not on.
#[tokio::test]
async fn a_restart_or_move_that_fails_keeps_the_previous_choice() {
    let (s, _) = fleet();
    seed_usage(&s, "htz", None, "acct-htz", 5.0, NOW);
    ready_host(&s, "htz");
    s.set_setting(SETTING_OPERATOR_LOGIN, PIN_MAC_HOME).unwrap();
    let store = Mutex::new(s);
    let before = pinned(&store.lock().unwrap());
    let exec = FakeExec {
        restart_fails: true,
        ..Default::default()
    };
    let e = set_with(&store, &exec, "mac", Some("work"), false, NOW)
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_SSH);
    assert_eq!(pinned(&store.lock().unwrap()), before);
    // The move: the fake has no row to answer, so it fails.
    let e = set_with(&store, &exec, "htz", None, false, NOW)
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_SSH);
    assert_eq!(pinned(&store.lock().unwrap()), before);
    let calls = exec.calls.lock().unwrap().clone();
    assert!(calls.iter().all(|c| !c.starts_with("note")), "{calls:?}");
    // Trying the same login again is allowed and goes through.
    let exec = FakeExec::default();
    set_with(&store, &exec, "mac", Some("work"), false, NOW)
        .await
        .unwrap();
    assert_eq!(
        pinned(&store.lock().unwrap()).unwrap().profile.as_deref(),
        Some("work")
    );
}

/// Review w01-7: the birth falls back when the chosen host stopped being
/// usable mid-move. The answer says where Control went, and the choice is
/// not stored as if it had worked.
#[tokio::test]
async fn a_move_that_landed_elsewhere_is_an_error_naming_the_host() {
    let (s, id) = fleet();
    seed_usage(&s, "htz", None, "acct-htz", 5.0, NOW);
    ready_host(&s, "htz");
    // The row the "move" answers with is still on mac.
    let row = s.get_session_by_id(id).unwrap().unwrap();
    let store = Mutex::new(s);
    let exec = FakeExec {
        row: Mutex::new(Some(SessionRow {
            host_alias: "local".into(),
            ..row
        })),
        ..Default::default()
    };
    let e = set_with(&store, &exec, "htz", None, false, NOW)
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_INVALID_STATE);
    assert!(e.message.contains("runs on local now"), "{}", e.message);
    assert_eq!(pinned(&store.lock().unwrap()), None);
}

/// Review w19-5 (c), w01-7 (a): with no session, or with a Control a
/// person killed, the choice is stored for the next birth and nothing is
/// restarted.
#[tokio::test]
async fn without_a_live_control_the_choice_waits_for_the_next_birth() {
    let (s, id) = fleet();
    s.conn_for_test()
        .execute(
            "UPDATE sessions SET status = 'ghost', lost_at = 5, lost_reason = 'killed' \
             WHERE id = ?1",
            [id],
        )
        .unwrap();
    let store = Mutex::new(s);
    let exec = FakeExec::default();
    let done = set_with(&store, &exec, "mac", Some("work"), false, NOW)
        .await
        .unwrap();
    assert_eq!(done, Applied::Stored);
    assert!(exec.calls.lock().unwrap().is_empty());
    assert!(pinned(&store.lock().unwrap()).is_some());
    // Already on the chosen login: stored, nothing restarted.
    let (s, _) = fleet();
    seed_usage(&s, "mac", None, "acct-out", 10.0, NOW);
    let store = Mutex::new(s);
    let done = set_with(&store, &exec, "mac", None, false, NOW)
        .await
        .unwrap();
    assert_eq!(done, Applied::Stored);
    assert!(exec.calls.lock().unwrap().is_empty());
    // A lost Control on the chosen login is brought back under it.
    store
        .lock()
        .unwrap()
        .conn_for_test()
        .execute("UPDATE sessions SET lost_at = 5", [])
        .unwrap();
    let done = set_with(&store, &exec, "mac", None, false, NOW)
        .await
        .unwrap();
    assert_eq!(done, Applied::Restarted);
}

/// Reviews w01-2, w12-3: the pin keeps a Control that runs on it. One fleet
/// placed elsewhere (the pinned login could not take it at its birth) is
/// still switched at its limit.
#[tokio::test]
async fn a_pin_control_does_not_run_on_does_not_stop_the_switch() {
    let (s, _) = fleet();
    s.set_setting(SETTING_OPERATOR_LOGIN, PIN_MAC_HOME).unwrap();
    let store = Mutex::new(s);
    let exec = FakeExec::default();
    let ran = crate::service::operator_account::run_with(&store, &exec, &Mutex::new(None), NOW)
        .await
        .unwrap();
    assert!(ran);
    assert_eq!(
        exec.calls.lock().unwrap()[0],
        "restart mac fleet-operator work"
    );
}

/// Review w12-1: the automatic switch reaches a host Control never ran on.
#[tokio::test]
async fn the_automatic_switch_moves_control_to_a_host_it_never_ran_on() {
    let (s, _) = fleet();
    seed_usage(&s, "mac", Some("work"), "acct-work", 100.0, NOW);
    seed_usage(&s, "htz", None, "acct-htz", 5.0, NOW);
    ready_host(&s, "htz");
    assert!(
        list_with(&s, false, NOW)
            .unwrap()
            .choices
            .iter()
            .any(|c| c.host_alias == "htz"),
        "a host with no session of Control's project is offered"
    );
    let store = Mutex::new(s);
    let exec = FakeExec::default();
    let _ = crate::service::operator_account::run_with(&store, &exec, &Mutex::new(None), NOW)
        .await
        .unwrap();
    assert_eq!(exec.calls.lock().unwrap()[0], "move mac -> htz ");
}

/// Review w01-6: a switch by hand is on the timeline, and starts the
/// automatic switch's count of failures over.
#[tokio::test]
async fn a_choice_by_hand_is_on_the_timeline_as_a_switch() {
    use crate::service::account_switch::{EVENT_SWITCHED, EVENT_SWITCH_FAILED};
    let (s, id) = fleet();
    s.insert_session_event(id, EVENT_SWITCH_FAILED, Some(r#"{"failures":4}"#))
        .unwrap();
    let store = Mutex::new(s);
    set_with(
        &store,
        &FakeExec::default(),
        "mac",
        Some("work"),
        false,
        NOW,
    )
    .await
    .unwrap();
    let s = store.lock().unwrap();
    let switched = s
        .newest_session_event_of(id, &[EVENT_SWITCHED])
        .unwrap()
        .expect("the choice is on Control's timeline");
    let detail = switched.detail.unwrap();
    assert!(detail.contains(r#""by":"person""#), "{detail}");
    assert!(detail.contains(r#""profile":"work""#), "{detail}");
}

/// Review w15-2: a pin on a host since filed under an org no longer picks
/// the login of a birth there.
#[test]
fn a_pin_on_a_host_an_org_took_is_not_a_births_login() {
    let (s, _) = fleet();
    seed_usage(&s, "mac", Some("home"), "acct-home", 1.0, NOW);
    s.set_setting(
        SETTING_OPERATOR_LOGIN,
        r#"{"host_alias":"mac","profile":"work"}"#,
    )
    .unwrap();
    let org = s.add_org("Acme", None, false).unwrap().id;
    s.set_host_org("mac", Some(org)).unwrap();
    let p = crate::service::operator_account::birth_profile(&s, "mac", NOW);
    assert_ne!(p.as_deref(), Some("work"));
}

#[tokio::test]
async fn a_pinned_control_is_not_switched_at_its_limit() {
    let (s, _) = fleet();
    s.set_setting(
        SETTING_OPERATOR_LOGIN,
        r#"{"host_alias":"mac","profile":null}"#,
    )
    .unwrap();
    let store = Mutex::new(s);
    let exec = FakeExec::default();
    let ran = crate::service::operator_account::run_with(&store, &exec, &Mutex::new(None), NOW)
        .await
        .unwrap();
    assert!(!ran);
    assert!(exec.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_spent_or_unknown_login_is_refused_and_nothing_is_stored() {
    let (s, _) = fleet();
    let store = Mutex::new(s);
    let exec = FakeExec::default();
    let e = set_with(&store, &exec, "mac", None, false, NOW)
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_INVALID_STATE, "{}", e.message);
    let e = set_with(&store, &exec, "ghost", None, false, NOW)
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_INVALID_STATE, "{}", e.message);
    assert!(exec.calls.lock().unwrap().is_empty());
    assert_eq!(pinned(&store.lock().unwrap()), None);
}

#[tokio::test]
async fn choosing_another_host_moves_control_and_auto_clears_the_choice() {
    let (s, id) = fleet();
    seed_usage(&s, "htz", None, "acct-htz", 5.0, NOW);
    ready_host(&s, "htz");
    // The row the move answers with: Control, now on htz.
    let row = SessionRow {
        host_alias: "htz".into(),
        ..s.get_session_by_id(id).unwrap().unwrap()
    };
    let store = Mutex::new(s);
    let exec = FakeExec {
        row: Mutex::new(Some(row)),
        ..Default::default()
    };
    let done = set_with(&store, &exec, "htz", Some(""), false, NOW)
        .await
        .unwrap();
    assert_eq!(done, Applied::Moved);
    assert_eq!(exec.calls.lock().unwrap()[0], "move mac -> htz ");
    assert_eq!(
        pinned(&store.lock().unwrap()).map(|p| (p.host_alias, p.profile)),
        Some(("htz".to_string(), None))
    );
    clear(&store).await.unwrap();
    assert_eq!(pinned(&store.lock().unwrap()), None);
}

/// Reviews w21-5, w26-3: Automatic waits for a choice being applied, so
/// the choice's late pin write cannot undo it.
#[tokio::test]
async fn automatic_waits_for_a_choice_in_flight() {
    let (s, _) = fleet();
    s.set_setting(
        SETTING_OPERATOR_LOGIN,
        r#"{"host_alias":"htz","profile":null}"#,
    )
    .unwrap();
    let store = std::sync::Arc::new(Mutex::new(s));
    let held = serial().lock().await;
    let task = tokio::spawn({
        let store = std::sync::Arc::clone(&store);
        async move { clear(&store).await.map(|_| ()) }
    });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(
        pinned(&store.lock().unwrap()).is_some(),
        "clear waits for the choice in flight"
    );
    drop(held);
    task.await.unwrap().unwrap();
    assert_eq!(pinned(&store.lock().unwrap()), None);
}

#[tokio::test]
async fn an_org_host_is_never_chosen() {
    let (s, _) = fleet();
    seed_usage(&s, "acme", None, "acct-acme", 5.0, NOW);
    ready_host(&s, "acme");
    let org = s.add_org("Acme", None, false).unwrap().id;
    s.conn_for_test()
        .execute("UPDATE hosts SET org_id = ?1 WHERE alias = 'acme'", [org])
        .unwrap();
    assert!(!list_with(&s, false, NOW)
        .unwrap()
        .choices
        .iter()
        .any(|c| c.host_alias == "acme"));
    let store = Mutex::new(s);
    let exec = FakeExec::default();
    let e = set_with(&store, &exec, "acme", None, false, NOW)
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_INVALID_STATE);
}

#[test]
fn a_birth_on_the_pinned_host_takes_the_pinned_login() {
    let (s, _) = fleet();
    seed_usage(&s, "mac", Some("home"), "acct-home", 1.0, NOW);
    s.set_setting(
        SETTING_OPERATOR_LOGIN,
        r#"{"host_alias":"mac","profile":"work"}"#,
    )
    .unwrap();
    // `birth_profile` reads the clock; the usage readings were seeded at
    // NOW, which only matters for freshness, so the pin is checked on the
    // ranking it gets.
    let p = crate::service::operator_account::birth_profile(&s, "mac", NOW);
    assert_eq!(p.as_deref(), Some("work"));
}

#[test]
fn a_garbled_pin_reads_as_automatic() {
    let s = Store::open_in_memory().unwrap();
    s.set_setting(SETTING_OPERATOR_LOGIN, "not json").unwrap();
    assert_eq!(pinned(&s), None);
    s.set_setting(SETTING_OPERATOR_LOGIN, r#"{"host_alias":"  "}"#)
        .unwrap();
    assert_eq!(pinned(&s), None);
}

/// The w12-3 leftover: a pin naming a removed login or host goes; one on
/// another login or host stays.
#[test]
fn a_pin_on_a_removed_login_or_host_is_forgotten() {
    let (s, _) = fleet();
    let pin = |p: &str| s.set_setting(SETTING_OPERATOR_LOGIN, p).unwrap();
    pin(r#"{"host_alias":"htz","profile":"work"}"#);
    forget_pin_on(&s, "htz", Some(Some("other")));
    forget_pin_on(&s, "mac", None);
    forget_pin_on(&s, "htz", Some(None));
    assert!(pinned(&s).is_some());
    forget_pin_on(&s, "htz", Some(Some("work")));
    assert_eq!(pinned(&s), None);
    pin(r#"{"host_alias":"htz","profile":null}"#);
    forget_pin_on(&s, "htz", None);
    assert_eq!(pinned(&s), None);
}

/// Review w41-4: a merge moves a pin on `from` to `into` (the same
/// machine); when `into` is in an org after the merge, the pin goes.
#[test]
fn a_merge_moves_the_pin_or_drops_it_on_an_org_host() {
    let (s, _) = fleet();
    s.upsert_host("mac-old").unwrap();
    let pin = |p: &str| s.set_setting(SETTING_OPERATOR_LOGIN, p).unwrap();
    pin(r#"{"host_alias":"mac-old","profile":"work"}"#);
    rehome_pin(&s, "mac-old", "mac");
    assert_eq!(
        pinned(&s),
        Some(PinnedLogin {
            host_alias: "mac".into(),
            profile: Some("work".into()),
        })
    );
    rehome_pin(&s, "elsewhere", "htz");
    assert_eq!(
        pinned(&s).unwrap().host_alias,
        "mac",
        "another host's merge"
    );

    let org = s.add_org("acme", None, false).unwrap();
    s.set_host_org("mac", Some(org.id)).unwrap();
    rehome_pin(&s, "mac-old", "mac");
    assert_eq!(pinned(&s), None, "into is an org's host now");
}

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
}

#[async_trait::async_trait]
impl SwitchExec for FakeExec {
    async fn restart(&self, host: &str, tmux: &str, profile: &str) -> Result<i64, IpcError> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("restart {host} {tmux} {profile}"));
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
    let row = s.get_session_by_id(id).unwrap().unwrap();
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
    clear(&store).unwrap();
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

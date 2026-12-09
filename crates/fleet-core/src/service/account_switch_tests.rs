//! Automatic account switching: who it applies to, which login it picks,
//! and what a run records. The switch itself is a fake; nothing reaches a
//! host.

use super::*;
use crate::service::account_limits::seed_usage;
use crate::store::Store;

const NOW: i64 = 1_000_000;

/// `mac` with its own login out of credit, `work` at 40% and `spare` at
/// 10%, the fleet switch on, and one idle Claude session on the own login,
/// owned by the personal owner. Returns the session id and the owner.
fn fleet() -> (Store, i64, i64) {
    let s = Store::open_in_memory().unwrap();
    seed_usage(&s, "mac", None, "acct-out", 100.0, NOW);
    seed_usage(&s, "mac", Some("work"), "acct-work", 40.0, NOW);
    seed_usage(&s, "mac", Some("spare"), "acct-spare", 10.0, NOW);
    reachable(&s, "mac");
    settings::set(&s, settings::ACCOUNTS_AUTO_SWITCH, "true").unwrap();
    let owner = s.mint_personal_owner().unwrap();
    let id = session(&s, "s1", "acct-out", Some(owner));
    (s, id, owner)
}

fn reachable(s: &Store, alias: &str) {
    s.conn_for_test()
        .execute(
            "UPDATE hosts SET reachable = 1, last_pinged_at = 1 WHERE alias = ?1",
            [alias],
        )
        .unwrap();
}

fn session(s: &Store, name: &str, account: &str, owner: Option<i64>) -> i64 {
    let id = s
        .upsert_session(name, "mac", None, None, 1, 1, "running", Some(account))
        .unwrap();
    s.conn_for_test()
        .execute(
            "UPDATE sessions SET owner_person_id = ?2, \
             visibility = CASE WHEN ?2 IS NULL THEN 'unclaimed' ELSE 'private' END, \
             claude_status = 'idle' WHERE id = ?1",
            rusqlite::params![id, owner],
        )
        .unwrap();
    id
}

fn plan_now(s: &Store) -> Vec<Planned> {
    plan(s, true, &Recent::default(), NOW).unwrap()
}

#[test]
fn a_paused_session_moves_to_the_login_with_the_most_headroom() {
    let (s, id, _) = fleet();
    let p = plan_now(&s);
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].session_id, id);
    assert_eq!(p[0].from_account, "acct-out");
    assert_eq!(p[0].target.profile.as_deref(), Some("spare"));
    assert_eq!(p[0].candidates.len(), 2, "work and spare both qualify");
}

#[test]
fn off_for_the_fleet_nothing_moves() {
    let (s, _, _) = fleet();
    settings::set(&s, settings::ACCOUNTS_AUTO_SWITCH, "false").unwrap();
    assert!(plan_now(&s).is_empty());
}

#[test]
fn a_paired_desktop_never_switches() {
    let (s, _, _) = fleet();
    s.set_setting(
        crate::service::decide::HUB_REMOTE_URL_KEY,
        "https://hub.example:7443",
    )
    .unwrap();
    assert!(plan_now(&s).is_empty());
}

#[test]
fn a_person_who_turned_it_off_keeps_their_session_where_it_is() {
    let (s, _, owner) = fleet();
    assert!(s.person_auto_switch(owner).unwrap(), "on by default");
    let ada = s.create_person("ada", None).unwrap().id;
    let hers = session(&s, "s2", "acct-out", Some(ada));
    s.set_person_auto_switch(ada, false).unwrap();
    let ids: Vec<i64> = plan_now(&s).iter().map(|p| p.session_id).collect();
    assert!(!ids.contains(&hers), "ada said no");
    assert_eq!(ids.len(), 1, "the owner's own still moves");
    s.set_person_auto_switch(owner, false).unwrap();
    assert!(plan_now(&s).is_empty());
}

#[test]
fn an_unclaimed_session_follows_the_owner() {
    let (s, owned, owner) = fleet();
    let unclaimed = session(&s, "s2", "acct-out", None);
    let ids: Vec<i64> = plan_now(&s).iter().map(|p| p.session_id).collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&owned) && ids.contains(&unclaimed));
    s.set_person_auto_switch(owner, false).unwrap();
    assert!(plan_now(&s).is_empty());
}

#[test]
fn only_a_session_paused_by_its_limit_moves() {
    let (s, id, _) = fleet();
    let set = |sql: &str| {
        s.conn_for_test()
            .execute(&format!("UPDATE sessions SET {sql} WHERE id = ?1"), [id])
            .unwrap();
    };
    set("claude_status = 'working'");
    assert!(plan_now(&s).is_empty(), "a working session is left alone");
    set("claude_status = 'idle', kind = 'shell'");
    assert!(plan_now(&s).is_empty(), "a shell has no login");
    set("kind = 'work', status = 'ghost'");
    assert!(plan_now(&s).is_empty(), "a ghost is not live");
    set("status = 'running', account_uuid = 'acct-work'");
    assert!(
        plan_now(&s).is_empty(),
        "an account with room is not paused"
    );
}

#[test]
fn with_no_login_under_the_line_the_session_waits_for_a_person() {
    let (s, _, _) = fleet();
    seed_usage(&s, "mac", Some("work"), "acct-work", 95.0, NOW);
    seed_usage(&s, "mac", Some("spare"), "acct-spare", 100.0, NOW);
    assert!(plan_now(&s).is_empty());
}

#[test]
fn a_second_login_on_the_same_account_is_no_way_out() {
    let (s, _, _) = fleet();
    seed_usage(&s, "mac", Some("work"), "acct-out", 100.0, NOW);
    seed_usage(&s, "mac", Some("spare"), "acct-out", 100.0, NOW);
    assert!(plan_now(&s).is_empty());
}

#[test]
fn a_session_tried_recently_is_left_alone() {
    let (s, id, _) = fleet();
    let tried = |at| Recent {
        sessions: HashMap::from([(id, at)]),
        ..Default::default()
    };
    let recent = tried(NOW - 60);
    assert!(plan(&s, true, &recent, NOW).unwrap().is_empty());
    let old = tried(NOW - RETRY_AFTER_SECS);
    assert_eq!(plan(&s, true, &old, NOW).unwrap().len(), 1);
}

fn sign_out(s: &Store, profiles: &[&str]) {
    let logins: Vec<crate::store::SignedOutLogin> = profiles
        .iter()
        .map(|p| crate::store::SignedOutLogin {
            profile: Some(p.to_string()),
            since: NOW,
            checked_at: NOW,
        })
        .collect();
    s.set_host_signed_out_logins("mac", &logins).unwrap();
}

#[test]
fn a_signed_out_login_is_no_way_out_whatever_its_last_reading() {
    let (s, _, _) = fleet();
    // `spare` read 10% before its login expired; the poll writes no reading
    // for a failed fetch, so that number stays the newest.
    sign_out(&s, &["spare"]);
    let p = plan_now(&s);
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].target.profile.as_deref(), Some("work"));
    assert_eq!(p[0].candidates.len(), 1);
    sign_out(&s, &["spare", "work"]);
    assert!(plan_now(&s).is_empty());
}

#[test]
fn control_is_left_to_its_own_failover() {
    let (s, _, _) = fleet();
    crate::service::operator::set_operator_ref(
        &s,
        &crate::service::operator::OperatorRef {
            host_alias: "mac".into(),
            tmux_name: "s1".into(),
        },
    )
    .unwrap();
    assert!(plan_now(&s).is_empty());
}

#[test]
fn a_dozen_sessions_on_a_spent_account_do_not_all_pile_onto_one_login() {
    let (s, _, owner) = fleet();
    for n in 2..=6 {
        session(&s, &format!("s{n}"), "acct-out", Some(owner));
    }
    let p = plan_now(&s);
    let mut targets: Vec<&str> = p.iter().map(|p| p.target.account_uuid.as_str()).collect();
    targets.sort();
    assert_eq!(
        targets,
        ["acct-spare", "acct-work"],
        "one per account per run"
    );
    // The next run, before either account has a reading newer than the
    // move: nobody else goes.
    let recent = Recent {
        sessions: p.iter().map(|p| (p.session_id, NOW)).collect(),
        targets: p
            .iter()
            .map(|p| (p.target.account_uuid.clone(), NOW))
            .collect(),
        ..Default::default()
    };
    assert!(plan(&s, true, &recent, NOW + 60).unwrap().is_empty());
    // A fresh reading of spare (now counting the session it took) opens
    // it to the next one.
    seed_usage(&s, "mac", Some("spare"), "acct-spare", 30.0, NOW + 300);
    let next = plan(&s, true, &recent, NOW + 360).unwrap();
    assert_eq!(next.len(), 1);
    assert_eq!(next[0].target.account_uuid, "acct-spare");
}

#[test]
fn a_login_whose_reading_went_stale_is_no_target() {
    let (s, _, _) = fleet();
    // spare's poll has been failing for two days; its 10% is that old,
    // past even an idle login's allowance.
    s.conn_for_test()
        .execute(
            "UPDATE account_usage_snapshots SET fetched_at = ?1 WHERE account_uuid = 'acct-spare'",
            [NOW - IDLE_TARGET_SECS - 86_400],
        )
        .unwrap();
    let p = plan_now(&s);
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].target.profile.as_deref(), Some("work"));
}

#[test]
fn an_idle_logins_old_reading_still_makes_it_a_target() {
    let (s, _, _) = fleet();
    // Nothing runs on spare: its access token lapsed overnight, so its
    // 10% is twenty hours old; work runs a session and read an hour ago.
    session(&s, "s2", "acct-work", None);
    s.conn_for_test()
        .execute(
            "UPDATE account_usage_snapshots SET fetched_at = ?1 WHERE account_uuid = 'acct-spare'",
            [NOW - 20 * 3600],
        )
        .unwrap();
    let p = plan_now(&s);
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].target.profile.as_deref(), Some("spare"));
}

/// Review w15-3: a shell pane on the spare login spends nothing on it, so
/// the login keeps the idle allowance for its old reading.
#[test]
fn a_shell_pane_does_not_make_a_spare_login_busy() {
    let (s, _, _) = fleet();
    session(&s, "s2", "acct-work", None);
    let sh = session(&s, "mac-sh", "acct-spare", None);
    s.conn_for_test()
        .execute(
            "UPDATE sessions SET kind = 'shell', agent = 'shell' WHERE id = ?1",
            [sh],
        )
        .unwrap();
    s.conn_for_test()
        .execute(
            "UPDATE account_usage_snapshots SET fetched_at = ?1 WHERE account_uuid = 'acct-spare'",
            [NOW - 9 * 3600],
        )
        .unwrap();
    let p = plan_now(&s);
    assert!(
        p.iter()
            .any(|x| x.target.profile.as_deref() == Some("spare")),
        "{p:?}"
    );
}

#[test]
fn a_busy_logins_old_reading_is_no_target() {
    let (s, _, _) = fleet();
    // A session runs on spare, so its two-hour-old 10% may be far behind.
    session(&s, "s2", "acct-spare", None);
    s.conn_for_test()
        .execute(
            "UPDATE account_usage_snapshots SET fetched_at = ?1 WHERE account_uuid = 'acct-spare'",
            [NOW - 2 * 3600],
        )
        .unwrap();
    let p = plan_now(&s);
    assert!(
        p.iter()
            .all(|x| x.target.profile.as_deref() != Some("spare")),
        "{p:?}"
    );
}

#[test]
fn an_unreachable_host_is_skipped() {
    let (s, _, _) = fleet();
    s.conn_for_test()
        .execute("UPDATE hosts SET reachable = 0 WHERE alias = 'mac'", [])
        .unwrap();
    assert!(plan_now(&s).is_empty());
}

#[test]
fn the_pick_is_the_least_used_and_the_hosts_own_wins_a_tie() {
    let l = |p: Option<&str>, u: f64| HostLogin {
        profile: p.map(str::to_string),
        account_uuid: p.unwrap_or("own").to_string(),
        used_pct: Some(u),
        read_at: None,
        signed_out: false,
        conflicted: false,
    };
    let c = [l(None, 20.0), l(Some("a"), 20.0), l(Some("b"), 30.0)];
    assert_eq!(pick(&c).unwrap().profile, None);
    let c = [l(None, 50.0), l(Some("a"), 20.0)];
    assert_eq!(pick(&c).unwrap().profile.as_deref(), Some("a"));
    assert!(pick(&[]).is_none());
}

/// Review w09-9: a login a conflict names is picked only when no other is
/// a candidate.
#[test]
fn a_conflicted_login_is_the_last_pick() {
    let l = |p: &str, u: f64, conflicted: bool| HostLogin {
        profile: Some(p.to_string()),
        account_uuid: p.to_string(),
        used_pct: Some(u),
        read_at: None,
        signed_out: false,
        conflicted,
    };
    let c = [
        l("copied", 5.0, true),
        l("b", 60.0, false),
        l("c", 70.0, false),
    ];
    assert_eq!(pick(&c).unwrap().profile.as_deref(), Some("b"));
    let c = [l("copied", 5.0, true), l("other", 2.0, true)];
    assert_eq!(pick(&c).unwrap().profile.as_deref(), Some("other"));
}

/// Review w10-5: a spent model window moves only the sessions launched on
/// that model, and only to a login whose window for it has room.
#[test]
fn a_spent_model_window_moves_only_the_sessions_on_that_model() {
    use crate::service::account_usage::{AccountUsage, Window};
    use crate::store::UsageSnapshotRow;
    let (s, id, _) = fleet();
    let w = |u: f64| {
        Some(Window {
            utilization: u,
            resets_at: Some(NOW + 3_600),
        })
    };
    let put = |uuid: &str, opus: f64| {
        s.insert_usage_snapshot(&UsageSnapshotRow {
            account_uuid: uuid.into(),
            fetched_at: NOW - 30,
            usage: AccountUsage {
                five_hour: w(if uuid == "acct-spare" { 10.0 } else { 40.0 }),
                seven_day: w(if uuid == "acct-spare" { 10.0 } else { 40.0 }),
                seven_day_opus: w(opus),
                seven_day_sonnet: None,
            },
            subscription: None,
            source_host: None,
        })
        .unwrap();
    };
    // The session's account has room overall but its Opus week is spent;
    // so is spare's.
    put("acct-out", 100.0);
    put("acct-spare", 100.0);
    put("acct-work", 30.0);
    assert!(plan_now(&s).is_empty(), "a default-model session stays");
    s.set_session_launch_model(id, Some("sonnet")).unwrap();
    assert!(plan_now(&s).is_empty(), "a Sonnet session stays");
    s.set_session_launch_model(id, Some("opus")).unwrap();
    let p = plan_now(&s);
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].target.profile.as_deref(), Some("work"));
}

#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<(String, String, String)>>,
    fail: bool,
    /// Fails with `E_CONFLICT`: someone else is relaunching the pane.
    conflict: bool,
}

#[async_trait::async_trait]
impl Switcher for Fake {
    async fn switch(&self, host: &str, name: &str, profile: &str) -> Result<(), IpcError> {
        self.calls
            .lock()
            .unwrap()
            .push((host.into(), name.into(), profile.into()));
        if self.conflict {
            Err(IpcError::new(
                crate::ipc_error::codes::E_CONFLICT,
                "already being restarted",
            ))
        } else if self.fail {
            Err(IpcError::new(
                crate::ipc_error::codes::E_SSH,
                "host went away",
            ))
        } else {
            Ok(())
        }
    }
}

fn events(s: &Store, id: i64) -> Vec<(String, String)> {
    let mut st = s
        .conn_for_test()
        .prepare("SELECT kind, detail FROM session_events WHERE session_id = ?1 ORDER BY id")
        .unwrap();
    st.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[tokio::test]
async fn a_run_switches_records_and_does_not_try_again_at_once() {
    let (s, id, _) = fleet();
    let store = Arc::new(Mutex::new(s));
    let fake = Fake::default();
    let recent = Mutex::new(Recent::default());
    let r = run_with(&store, &fake, None, &recent, true, NOW)
        .await
        .unwrap();
    assert_eq!(
        r,
        RunReport {
            switched: 1,
            failed: 0
        }
    );
    assert_eq!(
        fake.calls.lock().unwrap().as_slice(),
        [("mac".to_string(), "s1".to_string(), "spare".to_string())]
    );
    let ev = events(&store.lock().unwrap(), id);
    let (kind, detail) = ev.last().unwrap();
    assert_eq!(kind, EVENT_SWITCHED);
    let d: serde_json::Value = serde_json::from_str(detail).unwrap();
    assert_eq!(d["from_account"], "acct-out");
    assert_eq!(d["to_account"], "acct-spare");
    assert_eq!(d["profile"], "spare");
    // The fake did not drop the row's account, so the row still reads
    // paused: the retry window keeps the next run from trying again.
    let again = run_with(&store, &fake, None, &recent, true, NOW + 60)
        .await
        .unwrap();
    assert_eq!(again, RunReport::default());
    assert_eq!(fake.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_failed_switch_is_recorded_with_its_code() {
    let (s, id, _) = fleet();
    let store = Arc::new(Mutex::new(s));
    let fake = Fake {
        fail: true,
        ..Default::default()
    };
    let recent = Mutex::new(Recent::default());
    let r = run_with(&store, &fake, None, &recent, true, NOW)
        .await
        .unwrap();
    assert_eq!(
        r,
        RunReport {
            switched: 0,
            failed: 1
        }
    );
    let ev = events(&store.lock().unwrap(), id);
    let (kind, detail) = ev.last().unwrap();
    assert_eq!(kind, EVENT_SWITCH_FAILED);
    assert!(detail.contains(crate::ipc_error::codes::E_SSH), "{detail}");
    // w06-5: which try it was and when the next comes.
    let d: serde_json::Value = serde_json::from_str(detail).unwrap();
    assert_eq!(d["failures"], 1);
    assert_eq!(d["next_try_at"], NOW + RETRY_AFTER_SECS);
}

/// Review w83-3: a person's own Switch now holds the pane. The overlapping
/// automatic run records nothing, backs nothing off, and tries again next
/// run.
#[tokio::test]
async fn a_switch_someone_else_is_relaunching_is_no_failure() {
    let (s, id, _) = fleet();
    let store = Arc::new(Mutex::new(s));
    let fake = Fake {
        conflict: true,
        ..Default::default()
    };
    let recent = Mutex::new(Recent::default());
    let r = run_with(&store, &fake, None, &recent, true, NOW)
        .await
        .unwrap();
    assert_eq!(r, RunReport::default());
    let ev = events(&store.lock().unwrap(), id);
    assert!(
        !ev.iter()
            .any(|(k, _)| k == EVENT_SWITCH_FAILED || k == EVENT_SWITCHED),
        "{ev:?}"
    );
    {
        let r = recent.lock().unwrap();
        assert!(r.sessions.is_empty() && r.targets.is_empty() && r.failures.is_empty());
    }
    run_with(&store, &fake, None, &recent, true, NOW + 60)
        .await
        .unwrap();
    assert_eq!(fake.calls.lock().unwrap().len(), 2, "planned afresh");
}

/// Insert an event on `id` stamped `at` (the store stamps the real clock).
fn event_at(s: &Store, id: i64, kind: &str, at: i64) {
    s.insert_session_event(id, kind, None).unwrap();
    s.conn_for_test()
        .execute(
            "UPDATE session_events SET at = ?2 WHERE id = (SELECT MAX(id) FROM session_events WHERE session_id = ?1)",
            rusqlite::params![id, at],
        )
        .unwrap();
}

/// w06-4: a hub restart reads the backoff back from the timeline instead
/// of retrying every backed-off session at once.
#[test]
fn the_backoff_is_read_back_from_the_timeline_once() {
    let (s, id, _) = fleet();
    event_at(&s, id, EVENT_SWITCH_FAILED, NOW - 2 * MAX_RETRY_AFTER_SECS);
    event_at(&s, id, EVENT_SWITCHED, NOW - 10_000);
    event_at(&s, id, EVENT_SWITCH_FAILED, NOW - 5_000);
    event_at(&s, id, EVENT_SWITCH_FAILED, NOW - 1_000);
    let mut r = Recent::default();
    r.seed(&s, NOW).unwrap();
    assert_eq!(r.sessions.get(&id), Some(&(NOW - 1_000)));
    assert_eq!(
        r.failures.get(&id),
        Some(&2),
        "two in a row since the last switch"
    );
    assert_eq!(r.retry_after(id), 2 * RETRY_AFTER_SECS);
    assert!(plan(&s, true, &r, NOW).unwrap().is_empty());
    // Once per process: a later event is this process's own to count.
    event_at(&s, id, EVENT_SWITCH_FAILED, NOW - 500);
    r.seed(&s, NOW).unwrap();
    assert_eq!(r.failures.get(&id), Some(&2));
}

/// Review w07-3: at the daily cap the count of failures in a row outlives
/// the wait. A run right after the 24 h with no target to offer used to
/// drop it, and a restart counted only the rows of the last 24 h: the next
/// failure was "the first" again, tried every half hour.
#[tokio::test]
async fn the_failure_count_outlives_the_daily_cap() {
    let (s, id, _) = fleet();
    // A restart: the newest failure says it was the seventh in a row (one
    // row in the window; counting rows would say the first).
    s.insert_session_event(id, EVENT_SWITCH_FAILED, Some(r#"{"failures":7}"#))
        .unwrap();
    s.conn_for_test()
        .execute(
            "UPDATE session_events SET at = ?2 WHERE id = (SELECT MAX(id) FROM session_events WHERE session_id = ?1)",
            rusqlite::params![id, NOW - 100],
        )
        .unwrap();
    let mut r = Recent::default();
    r.seed(&s, NOW).unwrap();
    assert_eq!(r.failures.get(&id), Some(&7));
    assert_eq!(r.retry_after(id), MAX_RETRY_AFTER_SECS);
    // A run just past the 24 h wait, on day-old readings (no target):
    // nothing is tried, and the count is still there for the next failure.
    // (The try is remembered `FAILED_KEPT_SECS`, two days.)
    let store = Arc::new(Mutex::new(s));
    let recent = Mutex::new(r);
    let at = NOW + MAX_RETRY_AFTER_SECS;
    let report = run_with(&store, &Fake::default(), None, &recent, true, at)
        .await
        .unwrap();
    assert_eq!(report, RunReport::default());
    let r = recent.lock().unwrap();
    assert_eq!(r.failures.get(&id), Some(&7));
    assert_eq!(r.retry_after(id), MAX_RETRY_AFTER_SECS);
}

/// w06-3: a repaired workspace ends the backoff its failures set.
#[tokio::test]
async fn a_repair_after_failed_switches_ends_the_backoff() {
    let (s, id, _) = fleet();
    let store = Arc::new(Mutex::new(s));
    let working = Fake::default();
    let backed_off = Recent {
        sessions: HashMap::from([(id, NOW - 3_600)]),
        failures: HashMap::from([(id, 5)]),
        seeded: true,
        ..Default::default()
    };
    let recent = Mutex::new(backed_off.clone());
    let r = run_with(&store, &working, None, &recent, true, NOW)
        .await
        .unwrap();
    assert_eq!(r, RunReport::default(), "eight hours' wait, one gone");
    event_at(
        &store.lock().unwrap(),
        id,
        crate::service::repair::EVENT_REPAIRED,
        NOW - 60,
    );
    let r = run_with(&store, &working, None, &recent, true, NOW)
        .await
        .unwrap();
    assert_eq!(r.switched, 1);
    assert!(recent.lock().unwrap().failures.is_empty());
}

/// A switch that keeps failing is tried less and less often: half an hour
/// after the first failure, then an hour, two, and so on up to a day. It
/// used to be every half hour for as long as the session stayed paused,
/// which for a failure only a person can clear was 21 tries in ten hours.
/// A switch that goes through starts the count over.
#[tokio::test]
async fn a_switch_that_keeps_failing_is_tried_less_often() {
    let (s, id, _) = fleet();
    let store = Arc::new(Mutex::new(s));
    let failing = Fake {
        fail: true,
        ..Default::default()
    };
    let recent = Mutex::new(Recent::default());
    // A run at `at`, on readings taken then (an old one is no target).
    async fn run_at(
        store: &Arc<Mutex<Store>>,
        fake: &Fake,
        recent: &Mutex<Recent>,
        at: i64,
    ) -> RunReport {
        {
            let s = store.lock().unwrap();
            seed_usage(&s, "mac", None, "acct-out", 100.0, at);
            seed_usage(&s, "mac", Some("work"), "acct-work", 40.0, at);
            seed_usage(&s, "mac", Some("spare"), "acct-spare", 10.0, at);
        }
        run_with(store, fake, None, recent, true, at).await.unwrap()
    }
    let tried = |r: RunReport| r.switched + r.failed;
    let half_hour = RETRY_AFTER_SECS;

    // The first failure waits the plain half hour, as before.
    let mut at = NOW;
    assert_eq!(tried(run_at(&store, &failing, &recent, at).await), 1);
    assert_eq!(
        tried(run_at(&store, &failing, &recent, at + half_hour - 60).await),
        0
    );
    at += half_hour;
    assert_eq!(tried(run_at(&store, &failing, &recent, at).await), 1);
    // The second in a row waits an hour: half an hour later nothing is tried.
    assert_eq!(
        tried(run_at(&store, &failing, &recent, at + half_hour).await),
        0
    );
    at += 2 * half_hour;
    assert_eq!(tried(run_at(&store, &failing, &recent, at).await), 1);
    // The third waits two hours.
    assert_eq!(
        tried(run_at(&store, &failing, &recent, at + 2 * half_hour).await),
        0
    );
    assert_eq!(failing.calls.lock().unwrap().len(), 3);
    assert_eq!(recent.lock().unwrap().retry_after(id), 4 * half_hour);

    // However often it fails, a day is the longest wait.
    let many = Recent {
        failures: HashMap::from([(id, 40)]),
        ..Default::default()
    };
    assert_eq!(many.retry_after(id), MAX_RETRY_AFTER_SECS);
    assert_eq!(Recent::default().retry_after(id), RETRY_AFTER_SECS);

    // A switch that goes through starts over.
    at += 4 * half_hour;
    let working = Fake::default();
    let r = run_at(&store, &working, &recent, at).await;
    assert_eq!((r.switched, r.failed), (1, 0));
    let r = recent.lock().unwrap();
    assert!(r.failures.is_empty());
    assert_eq!(r.retry_after(id), RETRY_AFTER_SECS);
}

#[tokio::test]
async fn pause_all_stops_the_account_switch() {
    let (s, _, _) = fleet();
    settings::set(&s, settings::AUTOMATION_PAUSED, "true").unwrap();
    let store = Arc::new(Mutex::new(s));
    let ssh = Arc::new(SshClient::new());
    assert!(!maybe_run(&store, &ssh), "paused: the pass does not start");
}

#[test]
fn a_person_reads_and_sets_their_own_answer() {
    let (s, _, owner) = fleet();
    let read = AutoSwitchArgs::default();
    assert_eq!(
        my_auto_switch(&s, Some(owner), &read).unwrap(),
        AutoSwitchView {
            enabled: true,
            continue_after: false,
            fleet_enabled: true
        }
    );
    let off = AutoSwitchArgs {
        enabled: Some(false),
        continue_after: Some(true),
    };
    let v = my_auto_switch(&s, Some(owner), &off).unwrap();
    assert!(!v.enabled && v.continue_after);
    assert!(!s.person_auto_switch(owner).unwrap());
    let err = my_auto_switch(&s, None, &read).unwrap_err();
    assert_eq!(err.code, crate::ipc_error::codes::E_FORBIDDEN);
    assert_eq!(
        my_auto_switch(&s, Some(9_999), &read).unwrap_err().code,
        crate::ipc_error::codes::E_NOTFOUND
    );
}

fn turn_end(s: &Store, id: i64, kind: &str, detail: &str) {
    s.insert_session_event(id, kind, Some(detail)).unwrap();
}

fn queued(s: &Store, id: i64) -> Vec<(String, Option<i64>)> {
    let mut st = s
        .conn_for_test()
        .prepare("SELECT body, not_before FROM deferred_prompts WHERE session_id = ?1 ORDER BY id")
        .unwrap();
    st.query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn only_a_turn_the_limit_cut_off_is_told_to_carry_on() {
    assert!(cut_off_by_limit(
        "stop_failure",
        Some("rate_limit: 429 Too Many Requests")
    ));
    assert!(cut_off_by_limit("stop_failure", Some("rate_limit")));
    assert!(!cut_off_by_limit("stop_failure", Some("auth (401)")));
    assert!(!cut_off_by_limit("turn_done", Some("rate_limit")));
    let (s, id, owner) = fleet();
    turn_end(&s, id, "stop_failure", "rate_limit: 429");
    assert!(!plan_now(&s)[0].continue_after, "off until the person asks");
    s.set_person_auto_switch_continue(owner, true).unwrap();
    assert!(plan_now(&s)[0].continue_after);
    turn_end(&s, id, "turn_done", "");
    assert!(
        !plan_now(&s)[0].continue_after,
        "a finished turn is only resumed"
    );
}

#[tokio::test]
async fn a_switch_queues_continue_for_a_turn_the_limit_cut_off() {
    let (s, id, owner) = fleet();
    s.set_person_auto_switch_continue(owner, true).unwrap();
    turn_end(&s, id, "stop_failure", "rate_limit: 429");
    let store = Arc::new(Mutex::new(s));
    let recent = Mutex::new(Recent::default());
    run_with(&store, &Fake::default(), None, &recent, true, NOW)
        .await
        .unwrap();
    let s = store.lock().unwrap();
    assert_eq!(
        queued(&s, id),
        [(CONTINUE_PROMPT.to_string(), Some(NOW + CONTINUE_AFTER_SECS))]
    );
    let ev = events(&s, id);
    let d: serde_json::Value = serde_json::from_str(&ev.last().unwrap().1).unwrap();
    assert_eq!(d["continue"], true);
}

/// Review w07-4: two switches with no turn between them (the first
/// Continue is still held) leave one prompt waiting, not two.
#[test]
fn a_second_switch_before_a_turn_queues_no_second_continue() {
    let (s, id, _) = fleet();
    let store = Mutex::new(s);
    queue_continue(&store, id, NOW);
    queue_continue(&store, id, NOW + 1_800);
    let s = store.lock().unwrap();
    assert_eq!(
        queued(&s, id),
        [(CONTINUE_PROMPT.to_string(), Some(NOW + CONTINUE_AFTER_SECS))]
    );
    // Once that one was typed, a later cut-off turn gets its own.
    let first = s.list_deferred_prompts(Some(id)).unwrap()[0].id;
    assert!(s.claim_deferred_prompt(first, NOW + 2_000).unwrap());
    drop(s);
    queue_continue(&store, id, NOW + 4_000);
    assert_eq!(queued(&store.lock().unwrap(), id).len(), 2);
}

#[tokio::test]
async fn a_failed_switch_queues_nothing() {
    let (s, id, owner) = fleet();
    s.set_person_auto_switch_continue(owner, true).unwrap();
    turn_end(&s, id, "stop_failure", "rate_limit: 429");
    let store = Arc::new(Mutex::new(s));
    let fake = Fake {
        fail: true,
        ..Default::default()
    };
    run_with(
        &store,
        &fake,
        None,
        &Mutex::new(Recent::default()),
        true,
        NOW,
    )
    .await
    .unwrap();
    assert!(queued(&store.lock().unwrap(), id).is_empty());
}

#[test]
fn a_session_waiting_on_a_dialog_or_stuck_is_never_restarted() {
    let (s, id, _) = fleet();
    let set = |sql: &str| {
        s.conn_for_test()
            .execute(&format!("UPDATE sessions SET {sql} WHERE id = ?1"), [id])
            .unwrap();
    };
    set("claude_status = 'blocked'");
    assert!(plan_now(&s).is_empty(), "a permission prompt would be lost");
    set("claude_status = 'idle', stuck_kind = 'auth_menu'");
    assert!(plan_now(&s).is_empty(), "stuck is a person's");
    set("stuck_kind = NULL");
    assert_eq!(plan_now(&s).len(), 1);
}

#[test]
fn early_an_idle_session_moves_past_the_line_not_only_at_the_limit() {
    let (s, id, _) = fleet();
    seed_usage(&s, "mac", None, "acct-out", 93.0, NOW);
    assert!(plan_now(&s).is_empty(), "93% is not out");
    settings::set(&s, settings::ACCOUNTS_AUTO_SWITCH_EARLY, "true").unwrap();
    let p = plan_now(&s);
    assert_eq!(p.len(), 1, "past accounts.pause_at (90)");
    assert_eq!(p[0].target.profile.as_deref(), Some("spare"));
    s.conn_for_test()
        .execute(
            "UPDATE sessions SET claude_status = 'working' WHERE id = ?1",
            [id],
        )
        .unwrap();
    assert!(plan_now(&s).is_empty(), "a working session is never moved");
    seed_usage(&s, "mac", None, "acct-out", 80.0, NOW);
    s.conn_for_test()
        .execute(
            "UPDATE sessions SET claude_status = 'idle' WHERE id = ?1",
            [id],
        )
        .unwrap();
    assert!(plan_now(&s).is_empty(), "under the line");
}

/// Control review F8, from the real hook path: a quota notification
/// (`quota_auto_resume_disabled`, `quota_auto_resume_stale`) marks the row
/// blocked (`hooks::notification_effect`), and a session parked at its limit
/// that way must still move. A permission dialog stays put.
#[test]
fn a_session_parked_by_a_quota_notification_still_moves() {
    for kind in ["quota_auto_resume_disabled", "quota_auto_resume_stale"] {
        let (s, id, _) = fleet();
        let (status, stuck) = crate::service::hooks::notification_effect(kind).unwrap();
        s.record_notification_hook_for_row(id, status, stuck)
            .unwrap();
        s.insert_session_event(id, "notification", Some(kind))
            .unwrap();
        let row = s.get_session_by_id(id).unwrap().unwrap();
        assert_eq!(row.claude_status.as_deref(), Some("blocked"), "{kind}");
        let p = plan_now(&s);
        assert_eq!(p.len(), 1, "{kind}: a quota-parked session is switched");
        assert_eq!(p[0].session_id, id);
    }
    // Review w83-2: the parked turn has not ended (the newest turn end is
    // an earlier `turn_done`), and the restart discards it: told to go on.
    let (s, id, owner) = fleet();
    s.set_person_auto_switch_continue(owner, true).unwrap();
    turn_end(&s, id, "turn_done", "");
    let (status, stuck) =
        crate::service::hooks::notification_effect("quota_auto_resume_disabled").unwrap();
    s.record_notification_hook_for_row(id, status, stuck)
        .unwrap();
    s.insert_session_event(id, "notification", Some("quota_auto_resume_disabled"))
        .unwrap();
    assert!(plan_now(&s)[0].continue_after);
    let (s, id, _) = fleet();
    let (status, stuck) = crate::service::hooks::notification_effect("permission_prompt").unwrap();
    s.record_notification_hook_for_row(id, status, stuck)
        .unwrap();
    s.insert_session_event(id, "notification", Some("permission_prompt"))
        .unwrap();
    assert!(plan_now(&s).is_empty(), "a permission dialog would be lost");
    // A dialog raised after the quota note is the newer word.
    let (s, id, _) = fleet();
    for kind in ["quota_auto_resume_disabled", "permission_prompt"] {
        let (status, stuck) = crate::service::hooks::notification_effect(kind).unwrap();
        s.record_notification_hook_for_row(id, status, stuck)
            .unwrap();
        s.insert_session_event(id, "notification", Some(kind))
            .unwrap();
    }
    assert!(plan_now(&s).is_empty());
}

/// `fleet()` with nothing at a limit, and `s1` on the `work` profile.
fn on_work_nothing_spent() -> (Store, i64) {
    let (s, id, _) = fleet();
    seed_usage(&s, "mac", None, "acct-out", 20.0, NOW);
    s.conn_for_test()
        .execute(
            "UPDATE sessions SET claude_profile = 'work', account_uuid = 'acct-work' WHERE id = ?1",
            [id],
        )
        .unwrap();
    (s, id)
}

#[test]
fn a_session_whose_login_is_signed_out_moves_off_it() {
    let (s, id) = on_work_nothing_spent();
    assert!(plan_now(&s).is_empty(), "nothing spent, nothing signed out");
    sign_out(&s, &["work"]);
    let p = plan_now(&s);
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].session_id, id);
    assert_eq!(p[0].reason, Reason::SignedOut);
    assert_eq!(p[0].from_account, "acct-work");
    assert_eq!(
        p[0].target.profile.as_deref(),
        Some("spare"),
        "the least used"
    );
    assert!(
        p[0].candidates
            .iter()
            .all(|l| l.profile.as_deref() != Some("work")),
        "never back onto the signed-out login"
    );
    assert!(detail(&p[0], None, None).contains("\"reason\":\"signed_out\""));
}

#[test]
fn off_a_signed_out_login_its_own_account_is_a_way_out() {
    let (s, _) = on_work_nothing_spent();
    // A setup token of the same account beside the expired `/login` (a
    // token, not a second `/login`: no login conflict, review w09-9).
    seed_usage(&s, "mac", Some("tok"), "acct-work", 5.0, NOW);
    let mut profiles = s
        .get_host_row("mac")
        .unwrap()
        .unwrap()
        .claude_profiles
        .unwrap();
    for p in &mut profiles {
        if p.name == "tok" {
            p.credential = Some(crate::service::add_account::SETUP_TOKEN_CREDENTIAL.into());
        }
    }
    s.set_host_profiles("mac", &profiles).unwrap();
    sign_out(&s, &["work"]);
    let p = plan_now(&s);
    assert_eq!(p[0].target.profile.as_deref(), Some("tok"));
    // At the limit, though, a second login of the account is no way out.
    seed_usage(&s, "mac", Some("work"), "acct-work", 100.0, NOW);
    seed_usage(&s, "mac", Some("tok"), "acct-work", 100.0, NOW);
    s.set_host_signed_out_logins("mac", &[]).unwrap();
    let p = plan_now(&s);
    assert_eq!(p[0].reason, Reason::Limit);
    assert!(p[0]
        .candidates
        .iter()
        .all(|l| l.account_uuid != "acct-work"));
}

/// w10-2 / w11-4: the setup token is never a usage source and the expired
/// `/login` was the account's only one, so the account's newest reading is
/// hours old. Its sessions still get out onto the token, every one of them
/// (no new reading ever comes to open the next wave).
#[test]
fn off_a_signed_out_login_a_setup_token_of_its_account_needs_no_new_reading() {
    let (s, id) = on_work_nothing_spent();
    let owner = s.personal_owner_id().unwrap();
    let second = session(&s, "s2", "acct-work", owner);
    s.conn_for_test()
        .execute(
            "UPDATE sessions SET claude_profile = 'work', account_uuid = 'acct-work' WHERE id = ?1",
            [second],
        )
        .unwrap();
    s.conn_for_test()
        .execute(
            "DELETE FROM account_usage_snapshots WHERE account_uuid = 'acct-work'",
            [],
        )
        .unwrap();
    // The last reading, from the `/login`, eight hours before it expired.
    seed_usage(&s, "mac", Some("work"), "acct-work", 30.0, NOW - 8 * 3600);
    let mut profiles = s
        .get_host_row("mac")
        .unwrap()
        .unwrap()
        .claude_profiles
        .unwrap();
    profiles.push(crate::store::HostProfileRow {
        name: "tok".into(),
        account_uuid: Some("acct-work".into()),
        email: None,
        credential: Some(crate::service::add_account::SETUP_TOKEN_CREDENTIAL.into()),
    });
    s.set_host_profiles("mac", &profiles).unwrap();
    // `spare` and the own login are spent, so only the token is a way out.
    seed_usage(&s, "mac", Some("spare"), "acct-spare", 100.0, NOW);
    seed_usage(&s, "mac", None, "acct-out", 100.0, NOW);
    sign_out(&s, &["work"]);

    let p = plan_now(&s);
    assert_eq!(p.len(), 1, "one per account per run");
    assert_eq!(p[0].session_id, id);
    assert_eq!(p[0].target.profile.as_deref(), Some("tok"));
    // The next run takes the other session, with no newer reading.
    let recent = Recent {
        sessions: HashMap::from([(id, NOW)]),
        targets: HashMap::from([("acct-work".to_string(), NOW)]),
        ..Default::default()
    };
    let p = plan(&s, true, &recent, NOW + 60).unwrap();
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].session_id, second);
    assert_eq!(p[0].target.profile.as_deref(), Some("tok"));

    // A `tok` that is a `/login` of its own reads usage: the wave rule holds
    // for it, and no reading newer than the last move has come.
    let mut profiles = s
        .get_host_row("mac")
        .unwrap()
        .unwrap()
        .claude_profiles
        .unwrap();
    for p in profiles.iter_mut() {
        p.credential = None;
    }
    s.set_host_profiles("mac", &profiles).unwrap();
    assert!(plan(&s, true, &recent, NOW + 60).unwrap().is_empty());
}

#[test]
fn a_working_session_on_a_signed_out_login_is_left_alone() {
    let (s, _) = on_work_nothing_spent();
    sign_out(&s, &["work"]);
    s.conn_for_test()
        .execute("UPDATE sessions SET claude_status = 'working'", [])
        .unwrap();
    assert!(plan_now(&s).is_empty());
    // Another login being signed out is no reason to move this one.
    s.conn_for_test()
        .execute("UPDATE sessions SET claude_status = 'idle'", [])
        .unwrap();
    sign_out(&s, &["spare"]);
    assert!(plan_now(&s).is_empty());
}

#[test]
fn an_auth_failure_is_what_cuts_a_turn_off_a_signed_out_login() {
    assert!(cut_off_by_sign_out("stop_failure", Some("auth (401)")));
    assert!(!cut_off_by_sign_out("stop_failure", Some("rate_limit")));
    assert!(!cut_off_by_sign_out("turn_done", Some("auth")));
}

/// A switcher that starts a turn in every other session on its first
/// call, as a person typing into a paused row while the run works through
/// its plan.
struct StartsATurn {
    store: Arc<Mutex<Store>>,
    calls: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl Switcher for StartsATurn {
    async fn switch(&self, _host: &str, name: &str, _profile: &str) -> Result<(), IpcError> {
        let mut calls = self.calls.lock().unwrap();
        if calls.is_empty() {
            self.store
                .lock()
                .unwrap()
                .conn_for_test()
                .execute(
                    "UPDATE sessions SET claude_status = 'working' WHERE tmux_name != ?1",
                    [name],
                )
                .unwrap();
        }
        calls.push(name.into());
        Ok(())
    }
}

/// Review w10-3: a planned switch is checked again right before its
/// restart, so a session that started working since the plan is left
/// alone and nothing is recorded for it.
#[tokio::test]
async fn a_session_that_started_working_since_the_plan_is_not_switched() {
    let (s, first, owner) = fleet();
    let second = session(&s, "s2", "acct-out", Some(owner));
    assert_eq!(plan_now(&s).len(), 2, "both planned");
    let store = Arc::new(Mutex::new(s));
    let switcher = StartsATurn {
        store: store.clone(),
        calls: Mutex::new(Vec::new()),
    };
    let recent = Mutex::new(Recent::default());
    let r = run_with(&store, &switcher, None, &recent, true, NOW)
        .await
        .unwrap();
    assert_eq!(
        r,
        RunReport {
            switched: 1,
            failed: 0
        }
    );
    let calls = switcher.calls.lock().unwrap().clone();
    assert_eq!(calls.len(), 1, "{calls:?}");
    let (moved, left) = if calls[0] == "s1" {
        (first, second)
    } else {
        (second, first)
    };
    let s = store.lock().unwrap();
    assert_eq!(events(&s, moved).last().unwrap().0, EVENT_SWITCHED);
    assert!(
        events(&s, left)
            .iter()
            .all(|(k, _)| k != EVENT_SWITCHED && k != EVENT_SWITCH_FAILED),
        "nothing recorded for the session left alone"
    );
    assert!(
        !recent.lock().unwrap().sessions.contains_key(&left),
        "not counted as tried"
    );
}

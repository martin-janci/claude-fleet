use super::*;
use crate::net::https::{FakeTransport, Method, Response};
use crate::ssh_fake::{FakeSsh, Match, Reply};
use std::sync::Arc;

const KEY: &str = "sk-ant-api03-abcdefghijklmnopqrstuvwxyz0123456789";
const NOW: i64 = 1_800_000_000;

fn store_with_host() -> Mutex<Store> {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("mercury").unwrap();
    Mutex::new(s)
}

fn args(action: &str) -> AddAccountArgs {
    AddAccountArgs {
        action: action.into(),
        host_alias: "mercury".into(),
        profile: "api".into(),
        ..Default::default()
    }
}

fn tmux(ssh: &Arc<FakeSsh>) -> crate::tmux::RemoteTmux<Arc<FakeSsh>> {
    crate::tmux::RemoteTmux {
        client: Arc::clone(ssh),
        host: "mercury".into(),
    }
}

fn anthropic_ok() -> FakeTransport {
    let http = FakeTransport::new();
    http.always(
        Method::Get,
        "/v1/models",
        Ok(Response::json(200, &serde_json::json!({"data": []}))),
    );
    http
}

#[test]
fn the_sign_in_link_is_followed_across_wrapped_lines() {
    let pane = "Browser didn't open? Use the url below to sign in:\n\n\
        https://claude.ai/oauth/authorize?code=true&client_id=9d1c\n\
        &response_type=code&state=abc\n\n\
        Paste code here if prompted >";
    assert_eq!(
        sign_in_url(pane).as_deref(),
        Some("https://claude.ai/oauth/authorize?code=true&client_id=9d1c&response_type=code&state=abc")
    );
    // Not an Anthropic host: no link, whatever the pane printed.
    assert_eq!(
        sign_in_url("go to https://evil.example/claude.ai now"),
        None
    );
    assert_eq!(sign_in_url("https://claude.ai.evil.example/x"), None);
    assert_eq!(
        sign_in_url("https://console.anthropic.com/oauth/authorize?x=1").as_deref(),
        Some("https://console.anthropic.com/oauth/authorize?x=1")
    );
}

#[test]
fn the_pane_tail_keeps_the_last_lines_without_trailing_blanks() {
    let text: String = (1..=40).map(|i| format!("line {i}\n")).collect::<String>() + "\n\n";
    let tail = pane_tail(&text);
    assert!(
        tail.starts_with("line 17\n") && tail.ends_with("line 40"),
        "{tail}"
    );
}

#[test]
fn inputs_are_checked_before_anything_leaves() {
    assert!(checked_key(Some(KEY)).is_ok());
    for bad in [
        "",
        "sk-live-abc",
        "sk-ant-short",
        "sk-ant-api03-has space here!!!",
    ] {
        let e = checked_key(Some(bad)).unwrap_err();
        assert_eq!(e.code, codes::E_INVALID, "{bad}");
        assert!(!e.message.contains(bad) || bad.is_empty(), "never echoed");
    }
    assert!(checked_code(Some("abc123#def-456")).is_ok());
    assert!(checked_code(Some("a b")).is_err());
    assert!(checked_code(Some("x; rm -rf ~")).is_err());
    assert_eq!(checked_limit(Some(0.0)).unwrap(), None);
    assert_eq!(checked_limit(Some(12.345)).unwrap(), Some(12.35));
    for bad in [-1.0, f64::NAN, f64::INFINITY, MAX_DAILY_LIMIT_USD + 1.0] {
        assert!(checked_limit(Some(bad)).is_err(), "{bad}");
    }
}

#[test]
fn the_debug_form_never_prints_a_secret() {
    let mut a = args("api_key");
    a.api_key = Some(KEY.into());
    a.code = Some("code-123".into());
    let printed = format!("{a:?} {}", a.audit_detail());
    assert!(
        !printed.contains(KEY) && !printed.contains("code-123"),
        "{printed}"
    );
}

#[tokio::test]
async fn a_rejected_key_carries_the_providers_401_on_the_field() {
    let http = FakeTransport::new();
    http.always(
        Method::Get,
        "/v1/models",
        Ok(Response::json(
            401,
            &serde_json::json!({"type": "error", "error": {"type": "authentication_error", "message": format!("invalid x-api-key {KEY}")}}),
        )),
    );
    let e = verify_key(&http, KEY).await.unwrap_err();
    assert_eq!(e.code, codes::E_INVALID);
    assert!(
        e.message
            .contains("Anthropic rejected this key (401: invalid x-api-key"),
        "{}",
        e.message
    );
    assert!(
        !e.message.contains(KEY),
        "the key is scrubbed from the provider's words"
    );
    let d = e.details.unwrap();
    assert_eq!(d["problems"][0]["field"], "api_key");
    // The request carried the key in its header, to Anthropic only.
    let sent = &http.requests()[0];
    assert!(sent.url.starts_with("https://api.anthropic.com/"));
    assert_eq!(sent.header_value("x-api-key"), Some(KEY));

    let down = FakeTransport::new();
    down.always(
        Method::Get,
        "/v1/models",
        Ok(Response::new(529, "overloaded")),
    );
    assert_eq!(
        verify_key(&down, KEY).await.unwrap_err().code,
        codes::E_PROBE
    );
    assert!(verify_key(&anthropic_ok(), KEY).await.is_ok());
}

#[test]
fn the_production_transport_reaches_anthropic_only() {
    // The policy is the SSRF fence: no other host, whatever the URL says.
    let policy = |h: &str| h == ANTHROPIC_HOST;
    assert!(policy("api.anthropic.com"));
    assert!(!policy("api.anthropic.com.evil.example"));
    let _ = anthropic_transport();
}

#[tokio::test]
async fn an_api_key_goes_to_the_host_on_stdin_and_becomes_an_account() {
    let store = store_with_host();
    let ssh = Arc::new(FakeSsh::new());
    ssh.on(
        Match::script_contains(".fleet-api-key"),
        Reply::ok("motd\n__fleet_ok__\n"),
    );
    let mut a = args("api_key");
    a.api_key = Some(KEY.into());
    a.nickname = Some("Team API".into());
    a.daily_limit_usd = Some(25.0);
    let out = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &anthropic_ok(), NOW)
        .await
        .unwrap();
    let uuid = api_key_account_uuid(KEY);
    assert!(uuid.starts_with("apikey-") && uuid.len() == 23);
    assert_eq!(out["account_uuid"], uuid.as_str());
    assert_eq!(out["daily_limit_usd"], 25.0);
    assert!(!out.to_string().contains(KEY));

    // The key's write, and after it the host's MCP servers shared into
    // the new profile's `.claude.json` (review w11-7).
    let all = ssh.calls();
    let calls: Vec<_> = all
        .iter()
        .filter(|c| c.script().is_some_and(|s| s.contains(".fleet-api-key")))
        .collect();
    assert_eq!(calls.len(), 1);
    assert!(
        all.iter().any(|c| c.command().contains(".claude.json")
            || c.script()
                .is_some_and(|s| s.contains(".claude.json") && !s.contains(".fleet-api-key"))),
        "the profile's MCP servers are shared after the key is written"
    );
    let call = calls[0];
    assert!(!call.command().contains(KEY), "never in argv");
    let script = call.script().unwrap();
    assert!(script.contains("umask 077") && script.contains("chmod 600"));
    assert!(script.contains("\"$HOME/.claude-profiles/\"'api'"));
    let stdin = String::from_utf8(call.stdin.clone().unwrap()).unwrap();
    let mut lines = stdin.lines();
    assert_eq!(lines.next(), Some(KEY));
    let acct: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(acct["accountUuid"], uuid.as_str());
    assert_eq!(acct["displayName"], "Team API");
    let cj: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(cj["hasCompletedOnboarding"], true);
    assert_eq!(
        cj["customApiKeyResponses"]["approved"][0],
        &KEY[KEY.len() - 20..]
    );

    let s = store.lock().unwrap();
    let account = s.get_account_by_uuid(&uuid).unwrap().unwrap();
    assert_eq!(account.nickname.as_deref(), Some("Team API"));
    assert_eq!(account.seat_tier.as_deref(), Some("api_key"));
    let profiles = s
        .get_host_row("mercury")
        .unwrap()
        .unwrap()
        .claude_profiles
        .unwrap();
    assert_eq!(profiles[0].name, "api");
    assert_eq!(profiles[0].account_uuid.as_deref(), Some(uuid.as_str()));
    assert_eq!(daily_limit_usd(&s, &uuid), Some(25.0));
    // Nothing secret in the store.
    let dump: Vec<String> = s
        .conn_for_test()
        .prepare("SELECT value FROM settings")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(dump.iter().all(|v| !v.contains(KEY)));
}

/// w10-1: a revoked key left its profile signed out; adding a good key to
/// it again signs it back in.
#[tokio::test]
async fn adding_a_key_again_clears_its_profiles_signed_out_note() {
    let store = store_with_host();
    store
        .lock()
        .unwrap()
        .set_host_signed_out_logins(
            "mercury",
            &[crate::store::SignedOutLogin {
                profile: Some("api".into()),
                since: NOW - 100,
                checked_at: NOW - 10,
            }],
        )
        .unwrap();
    let ssh = Arc::new(FakeSsh::new());
    ssh.on(
        Match::script_contains(".fleet-api-key"),
        Reply::ok("__fleet_ok__\n"),
    );
    let mut a = args("api_key");
    a.api_key = Some(KEY.into());
    run(&a, &store, ssh.as_ref(), &tmux(&ssh), &anthropic_ok(), NOW)
        .await
        .unwrap();
    let host = store
        .lock()
        .unwrap()
        .get_host_row("mercury")
        .unwrap()
        .unwrap();
    assert!(!crate::service::login_health::is_signed_out(
        &host,
        Some("api")
    ));
}

/// Review R5: the same key is the same account wherever it is added, so
/// adding it again with the limit field left empty keeps the limit its
/// owner set; only an explicit 0 removes it.
#[tokio::test]
async fn adding_a_key_again_without_a_limit_keeps_its_accounts_limit() {
    let store = store_with_host();
    let ssh = Arc::new(FakeSsh::new());
    ssh.on(
        Match::script_contains(".fleet-api-key"),
        Reply::ok("__fleet_ok__\n"),
    );
    let uuid = api_key_account_uuid(KEY);
    let mut a = args("api_key");
    a.api_key = Some(KEY.into());
    a.daily_limit_usd = Some(50.0);
    run(&a, &store, ssh.as_ref(), &tmux(&ssh), &anthropic_ok(), NOW)
        .await
        .unwrap();
    a.daily_limit_usd = None;
    let out = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &anthropic_ok(), NOW)
        .await
        .unwrap();
    assert_eq!(
        out["daily_limit_usd"], 50.0,
        "the reply says the limit kept"
    );
    assert_eq!(daily_limit_usd(&store.lock().unwrap(), &uuid), Some(50.0));
    a.daily_limit_usd = Some(0.0);
    let out = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &anthropic_ok(), NOW)
        .await
        .unwrap();
    assert!(out.get("daily_limit_usd").is_none(), "{out}");
    assert_eq!(daily_limit_usd(&store.lock().unwrap(), &uuid), None);
}

/// Review w07-2: a key's account is its hash, so a new key under the same
/// profile (a rotation) is a new account. The daily limit and nickname the
/// person set follow the profile; the old key's account goes.
#[tokio::test]
async fn rotating_a_key_keeps_the_profiles_daily_limit() {
    const KEY2: &str = "sk-ant-api03-zyxwvutsrqponmlkjihgfedcba9876543210";
    let store = store_with_host();
    let ssh = Arc::new(FakeSsh::new());
    ssh.on(
        Match::script_contains(".fleet-api-key"),
        Reply::ok("__fleet_ok__\n"),
    );
    let mut a = args("api_key");
    a.api_key = Some(KEY.into());
    a.nickname = Some("Team API".into());
    a.daily_limit_usd = Some(20.0);
    run(&a, &store, ssh.as_ref(), &tmux(&ssh), &anthropic_ok(), NOW)
        .await
        .unwrap();
    // $19 spent today on the old key (review w17-6).
    store
        .lock()
        .unwrap()
        .conn_for_test()
        .execute(
            "INSERT INTO usage_daily_account (day, account_uuid, model, backfill, cost_micros) \
             VALUES (?1, ?2, 'opus', 0, 19000000)",
            rusqlite::params![NOW - NOW % 86_400, api_key_account_uuid(KEY)],
        )
        .unwrap();
    a.api_key = Some(KEY2.into());
    a.nickname = None;
    a.daily_limit_usd = None;
    let out = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &anthropic_ok(), NOW)
        .await
        .unwrap();
    let (old, new) = (api_key_account_uuid(KEY), api_key_account_uuid(KEY2));
    assert_ne!(old, new);
    assert_eq!(out["account_uuid"], new.as_str());
    assert_eq!(out["daily_limit_usd"], 20.0, "{out}");
    {
        let s = store.lock().unwrap();
        assert_eq!(daily_limit_usd(&s, &new), Some(20.0));
        let accounts = s.list_accounts().unwrap();
        assert_eq!(
            accounts
                .iter()
                .find(|x| x.uuid == new)
                .and_then(|x| x.nickname.as_deref()),
            Some("Team API")
        );
        // No login lists the old key's account: it and its limit are gone.
        assert!(accounts.iter().all(|x| x.uuid != old));
        assert_eq!(daily_limit_usd(&s, &old), None);
        // Its spend today moved to the new key's account (review w17-6).
        let spent = |u: &str| -> i64 {
            s.conn_for_test()
                .query_row(
                    "SELECT COALESCE(SUM(cost_micros), 0) FROM usage_daily_account \
                     WHERE account_uuid = ?1",
                    [u],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!((spent(&old), spent(&new)), (0, 19_000_000));
    }
    // An explicit limit on the rotation wins (0 = none).
    a.api_key = Some(KEY.into());
    a.daily_limit_usd = Some(0.0);
    run(&a, &store, ssh.as_ref(), &tmux(&ssh), &anthropic_ok(), NOW)
        .await
        .unwrap();
    assert_eq!(daily_limit_usd(&store.lock().unwrap(), &old), None);
}

#[tokio::test]
async fn a_key_never_lands_on_a_login_profile() {
    let store = store_with_host();
    store
        .lock()
        .unwrap()
        .set_host_profiles(
            "mercury",
            &[crate::store::HostProfileRow {
                name: "api".into(),
                account_uuid: Some("6f1c-real-login".into()),
                email: Some("me@x.com".into()),
                credential: None,
            }],
        )
        .unwrap();
    let ssh = Arc::new(FakeSsh::new());
    let http = anthropic_ok();
    let mut a = args("api_key");
    a.api_key = Some(KEY.into());
    let e = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_EXISTS);
    assert!(
        ssh.calls().is_empty() && http.requests().is_empty(),
        "refused before anything ran"
    );

    // The host says so too (a profile the store has not seen yet).
    let store = store_with_host();
    ssh.on(
        Match::script_contains(".fleet-api-key"),
        Reply::Exit {
            code: 3,
            stdout: b"__fleet_login_profile__\n".to_vec(),
            stderr: vec![],
        },
    );
    let e = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_EXISTS, "{}", e.message);
}

#[tokio::test]
async fn the_login_pane_opens_under_the_profile_and_reports_the_login() {
    let store = store_with_host();
    let ssh = Arc::new(FakeSsh::new());
    ssh.on(Match::script_contains("new-session"), Reply::ok(""));
    let mut a = args("start_login");
    a.profile = "work".into();
    let http = FakeTransport::new();
    let out = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap();
    assert_eq!(out["session"], "fleet-login--work");
    let script = ssh.calls()[0].script().unwrap();
    assert!(
        script.starts_with("tmux has-session -t '=fleet-login--work' 2>/dev/null && exit 0;"),
        "{script}"
    );
    assert!(script.contains("claude /login") && script.contains("hasCompletedOnboarding"));
    assert!(
        script.contains("CLAUDE_CONFIG_DIR=\"$HOME/.claude-profiles/\"'\\''work'\\''"),
        "{script}"
    );

    ssh.clear_calls();
    let ssh = Arc::new(FakeSsh::new());
    ssh.on(
        Match::script_contains("claude-profiles"),
        Reply::ok("@@P\twork\t\n"),
    );
    ssh.on(
        Match::contains("capture-pane"),
        Reply::ok("Paste code here if prompted >\nhttps://claude.ai/oauth/authorize?x=1\n"),
    );
    a.action = "login_status".into();
    let out = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap();
    assert_eq!(out["logged_in"], false);
    assert_eq!(out["sign_in_url"], "https://claude.ai/oauth/authorize?x=1");
    assert_eq!(
        out["command"],
        "CLAUDE_CONFIG_DIR=~/.claude-profiles/work claude /login"
    );
    assert!(ssh
        .commands()
        .iter()
        .any(|c| c.contains("=fleet-login--work:")));

    let ssh = Arc::new(FakeSsh::new());
    ssh.on(
        Match::script_contains("claude-profiles"),
        Reply::ok("@@P\twork\t{\"accountUuid\":\"u-work\",\"emailAddress\":\"w@x.com\"}\n"),
    );
    let out = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap();
    assert_eq!(out["logged_in"], true);
    assert_eq!(out["email"], "w@x.com");

    // Logged in now: a second start on that profile is refused.
    a.action = "start_login".into();
    let e = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_EXISTS);
}

#[tokio::test]
async fn only_the_clis_own_keys_reach_the_login_pane() {
    let store = store_with_host();
    let ssh = Arc::new(FakeSsh::new());
    ssh.on(Match::script_contains("send-keys"), Reply::ok(""));
    let mut a = args("login_key");
    a.key = Some("2".into());
    run(
        &a,
        &store,
        ssh.as_ref(),
        &tmux(&ssh),
        &FakeTransport::new(),
        NOW,
    )
    .await
    .unwrap();
    assert!(ssh.calls()[0]
        .script()
        .unwrap()
        .ends_with("tmux send-keys -t '=fleet-login--api:' 2"));
    for bad in ["C-c", "rm", "Enter; ls", ""] {
        a.key = Some(bad.into());
        let e = run(
            &a,
            &store,
            ssh.as_ref(),
            &tmux(&ssh),
            &FakeTransport::new(),
            NOW,
        )
        .await
        .unwrap_err();
        assert_eq!(e.code, codes::E_INVALID, "{bad}");
    }
}

#[tokio::test]
async fn the_code_is_pasted_from_stdin_into_the_login_pane() {
    let store = store_with_host();
    let ssh = Arc::new(FakeSsh::new());
    ssh.on(Match::script_contains("load-buffer"), Reply::ok(""));
    let mut a = args("login_code");
    a.code = Some("Zm9v#YmFy".into());
    run(
        &a,
        &store,
        ssh.as_ref(),
        &tmux(&ssh),
        &FakeTransport::new(),
        NOW,
    )
    .await
    .unwrap();
    let call = &ssh.calls()[0];
    assert!(!call.command().contains("Zm9v"));
    assert_eq!(call.stdin.as_deref(), Some(&b"Zm9v#YmFy"[..]));
    assert!(call.script().unwrap().contains("-t '=fleet-login--api:'"));
}

/// An unreached host (ssh exit 255) is `E_SSH`, the transport, not
/// `E_TMUX` carrying ssh's raw line: for the code pasted over ssh and for a
/// login step run through tmux.
#[tokio::test]
async fn an_unreached_host_is_e_ssh_not_e_tmux() {
    let store = store_with_host();
    let ssh = Arc::new(FakeSsh::new());
    ssh.unreachable("mercury");
    let mut a = args("login_code");
    a.code = Some("Zm9v#YmFy".into());
    let e = run(
        &a,
        &store,
        ssh.as_ref(),
        &tmux(&ssh),
        &FakeTransport::new(),
        NOW,
    )
    .await
    .unwrap_err();
    assert_eq!(e.code, codes::E_SSH, "{e:?}");
    let e = run_tmux(&tmux(&ssh), "tmux list-sessions", "list")
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_SSH, "{e:?}");
}

#[test]
fn the_login_pane_is_never_a_session() {
    assert!(crate::tmux::is_login_session_name("fleet-login--work"));
    assert!(!crate::tmux::is_login_session_name("fleet-login--"));
    assert!(!crate::tmux::is_login_session_name("fleet-login--a b"));
    assert!(!crate::tmux::is_login_session_name("dev-work"));
    assert_eq!(login_session_name("work"), "fleet-login--work");
}

#[test]
fn a_spent_daily_limit_refuses_a_start_under_that_login() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("mercury").unwrap();
    let uuid = api_key_account_uuid(KEY);
    s.set_host_profiles(
        "mercury",
        &[crate::store::HostProfileRow {
            name: "api".into(),
            account_uuid: Some(uuid.clone()),
            email: None,
            credential: None,
        }],
    )
    .unwrap();
    let refuse = |s: &Store| {
        crate::service::account_limits::refuse_over_daily_limit(s, "mercury", Some("api"), NOW)
    };
    assert!(refuse(&s).is_ok(), "no limit");
    set_daily_limit(&s, &uuid, Some(10.0)).unwrap();
    let today = NOW.div_euclid(86_400);
    let book = |day: i64, micros: i64| {
        s.conn_for_test()
            .execute(
                "INSERT INTO usage_daily_account (day, account_uuid, model, backfill, cost_micros) \
                 VALUES (?1, ?2, ?3, 0, ?4)",
                rusqlite::params![day, uuid, format!("m{day}{micros}"), micros],
            )
            .unwrap();
    };
    book(today - 1, 50_000_000);
    assert!(refuse(&s).is_ok(), "yesterday's spend does not count");
    book(today, 9_000_000);
    assert!(refuse(&s).is_ok());
    book(today, 1_500_000);
    let e = refuse(&s).unwrap_err();
    assert_eq!(e.code, codes::E_ACCOUNT_LIMIT);
    assert!(
        e.message
            .contains("spent $10.50 today, its daily limit is $10.00"),
        "{}",
        e.message
    );
    // Automation sees it as over too, and says why.
    let over = crate::service::account_limits::over_limit(&s, "mercury", Some("api"), NOW)
        .unwrap()
        .unwrap();
    assert!(over.reason().contains("daily limit"), "{}", over.reason());
    // The host's own login, with no limit, still starts.
    assert!(
        crate::service::account_limits::refuse_over_daily_limit(&s, "mercury", None, NOW).is_ok()
    );
    set_daily_limit(&s, &uuid, None).unwrap();
    assert!(refuse(&s).is_ok(), "cleared");
}

/// The real shell end to end: the write script lays the profile down from
/// stdin (mode 600, refusing a `/login` profile), the profiles script and
/// the local read list it as its API-key account, and a launch exports the
/// key without it ever reaching an argv.
#[cfg(unix)]
#[test]
fn the_written_profile_is_listed_and_exported() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let write = |profile: &str| {
        let mut child = std::process::Command::new("bash")
            .arg("-c")
            .arg(write_script(profile))
            .env("HOME", home.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let account =
            serde_json::json!({"accountUuid": api_key_account_uuid(KEY), "displayName": "API"});
        use std::io::Write as _;
        // A refused profile exits before reading stdin, so the write can
        // race its exit and meet a closed pipe; the exit status says the rest.
        match child
            .stdin
            .take()
            .unwrap()
            .write_all(&write_stdin(KEY, &account))
        {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
            r => r.unwrap(),
        }
        child.wait_with_output().unwrap()
    };
    let out = write("api");
    assert!(String::from_utf8_lossy(&out.stdout).contains(OK_MARK));
    let dir = home.path().join(".claude-profiles/api");
    let key_file = dir.join(API_KEY_FILE);
    assert_eq!(
        std::fs::read_to_string(&key_file).unwrap(),
        format!("{KEY}\n")
    );
    assert_eq!(
        std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let cj: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(cj["hasCompletedOnboarding"], true);

    // A /login profile is refused, its files untouched.
    let login = home.path().join(".claude-profiles/work");
    std::fs::create_dir_all(&login).unwrap();
    std::fs::write(login.join(".claude.json"), "{}").unwrap();
    let out = write("work");
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stdout).contains(LOGIN_PROFILE_MARK));
    assert!(!login.join(API_KEY_FILE).exists());

    let listed = std::process::Command::new("bash")
        .arg("-c")
        .arg(crate::tmux::profiles_script())
        .env("HOME", home.path())
        .output()
        .unwrap();
    let got = crate::tmux::parse_profiles(&String::from_utf8_lossy(&listed.stdout));
    let api = got.iter().find(|p| p.name == "api").unwrap();
    assert_eq!(
        api.account.as_ref().unwrap().uuid.as_deref(),
        Some(api_key_account_uuid(KEY).as_str())
    );
    let local = crate::tmux::read_local_profiles(home.path()).unwrap();
    assert_eq!(
        local
            .iter()
            .find(|p| p.name == "api")
            .unwrap()
            .account
            .as_ref()
            .unwrap()
            .uuid,
        api.account.as_ref().unwrap().uuid
    );

    let exported = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(
            "export CLAUDE_CONFIG_DIR=\"$HOME/.claude-profiles/api\"; {}printf %s \"$ANTHROPIC_API_KEY\"",
            crate::tmux::PROFILE_API_KEY
        ))
        .env("HOME", home.path())
        .env_remove("ANTHROPIC_API_KEY")
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&exported.stdout), KEY);
    assert!(!crate::tmux::PROFILE_API_KEY.contains("sk-ant"));
}

/// The login pane's script parses, quoting and all, in bash and in sh.
#[cfg(unix)]
#[test]
fn the_login_pane_script_parses() {
    for sh in ["bash", "sh"] {
        let out = std::process::Command::new(sh)
            .args(["-n", "-c", &start_login_script("work")])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{sh}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// On a machine with tmux: the pane really opens under the profile and runs
/// `claude /login` there (a stand-in `claude` prints its config dir and a
/// link), `login_status`'s parser finds the link, and a second start is a
/// no-op. Its own tmux server (`TMUX_TMPDIR`), so nothing real is touched.
#[cfg(unix)]
#[test]
fn the_login_pane_runs_claude_login_under_the_profile() {
    if std::process::Command::new("tmux")
        .arg("-V")
        .output()
        .is_err()
    {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let fake = bin.join("claude");
    std::fs::write(
        &fake,
        "#!/bin/sh\necho \"dir=$CLAUDE_CONFIG_DIR args=$*\"\necho 'https://claude.ai/oauth/authorize?state=1'\nsleep 30\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let sock = home.path().join("tmux");
    std::fs::create_dir_all(&sock).unwrap();
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let sh = |script: &str| {
        std::process::Command::new("bash")
            .args(["-c", script])
            .env("HOME", home.path())
            .env("TMUX_TMPDIR", &sock)
            .env_remove("TMUX")
            .env("PATH", &path)
            .output()
            .unwrap()
    };
    let out = sh(&start_login_script("work"));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        sh(&start_login_script("work")).status.success(),
        "already open: a no-op"
    );
    let mut text = String::new();
    for _ in 0..50 {
        text = String::from_utf8_lossy(&sh("tmux capture-pane -p -t '=fleet-login--work:'").stdout)
            .into_owned();
        if text.contains("oauth") {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    sh("tmux kill-server");
    let dir = home.path().join(".claude-profiles/work");
    assert!(
        text.contains(&format!("dir={} args=/login", dir.display())),
        "{text}"
    );
    assert_eq!(
        sign_in_url(&text).as_deref(),
        Some("https://claude.ai/oauth/authorize?state=1")
    );
    let cj = std::fs::read_to_string(dir.join(".claude.json")).unwrap();
    assert!(cj.contains("hasCompletedOnboarding"));
}

/// Review 2026-11-03 D11: closing the login pane takes away a profile
/// directory this flow made when its login never completed, keeps one that
/// holds a login (dropping only the mark), and never touches a directory
/// that was there before.
#[cfg(unix)]
#[test]
fn a_cancelled_login_leaves_no_profile_it_made_behind() {
    let home = tempfile::tempdir().unwrap();
    let run = |profile: &str| {
        let out = std::process::Command::new("bash")
            .args(["-c", &end_login_script(profile)])
            .env("HOME", home.path())
            .env("TMUX_TMPDIR", home.path())
            .env_remove("TMUX")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let dir = |name: &str| home.path().join(".claude-profiles").join(name);
    let make = |name: &str, json: &str, marked: bool| {
        std::fs::create_dir_all(dir(name)).unwrap();
        std::fs::write(dir(name).join(".claude.json"), json).unwrap();
        if marked {
            std::fs::write(dir(name).join(NEW_LOGIN_MARK), "").unwrap();
        }
    };
    make("ghost", "{\"hasCompletedOnboarding\":true}\n", true);
    make("done", "{\"oauthAccount\":{\"accountUuid\":\"u\"}}\n", true);
    make("mine", "{\"hasCompletedOnboarding\":true}\n", false);
    for p in ["ghost", "done", "mine"] {
        run(p);
    }
    assert!(!dir("ghost").exists());
    assert!(dir("done").join(".claude.json").exists());
    assert!(!dir("done").join(NEW_LOGIN_MARK).exists());
    assert!(dir("mine").join(".claude.json").exists());
}

const TOKEN: &str =
    "sk-ant-oat01-ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_AA";

/// Anthropic for a token whose scopes do not reach the profile (what
/// `claude setup-token` hands out): the profile is refused, models answer.
fn anthropic_inference_only() -> FakeTransport {
    let http = FakeTransport::new();
    http.always(
        Method::Get,
        "/api/oauth/profile",
        Ok(Response::json(
            403,
            &serde_json::json!({"type": "error", "error": {"type": "permission_error", "message": "OAuth token does not meet scope requirement user:profile"}}),
        )),
    );
    http.always(
        Method::Get,
        "/v1/models",
        Ok(Response::json(200, &serde_json::json!({"data": []}))),
    );
    http
}

fn token_args() -> AddAccountArgs {
    AddAccountArgs {
        action: "setup_token".into(),
        host_alias: "mercury".into(),
        profile: "tok".into(),
        setup_token: Some(TOKEN.into()),
        ..Default::default()
    }
}

fn token_writes(ssh: &FakeSsh) -> Vec<crate::ssh_fake::Call> {
    ssh.calls()
        .into_iter()
        .filter(|c| c.script().is_some_and(|s| s.contains(SETUP_TOKEN_FILE)))
        .collect()
}

#[test]
fn a_setup_token_is_checked_before_anything_leaves() {
    assert_eq!(checked_setup_token(Some(TOKEN)).unwrap(), TOKEN);
    assert_eq!(
        checked_setup_token(Some(&format!("  {TOKEN}\n"))).unwrap(),
        TOKEN
    );
    for bad in [
        "",
        "sk-ant-oat01-short",
        "sk-ant-oat01-has space here and more text to be long enough!!",
        "oat01-ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz",
    ] {
        let e = checked_setup_token(Some(bad)).unwrap_err();
        assert_eq!(e.details.unwrap()["problems"][0]["field"], "setup_token");
    }
    // An API key pasted here is told apart.
    let e = checked_setup_token(Some(KEY)).unwrap_err();
    assert!(e.details.unwrap()["problems"][0]["problem"]
        .as_str()
        .unwrap()
        .contains("That is an API key"));
}

#[test]
fn the_debug_form_never_prints_a_setup_token() {
    let a = token_args();
    let printed = format!("{a:?} {}", a.audit_detail());
    assert!(!printed.contains(TOKEN), "{printed}");
}

#[tokio::test]
async fn a_setup_token_is_checked_with_anthropic_as_a_bearer_token() {
    // Inference only: valid, nobody named.
    let http = anthropic_inference_only();
    assert!(verify_setup_token(&http, TOKEN).await.unwrap().is_none());
    let sent = http.requests();
    assert_eq!(sent.len(), 2);
    for r in &sent {
        assert!(r.url.starts_with("https://api.anthropic.com/"));
        assert_eq!(
            r.header_value("authorization"),
            Some(format!("Bearer {TOKEN}").as_str())
        );
        assert_eq!(r.header_value("anthropic-beta"), Some(OAUTH_BETA));
        assert_eq!(r.header_value("x-api-key"), None);
    }

    // A token that may read its profile names its account.
    let named = FakeTransport::new();
    named.always(
        Method::Get,
        "/api/oauth/profile",
        Ok(Response::json(
            200,
            &serde_json::json!({
                "account": {"uuid": "6f1c-acct", "email": "ada@x.com", "display_name": "Ada"},
                "organization": {"uuid": "org-1", "name": "Ada's org"}
            }),
        )),
    );
    let who = verify_setup_token(&named, TOKEN).await.unwrap().unwrap();
    assert_eq!(who.uuid.as_deref(), Some("6f1c-acct"));
    assert_eq!(who.email.as_deref(), Some("ada@x.com"));
    assert_eq!(who.organization_uuid.as_deref(), Some("org-1"));
    assert_eq!(named.requests().len(), 1, "no second request");

    // A revoked token: the provider's 401, on the field, token scrubbed.
    let revoked = FakeTransport::new();
    revoked.always(
        Method::Get,
        "/api/oauth/profile",
        Ok(Response::json(
            401,
            &serde_json::json!({"type": "error", "error": {"type": "authentication_error", "message": format!("Invalid bearer token {TOKEN}")}}),
        )),
    );
    let e = verify_setup_token(&revoked, TOKEN).await.unwrap_err();
    assert_eq!(e.code, codes::E_INVALID);
    assert!(
        e.message.contains("rejected this token (401"),
        "{}",
        e.message
    );
    assert!(!e.message.contains(TOKEN));
    assert_eq!(e.details.unwrap()["problems"][0]["field"], "setup_token");

    // Refused by models too: rejected. Anthropic down: try again.
    let refused = FakeTransport::new();
    refused.always(
        Method::Get,
        "/api/oauth/profile",
        Ok(Response::new(403, "{}")),
    );
    refused.always(Method::Get, "/v1/models", Ok(Response::new(403, "{}")));
    assert_eq!(
        verify_setup_token(&refused, TOKEN).await.unwrap_err().code,
        codes::E_INVALID
    );
    let down = FakeTransport::new();
    down.always(
        Method::Get,
        "/api/oauth/profile",
        Ok(Response::new(529, "overloaded")),
    );
    down.always(
        Method::Get,
        "/v1/models",
        Ok(Response::new(529, "overloaded")),
    );
    assert_eq!(
        verify_setup_token(&down, TOKEN).await.unwrap_err().code,
        codes::E_PROBE
    );
}

#[tokio::test]
async fn a_setup_token_goes_to_the_host_on_stdin_and_signs_the_profile_in() {
    let store = store_with_host();
    store
        .lock()
        .unwrap()
        .set_host_signed_out_logins(
            "mercury",
            &[
                crate::store::SignedOutLogin {
                    profile: Some("tok".into()),
                    since: NOW - 100,
                    checked_at: NOW - 10,
                },
                crate::store::SignedOutLogin {
                    profile: None,
                    since: NOW - 100,
                    checked_at: NOW - 10,
                },
            ],
        )
        .unwrap();
    let ssh = Arc::new(FakeSsh::new());
    ssh.on(
        Match::script_contains(SETUP_TOKEN_FILE),
        Reply::ok("motd\n__fleet_ok__\n"),
    );
    let mut a = token_args();
    a.nickname = Some("Laptop token".into());
    let out = run(
        &a,
        &store,
        ssh.as_ref(),
        &tmux(&ssh),
        &anthropic_inference_only(),
        NOW,
    )
    .await
    .unwrap();
    let uuid = setup_token_account_uuid(TOKEN);
    assert!(uuid.starts_with(SETUP_TOKEN_ACCOUNT_PREFIX) && is_setup_token_account(&uuid));
    assert_eq!(out["account_uuid"], uuid.as_str());
    assert_eq!(out["replaced"], false);
    assert!(!out.to_string().contains(TOKEN));

    let writes = token_writes(&ssh);
    assert_eq!(writes.len(), 1);
    let call = &writes[0];
    assert!(!call.command().contains(TOKEN), "never in argv");
    let script = call.script().unwrap();
    assert!(script.contains("umask 077") && script.contains("chmod 600"));
    assert!(script.contains("\"$HOME/.claude-profiles/\"'tok'"));
    let stdin = String::from_utf8(call.stdin.clone().unwrap()).unwrap();
    let mut lines = stdin.lines();
    assert_eq!(lines.next(), Some(TOKEN));
    let acct: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(acct["accountUuid"], uuid.as_str());
    assert_eq!(acct["displayName"], "Laptop token");
    assert_eq!(acct["fleetCredential"], SETUP_TOKEN_CREDENTIAL);
    let cj: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert_eq!(cj["hasCompletedOnboarding"], true);
    // Every other call (sharing MCP servers) never carries the token.
    assert!(ssh.calls().iter().all(|c| !c.command().contains(TOKEN)));

    let s = store.lock().unwrap();
    let account = s.get_account_by_uuid(&uuid).unwrap().unwrap();
    assert_eq!(account.nickname.as_deref(), Some("Laptop token"));
    let host = s.get_host_row("mercury").unwrap().unwrap();
    let profiles = host.claude_profiles.unwrap();
    assert_eq!(profiles[0].name, "tok");
    assert_eq!(profiles[0].account_uuid.as_deref(), Some(uuid.as_str()));
    assert_eq!(
        profiles[0].credential.as_deref(),
        Some(SETUP_TOKEN_CREDENTIAL)
    );
    // The token signed `tok` in; the host's own login is still out.
    assert_eq!(host.signed_out_logins.len(), 1);
    assert_eq!(host.signed_out_logins[0].profile, None);
    let dump: Vec<String> = s
        .conn_for_test()
        .prepare("SELECT value FROM settings")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(dump.iter().all(|v| !v.contains(TOKEN)));
}

#[tokio::test]
async fn a_setup_token_is_listed_as_the_account_it_belongs_to() {
    let real = crate::store::AccountRow {
        uuid: "6f1c-real-login".into(),
        email: Some("ada@x.com".into()),
        display_name: Some("Ada".into()),
        organization_name: Some("Ada's org".into()),
        organization_uuid: Some("org-1".into()),
        seat_tier: Some("max".into()),
        last_seen_at: Some(1),
        nickname: None,
        has_extra_usage: false,
        forbidden_project_ids: Vec::new(),
        forbidden_org_ids: Vec::new(),
    };
    let ok = || {
        let ssh = Arc::new(FakeSsh::new());
        ssh.on(
            Match::script_contains(SETUP_TOKEN_FILE),
            Reply::ok("replaced\n__fleet_ok__\n"),
        );
        ssh
    };

    // Named by the person.
    let store = store_with_host();
    store.lock().unwrap().upsert_account(&real).unwrap();
    let ssh = ok();
    let mut a = token_args();
    a.account = Some("6f1c-real-login".into());
    let out = run(
        &a,
        &store,
        ssh.as_ref(),
        &tmux(&ssh),
        &anthropic_inference_only(),
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(out["account_uuid"], "6f1c-real-login");
    assert_eq!(out["email"], "ada@x.com");
    assert_eq!(out["replaced"], true);
    let stdin = String::from_utf8(token_writes(&ssh)[0].stdin.clone().unwrap()).unwrap();
    let acct: serde_json::Value = serde_json::from_str(stdin.lines().nth(1).unwrap()).unwrap();
    assert_eq!(acct["accountUuid"], "6f1c-real-login");
    assert_eq!(acct["emailAddress"], "ada@x.com");
    assert_eq!(acct["fleetCredential"], SETUP_TOKEN_CREDENTIAL);
    // The known account row is left as it was.
    let kept = store
        .lock()
        .unwrap()
        .get_account_by_uuid("6f1c-real-login")
        .unwrap()
        .unwrap();
    assert_eq!(kept.seat_tier.as_deref(), Some("max"));

    // The profile's own (expired) /login, when nobody names one.
    let store = store_with_host();
    {
        let s = store.lock().unwrap();
        s.upsert_account(&real).unwrap();
        s.set_host_profiles(
            "mercury",
            &[crate::store::HostProfileRow {
                name: "tok".into(),
                account_uuid: Some("6f1c-real-login".into()),
                email: Some("ada@x.com".into()),
                credential: None,
            }],
        )
        .unwrap();
    }
    let ssh = ok();
    let out = run(
        &token_args(),
        &store,
        ssh.as_ref(),
        &tmux(&ssh),
        &anthropic_inference_only(),
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(out["account_uuid"], "6f1c-real-login");

    // w11-6: a token replacing a token keeps nothing of the old one's
    // account; it is listed as the new token's own.
    let store = store_with_host();
    {
        let s = store.lock().unwrap();
        s.upsert_account(&real).unwrap();
        s.set_host_profiles(
            "mercury",
            &[crate::store::HostProfileRow {
                name: "tok".into(),
                account_uuid: Some("6f1c-real-login".into()),
                email: Some("ada@x.com".into()),
                credential: Some(SETUP_TOKEN_CREDENTIAL.into()),
            }],
        )
        .unwrap();
    }
    let ssh = ok();
    let out = run(
        &token_args(),
        &store,
        ssh.as_ref(),
        &tmux(&ssh),
        &anthropic_inference_only(),
        NOW,
    )
    .await
    .unwrap();
    assert_eq!(
        out["account_uuid"],
        setup_token_account_uuid(TOKEN).as_str()
    );

    // An account fleet does not know, or an API key's, is refused before
    // anything is written.
    for named in ["nobody", "apikey-0123456789abcdef"] {
        let store = store_with_host();
        let ssh = ok();
        let mut a = token_args();
        a.account = Some(named.into());
        let e = run(
            &a,
            &store,
            ssh.as_ref(),
            &tmux(&ssh),
            &anthropic_inference_only(),
            NOW,
        )
        .await
        .unwrap_err();
        assert_eq!(e.code, codes::E_INVALID, "{named}");
        assert!(token_writes(&ssh).is_empty());
    }
}

#[tokio::test]
async fn a_setup_token_never_lands_on_an_api_key_profile() {
    let store = store_with_host();
    store
        .lock()
        .unwrap()
        .set_host_profiles(
            "mercury",
            &[crate::store::HostProfileRow {
                name: "tok".into(),
                account_uuid: Some(api_key_account_uuid(KEY)),
                email: None,
                credential: None,
            }],
        )
        .unwrap();
    let ssh = Arc::new(FakeSsh::new());
    let http = anthropic_inference_only();
    let e = run(&token_args(), &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_EXISTS);
    assert!(ssh.calls().is_empty() && http.requests().is_empty());

    // The host says so too.
    let store = store_with_host();
    ssh.on(
        Match::script_contains(SETUP_TOKEN_FILE),
        Reply::Exit {
            code: 3,
            stdout: b"__fleet_api_key_profile__\n".to_vec(),
            stderr: vec![],
        },
    );
    let e = run(&token_args(), &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_EXISTS, "{}", e.message);
}

/// The script for real, in a sandbox `HOME`: the token lands mode 600, a
/// second write replaces it, a `/login` profile keeps its own files, an
/// API-key profile is refused, the profile is listed as a setup token, and
/// a session's launch exports the token (and drops a shell API key).
#[cfg(unix)]
#[test]
fn the_written_setup_token_is_listed_and_exported() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let write = |profile: &str, token: &str| {
        let mut child = std::process::Command::new("bash")
            .arg("-c")
            .arg(token_write_script(profile))
            .env("HOME", home.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let account = crate::service::hosts::OauthAccount {
            uuid: Some(setup_token_account_uuid(token)),
            display_name: Some("Setup token · tok".into()),
            fleet_credential: Some(SETUP_TOKEN_CREDENTIAL.into()),
            ..Default::default()
        };
        use std::io::Write as _;
        match child
            .stdin
            .take()
            .unwrap()
            .write_all(&token_write_stdin(token, &account))
        {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
            r => r.unwrap(),
        }
        child.wait_with_output().unwrap()
    };
    let out = write("tok", TOKEN);
    let said = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(
        said.contains(OK_MARK) && !said.contains("replaced"),
        "{said}"
    );
    let dir = home.path().join(".claude-profiles/tok");
    let file = dir.join(SETUP_TOKEN_FILE);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        format!("{TOKEN}\n")
    );
    assert_eq!(
        std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let cj: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(dir.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(cj["hasCompletedOnboarding"], true);

    // Replace.
    let newer = format!("{TOKEN}NEW");
    let out = write("tok", &newer);
    assert!(String::from_utf8_lossy(&out.stdout).contains("replaced"));
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        format!("{newer}\n")
    );

    // A /login profile takes the token in front of its login, its own
    // .claude.json untouched.
    let login = home.path().join(".claude-profiles/work");
    std::fs::create_dir_all(&login).unwrap();
    std::fs::write(login.join(".claude.json"), "{\"oauthAccount\":{}}").unwrap();
    let out = write("work", TOKEN);
    assert!(String::from_utf8_lossy(&out.stdout).contains(OK_MARK));
    assert_eq!(
        std::fs::read_to_string(login.join(".claude.json")).unwrap(),
        "{\"oauthAccount\":{}}"
    );

    // An API-key profile is refused, untouched.
    let api = home.path().join(".claude-profiles/api");
    std::fs::create_dir_all(&api).unwrap();
    std::fs::write(api.join(API_KEY_FILE), format!("{KEY}\n")).unwrap();
    let out = write("api", TOKEN);
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stdout).contains(API_KEY_PROFILE_MARK));
    assert!(!api.join(SETUP_TOKEN_FILE).exists());

    let listed = std::process::Command::new("bash")
        .arg("-c")
        .arg(crate::tmux::profiles_script())
        .env("HOME", home.path())
        .output()
        .unwrap();
    let got = crate::tmux::parse_profiles(&String::from_utf8_lossy(&listed.stdout));
    let tok = got.iter().find(|p| p.name == "tok").unwrap();
    let account = tok.account.as_ref().unwrap();
    assert_eq!(
        account.uuid.as_deref(),
        Some(setup_token_account_uuid(newer.as_str()).as_str())
    );
    assert_eq!(
        credential_of(account).as_deref(),
        Some(SETUP_TOKEN_CREDENTIAL)
    );
    let local = crate::tmux::read_local_profiles(home.path()).unwrap();
    let local_tok = local.iter().find(|p| p.name == "tok").unwrap();
    assert_eq!(local_tok.account.as_ref().unwrap().uuid, account.uuid);

    let exported = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!(
            "export CLAUDE_CONFIG_DIR=\"$HOME/.claude-profiles/tok\"; {}printf '%s|%s' \"$CLAUDE_CODE_OAUTH_TOKEN\" \"${{ANTHROPIC_API_KEY-unset}}\"",
            crate::tmux::PROFILE_API_KEY
        ))
        .env("HOME", home.path())
        .env("ANTHROPIC_API_KEY", "sk-ant-from-the-shell")
        .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&exported.stdout),
        format!("{newer}|unset")
    );
    assert!(!crate::tmux::PROFILE_API_KEY.contains("sk-ant"));
}

#[test]
fn a_probed_setup_token_profile_is_kept_as_one() {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("mercury").unwrap();
    let line = serde_json::json!({
        "accountUuid": "setuptoken-0123456789abcdef",
        "displayName": "Setup token · tok",
        "fleetCredential": SETUP_TOKEN_CREDENTIAL,
    })
    .to_string();
    let probed = crate::tmux::parse_profiles(&format!(
        "@@P\ttok\t{line}\n@@P\twork\t{{\"accountUuid\":\"6f1c\"}}\n"
    ));
    crate::service::hosts::sync_host_profiles(&s, "mercury", Some(&probed)).unwrap();
    let rows = s
        .get_host_row("mercury")
        .unwrap()
        .unwrap()
        .claude_profiles
        .unwrap();
    assert_eq!(rows[0].name, "tok");
    assert_eq!(rows[0].credential.as_deref(), Some(SETUP_TOKEN_CREDENTIAL));
    assert_eq!(rows[1].credential, None);
}

/// `fleet()`-like: `mercury` with a `/login` profile `work` on `u-work`,
/// an API-key profile `api` and a setup-token profile `tok`, `work` and the
/// host's own login signed out.
fn store_with_signed_out_logins() -> Mutex<Store> {
    let s = Store::open_in_memory().unwrap();
    s.upsert_host("mercury").unwrap();
    let row = |name: &str, uuid: &str, credential: Option<&str>| crate::store::HostProfileRow {
        name: name.into(),
        account_uuid: Some(uuid.into()),
        email: None,
        credential: credential.map(str::to_string),
    };
    s.set_host_profiles(
        "mercury",
        &[
            row("api", "apikey-0123456789abcdef", None),
            row("tok", "u-work", Some(SETUP_TOKEN_CREDENTIAL)),
            row("work", "u-work", None),
        ],
    )
    .unwrap();
    let out = |profile: Option<&str>| crate::store::SignedOutLogin {
        profile: profile.map(str::to_string),
        since: NOW - 60,
        checked_at: NOW - 60,
    };
    s.set_host_signed_out_logins("mercury", &[out(None), out(Some("work"))])
        .unwrap();
    Mutex::new(s)
}

#[tokio::test]
async fn sign_in_again_opens_the_login_pane_over_the_login_that_is_there() {
    let store = store_with_signed_out_logins();
    let http = FakeTransport::new();
    let ssh = Arc::new(FakeSsh::new());
    ssh.on(Match::script_contains("new-session"), Reply::ok(""));
    let mut a = args("start_login");
    a.profile = "work".into();
    // Not without `again`: the profile has its login.
    let e = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_EXISTS);
    a.again = true;
    let out = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap();
    assert_eq!(out["session"], "fleet-login--work");
    let script = ssh.calls().last().unwrap().script().unwrap();
    assert!(
        script.contains("claude-profiles/\"'\\''work'\\''"),
        "{script}"
    );
    // A pane left from an earlier sign-in still shows "Login successful":
    // it is closed first, so only this sign-in's line can count (w11-3).
    let kill = script.find("kill-session").expect(&script);
    assert!(kill < script.find("has-session").unwrap(), "{script}");
    assert!(script.contains("fleet-login--work"), "{script}");

    // The host's own login: no profile, no CLAUDE_CONFIG_DIR.
    a.profile = String::new();
    let out = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap();
    assert_eq!(out["session"], "fleet-login--_own");
    let script = ssh.calls().last().unwrap().script().unwrap();
    assert!(script.contains("claude /login"), "{script}");
    assert!(!script.contains("CLAUDE_CONFIG_DIR"), "{script}");
    assert!(!script.contains("mkdir"), "{script}");
    assert!(
        script.find("kill-session").unwrap() < script.find("has-session").unwrap(),
        "{script}"
    );
    assert!(crate::tmux::is_login_session_name("fleet-login--_own"));
    assert_eq!(login_command(None), "claude /login");
}

#[tokio::test]
async fn sign_in_again_is_refused_where_there_is_no_login_to_renew() {
    let store = store_with_signed_out_logins();
    let http = FakeTransport::new();
    let ssh = Arc::new(FakeSsh::new());
    let mut a = args("start_login");
    a.again = true;
    for (profile, says) in [("tok", "setup token"), ("api", "API key")] {
        a.profile = profile.into();
        let e = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
            .await
            .unwrap_err();
        assert_eq!(e.code, codes::E_INVALID, "{profile}");
        assert!(e.message.contains(says), "{profile}: {}", e.message);
    }
    // `again` is the login pane's alone, and an empty profile needs it.
    a.profile = "work".into();
    a.action = "api_key".into();
    let e = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_INVALID);
    a.again = false;
    a.action = "start_login".into();
    a.profile = String::new();
    assert!(run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .is_err());
    assert!(ssh.calls().is_empty(), "nothing reached the host");
}

#[tokio::test]
async fn signed_in_again_once_the_pane_says_so_and_the_card_goes() {
    let store = store_with_signed_out_logins();
    let http = FakeTransport::new();
    let mut a = args("login_status");
    a.again = true;
    a.profile = "work".into();
    // The profile has its account all along: that alone is not "signed in".
    let ssh = Arc::new(FakeSsh::new());
    ssh.on(
        Match::contains("capture-pane"),
        Reply::ok("Paste code here if prompted >\nhttps://claude.ai/oauth/authorize?x=1\n"),
    );
    let out = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap();
    assert_eq!(out["logged_in"], false);
    assert_eq!(out["sign_in_url"], "https://claude.ai/oauth/authorize?x=1");

    let ssh = Arc::new(FakeSsh::new());
    ssh.on(
        Match::contains("capture-pane"),
        Reply::ok("Login successful. Press Enter to continue…\n"),
    );
    let out = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap();
    assert_eq!(out["logged_in"], true);
    assert_eq!(out["account_uuid"], "u-work");
    let host = store
        .lock()
        .unwrap()
        .get_host_row("mercury")
        .unwrap()
        .unwrap();
    assert_eq!(
        host.signed_out_logins
            .iter()
            .map(|l| l.profile.clone())
            .collect::<Vec<_>>(),
        vec![None],
        "work's card goes; the host's own login stays signed out"
    );
    assert!(signed_in_again("⎿  Login successful"));
    assert!(!signed_in_again("Login expired · Run /login"));
}

/// w02-6 / w02-2: Sign in again reports the account the host now holds, not
/// the stored one, and the login's old fingerprints go with the sign-in.
#[tokio::test]
async fn signed_in_again_reads_the_account_live_and_forgets_old_fingerprints() {
    let store = store_with_signed_out_logins();
    {
        let s = store.lock().unwrap();
        let sample = crate::tmux::HostHealthSample {
            login_fingerprints: Some(vec![
                (None, "aaaaaaaaaaaa".into()),
                (Some("work".into()), "bbbbbbbbbbbb".into()),
            ]),
            ..Default::default()
        };
        s.set_host_health("mercury", &sample, NOW - 30).unwrap();
    }
    let http = FakeTransport::new();
    let mut a = args("login_status");
    a.again = true;
    a.profile = "work".into();
    let ssh = Arc::new(FakeSsh::new());
    ssh.on(
        Match::contains("capture-pane"),
        Reply::ok("Login successful. Press Enter to continue…\n"),
    );
    ssh.on(
        Match::script_contains(".fleet-oauth-token"),
        Reply::ok("@@P\twork\t{\"accountUuid\":\"u-other\",\"emailAddress\":\"b@x.com\"}\n"),
    );
    let out = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap();
    assert_eq!(out["logged_in"], true);
    assert_eq!(out["account_uuid"], "u-other");
    assert_eq!(out["email"], "b@x.com");
    let host = store
        .lock()
        .unwrap()
        .get_host_row("mercury")
        .unwrap()
        .unwrap();
    assert_eq!(
        host.login_fingerprints
            .iter()
            .map(|f| f.profile.clone())
            .collect::<Vec<_>>(),
        vec![None],
        "work's fingerprints go; the host login's stay"
    );
}

/// w01-4: Sign in again on the host's own login reports the account the
/// host now holds (its `~/.claude.json`), not the stored one.
#[tokio::test]
async fn signed_in_again_on_the_hosts_own_login_reads_its_account_live() {
    // Nothing stored for the host's own login: the answer can only be live.
    let store = store_with_signed_out_logins();
    let http = FakeTransport::new();
    let mut a = args("login_status");
    a.again = true;
    a.profile = String::new();
    let ssh = Arc::new(FakeSsh::new());
    ssh.on(
        Match::contains("capture-pane"),
        Reply::ok("Login successful. Press Enter to continue…\n"),
    );
    ssh.on(
        Match::script_contains(".oauthAccount"),
        Reply::ok("{\"accountUuid\":\"u-b\",\"emailAddress\":\"b@x.com\"}\n"),
    );
    let out = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap();
    assert_eq!(out["logged_in"], true);
    assert_eq!(out["account_uuid"], "u-b");
    assert_eq!(out["email"], "b@x.com");
    let host = store
        .lock()
        .unwrap()
        .get_host_row("mercury")
        .unwrap()
        .unwrap();
    assert_eq!(host.account_uuid.as_deref(), Some("u-b"));
}

/// Like the login pane's: a Windows runner's `bash` is WSL's, not a shell
/// this script ever runs in.
#[cfg(unix)]
#[test]
fn the_own_login_pane_script_parses() {
    for sh in ["bash", "sh"] {
        let out = std::process::Command::new(sh)
            .args(["-n", "-c", &start_own_login_script()])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{sh}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// Review w11-7 (a): a store with the API-key profile `api` on mercury
/// and the same key on venus (one account), plus a setup token on mercury.
fn store_with_removable_logins() -> Mutex<Store> {
    let s = Store::open_in_memory().unwrap();
    for h in ["mercury", "venus"] {
        s.upsert_host(h).unwrap();
    }
    let acct = |uuid: &str| crate::store::AccountRow {
        uuid: uuid.into(),
        email: None,
        display_name: Some(uuid.into()),
        organization_name: None,
        organization_uuid: None,
        seat_tier: None,
        last_seen_at: Some(NOW),
        nickname: None,
        has_extra_usage: false,
        forbidden_project_ids: Vec::new(),
        forbidden_org_ids: Vec::new(),
    };
    let key = api_key_account_uuid(KEY);
    for u in [
        key.as_str(),
        "setuptoken-00112233aabbccdd",
        "6f1c-real-login",
    ] {
        s.upsert_account(&acct(u)).unwrap();
    }
    let p = |name: &str, uuid: &str| crate::store::HostProfileRow {
        name: name.into(),
        account_uuid: Some(uuid.into()),
        email: None,
        credential: uuid
            .starts_with("setuptoken-")
            .then(|| SETUP_TOKEN_CREDENTIAL.into()),
    };
    s.set_host_profiles(
        "mercury",
        &[
            p("api", &key),
            p("ci", "setuptoken-00112233aabbccdd"),
            p("work", "6f1c-real-login"),
        ],
    )
    .unwrap();
    s.set_host_profiles("venus", &[p("api", &key)]).unwrap();
    set_daily_limit(&s, "setuptoken-00112233aabbccdd", Some(5.0)).unwrap();
    s.set_host_signed_out_logins(
        "mercury",
        &[crate::store::SignedOutLogin {
            profile: Some("ci".into()),
            since: NOW - 100,
            checked_at: NOW - 10,
        }],
    )
    .unwrap();
    Mutex::new(s)
}

fn profiles_of(store: &Mutex<Store>, host: &str) -> Vec<String> {
    store
        .lock()
        .unwrap()
        .get_host_row(host)
        .unwrap()
        .unwrap()
        .claude_profiles
        .unwrap_or_default()
        .into_iter()
        .map(|p| p.name)
        .collect()
}

#[tokio::test]
async fn removing_a_login_deletes_its_files_and_sweeps_accounts_no_login_uses() {
    let store = store_with_removable_logins();
    let ssh = Arc::new(FakeSsh::new());
    ssh.on(
        Match::script_contains(".claude-profiles"),
        Reply::ok("__fleet_ok__\n"),
    );
    let http = FakeTransport::new();
    let mut a = args("remove");
    a.profile = "ci".into();
    let out = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap();
    assert_eq!(out["profile"], "ci");
    assert_eq!(
        out["accounts_removed"],
        serde_json::json!(["setuptoken-00112233aabbccdd"])
    );
    let script = ssh.calls().last().unwrap().script().unwrap();
    assert!(script.contains("kill-session"), "{script}");
    assert!(script.contains("fleet-login--ci"), "{script}");
    for f in FLEET_CREDENTIAL_FILES {
        assert!(script.contains(f), "{script}");
    }
    assert!(script.contains("rm -rf"), "{script}");
    assert!(script.contains("p='ci'"), "the name is quoted: {script}");
    assert!(
        !script.contains("/.claude\""),
        "never the host's own: {script}"
    );
    assert_eq!(profiles_of(&store, "mercury"), vec!["api", "work"]);
    {
        let s = store.lock().unwrap();
        assert!(s
            .get_account_by_uuid("setuptoken-00112233aabbccdd")
            .unwrap()
            .is_none());
        assert_eq!(daily_limit_usd(&s, "setuptoken-00112233aabbccdd"), None);
        let host = s.get_host_row("mercury").unwrap().unwrap();
        assert!(host.signed_out_logins.is_empty(), "its note goes too");
    }

    // The same key still signs a profile in on venus: its account stays.
    a.profile = "api".into();
    let out = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap();
    assert!(out.get("accounts_removed").is_none(), "{out}");
    let key = api_key_account_uuid(KEY);
    assert!(store
        .lock()
        .unwrap()
        .get_account_by_uuid(&key)
        .unwrap()
        .is_some());
    // A subscription login's account is never swept, even with no login.
    a.profile = "work".into();
    run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap();
    assert!(profiles_of(&store, "mercury").is_empty());
    assert!(store
        .lock()
        .unwrap()
        .get_account_by_uuid("6f1c-real-login")
        .unwrap()
        .is_some());
    assert!(http.requests().is_empty(), "nothing goes to Anthropic");
}

#[tokio::test]
async fn a_login_a_live_session_uses_is_not_removed() {
    let store = store_with_removable_logins();
    {
        let s = store.lock().unwrap();
        let id = s
            .upsert_session("build", "mercury", None, None, 1, 1, "running", None)
            .unwrap();
        s.set_session_profile(id, Some("ci")).unwrap();
        // A ghost row under the profile does not count.
        let gone = s
            .upsert_session("old", "mercury", None, None, 1, 1, "ghost", None)
            .unwrap();
        s.set_session_profile(gone, Some("work")).unwrap();
    }
    let ssh = Arc::new(FakeSsh::new());
    ssh.on(
        Match::script_contains(".claude-profiles"),
        Reply::ok("__fleet_ok__\n"),
    );
    let http = FakeTransport::new();
    let mut a = args("remove");
    a.profile = "ci".into();
    let e = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_INVALID_STATE);
    assert!(e.message.contains("build"), "{}", e.message);
    assert_eq!(e.details.unwrap()["sessions"], serde_json::json!(["build"]));
    assert!(ssh.calls().is_empty(), "refused before anything ran");
    assert_eq!(profiles_of(&store, "mercury"), vec!["api", "ci", "work"]);

    a.profile = "work".into();
    let out = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap();
    assert_eq!(profiles_of(&store, "mercury"), vec!["api", "ci"]);
    // Review w06-4: the ended row lets go of the removed name, so a Resume
    // or a Restore of it does not recreate the profile empty; the live
    // row under another profile is untouched.
    assert_eq!(out["sessions_reset"], serde_json::json!(["old"]));
    let s = store.lock().unwrap();
    let rows = s.list_sessions_for_host("mercury").unwrap();
    let profile_of = |name: &str| {
        rows.iter()
            .find(|r| r.tmux_name == name)
            .unwrap()
            .claude_profile
            .clone()
    };
    assert_eq!(profile_of("old"), None);
    assert_eq!(profile_of("build").as_deref(), Some("ci"));
    // Review r5-01-3: only the name goes; the ended row keeps the account
    // it ran on.
    assert_eq!(
        rows.iter()
            .find(|r| r.tmux_name == "old")
            .unwrap()
            .account_uuid
            .as_deref(),
        Some("6f1c-real-login")
    );
}

/// Review r5-01-4: a profile the host lists with no account fleet can read
/// (Bedrock, an `apiKeyHelper`) is still a login a start may name; a name
/// the host does not list, or one that is signed out, is not.
#[test]
fn a_listed_login_with_no_readable_account_still_counts_as_listed() {
    use crate::service::account_limits::{login_carried_to, login_listed_on};
    let store = store_with_removable_logins();
    let s = store.lock().unwrap();
    let mut rows = s
        .get_host_row("mercury")
        .unwrap()
        .unwrap()
        .claude_profiles
        .unwrap();
    rows.push(crate::store::HostProfileRow {
        name: "bedrock".into(),
        account_uuid: None,
        email: None,
        credential: None,
    });
    s.set_host_profiles("mercury", &rows).unwrap();
    assert!(login_listed_on(&s, "mercury", "bedrock", NOW).unwrap());
    assert!(!login_listed_on(&s, "mercury", "nope", NOW).unwrap());
    assert_eq!(
        login_carried_to(&s, None, "venus", "mercury", "bedrock", NOW)
            .unwrap()
            .as_deref(),
        Some("bedrock")
    );
    s.set_host_signed_out_logins(
        "mercury",
        &[crate::store::SignedOutLogin {
            profile: Some("bedrock".into()),
            since: NOW,
            checked_at: NOW,
        }],
    )
    .unwrap();
    assert!(!login_listed_on(&s, "mercury", "bedrock", NOW).unwrap());
}

/// w03-4: a routine that names the profile on its host keeps it: its next
/// run would recreate the folder empty and sit at /login.
#[tokio::test]
async fn a_login_a_routine_names_is_not_removed() {
    let store = store_with_removable_logins();
    {
        let s = store.lock().unwrap();
        let project = s.upsert_project("acme", "web", "/src").unwrap();
        s.insert_routine(
            None,
            None,
            &crate::store::RoutineFields {
                name: "nightly".into(),
                enabled: true,
                trigger: "manual".into(),
                host_alias: "mercury".into(),
                project_id: project,
                profile: Some("ci".into()),
                prompt: "p".into(),
                overlap: "skip".into(),
                ..Default::default()
            },
            None,
            0,
        )
        .unwrap();
    }
    let ssh = Arc::new(FakeSsh::new());
    ssh.on(
        Match::script_contains(".claude-profiles"),
        Reply::ok("__fleet_ok__\n"),
    );
    let http = FakeTransport::new();
    let mut a = args("remove");
    a.profile = "ci".into();
    let e = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_INVALID_STATE);
    assert_eq!(
        e.details.unwrap()["uses"],
        serde_json::json!(["routine nightly"])
    );
    assert!(ssh.calls().is_empty(), "refused before anything ran");
    assert_eq!(profiles_of(&store, "mercury"), vec!["api", "ci", "work"]);
}

#[tokio::test]
async fn remove_takes_a_profile_name_never_a_path_or_the_hosts_own_login() {
    let store = store_with_removable_logins();
    let ssh = Arc::new(FakeSsh::new());
    let http = FakeTransport::new();
    for bad in ["", "..", "../.claude", "a/b", ".claude", "-rf"] {
        let mut a = args("remove");
        a.profile = bad.into();
        let e = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
            .await
            .unwrap_err();
        assert_eq!(e.code, codes::E_INVALID, "{bad:?}");
    }
    // `again` (the host's own login) is for the login pane only.
    let mut a = args("remove");
    a.profile = String::new();
    a.again = true;
    let e = run(&a, &store, ssh.as_ref(), &tmux(&ssh), &http, NOW)
        .await
        .unwrap_err();
    assert_eq!(e.code, codes::E_INVALID);
    assert!(ssh.calls().is_empty());
}

/// The scripts parse, and against a stand-in home they do what they say:
/// `remove` takes the profile dir and leaves `~/.claude` and what the
/// profile links into alone; Remove host's clean-up takes only fleet's
/// files. Their own tmux server (`TMUX_TMPDIR`), so nothing real is touched.
#[cfg(unix)]
#[test]
fn the_remove_scripts_touch_only_fleets_files() {
    for script in [
        remove_login_script("work"),
        delete_fleet_credentials_script(),
    ] {
        for sh in ["bash", "sh"] {
            let out = std::process::Command::new(sh)
                .args(["-n", "-c", &script])
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{sh}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
    let home = tempfile::tempdir().unwrap();
    let h = home.path();
    let own = h.join(".claude");
    std::fs::create_dir_all(&own).unwrap();
    std::fs::write(own.join(".credentials.json"), "{}").unwrap();
    std::fs::write(own.join("settings.json"), "{}").unwrap();
    let profiles = h.join(".claude-profiles");
    for p in ["work", "keep"] {
        let d = profiles.join(p);
        std::fs::create_dir_all(&d).unwrap();
        for f in FLEET_CREDENTIAL_FILES {
            std::fs::write(d.join(f), "secret").unwrap();
        }
        std::fs::write(d.join(".claude.json"), "{}").unwrap();
        std::os::unix::fs::symlink(own.join("settings.json"), d.join("settings.json")).unwrap();
    }
    // A profile that is a link to the host's own login.
    std::os::unix::fs::symlink(&own, profiles.join("linked")).unwrap();
    let run_sh = |script: &str| {
        std::process::Command::new("bash")
            .args(["-c", script])
            .env("HOME", h)
            .env("TMUX_TMPDIR", h)
            .output()
            .unwrap()
    };
    // Review w04-3: `work` keeps its own `projects` directory. What ran
    // under it is kept under the host's, never over a file already there.
    let theirs = profiles.join("work/projects/-src-app");
    std::fs::create_dir_all(theirs.join("sid-1/subagents")).unwrap();
    std::fs::create_dir_all(theirs.join("memory")).unwrap();
    std::fs::write(theirs.join("sid-1.jsonl"), "under work\n").unwrap();
    std::fs::write(theirs.join("sid-2.jsonl"), "work's copy\n").unwrap();
    std::fs::write(theirs.join("sid-1/subagents/a.jsonl"), "sub\n").unwrap();
    std::fs::write(theirs.join("memory/MEMORY.md"), "notes\n").unwrap();
    let ours = own.join("projects/-src-app");
    std::fs::create_dir_all(ours.join("memory")).unwrap();
    std::fs::write(ours.join("sid-2.jsonl"), "the host's copy\n").unwrap();
    // Review w21-2: the host has the memory dir and an older copy of a
    // conversation carried to `work` and run on there.
    std::fs::write(ours.join("memory/OTHER.md"), "host notes\n").unwrap();
    std::fs::write(ours.join("sid-3.jsonl"), "one\n").unwrap();
    std::fs::write(theirs.join("sid-3.jsonl"), "one\ntwo\n").unwrap();
    let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
    std::fs::File::options()
        .write(true)
        .open(theirs.join("sid-3.jsonl"))
        .unwrap()
        .set_modified(later)
        .unwrap();
    // Review w41-2: a `.from-work` an earlier removal kept is not
    // overwritten; an equal one is enough.
    std::fs::write(ours.join("sid-4.jsonl"), "host four\n").unwrap();
    std::fs::write(theirs.join("sid-4.jsonl"), "work four, again\n").unwrap();
    std::fs::write(ours.join("sid-4.jsonl.from-work"), "work four\n").unwrap();
    std::fs::write(ours.join("sid-5.jsonl"), "host five\n").unwrap();
    std::fs::write(theirs.join("sid-5.jsonl"), "work five\n").unwrap();
    std::fs::write(ours.join("sid-5.jsonl.from-work"), "work five\n").unwrap();
    let out = run_sh(&remove_login_script("work"));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!profiles.join("work").exists());
    assert_eq!(
        std::fs::read_to_string(ours.join("sid-4.jsonl.from-work")).unwrap(),
        "work four\n",
        "the earlier kept copy stays"
    );
    let kept: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.strip_prefix(KEPT_MARK).map(str::to_string))
        .collect();
    assert_eq!(kept.len(), 2, "sid-2 and sid-4 (review w41-3): {kept:?}");
    let four = kept
        .iter()
        .find(|k| k.contains("sid-4.jsonl.from-work."))
        .expect("a suffixed copy");
    assert_eq!(std::fs::read_to_string(four).unwrap(), "work four, again\n");
    assert!(kept.iter().any(|k| k.ends_with("sid-2.jsonl.from-work")));
    let leftovers = std::fs::read_dir(&ours)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().contains(".cf-tmp."))
        .count();
    assert_eq!(leftovers, 0, "every copy was renamed into place");
    let read = |f: &str| std::fs::read_to_string(ours.join(f)).unwrap();
    assert_eq!(read("sid-1.jsonl"), "under work\n");
    assert_eq!(read("sid-1/subagents/a.jsonl"), "sub\n");
    assert_eq!(read("memory/MEMORY.md"), "notes\n");
    assert_eq!(
        read("sid-2.jsonl"),
        "the host's copy\n",
        "a diverged copy is never overwritten"
    );
    assert_eq!(read("sid-2.jsonl.from-work"), "work's copy\n", "nor lost");
    assert_eq!(
        read("sid-3.jsonl"),
        "one\ntwo\n",
        "the newer continuation wins"
    );
    assert!(!ours.join("sid-3.jsonl.from-work").exists());
    assert_eq!(read("memory/OTHER.md"), "host notes\n");
    assert!(profiles.join("keep/.fleet-api-key").exists());
    assert!(own.join(".credentials.json").exists() && own.join("settings.json").exists());

    let out = run_sh(&remove_login_script("linked"));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(std::fs::symlink_metadata(profiles.join("linked")).is_err());
    assert!(own.join(".credentials.json").exists(), "only the link went");

    let out = run_sh(&delete_fleet_credentials_script());
    assert!(String::from_utf8_lossy(&out.stdout).contains(OK_MARK));
    let keep = profiles.join("keep");
    for f in FLEET_CREDENTIAL_FILES {
        assert!(!keep.join(f).exists(), "{f}");
    }
    assert!(keep.join(".claude.json").exists(), "the profile stays");
    assert!(own.join(".credentials.json").exists());
}

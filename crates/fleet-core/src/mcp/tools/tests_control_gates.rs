//! Who reaches Control's own state through the MCP tools: the pending
//! auto-continue pick (`control_auto_continue`), the paired-client list
//! (`diagnose`), and which hosts `suggest_placement` weighs.

use super::*;
use serde_json::Value;

const PERSON: i64 = 1;

fn tools(s: Store) -> FleetTools {
    s.set_setting(crate::service::hub::SETTING_LOCAL_HOST, "false")
        .unwrap();
    FleetTools::new(
        Arc::new(Mutex::new(s)),
        Arc::new(SshClient::new()),
        CancellationRegistry::new(),
        Arc::new(crate::service::tunnel::TunnelSupervisor::new()),
        McpGuards::new(Arc::new(|_: &guard::ConfirmRequest| {})),
    )
}

fn client(id: i64, name: &str, org_id: Option<i64>, owner: bool) -> Caller {
    Caller {
        api: None,
        host_alias: None,
        client: Some(crate::mcp::auth::ClientRef {
            id,
            name: name.into(),
            trusted: false,
            org_id,
            person_id: Some(if owner { PERSON } else { PERSON + 1 }),
        }),
        mode: TokenMode::Full,
        pane: None,
        is_personal_owner: owner && org_id.is_none(),
        is_fleet_admin: owner && org_id.is_none(),
    }
}

fn host(alias: &str) -> Caller {
    Caller {
        api: None,
        host_alias: Some(alias.into()),
        client: None,
        mode: TokenMode::Full,
        pane: None,
        is_personal_owner: false,
        is_fleet_admin: false,
    }
}

fn json(r: &CallToolResult) -> Value {
    let text: String = r
        .content
        .iter()
        .filter_map(|c| c.as_text().map(|t| t.text.clone()))
        .collect();
    serde_json::from_str(&text).unwrap()
}

fn forbidden(e: McpError) {
    assert!(e.message.starts_with("E_FORBIDDEN"), "{}", e.message);
}

#[test]
fn host_tokens_are_refused_controls_auto_continue_and_diagnose() {
    for tool in ["control_auto_continue", "diagnose"] {
        assert!(guard::NOT_FOR_HOST_TOKENS.contains(&tool), "{tool}");
        assert!(enforce_admin(&host("h"), tool).is_err(), "{tool}");
        assert!(!present::visible_to(&host("h"), tool), "{tool}");
    }
}

/// Review w44-3: starting Control and reading where it runs are the fleet
/// admin's. A per-host token is refused centrally; another person's device
/// and an org-bound one in the handler, before anything is started.
#[tokio::test]
async fn the_operator_tools_are_the_fleet_admins() {
    for tool in ["ensure_operator", "operator_status", "operator_login"] {
        assert!(guard::NOT_FOR_HOST_TOKENS.contains(&tool), "{tool}");
        assert!(enforce_admin(&host("h"), tool).is_err(), "{tool}");
        assert!(!present::visible_to(&host("h"), tool), "{tool}");
    }
    let t = tools(Store::open_in_memory().unwrap());
    for c in [
        client(8, "phone", None, false),
        client(9, "work", Some(5), true),
    ] {
        forbidden(t.ensure_operator(Extension(c.clone())).await.unwrap_err());
        forbidden(t.operator_status(Extension(c)).await.unwrap_err());
    }
    // Nothing was started or recorded by the refused calls.
    assert!(
        crate::service::operator::operator_ref(&t.store.lock().unwrap()).is_none(),
        "a refused ensure_operator must not record an operator"
    );
    // The owner's device and the master read the status; so does Control.
    for c in [
        client(7, "desk", None, true),
        Caller::master(),
        client(
            3,
            crate::service::operator::OPERATOR_CLIENT_NAME,
            None,
            true,
        ),
    ] {
        t.operator_status(Extension(c)).await.unwrap();
    }
}

#[tokio::test]
async fn auto_continue_is_controls_and_its_owners_only() {
    let t = tools(Store::open_in_memory().unwrap());
    let args = |a: &str| {
        Parameters(crate::service::control_continue::AutoContinueArgs {
            action: a.into(),
            turn_seq: None,
        })
    };
    // Another person's device and an org-bound one: not even status.
    for c in [
        client(8, "phone", None, false),
        client(9, "work", Some(5), true),
    ] {
        for a in ["status", "cancel", "take"] {
            forbidden(
                t.control_auto_continue(Extension(c.clone()), args(a))
                    .await
                    .unwrap_err(),
            );
        }
    }
    // Control reads it only.
    let op = client(
        3,
        crate::service::operator::OPERATOR_CLIENT_NAME,
        None,
        true,
    );
    t.control_auto_continue(Extension(op.clone()), args("status"))
        .await
        .unwrap();
    forbidden(
        t.control_auto_continue(Extension(op), args("cancel"))
            .await
            .unwrap_err(),
    );
    // The master and the owner's own device act.
    for c in [Caller::master(), client(7, "phone", None, true)] {
        t.control_auto_continue(Extension(c.clone()), args("status"))
            .await
            .unwrap();
        t.control_auto_continue(Extension(c), args("cancel"))
            .await
            .unwrap();
    }
}

/// Reviews w01-1, w15-1, w19-4: Control's login is read by Control and its
/// owner and chosen by the owner alone. Control's own token is the owner's
/// org-free device, so only the refusal by name keeps it from pinning
/// itself.
#[tokio::test]
async fn controls_login_is_read_by_control_and_chosen_by_its_owner_only() {
    use crate::service::operator_login::{pinned, SETTING_OPERATOR_LOGIN};
    let s = Store::open_in_memory().unwrap();
    let pin = r#"{"host_alias":"mac","profile":"work"}"#;
    s.set_setting(SETTING_OPERATOR_LOGIN, pin).unwrap();
    let t = tools(s);
    let args = |a: &str| {
        Parameters(crate::service::operator_login::OperatorLoginArgs {
            action: a.into(),
            host_alias: Some("mac".into()),
            profile: None,
        })
    };
    // Another person's device and an org-bound one: not even the list.
    for c in [
        client(8, "phone", None, false),
        client(9, "work", Some(5), true),
    ] {
        for a in ["list", "set", "auto"] {
            forbidden(
                t.operator_login(Extension(c.clone()), args(a))
                    .await
                    .unwrap_err(),
            );
        }
    }
    // Control reads it, and is told it may not choose.
    let op = client(
        3,
        crate::service::operator::OPERATOR_CLIENT_NAME,
        None,
        true,
    );
    let listed = json(
        &t.operator_login(Extension(op.clone()), args("list"))
            .await
            .unwrap(),
    );
    assert_eq!(listed["can_choose"], false);
    assert_eq!(listed["pinned"]["profile"], "work");
    for a in ["set", "auto"] {
        let e = t
            .operator_login(Extension(op.clone()), args(a))
            .await
            .unwrap_err();
        assert!(e.message.contains("Control may only read it"), "{a}");
        forbidden(e);
    }
    assert_eq!(
        pinned(&t.store.lock().unwrap()).unwrap().profile.as_deref(),
        Some("work"),
        "a refused call leaves the person's choice alone"
    );
    // The master and the owner's own device choose.
    for c in [Caller::master(), client(7, "desk", None, true)] {
        let listed = json(
            &t.operator_login(Extension(c.clone()), args("list"))
                .await
                .unwrap(),
        );
        assert_eq!(listed["can_choose"], true, "{c:?}");
        t.operator_login(Extension(c), args("auto")).await.unwrap();
    }
    assert!(pinned(&t.store.lock().unwrap()).is_none());
}

#[tokio::test]
async fn diagnose_shows_a_non_owner_caller_only_its_own_client() {
    let s = Store::open_in_memory().unwrap();
    let mine = s.insert_client_token("mine", "sha-mine", "full").unwrap();
    s.insert_client_token("other", "sha-other", "full").unwrap();
    let t = tools(s);
    let names = |v: &Value| -> Vec<String> {
        let mut n: Vec<String> = v["clients"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["name"].as_str().unwrap().to_string())
            .collect();
        n.sort();
        n
    };
    let call = |c: Caller| {
        let t = t.clone();
        async move {
            json(
                &t.diagnose(Extension(c), Parameters(Default::default()))
                    .await
                    .unwrap(),
            )
        }
    };
    assert_eq!(names(&call(Caller::master()).await), ["mine", "other"]);
    assert_eq!(
        names(&call(client(mine.id, "mine", None, false)).await),
        ["mine"]
    );
}

#[tokio::test]
async fn suggest_placement_weighs_only_the_callers_orgs_hosts() {
    let s = Store::open_in_memory().unwrap();
    for h in ["h-a", "h-b"] {
        s.upsert_host(h).unwrap();
    }
    let a = s.add_org("Company A", None, false).unwrap().id;
    let b = s.add_org("Company B", None, false).unwrap().id;
    s.set_host_org("h-a", Some(a)).unwrap();
    s.set_host_org("h-b", Some(b)).unwrap();
    let t = tools(s);
    let hosts_in = |v: &Value| -> Vec<String> {
        let mut out: Vec<String> = ["candidates", "excluded"]
            .iter()
            .flat_map(|k| v[*k].as_array().cloned().unwrap_or_default())
            .map(|r| r["host_alias"].as_str().unwrap().to_string())
            .collect();
        out.sort();
        out.dedup();
        out
    };
    let call = |c: Caller, hosts: Option<Vec<String>>| {
        let t = t.clone();
        async move {
            let p = crate::service::placement::SuggestArgs {
                hosts,
                ..Default::default()
            };
            json(
                &t.suggest_placement(Extension(c), Parameters(p))
                    .await
                    .unwrap(),
            )
        }
    };
    assert_eq!(
        hosts_in(&call(Caller::master(), None).await),
        ["h-a", "h-b"]
    );
    for c in [client(9, "work", Some(a), true), host("h-a")] {
        assert_eq!(hosts_in(&call(c.clone(), None).await), ["h-a"], "{c:?}");
        // Naming another org's host does not reach it either.
        let asked = Some(vec!["h-b".to_string()]);
        assert!(hosts_in(&call(c, asked).await).is_empty());
    }
}

/// Review w44-4: a device bound to org A may not make the hub scan, probe or
/// write on org B's host through the host-addressed session tools. Refused
/// before any ssh, so this needs no host.
#[tokio::test]
async fn a_bound_device_is_refused_the_host_tools_on_another_orgs_host() {
    let s = Store::open_in_memory().unwrap();
    for h in ["h-a", "h-b"] {
        s.upsert_host(h).unwrap();
    }
    let a = s.add_org("Company A", None, false).unwrap().id;
    let b = s.add_org("Company B", None, false).unwrap().id;
    s.set_host_org("h-a", Some(a)).unwrap();
    s.set_host_org("h-b", Some(b)).unwrap();
    let project = s.upsert_project("acme", "api", "/src/acme").unwrap();
    let t = tools(s);
    let bound = client(9, "contractor", Some(a), false);
    let outside = |e: McpError| {
        assert!(e.message.starts_with("E_FORBIDDEN"), "{}", e.message);
        assert!(
            e.message.contains("outside this client's org"),
            "{}",
            e.message
        );
    };
    fn p<T: serde::de::DeserializeOwned>(v: Value) -> T {
        serde_json::from_value(v).unwrap()
    }
    outside(
        t.discover_lost_sessions(
            Extension(bound.clone()),
            Parameters(p(serde_json::json!({ "host_alias": "h-b" }))),
        )
        .await
        .unwrap_err(),
    );
    outside(
        t.restore_host_sessions(
            Extension(bound.clone()),
            Parameters(p(
                serde_json::json!({ "host_alias": "h-b", "dry_run": true }),
            )),
        )
        .await
        .unwrap_err(),
    );
    outside(
        t.place_transcript(
            Extension(bound.clone()),
            Parameters(p(serde_json::json!({
                "host_alias": "h-b",
                "claude_session_id": "0c0ffee0-0000-4000-8000-000000000000",
                "project_id": project,
            }))),
        )
        .await
        .unwrap_err(),
    );
    outside(
        t.lost_target(
            Extension(bound.clone()),
            Parameters(p(serde_json::json!({
                "host_alias": "h-b",
                "claude_session_id": "0c0ffee0-0000-4000-8000-000000000000",
                "cwd": "/src/acme",
            }))),
        )
        .await
        .unwrap_err(),
    );
    outside(
        t.list_host_worktrees(
            Extension(bound),
            Parameters(p(
                serde_json::json!({ "host_alias": "h-b", "project_id": project }),
            )),
        )
        .await
        .unwrap_err(),
    );
}

/// Review w88-3: a device bound to org A reads only the Claude accounts A's
/// hosts are logged in to, and another org's host is no host to its
/// headroom check. The master reads every account.
#[tokio::test]
async fn a_bound_device_reads_only_its_orgs_accounts() {
    let s = Store::open_in_memory().unwrap();
    let a = s.add_org("Company A", None, false).unwrap().id;
    let b = s.add_org("Company B", None, false).unwrap().id;
    for (h, org, uuid) in [("h-a", a, "ua"), ("h-b", b, "ub")] {
        s.upsert_host(h).unwrap();
        s.set_host_org(h, Some(org)).unwrap();
        s.upsert_account(&crate::store::AccountRow {
            uuid: uuid.into(),
            ..Default::default()
        })
        .unwrap();
        s.set_host_account(h, Some(uuid)).unwrap();
    }
    let t = tools(s);
    let uuids = |v: Value, key: &str| -> Vec<String> {
        let mut out: Vec<String> = v
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r[key].as_str().unwrap().to_string())
            .collect();
        out.sort();
        out
    };
    let bound = client(9, "work", Some(a), false);
    for (c, want) in [
        (Caller::master(), vec!["ua", "ub"]),
        (bound.clone(), vec!["ua"]),
    ] {
        let listed = json(&t.list_accounts(Extension(c.clone())).await.unwrap());
        assert_eq!(uuids(listed, "uuid"), want, "{c:?}");
        let usage = json(&t.account_usage(Extension(c.clone())).await.unwrap());
        assert_eq!(uuids(usage, "account_uuid"), want, "{c:?}");
    }
    let headroom = |c: Caller, host: &str| {
        let t = t.clone();
        let p: crate::service::account_limits::CheckAccountHeadroomArgs =
            serde_json::from_value(serde_json::json!({ "host_alias": host })).unwrap();
        async move { t.check_account_headroom(Extension(c), Parameters(p)).await }
    };
    let e = headroom(bound.clone(), "h-b").await.unwrap_err();
    assert!(e.message.starts_with("E_NOTFOUND"), "{}", e.message);
    headroom(bound, "h-a").await.unwrap();
    headroom(Caller::master(), "h-b").await.unwrap();
}

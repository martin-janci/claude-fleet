//! Tauri IPC wrappers for the MCP control-API Settings panel.
//!
//! `mcp_status` reports the current state; `mcp_configure` persists the
//! enable/port/token settings and starts or stops the server live (no app
//! restart). The server logic lives in the top-level `mcp` module.
//!
//! Track B additions: per-host token management (`list_host_tokens`,
//! `set_host_token_mode`, `rotate_host_token`), the destructive-call
//! confirmation toggle (`confirm_destructive` on `mcp_configure`) and its
//! answer path (`mcp_confirm`, `mcp_pending_confirms`).

use crate::backend::FleetBackend;
use fleet_core::cancel::CancellationRegistry;
use fleet_core::ipc_error::lock;
use fleet_core::ipc_error::{codes, IpcError};
use fleet_core::mcp::guard::ConfirmRequest;
use fleet_core::mcp::settings::{ensure_master_token, McpSettings};
use fleet_core::mcp::{self, McpGuards, McpRuntime};
use fleet_core::service::hooks_install;
use fleet_core::service::hub::HubBase;
use fleet_core::ssh::SshClient;
use fleet_core::store::Store;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use tauri::State;

#[derive(Serialize)]
pub struct McpStatus {
    /// The persisted on/off setting — may be `true` even when `running` is
    /// `false` (e.g. the configured port was already in use).
    pub enabled: bool,
    /// Whether the server is actually listening right now.
    pub running: bool,
    pub port: u16,
    /// The master bearer token (desktop / local clients). Generated on first
    /// read. Provisioned hosts get their own tokens — see `list_host_tokens`.
    pub token: String,
    /// Convenience: the full streamable-HTTP endpoint URL.
    pub url: String,
    /// The most recent start failure, if any.
    pub bind_error: Option<String>,
    /// `mcp.confirm_destructive`: every tool in `mcp::guard::CONFIRM_TOOLS`
    /// (broadcast, kill, delete_worktree, set_clipboard, repair_session,
    /// cancel_task, move_session) needs a desktop confirmation. Default off.
    pub confirm_destructive: bool,
}

#[derive(Deserialize)]
pub struct McpConfigureArgs {
    /// Desired on/off state.
    pub enabled: bool,
    /// New localhost port; `None` keeps the current one.
    pub port: Option<u16>,
    /// When `true`, mint a fresh master token (invalidates existing clients).
    pub regenerate_token: bool,
    /// New value for `mcp.confirm_destructive`; `None` keeps the current one.
    #[serde(default)]
    pub confirm_destructive: Option<bool>,
}

/// Read the persisted settings + live runtime into an `McpStatus`. Generates
/// and persists a token on first call so the UI always has one to display.
fn status(store: &Mutex<Store>, runtime: &Mutex<McpRuntime>) -> Result<McpStatus, IpcError> {
    let (enabled, port, token, confirm_destructive) = {
        let s = lock(store)?;
        let cfg = McpSettings::read(&s)?;
        let token = ensure_master_token(&s)?;
        (cfg.enabled, cfg.port, token, cfg.confirm_destructive)
    };
    let rt = lock(runtime)?;
    Ok(McpStatus {
        enabled,
        running: rt.is_running(),
        port,
        token,
        url: format!("http://127.0.0.1:{port}/mcp"),
        bind_error: rt.last_error().map(str::to_string),
        confirm_destructive,
    })
}

#[tauri::command(async)]
pub fn mcp_status(
    backend: State<'_, Arc<FleetBackend>>,
    store: State<'_, Arc<Mutex<Store>>>,
    runtime: State<'_, Mutex<McpRuntime>>,
) -> Result<McpStatus, IpcError> {
    backend.refuse_local_only("mcp_status")?;
    status(&store, &runtime)
}

// Seven `State` parameters plus the args. Every one is injected by Tauri, not
// passed by a caller, so the argument count is a property of what this command
// touches rather than of its interface — the readability the lint protects is
// not at risk here.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn mcp_configure(
    args: McpConfigureArgs,
    backend: State<'_, Arc<FleetBackend>>,
    store: State<'_, Arc<Mutex<Store>>>,
    ssh: State<'_, Arc<SshClient>>,
    reg: State<'_, Arc<CancellationRegistry>>,
    runtime: State<'_, Mutex<McpRuntime>>,
    tunnels: State<'_, Arc<fleet_core::service::tunnel::TunnelSupervisor>>,
    guards: State<'_, McpGuards>,
) -> Result<McpStatus, IpcError> {
    backend.refuse_local_only("mcp_configure")?;
    // 1. Persist the requested settings.
    {
        let s = lock(&store)?;
        // Through `set_owned` (review w20-10): these are registered keys, so
        // a change belongs in Settings › History like any other. The token
        // is not registered and stays a bare write, out of the audit trail.
        use fleet_core::service::settings::{set_owned, Actor};
        if let Some(p) = args.port {
            set_owned(&s, mcp::SETTING_PORT, &p.to_string(), Actor::Person)?;
        }
        if args.regenerate_token {
            s.set_setting(mcp::SETTING_TOKEN, &mcp::generate_token())?;
        }
        if let Some(c) = args.confirm_destructive {
            set_owned(
                &s,
                mcp::guard::SETTING_CONFIRM_DESTRUCTIVE,
                if c { "true" } else { "false" },
                Actor::Person,
            )?;
        }
        set_owned(
            &s,
            mcp::SETTING_ENABLED,
            if args.enabled { "true" } else { "false" },
            Actor::Person,
        )?;
    }

    // 2. Stop whatever is running — a port/token change is applied by restart.
    {
        let mut rt = lock(&runtime)?;
        rt.stop();
    }
    if !args.enabled {
        tunnels.stop_all();
    }

    // 3. If enabled, (re)start with the persisted port + token.
    if args.enabled {
        let (port, token) = {
            let s = lock(&store)?;
            (McpSettings::read(&s)?.port, ensure_master_token(&s)?)
        };
        let result = mcp::start(
            Arc::clone(&store),
            Arc::clone(&ssh),
            Arc::clone(&reg),
            Arc::clone(&tunnels),
            guards.inner().clone(),
            std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            port,
            token,
            Vec::new(),
        )
        .await;
        // Best-effort: the server is already up, so a bad `hub.public_url`
        // must not abort before its shutdown handle is recorded below.
        let base = match lock(&store).and_then(|s| HubBase::read(&s)) {
            Ok(base) => Some(base),
            Err(e) => {
                tracing::warn!(error = %e, "[mcp] cannot resolve the hub base URL");
                None
            }
        };
        let mut rt = lock(&runtime)?;
        match result {
            Ok(shutdown) => {
                // Re-establish tunnels for already-provisioned hosts (best-effort).
                if let Some(base) = &base {
                    if let Err(e) =
                        fleet_core::service::provision::reestablish_tunnels(&store, &tunnels, base)
                    {
                        tracing::warn!(error = %e, "[mcp] re-establishing host tunnels failed");
                    }
                }
                rt.set_running(shutdown);
            }
            Err(e) => rt.set_error(e),
        }
        let started = rt.is_running();
        drop(rt);
        // Q8 / R10: a local host with no fleet hook never reports turns, so
        // `turn_seq` never moves. Enabling the API installs it (best-effort,
        // same idempotent merge as the Settings button, user hooks kept).
        if let (true, Some(base)) = (started, &base) {
            hooks_install::auto_install_local_hook(&store, base);
        }
    }

    // 4. Return the resulting status.
    status(&store, &runtime)
}

#[tauri::command]
pub async fn provision_hosts(
    rotate: Option<bool>,
    // Orbit Fleet 4.7: re-provision one host from its detail.
    host: Option<String>,
    backend: State<'_, Arc<FleetBackend>>,
    store: State<'_, Arc<Mutex<Store>>>,
    ssh: State<'_, Arc<SshClient>>,
    tunnels: State<'_, Arc<fleet_core::service::tunnel::TunnelSupervisor>>,
    runtime: State<'_, Mutex<McpRuntime>>,
) -> Result<Vec<fleet_core::service::provision::HostProvisionResult>, IpcError> {
    // Standalone, the hooks and MCP entry point at this app's own control
    // API: with it off they would post to a port nothing serves while the
    // host read "provisioned" (review w13-5). Paired, they point at the hub.
    if backend.hub().is_none() {
        require_control_api_running(&runtime)?;
    }
    routed::provision_hosts(
        &backend,
        rotate.unwrap_or(false),
        host,
        &store,
        &ssh,
        &tunnels,
    )
    .await
}

// ---------------------------------------------------------------------------
// Per-host tokens
// ---------------------------------------------------------------------------

/// A host's token row WITHOUT the token itself — the frontend only needs to
/// know that one exists, its mode, and when it was minted.
#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
pub struct HostTokenInfo {
    pub host_alias: String,
    /// `full` | `readonly`.
    pub mode: String,
    pub created_at: i64,
    /// The last request the token authenticated, at minute grain.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<i64>,
    /// When a fresh token last replaced the host's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rotated_at: Option<i64>,
    /// Set only by `rotate_host_token`: a non-fatal re-provision warning,
    /// e.g. a WSL distribution whose hooks cannot reach the desktop.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

impl From<fleet_core::store::HostTokenRow> for HostTokenInfo {
    fn from(r: fleet_core::store::HostTokenRow) -> Self {
        Self {
            host_alias: r.host_alias,
            mode: r.mode,
            created_at: r.created_at,
            last_used_at: r.last_used_at,
            rotated_at: r.rotated_at,
            warning: None,
        }
    }
}

#[tauri::command(async)]
pub fn list_host_tokens(
    backend: State<'_, Arc<FleetBackend>>,
    store: State<'_, Arc<Mutex<Store>>>,
) -> Result<Vec<HostTokenInfo>, IpcError> {
    backend.refuse_local_only("list_host_tokens")?;
    let s = lock(&store)?;
    Ok(s.list_host_tokens()?
        .into_iter()
        .map(HostTokenInfo::from)
        .collect())
}

/// Pure: validate a mode string from the frontend.
pub fn parse_mode(mode: &str) -> Result<&'static str, IpcError> {
    match mode {
        "full" => Ok("full"),
        "readonly" => Ok("readonly"),
        other => Err(IpcError::new(
            codes::E_INVALID,
            format!("token mode must be 'full' or 'readonly', got {other:?}"),
        )),
    }
}

#[tauri::command(async)]
pub fn set_host_token_mode(
    host_alias: String,
    mode: String,
    backend: State<'_, Arc<FleetBackend>>,
    store: State<'_, Arc<Mutex<Store>>>,
) -> Result<HostTokenInfo, IpcError> {
    backend.refuse_local_only("set_host_token_mode")?;
    fleet_core::validate::host_alias(&host_alias)?;
    let mode = parse_mode(&mode)?;
    let s = lock(&store)?;
    s.set_host_token_mode(&host_alias, mode)?;
    s.get_host_token(&host_alias)?
        .map(HostTokenInfo::from)
        .ok_or_else(|| IpcError::new(codes::E_NOTFOUND, "host token vanished"))
}

/// Mint a fresh token for one host and re-provision it (the new token is
/// written to the host's `~/.claude.json` + hook block and only persisted
/// once that succeeded, so an unreachable host keeps its old token).
#[tauri::command]
pub async fn rotate_host_token(
    host_alias: String,
    backend: State<'_, Arc<FleetBackend>>,
    store: State<'_, Arc<Mutex<Store>>>,
    ssh: State<'_, Arc<SshClient>>,
    tunnels: State<'_, Arc<fleet_core::service::tunnel::TunnelSupervisor>>,
    runtime: State<'_, Mutex<McpRuntime>>,
) -> Result<HostTokenInfo, IpcError> {
    backend.refuse_local_only("rotate_host_token")?;
    fleet_core::validate::host_alias(&host_alias)?;
    require_control_api_running(&runtime)?;
    let base = HubBase::read(&*lock(&store)?)?;
    let warning = fleet_core::service::provision::provision_host_with_token(
        &store,
        &*ssh,
        &tunnels,
        &host_alias,
        &base,
        true,
    )
    .await?;
    let s = lock(&store)?;
    s.get_host_token(&host_alias)?
        .map(|r| HostTokenInfo {
            warning,
            ..HostTokenInfo::from(r)
        })
        .ok_or_else(|| IpcError::new(codes::E_NOTFOUND, "host token vanished"))
}

// ---------------------------------------------------------------------------
// Destructive-call confirmation
// ---------------------------------------------------------------------------

/// Answer a `mcp:confirm-required` prompt. Returns `false` when the nonce is
/// unknown or expired (the agent will be handed a fresh one on retry). On a
/// hub-backed desktop the waiting call sits in the hub's queue, so the answer
/// goes there (`answer_mcp_confirm`, redesign step 9.2).
#[tauri::command]
pub async fn mcp_confirm(
    nonce: String,
    approved: bool,
    backend: State<'_, Arc<FleetBackend>>,
    guards: State<'_, McpGuards>,
) -> Result<bool, IpcError> {
    routed::mcp_confirm(&backend, &guards, nonce, approved).await
}

/// Outstanding confirmation requests in full (oldest first): what the
/// dialog and Control's confirm cards (redesign step 9.2) show after a
/// reload or a `confirm:changed`, with the summary the person approves. The
/// hub's queue on a hub-backed desktop (`mcp_confirms`).
#[tauri::command]
pub async fn mcp_pending_confirms(
    backend: State<'_, Arc<FleetBackend>>,
    guards: State<'_, McpGuards>,
) -> Result<Vec<ConfirmRequest>, IpcError> {
    routed::mcp_pending_confirms(&backend, &guards).await
}

/// What Control's agent handed on, newest first (redesign step 9.3): the
/// receipts Control draws its chips and cards from. The hub's on a
/// hub-backed desktop (`control_handoffs`), where the agent runs.
#[tauri::command]
pub async fn control_handoffs(
    limit: Option<i64>,
    backend: State<'_, Arc<FleetBackend>>,
    store: State<'_, Arc<Mutex<Store>>>,
) -> Result<Vec<fleet_core::store::ControlHandoffRow>, IpcError> {
    routed::control_handoffs(&backend, &store, limit).await
}

/// Control's journal and thread mutes (Control review F10, F12): read it,
/// or mute / unmute a thread from the Control threads column. The hub's on
/// a hub-backed desktop (`control_journal`), where the agent runs.
#[tauri::command]
pub async fn control_journal(
    args: fleet_core::service::control_journal::JournalArgs,
    backend: State<'_, Arc<FleetBackend>>,
    store: State<'_, Arc<Mutex<Store>>>,
) -> Result<serde_json::Value, IpcError> {
    routed::control_journal(&backend, &store, args).await
}

pub(crate) mod routed {
    use super::*;
    use serde_json::json;

    /// A hub from before the journal refuses the tool as a protocol error,
    /// and it keeps none: nothing to show, nothing muted.
    pub async fn control_journal(
        backend: &FleetBackend,
        store: &Mutex<Store>,
        args: fleet_core::service::control_journal::JournalArgs,
    ) -> Result<serde_json::Value, IpcError> {
        match backend.hub() {
            Some(hub) => older_hub(
                hub.route(
                    "control_journal",
                    &serde_json::to_value(&args).unwrap_or_default(),
                )
                .await,
                serde_json::Value::Null,
            ),
            None => fleet_core::service::control_journal::call(
                store,
                &args,
                fleet_core::store::now_unix(),
            ),
        }
    }

    /// Paired with a hub, "Re-provision this host" asks the hub to refresh
    /// that one host's content (skills, CLAUDE.md block, hooks), which the
    /// hub's owner's device may do. Anything wider — every host, or a token
    /// rotation — rewrites tokens and `~/.claude.json`, which stays the
    /// hub operator's; so does any provisioning that would run from here and
    /// point the hooks at this app instead of the hub.
    pub async fn provision_hosts(
        backend: &FleetBackend,
        rotate: bool,
        host: Option<String>,
        store: &Mutex<Store>,
        ssh: &SshClient,
        tunnels: &Arc<fleet_core::service::tunnel::TunnelSupervisor>,
    ) -> Result<Vec<fleet_core::service::provision::HostProvisionResult>, IpcError> {
        if let Some(hub) = backend.hub() {
            if let (Some(host), false) = (&host, rotate) {
                return hub.reprovision_host(host).await;
            }
            backend.refuse_local_only("provision_hosts")?;
        }
        let base = HubBase::read(&*lock(store)?)?;
        fleet_core::service::provision::provision_hosts(
            store,
            ssh,
            tunnels,
            &base,
            fleet_core::service::provision::ProvisionScope {
                rotate,
                only_host: host,
                ..Default::default()
            },
        )
        .await
    }

    /// A hub from before the receipts (contract < 14) refuses the tool as a
    /// protocol error, and it never wrote one: nothing to show.
    pub async fn control_handoffs(
        backend: &FleetBackend,
        store: &Mutex<Store>,
        limit: Option<i64>,
    ) -> Result<Vec<fleet_core::store::ControlHandoffRow>, IpcError> {
        match backend.hub() {
            Some(hub) => older_hub(
                hub.route("control_handoffs", &json!({ "limit": limit }))
                    .await,
                Vec::new(),
            ),
            None => fleet_core::service::control_handoffs::list(store, limit),
        }
    }

    pub async fn mcp_confirm(
        backend: &FleetBackend,
        guards: &McpGuards,
        nonce: String,
        approved: bool,
    ) -> Result<bool, IpcError> {
        match backend.hub() {
            Some(hub) => older_hub(
                hub.route(
                    "mcp_confirm",
                    &json!({ "nonce": nonce, "approved": approved }),
                )
                .await,
                false,
            ),
            // `answer`: the operator's approved call runs and Control is
            // told (review 2026-10-17, F1), as on a hub.
            None => Ok(guards.confirms.answer(&nonce, approved)),
        }
    }

    /// A hub from before the confirm tools (contract < 14) refuses them as a
    /// protocol error. It also refused every call that needed a person, so
    /// its queue is empty: answer what this desktop answered before routing.
    fn older_hub<T>(r: Result<T, IpcError>, before: T) -> Result<T, IpcError> {
        match r {
            Err(e) if e.code == codes::E_HUB_PROTOCOL => Ok(before),
            r => r,
        }
    }

    pub async fn mcp_pending_confirms(
        backend: &FleetBackend,
        guards: &McpGuards,
    ) -> Result<Vec<ConfirmRequest>, IpcError> {
        match backend.hub() {
            Some(hub) => older_hub(
                hub.route("mcp_pending_confirms", &json!({})).await,
                Vec::new(),
            ),
            None => Ok(guards.confirms.pending()),
        }
    }
}

// ---------------------------------------------------------------------------
// Hook installation (logic in `service::hooks_install`)
// ---------------------------------------------------------------------------

/// Install (or update) the fleet hook in the local `~/.claude/settings.json`.
///
/// Uses the `local` host's own per-host token (minted here if the host was
/// never provisioned), so hook traffic from local sessions is attributed to
/// `local` like any other host. The file is written 0600 because it now
/// carries the token.
///
/// Only supports `host_alias == "local"` — remote hosts get their hook block
/// from `provision_hosts`, which also sets up the tunnel the hook needs.
#[tauri::command(async)]
pub fn install_fleet_hook(
    host_alias: String,
    backend: State<'_, Arc<FleetBackend>>,
    store: State<'_, Arc<Mutex<Store>>>,
    runtime: State<'_, Mutex<McpRuntime>>,
) -> Result<String, IpcError> {
    backend.refuse_local_only("install_fleet_hook")?;
    fleet_core::service::hub::ensure_local_allowed("local")?;
    if host_alias != "local" {
        return Err(IpcError::new(
            codes::E_UNSUPPORTED,
            "install_fleet_hook only supports the local host; use Provision hosts for remote ones",
        ));
    }

    // Token first: with no master token it refuses with `E_NO_TOKEN`.
    let token = hooks_install::local_hook_token(&store)?;
    let base = HubBase::read(&*lock(&store)?)?;

    require_control_api_running(&runtime)?;

    let settings_path = hooks_install::local_settings_path()?;
    // The SessionStart form follows `work.session_start_context`, as the
    // enable-time auto-install and remote provisioning do; the plain
    // `install_hook_at` would downgrade a synchronous install to async.
    let sync_start = fleet_core::service::settings::get_bool(
        &*lock(&store)?,
        fleet_core::service::settings::WORK_SESSION_START_CONTEXT,
    );
    hooks_install::install_hook_at_with(&settings_path, &base.hook_url(), &token, sync_start)?;

    Ok(format!(
        "Hook installed at {} (http hook, bearer header)\nSettings written to {}",
        base.hook_url(),
        settings_path.display()
    ))
}

/// `E_NOT_RUNNING` unless this app's control API is serving: what a hook
/// or MCP entry written for a standalone desktop points at.
fn require_control_api_running(runtime: &Mutex<McpRuntime>) -> Result<(), IpcError> {
    if lock(runtime)?.is_running() {
        return Ok(());
    }
    Err(IpcError::new(
        codes::E_NOT_RUNNING,
        "MCP server is not running — enable it in Settings → Control API first",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parse_mode_accepts_only_known_modes() {
        assert_eq!(parse_mode("full").unwrap(), "full");
        assert_eq!(parse_mode("readonly").unwrap(), "readonly");
        assert_eq!(parse_mode("admin").unwrap_err().code, "E_INVALID");
        assert_eq!(parse_mode("").unwrap_err().code, "E_INVALID");
    }

    #[test]
    fn host_token_info_never_carries_the_token() {
        let info = HostTokenInfo::from(fleet_core::store::HostTokenRow {
            host_alias: "mefistos".into(),
            token: "s3cret".into(),
            created_at: 7,
            mode: "readonly".into(),
            last_used_at: Some(9),
            rotated_at: None,
        });
        let json = serde_json::to_string(&info).unwrap();
        assert!(!json.contains("s3cret"), "{json}");
        assert_eq!(
            info,
            HostTokenInfo {
                host_alias: "mefistos".into(),
                mode: "readonly".into(),
                created_at: 7,
                last_used_at: Some(9),
                rotated_at: None,
                warning: None,
            }
        );
        // No warning → the field is absent on the wire (list / set_mode).
        assert!(!json.contains("warning"), "{json}");
    }

    #[test]
    fn host_token_info_carries_a_rotate_warning() {
        let info = HostTokenInfo {
            warning: Some("hooks can't reach the desktop".into()),
            ..HostTokenInfo::from(fleet_core::store::HostTokenRow {
                host_alias: "wsl-ubuntu".into(),
                token: "s3cret".into(),
                created_at: 7,
                mode: "full".into(),
                last_used_at: None,
                rotated_at: Some(8),
            })
        };
        let v = serde_json::to_value(&info).unwrap();
        assert_eq!(v["warning"], "hooks can't reach the desktop");
        assert_eq!(v["host_alias"], "wsl-ubuntu");
    }
}

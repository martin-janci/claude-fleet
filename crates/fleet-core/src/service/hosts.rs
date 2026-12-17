//! Service layer for SSH host management — transport-agnostic logic over
//! `store/` helpers plus `ssh_config.rs` (discovery) and any `ssh::SshExec`
//! (probing). Called by both the Tauri command wrappers and the MCP server.

use crate::cancel::CancellationRegistry;
use crate::ipc_error::lock;
use crate::ipc_error::{codes, IpcError};
use crate::service::tunnel::TunnelSupervisor;
use crate::shell::quote;
use crate::ssh::SshExec;
use crate::ssh_config::{self, SshHost};
use crate::store::{HostRow, Store};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// The hosts this machine can add: every `~/.ssh/config` alias, then, on
/// Windows, each WSL distribution the last [`crate::wsl::refresh`] found
/// (an alias the config already has stays the SSH host). This reads the
/// table as it is; [`discover_hosts_fresh`] (the Add-host dialog) first
/// detects again when that is due.
pub fn discover_hosts() -> Result<Vec<SshHost>, IpcError> {
    let mut hosts = ssh_config::load_user_config();
    for (alias, distro) in crate::wsl::hosts() {
        if hosts.iter().any(|h| h.alias == alias) {
            continue;
        }
        hosts.push(SshHost {
            alias,
            hostname: Some(format!("WSL: {distro}")),
            user: None,
            port: None,
            proxied: false,
        });
    }
    Ok(hosts)
}

/// [`discover_hosts`] for the Add-host dialog: waits for a WSL detection
/// still running (startup's, say), or runs one more when the last is stale
/// ([`crate::wsl::refresh_if_due`]), so a distribution installed since is
/// listed without a restart. Everywhere but Windows that is a no-op. The
/// `~/.ssh/config` read runs on a blocking thread.
pub async fn discover_hosts_fresh() -> Result<Vec<SshHost>, IpcError> {
    crate::wsl::refresh_if_due().await;
    tokio::task::spawn_blocking(discover_hosts)
        .await
        .map_err(|e| IpcError::new(codes::E_INTERNAL, format!("discover hosts: {e}")))?
}

/// Every registered host, each carrying the one thing M1 ever says about a
/// session nobody can speak for: [`HostRow::unclaimed_sessions`].
///
/// **Who gets the count is R5-d, and it is a two-way split, not a scale.**
///
/// * the hub's own reader ([`ViewScope::internal`] — the standalone
///   desktop, which is one person's machine by construction) and the ONE
///   live person on a single-person hub: the count;
/// * everybody else, the master on a hub with two people included: `None`.
///
/// `None`, never `Some(0)`: `0` is a claim about the host, and a caller who
/// may not know is not entitled to it. On a hub with more than one person
/// the count reaches a human only through `fleet-hub session unclaimed` —
/// shell access on the hub machine — and through no API surface at all.
/// Org administration phase D defined who administers a host, and the
/// count follows it ([`ViewScope::sees_unclaimed_count`]): the hub's owner
/// and the admins of the company that owns the hub on every host, an org's
/// admins on its own hosts when the hub's owner switched that on.
///
/// The master is resolved to the hub's personal owner for this read like
/// any other (`Caller::view_scope`), so on a hub with two people it is
/// served the count as that owner, a host administrator — not because it
/// is the master token.
///
/// [`ViewScope::internal`]: crate::service::view_scope::ViewScope::internal
pub fn list_hosts(
    store: &Mutex<Store>,
    scope: &crate::service::view_scope::ViewScope,
) -> Result<Vec<HostRow>, IpcError> {
    let s = lock(store)?;
    let mut rows = s.list_hosts().map_err(IpcError::from)?;
    if rows.iter().any(|h| scope.sees_unclaimed_count(h.org_id)) {
        let counts = s.unclaimed_counts_by_host()?;
        for h in &mut rows {
            if !scope.sees_unclaimed_count(h.org_id) {
                continue;
            }
            // Absent from the map is a real zero for a caller entitled to
            // the answer — and stays `None` for everyone else, which is
            // what the two values mean apart.
            h.unclaimed_sessions = Some(counts.get(&h.alias).copied().unwrap_or(0));
        }
    }
    Ok(rows)
}

/// The hosts a fleet-wide loop may touch: every non-hidden row, and `local`
/// only when this process has a local host (`hub.local_host`). ONE rule for
/// reconcile, usage collection, the account-usage poll, GC, the worktree
/// prune and the repair tick (hub-ops F6): before this each loop carried
/// its own filter, and the copied `local` row on the hub was hidden for
/// reconcile, skipped by a different gate for usage, and still collected
/// by GC. Reachability stays with the caller — a probe loop must see an
/// unreachable host to re-probe it, a kill loop must not.
pub fn active_hosts(rows: Vec<HostRow>, local_enabled: bool) -> Vec<HostRow> {
    rows.into_iter()
        .filter(|h| is_active(h, local_enabled))
        .collect()
}

/// The single definition behind [`active_hosts`]: not hidden, and not
/// `local` when this process has no local host. Reachability is not part
/// of it (see [`active_hosts`]).
pub fn is_active(h: &HostRow, local_enabled: bool) -> bool {
    !h.hidden && (local_enabled || h.alias != crate::service::projects::LOCAL_HOST)
}

/// One agent host, as `agent_status` reports it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AgentHostStatus {
    pub alias: String,
    /// A `fleet-agent` is connected for this host right now.
    pub connected: bool,
    /// Unix seconds the live connection was registered; `None` when offline.
    pub connected_at: Option<i64>,
    pub agent_version: Option<String>,
    pub host_name: Option<String>,
    pub os: Option<String>,
    /// Two fleet-agents keep taking this host's connection from each other
    /// (the same token on two machines, or a leftover service beside a
    /// reinstall): since when, how often, and which. Absent when not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duplicate: Option<crate::agent::DuplicateAgent>,
}

/// What `agent_status` answers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AgentStatusReport {
    /// This server accepts agent connections (a hub). `false` on the desktop,
    /// which reaches every host over SSH.
    pub enabled: bool,
    /// Every host on the agent transport, connected or not, by alias.
    pub hosts: Vec<AgentHostStatus>,
}

/// Which agent hosts have a `fleet-agent` connected, since when, and which
/// version — every host whose transport is `agent`, so an offline one is
/// listed too.
pub fn agent_status(
    store: &Mutex<Store>,
    registry: Option<&crate::agent::AgentRegistry>,
) -> Result<AgentStatusReport, IpcError> {
    let agent_hosts: Vec<String> = {
        let s = lock(store)?;
        s.list_hosts()?
            .into_iter()
            .filter(|h| h.transport == "agent")
            .map(|h| h.alias)
            .collect()
    };
    let live = registry.map(|r| r.snapshot()).unwrap_or_default();
    let mut hosts: Vec<AgentHostStatus> = agent_hosts
        .into_iter()
        .map(|alias| match live.iter().find(|a| a.alias == alias) {
            Some(a) => AgentHostStatus {
                duplicate: registry.and_then(|r| r.duplicate(&alias)),
                alias,
                connected: true,
                connected_at: Some(a.connected_at),
                agent_version: Some(a.agent_version.clone()),
                host_name: Some(a.host_name.clone()),
                os: Some(a.os.clone()),
            },
            None => AgentHostStatus {
                duplicate: registry.and_then(|r| r.duplicate(&alias)),
                alias,
                connected: false,
                connected_at: None,
                agent_version: None,
                host_name: None,
                os: None,
            },
        })
        .collect();
    hosts.sort_by(|a, b| a.alias.cmp(&b.alias));
    Ok(AgentStatusReport {
        enabled: registry.is_some(),
        hosts,
    })
}

pub fn list_accounts(store: &Mutex<Store>) -> Result<Vec<crate::store::AccountRow>, IpcError> {
    let s = lock(store)?;
    s.list_accounts().map_err(IpcError::from)
}

/// The Claude accounts an org-fenced caller sees: those a host in its
/// scope is logged in to, by its own login or a profile. `None` for an
/// unfenced caller, who sees every account. A device bound to one company
/// never reads another company's billing emails, plans or usage (review
/// w88-3), as `suggest_placement` never weighs another org's logins.
pub fn accounts_in_scope(
    s: &Store,
    scope: &crate::service::orgs::OrgScope,
) -> Option<std::collections::HashSet<String>> {
    // This is the org boundary, not a privacy fence: accounts are the
    // logins of hosts, and a host belongs to an org, never to a person, so
    // an unfenced caller (a person's own device included) sees them all, as
    // it sees every host.
    if matches!(scope, crate::service::orgs::OrgScope::All) {
        return None;
    }
    Some(
        crate::service::health::hosts_in_scope(s, scope)
            .into_iter()
            .flat_map(|h| {
                let profiles: Vec<String> = h
                    .claude_profiles
                    .iter()
                    .flatten()
                    .filter_map(|p| p.account_uuid.clone())
                    .collect();
                h.account_uuid.into_iter().chain(profiles)
            })
            .collect(),
    )
}

#[derive(Serialize, Deserialize, rmcp::schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars", rename = "AddHostParams")]
pub struct AddHostArgs {
    /// Fleet alias: letters, digits, dashes.
    pub alias: String,
    /// Its `~/.ssh/config` alias.
    pub ssh_alias: String,
    /// `"ssh"` (default) or `"agent"`; see the tool.
    #[serde(default)]
    pub transport: Option<String>,
}

pub async fn add_host(
    args: AddHostArgs,
    store: &Mutex<Store>,
    ssh: &dyn SshExec,
) -> Result<HostRow, IpcError> {
    // Reject hostile aliases (e.g. `-oProxyCommand=…`) before they reach ssh.
    crate::validate::host_alias(&args.alias)?;
    // Only ever an argument to `ssh`, never the `local` host itself.
    crate::validate::host_alias_syntax(&args.ssh_alias)?;
    // Validate the transport before the probe or any write: `insert_host`
    // autocommits and fires `host_added` immediately (no transaction wraps
    // this whole call), so validating only once we reach
    // `Store::set_host_transport` left a ghost, unreachable-looking row
    // behind — and an emitted event — on a rejected value.
    if let Some(t) = args.transport.as_deref() {
        if !crate::store::HOST_TRANSPORTS.contains(&t) {
            return Err(IpcError::new(
                codes::E_INVALID,
                format!("unknown transport {t:?}: must be \"ssh\" or \"agent\""),
            ));
        }
    }
    // A fleet name already in use for ANOTHER machine is not re-pointed by
    // an add: the row would keep that machine's token, provisioned flag and
    // fingerprint (so the new one never got hooks or an MCP entry, yet read
    // provisioned), and the old machine's token would still authenticate as
    // this host (review w13-3). Before the agent branch below: re-adding an
    // agent host under another SSH alias is the same move, and a later
    // `install_agent` would put this host's token on that other machine
    // (review w03-1).
    if let Some(existing) = lock(store)?.get_host_row(&args.alias)? {
        if let Some(old) = existing
            .ssh_alias
            .as_deref()
            .filter(|old| *old != args.ssh_alias)
        {
            return Err(IpcError::new(
                codes::E_CONFLICT,
                format!(
                    "a host named {:?} already exists and is reached as {old:?}: pick another \
                     name in fleet, or remove {:?} first to move the name to {:?}",
                    args.alias, args.alias, args.ssh_alias
                ),
            ));
        }
    }
    // An agent host is, by definition, one the hub cannot dial — that is the
    // whole reason it needs an agent — so an SSH probe must not be the price
    // of admission. Nor can the agent dial in first: the per-host token it
    // authenticates with is minted against the row this call creates. So the
    // row is persisted unprobed and `reachable=false`, and reachability
    // arrives from the agent registry — through the router, which needs the
    // row to exist — on the first `probe_host` or reconcile pass after the
    // agent connects.
    //
    // Re-adding a host that is ALREADY an agent host changes nothing the
    // agent registry has not already said (review r18 A6): its reachable,
    // versions and account stay as the last probe left them, rather than
    // reading offline until the next one.
    if args.transport.as_deref() == Some("agent") {
        let s = lock(store)?;
        if s.get_host_row(&args.alias)?
            .is_some_and(|h| h.transport == "agent")
        {
            s.insert_host(&args.alias, Some(&args.ssh_alias))?;
            drop(s);
            return list_one(store, &args.alias);
        }
    }
    let (reachable, claude_ver, tmux_ver, account) = if args.transport.as_deref() == Some("agent") {
        (false, None, None, None)
    } else {
        // Probe first; we don't want to persist a host we can't talk to.
        probe(ssh, &args.ssh_alias).await?
    };
    {
        let s = lock(store)?;
        s.insert_host(&args.alias, Some(&args.ssh_alias))?;
        // `insert_host` is an upsert, so this branch also runs on a re-add
        // of an existing alias. Only write the transport when the caller
        // named one: `None` means "unspecified", not "reset to ssh" — a
        // fresh row already gets 'ssh' from the column default, but an
        // existing row (e.g. already "agent") must not be silently
        // downgraded by a re-add that didn't mention transport at all.
        if let Some(t) = args.transport.as_deref() {
            s.set_host_transport(&args.alias, t)?;
        }
        // Link account if probe found one
        if let Some(acc) = probed_account_row(&s, account.as_ref(), now_unix())? {
            s.upsert_account(&acc)?;
            s.set_host_account(&args.alias, Some(&acc.uuid))?;
        } else {
            s.set_host_account(&args.alias, None)?;
        }
        s.update_host_probe(
            &args.alias,
            reachable,
            claude_ver.as_deref(),
            tmux_ver.as_deref(),
            now_unix(),
        )?;
        // Task 1: a version read from the host is stamped as such, so the
        // desktop's badge and the reconcile cadence trust it.
        if claude_ver.is_some() {
            s.set_host_versions_at(&args.alias, now_unix())?;
        }
    }
    list_one(store, &args.alias)
}

/// Preview-only probe used by AddHostPicker before the user confirms `Add`.
/// Does NOT persist anything; just runs the strict probe and returns versions
/// + the detected account so the picker can show it for confirmation.
#[derive(serde::Serialize, Debug)]
pub struct ProbePreview {
    pub reachable: bool,
    pub claude_version: Option<String>,
    pub tmux_version: Option<String>,
    pub account: Option<OauthAccount>,
}

#[derive(Deserialize)]
pub struct ProbeSshAliasArgs {
    pub ssh_alias: String,
    pub call_id: Option<u64>,
}

pub async fn probe_ssh_alias(
    args: ProbeSshAliasArgs,
    ssh: &dyn SshExec,
    reg: &Arc<CancellationRegistry>,
) -> Result<ProbePreview, IpcError> {
    crate::validate::host_alias_syntax(&args.ssh_alias)?;
    let (cancel_id, token) = match args.call_id {
        Some(id) => {
            let token = CancellationToken::new();
            reg.bind(id, token.clone());
            (id, token)
        }
        None => reg.register_anonymous(),
    };
    // RAII guard releases the registry slot on every exit path, including a
    // panic — a manual unregister would leak the slot on unwind.
    let _guard = crate::cancel::CancelGuard::new(Arc::clone(reg), cancel_id);

    let result = probe_with_token(ssh, &args.ssh_alias, token).await;

    let (reachable, claude_version, tmux_version, account) = result?;
    Ok(ProbePreview {
        reachable,
        claude_version,
        tmux_version,
        account,
    })
}

#[derive(Serialize, Deserialize, rmcp::schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars", rename = "HostAliasParams")]
pub struct HostAliasArgs {
    /// Host alias.
    pub alias: String,
}

pub async fn probe_host(
    args: HostAliasArgs,
    store: &Mutex<Store>,
    ssh: &dyn SshExec,
    reg: &Arc<CancellationRegistry>,
) -> Result<HostRow, IpcError> {
    let ssh_alias = {
        let s = lock(store)?;
        s.list_hosts()?
            .into_iter()
            .find(|h| h.alias == args.alias)
            .and_then(|h| h.ssh_alias)
    };
    let target = ssh_alias.as_deref().unwrap_or(&args.alias);
    // The `local` host has no ssh_alias; probe is best-effort via local shell.
    // For a remote host a failed probe is not an error to the UI: a Re-probe
    // of an unreachable host updates `reachable=false` and answers the row.
    let (reachable, claude_ver, tmux_ver, account) = if args.alias == "local" {
        crate::service::hub::ensure_local_allowed(&args.alias)?;
        // probe_local does blocking std::process + fs I/O — keep it off the
        // async runtime worker thread.
        tokio::task::spawn_blocking(probe_local)
            .await
            .unwrap_or_default()
    } else {
        // `target` is the ssh alias (or a non-local alias): syntax only.
        crate::validate::host_alias_syntax(target)?;
        // Anonymous token — probe_host is user-triggered re-probe; we give it
        // a token so it can be cancelled if needed, but no frontend call_id.
        // The CancelGuard releases the slot even if the probe panics.
        let (id, token) = reg.register_anonymous();
        let _guard = crate::cancel::CancelGuard::new(Arc::clone(reg), id);
        let cancelled = token.clone();
        match probe_with_token(ssh, target, token).await {
            Ok(probed) => probed,
            // Cancelled: nothing was learned, so nothing is written.
            Err(_) if cancelled.is_cancelled() => return list_one(store, &args.alias),
            // Not answering says nothing about what is installed there or
            // who is signed in: the row goes unreachable with its versions
            // and its account link as they were (as the reconcile's
            // unreachable pass leaves them), and says why.
            Err(e) => {
                lock(store)?.mark_host_probe_failed(
                    &args.alias,
                    now_unix(),
                    (&e.code, &e.message),
                )?;
                return list_one(store, &args.alias);
            }
        }
    };
    {
        let s = lock(store)?;
        if let Some(acc) = probed_account_row(&s, account.as_ref(), now_unix())? {
            s.upsert_account(&acc)?;
            s.set_host_account(&args.alias, Some(&acc.uuid))?;
        } else {
            s.set_host_account(&args.alias, None)?;
        }
        // A probe that found no version keeps the stored one (review w13-6):
        // a narrower shell PATH than the sessions' is not an uninstall, and
        // the reconcile's versions pass reads them where sessions run.
        let read_claude = claude_ver.is_some();
        let stored = s.get_host_row(&args.alias)?;
        let claude_ver =
            claude_ver.or_else(|| stored.as_ref().and_then(|h| h.claude_version.clone()));
        let tmux_ver = tmux_ver.or_else(|| stored.as_ref().and_then(|h| h.tmux_version.clone()));
        s.update_host_probe(
            &args.alias,
            reachable,
            claude_ver.as_deref(),
            tmux_ver.as_deref(),
            now_unix(),
        )?;
        // Task 1: an explicit re-probe that read a version from the host
        // stamps it like the reconcile pass does.
        if read_claude {
            s.set_host_versions_at(&args.alias, now_unix())?;
        }
    }
    list_one(store, &args.alias)
}

#[derive(Serialize, Deserialize, rmcp::schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars", rename = "RemoveHostParams")]
pub struct RemoveHostArgs {
    /// Host alias.
    pub alias: String,
    /// Also delete fleet's tokens and keys there (setup tokens and API
    /// keys only), best effort.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delete_credentials: bool,
    /// Also remove the login profiles fleet lists there
    /// (`~/.claude-profiles/<name>`, signing their subscription logins
    /// out), best effort.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub delete_login_profiles: bool,
}

/// What `remove_host` did: the removed row, and what it did beyond it.
#[derive(Debug, Serialize, Deserialize)]
pub struct RemovedHost {
    #[serde(flatten)]
    pub row: HostRow,
    /// Present when `delete_credentials` was asked: whether fleet's token
    /// and key files left the host's login profiles.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credentials: Option<CredentialsCleanup>,
    /// Present when `delete_login_profiles` was asked: the profiles removed
    /// there, and why the rest were not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login_profiles: Option<LoginProfilesCleanup>,
    /// Present when fleet had noted session env files on the host that its
    /// sweep had not deleted yet: whether they went (review w46-4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_files: Option<CredentialsCleanup>,
    /// The accounts fleet made up for a key or a token on this host that no
    /// login uses any more, now deleted.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub accounts_removed: Vec<String>,
}

/// Remove host's "also delete fleet's tokens and keys there", reported.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CredentialsCleanup {
    pub deleted: bool,
    /// Why not, when not: the host did not answer, say. The host is
    /// removed all the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Remove host's "also delete fleet's login profiles there", reported.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoginProfilesCleanup {
    /// The profiles removed from the host.
    pub removed: Vec<String>,
    /// Why one was not, when one was not. The host is removed all the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Remove a host, and stop its reverse tunnel: the supervisor otherwise
/// re-dials `ssh -R` to the removed alias until the app restarts. With
/// `delete_credentials`, fleet's token and key files go from the host's
/// login profiles first (best effort over SSH, reported, never blocking the
/// removal). Then the made-up accounts no login uses any more go.
pub async fn remove_host(
    args: RemoveHostArgs,
    store: &Mutex<Store>,
    tunnels: &TunnelSupervisor,
    ssh: &Arc<crate::ssh::SshClient>,
) -> Result<RemovedHost, IpcError> {
    let tmux = crate::service::sessions::exec_for(&args.alias, ssh);
    remove_host_with(args, store, tunnels, tmux.as_ref()).await
}

/// [`remove_host`], with `tmux` reaching the host.
pub async fn remove_host_with(
    args: RemoveHostArgs,
    store: &Mutex<Store>,
    tunnels: &TunnelSupervisor,
    tmux: &dyn crate::tmux::TmuxExec,
) -> Result<RemovedHost, IpcError> {
    let row = list_one(store, &args.alias)?;
    // An install job mid-way would mint and store a token for the gone
    // alias and start an agent with it (review w33-5): wait for it.
    let installing = lock(store)?
        .agent_installs(Some(&args.alias), 1)?
        .first()
        .is_some_and(|j| j.state == "running");
    if installing {
        return Err(IpcError::new(
            codes::E_CONFLICT,
            format!(
                "an agent install on {} is running; remove the host once it has finished",
                args.alias
            ),
        ));
    }
    // `local` is never removed (`Store::delete_host`), so its files stay.
    let credentials = if args.delete_credentials && args.alias != "local" {
        Some(
            match crate::service::add_account::delete_fleet_credentials(tmux).await {
                Ok(()) => CredentialsCleanup {
                    deleted: true,
                    error: None,
                },
                Err(e) => CredentialsCleanup {
                    deleted: false,
                    error: Some(e.message),
                },
            },
        )
    } else {
        None
    };
    let login_profiles = if args.delete_login_profiles && args.alias != "local" {
        // A profile a live session still runs under stays: removing it
        // would sign that session out mid-turn, as `remove` refuses to
        // (w01-5). It is named in `error`, the rest go.
        let mut names: Vec<String> = Vec::new();
        let mut in_use: Vec<String> = Vec::new();
        {
            let s = lock(store)?;
            for p in row.claude_profiles.iter().flatten() {
                let live =
                    crate::service::add_account::live_sessions_under(&s, &args.alias, &p.name)?;
                if live.is_empty() {
                    names.push(p.name.clone());
                } else {
                    in_use.push(format!("{}: in use by {}", p.name, live.join(", ")));
                }
            }
        }
        let (removed, error) =
            crate::service::add_account::remove_login_profiles(tmux, &names).await;
        let error = match (in_use.is_empty(), error) {
            (true, error) => error,
            (false, None) => Some(in_use.join("; ")),
            (false, Some(e)) => Some(format!("{}; {e}", in_use.join("; "))),
        };
        Some(LoginProfilesCleanup { removed, error })
    } else {
        None
    };
    // Session env files (0600, every secret of a launch) the sweep has not
    // reached yet: once the alias is gone nothing reaches them (review
    // w46-4). Best effort and bounded, reported like the cleanups above.
    let noted = args.alias != "local" && crate::service::env::is_noted(&*lock(store)?, &args.alias);
    let env_files = if noted {
        Some(
            match crate::service::env::delete_env_files_on_removal(tmux).await {
                Ok(()) => CredentialsCleanup {
                    deleted: true,
                    error: None,
                },
                Err(e) => CredentialsCleanup {
                    deleted: false,
                    error: Some(e.message),
                },
            },
        )
    } else {
        None
    };
    let accounts_removed = {
        let s = lock(store)?;
        s.delete_host(&args.alias)?;
        rehome_host_settings(&s, &args.alias, None);
        crate::service::operator_login::forget_pin_on(&s, &args.alias, None);
        crate::service::add_account::sweep_unused_accounts(&s)?
    };
    tunnels.stop(&args.alias);
    Ok(RemovedHost {
        row,
        credentials,
        login_profiles,
        env_files,
        accounts_removed,
    })
}

#[derive(Serialize, Deserialize, rmcp::schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars", rename = "MergeHostParams")]
pub struct MergeHostArgs {
    /// The alias to retire (its rows move).
    pub from: String,
    /// The alias that keeps them.
    pub into: String,
    /// Nonce from an approved `E_CONFIRM_REQUIRED`.
    #[serde(default)]
    pub confirm_nonce: Option<String>,
}

/// The settings that name a host by its alias follow it (review w13-5):
/// `projects.base_path`'s entry for `from` and `decide.haiku.host`. After a
/// merge (`into`) the root moves to `into` unless it has its own, and the
/// second opinion's host becomes `into`; after a removal (`None`) both are
/// dropped, so a machine added later under the alias does not inherit the
/// old one's projects root or become the host the second opinion is asked
/// on. `local`'s root is this machine's and stays. Through `settings::set`,
/// so each change is audited and announced; best effort, the host is
/// already gone.
fn rehome_host_settings(s: &Store, from: &str, into: Option<&str>) {
    use crate::service::settings;
    let mut result = Ok(());
    if from != crate::service::projects::LOCAL_HOST {
        let mut map = settings::base_path_map(s);
        if let Some(root) = map.remove(from) {
            if let Some(into) = into {
                map.entry(into.to_string()).or_insert(root);
            }
            result = serde_json::to_string(&map)
                .map_err(|e| IpcError::new(codes::E_INTERNAL, e.to_string()))
                .and_then(|v| settings::set(s, settings::PROJECTS_BASE_PATH, &v));
        }
    }
    if result.is_ok() && settings::get_string(s, settings::DECIDE_HAIKU_HOST) == from {
        result = settings::set(s, settings::DECIDE_HAIKU_HOST, into.unwrap_or(""));
    }
    if let Err(e) = result {
        tracing::warn!(
            host = %from,
            error = %e.message,
            "[hosts] a setting that names the host could not follow it"
        );
    }
    // The env files noted for `from` are on the machine `into` names now
    // (review w46-4). After a removal there is no alias left to reach them
    // by; the sweep forgets the record.
    if let Some(into) = into {
        if let Err(e) = crate::service::env::rehome_noted_host(s, from, into) {
            tracing::warn!(host = %from, error = %e, "[hosts] the env file record could not follow the merge");
        }
    }
}

/// Fold `from` into `into` (see `Store::merge_host_alias`). `local` may be
/// the source only on a hub that disabled it — on the desktop `local` is
/// this machine and `delete_host` refuses it anyway.
pub fn merge_host(
    args: MergeHostArgs,
    store: &Mutex<Store>,
    tunnels: &TunnelSupervisor,
) -> Result<crate::store::MergeReport, IpcError> {
    crate::validate::host_alias_syntax(&args.into)?;
    if args.from == crate::service::projects::LOCAL_HOST
        && crate::service::hub::local_host_enabled()
    {
        return Err(IpcError::new(
            codes::E_INVALID,
            "local is this machine; merge it only on a hub with hub.local_host=false",
        ));
    }
    let report = {
        let s = lock(store)?;
        // The merge can move `into`'s own sessions to another org (from's
        // org and rules become into's): announce them as the org tool does,
        // a new generation first so a scoped stream re-reads (w06-3).
        let before = s.session_orgs()?;
        let report = s.merge_host_alias(&args.from, &args.into)?;
        rehome_host_settings(&s, &args.from, Some(&args.into));
        crate::service::operator_login::rehome_pin(&s, &args.from, &args.into);
        crate::service::orgs::bump_org_generation();
        s.announce_org_moves(&before)?;
        report
    };
    // `from` is deleted: its tunnel goes with it, as `remove_host`'s does.
    tunnels.stop(&args.from);
    Ok(report)
}

#[derive(Deserialize, rmcp::schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars", rename = "HideHostParams")]
pub struct HideHostArgs {
    /// Host alias.
    pub alias: String,
    /// true hides, false shows.
    pub hidden: bool,
}

pub fn hide_host(args: HideHostArgs, store: &Mutex<Store>) -> Result<HostRow, IpcError> {
    lock(store)?.set_host_hidden(&args.alias, args.hidden)?;
    list_one(store, &args.alias)
}

#[derive(Serialize, Deserialize, rmcp::schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars", rename = "SetAccountNicknameParams")]
pub struct SetAccountNicknameArgs {
    /// Account uuid (list_accounts).
    pub uuid: String,
    /// The name; empty or null clears.
    #[serde(default)]
    pub nickname: Option<String>,
}

pub fn set_account_nickname(
    args: SetAccountNicknameArgs,
    store: &Mutex<Store>,
) -> Result<crate::store::AccountRow, IpcError> {
    let s = lock(store)?;
    s.set_account_nickname(&args.uuid, args.nickname.as_deref())
}

// --- helpers ---

fn list_one(store: &Mutex<Store>, alias: &str) -> Result<HostRow, IpcError> {
    let s = lock(store)?;
    s.list_hosts()?
        .into_iter()
        .find(|h| h.alias == alias)
        .ok_or_else(|| IpcError::new(codes::E_NOTFOUND, format!("host {alias} not found")))
}

/// Strict probe — returns Err(E_PROBE) if the SSH round trip fails. Used by
/// add_host. Reads tmux + claude versions AND the oauthAccount in a single
/// round trip (sections separated by literal `---`).
async fn probe(
    ssh: &dyn SshExec,
    host: &str,
) -> Result<(bool, Option<String>, Option<String>, Option<OauthAccount>), IpcError> {
    let token = CancellationToken::new();
    probe_with_token(ssh, host, token).await
}

/// The `oauthAccount` section of the probe on its own: prints
/// `.claude.json`'s `oauthAccount` as one line of compact JSON (via `jq`,
/// falling back to `python3`), or nothing when the file/tools are missing.
/// Also run by itself every reconcile pass for each remote host
/// (`RemoteTmux::read_oauth_account`) so an account switch on a remote host
/// is picked up without a manual Re-probe. A macro rather than a `const` so
/// `PROBE_SCRIPT` can `concat!` it. MUST be `quote`'d before it is handed to
/// `bash -lc` over ssh.
///
/// The file is `$CLAUDE_CONFIG_DIR/.claude.json` when that variable is set
/// (Claude Code keeps its whole config there, login included), else
/// `$HOME/.claude.json` — the same rule `account_usage`'s script uses for
/// `.credentials.json`, so the account and its usage come from one login.
macro_rules! oauth_account_script {
    () => {
        r#"( cj="${CLAUDE_CONFIG_DIR:-$HOME}/.claude.json"; cat "$cj" 2>/dev/null | jq -c .oauthAccount 2>/dev/null \
  || python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print(json.dumps(d.get("oauthAccount") or {}))' "$cj" 2>/dev/null \
  || true )"#
    };
}
pub(crate) const OAUTH_ACCOUNT_SCRIPT: &str = oauth_account_script!();

/// The remote probe script: reads tmux + claude versions AND the
/// `oauthAccount` from `~/.claude.json` in one SSH round trip, with the three
/// sections separated by a literal `---`. Each section is independently
/// guarded (`|| true`) so a missing tool/file degrades to an empty section
/// rather than failing the whole probe. MUST be `quote`'d before it's handed to
/// `bash -lc` over ssh (see `probe_with_token`).
const PROBE_SCRIPT: &str = concat!(
    // `crate::ssh::TOOL_PATH_PREFIX`, spelled out for `concat!` (review
    // w13-6; a test holds the two equal).
    "PATH=\"$PATH:/opt/homebrew/bin:/usr/local/bin:$HOME/.local/bin\"; export PATH; ",
    "tmux -V 2>/dev/null || true\necho ---\nclaude --version 2>/dev/null || true\necho ---\n",
    oauth_account_script!()
);

/// Like `probe` but uses the provided `CancellationToken` so the caller can
/// cancel the SSH round trip.
async fn probe_with_token(
    ssh: &dyn SshExec,
    host: &str,
    token: CancellationToken,
) -> Result<(bool, Option<String>, Option<String>, Option<OauthAccount>), IpcError> {
    // Single-quote the WHOLE script so it crosses the ssh argv-join as one
    // word. ssh concatenates the trailing args with spaces and the remote
    // LOGIN shell (often zsh) re-tokenizes them — without quoting, this
    // multi-line `||`/`(...)` probe splits at the login-shell level: the first
    // line collapses to `bash -lc tmux` (with `-V` swallowed as $0) and the
    // remaining lines run in the login shell, not under `bash -lc`, so the
    // probe came back degraded/partial (the tmux-version section came back
    // empty; depending on the remote login shell other sections can drop too).
    // `quote` also escapes the inner single-quotes of the embedded python3
    // one-liner. Same fix as `ensure_remote_project` in commands/sessions.rs.
    let quoted = quote(PROBE_SCRIPT);
    let out = ssh
        .run_cancellable(
            host,
            &["bash", "-lc", &quoted],
            Duration::from_secs(5),
            token,
        )
        .await
        .map_err(|e| IpcError::new(codes::E_PROBE, format!("ssh {host}: {}", e.message)))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let failure = crate::ssh_diag::classify(host, out.status.code(), &stderr);
        // ssh's own failure reads as its kind and ssh's last line (w33-4);
        // the probe script's own failure keeps its stderr.
        let what =
            crate::ssh_diag::failure_line(out.status.code(), &stderr).unwrap_or_else(|| match out
                .status
                .code()
            {
                Some(c) => format!("exit {c}: {}", stderr.trim()),
                None => format!("killed by a signal: {}", stderr.trim()),
            });
        let err = IpcError::new(codes::E_PROBE, format!("ssh {host}: {what}"));
        return Err(match failure {
            Some(f) => err.with_details(serde_json::json!({ "ssh_failure": f })),
            None => err,
        });
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let (tmux_line, claude_line, oauth_line) = probe_sections(&stdout);
    Ok((
        true,
        parse_claude_version(&claude_line),
        parse_tmux_version(&tmux_line),
        parse_oauth_account(&oauth_line),
    ))
}

/// [`PROBE_SCRIPT`]'s stdout as its three sections: the tmux line, the
/// claude line and the account JSON. Sections end at a line that is exactly
/// `---` — never at a `---` inside a value (an org named `Acme --- Labs`
/// would cut the JSON) — and the version sections take their LAST matching
/// line, since the script runs under `bash -lc` and a login banner prints
/// ahead of `tmux -V`.
fn probe_sections(stdout: &str) -> (String, String, String) {
    let mut sections: Vec<Vec<&str>> = vec![Vec::new()];
    for line in stdout.lines() {
        if line.trim_end_matches('\r') == "---" && sections.len() < 3 {
            sections.push(Vec::new());
        } else if let Some(cur) = sections.last_mut() {
            cur.push(line);
        }
    }
    sections.resize(3, Vec::new());
    let tmux = sections[0]
        .iter()
        .rev()
        .map(|l| l.trim())
        .find(|l| l.starts_with("tmux "))
        .unwrap_or_default();
    let claude = sections[1]
        .iter()
        .rev()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    let oauth = sections[2].join("\n");
    (
        tmux.to_string(),
        claude.to_string(),
        oauth.trim().to_string(),
    )
}

/// The real local home directory (`$HOME`), used by production callers of
/// [`probe_local`]/[`sync_local_account`]. Falls back to the system temp dir
/// (almost certainly without a `.claude.json`) on the exotic case where
/// `HOME` is unset, so the account simply comes back `None` instead of
/// accidentally reading a relative `.claude.json` from the current dir.
pub(crate) fn local_home_dir() -> std::path::PathBuf {
    std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
}

/// The directory holding this machine's `.claude.json`: `CLAUDE_CONFIG_DIR`
/// when this process has it (non-empty), else [`local_home_dir`]. The same
/// rule as the remote [`OAUTH_ACCOUNT_SCRIPT`], so `local` reads the login a
/// `claude` started from this environment would use.
pub(crate) fn local_claude_json_dir() -> std::path::PathBuf {
    claude_json_dir(&local_home_dir(), std::env::var_os("CLAUDE_CONFIG_DIR"))
}

/// Pure half of [`local_claude_json_dir`], for tests.
fn claude_json_dir(
    home: &std::path::Path,
    config_dir: Option<std::ffi::OsString>,
) -> std::path::PathBuf {
    match config_dir {
        Some(d) if !d.is_empty() => std::path::PathBuf::from(d),
        _ => home.to_path_buf(),
    }
}

/// Thin wrapper around [`probe_local_in`] that resolves the real directory
/// holding `.claude.json` ([`local_claude_json_dir`]).
/// Kept zero-arg so `tokio::task::spawn_blocking(probe_local)` (blocking
/// std::process + fs I/O, off the async runtime worker thread) needs no
/// closure allocation at its one production call site.
fn probe_local() -> (bool, Option<String>, Option<String>, Option<OauthAccount>) {
    probe_local_in(&local_claude_json_dir())
}

/// How long the local probe waits for `tmux -V` / `claude --version`. A
/// `claude` that hangs (a first-run prompt, a stuck updater) used to hold the
/// blocking thread, and with it the `local` probe, for as long as it liked
/// (review w20-12).
const LOCAL_VERSION_WAIT: std::time::Duration = std::time::Duration::from_secs(3);

/// `<bin> <arg>`'s trimmed stdout when it exits 0 within `wait`; `None` when
/// it is missing, fails, or is still running at the deadline (it is killed
/// and reaped then). A version line is far under a pipe buffer, so reading
/// stdout after the exit cannot block the child.
pub(crate) fn local_version_within(
    bin: &str,
    arg: &str,
    wait: std::time::Duration,
) -> Option<String> {
    use std::io::Read as _;
    let mut child = crate::proc::std_command(bin)
        .arg(arg)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + wait;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };
    if !status.success() {
        return None;
    }
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    Some(out.trim().to_string())
}

/// Probe the local machine's tmux/claude versions and `oauthAccount`, reading
/// `<home>/.claude.json` for the account instead of `$HOME` directly — so
/// tests can drive this with a temp directory and never touch the real
/// `~/.claude.json`.
pub(crate) fn probe_local_in(
    home: &std::path::Path,
) -> (bool, Option<String>, Option<String>, Option<OauthAccount>) {
    let tmux = local_version_within("tmux", "-V", LOCAL_VERSION_WAIT);
    let claude = local_version_within("claude", "--version", LOCAL_VERSION_WAIT);
    // Read local ~/.claude.json directly — no subprocess needed.
    let account = match probe_local_account_in(home) {
        LocalAccountProbe::LoggedIn(a) => Some(a),
        LocalAccountProbe::LoggedOut | LocalAccountProbe::Unavailable => None,
    };
    (
        true,
        parse_claude_version(claude.as_deref().unwrap_or("")),
        parse_tmux_version(tmux.as_deref().unwrap_or("")),
        account,
    )
}

/// Outcome of reading `<home>/.claude.json`'s `oauthAccount`, distinguishing
/// a real state (logged in / explicitly logged out) from a failed read. See
/// `sync_local_account`, the only caller that cares about the distinction —
/// `probe_local_in` collapses `LoggedOut` and `Unavailable` to `None` since
/// its caller (a manual "Re-probe") already treats "no account" uniformly.
pub(crate) enum LocalAccountProbe {
    /// The file parsed and has an `oauthAccount` with a uuid.
    LoggedIn(OauthAccount),
    /// The file parsed but has no `oauthAccount` (or one without a uuid) —
    /// an explicit logout.
    LoggedOut,
    /// The file is missing, unreadable, or not valid JSON — a failed read,
    /// not evidence of anything about the account.
    Unavailable,
}

pub(crate) fn probe_local_account_in(home: &std::path::Path) -> LocalAccountProbe {
    let Ok(contents) = std::fs::read_to_string(home.join(".claude.json")) else {
        return LocalAccountProbe::Unavailable;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&contents) else {
        return LocalAccountProbe::Unavailable;
    };
    match v.get("oauthAccount") {
        None => LocalAccountProbe::LoggedOut,
        Some(oa) => match serde_json::from_value::<OauthAccount>(oa.clone()) {
            Ok(a) if a.uuid.is_some() => LocalAccountProbe::LoggedIn(a),
            // Present but malformed/uuid-less: same as absent — nothing to
            // link to.
            _ => LocalAccountProbe::LoggedOut,
        },
    }
}

/// Keep `local`'s linked Claude account in sync with `<home>/.claude.json`,
/// distinguishing a real account change from a failed read so a transient
/// glitch never clears or changes an established link:
///
///   - readable, parses, `oauthAccount.accountUuid` DIFFERS from the stored
///     `account_uuid` (including "nothing stored yet") ⇒ the user switched
///     (or first linked) accounts: upsert the account row and relink.
///   - readable, parses, SAME uuid ⇒ no-op on the link, but the account row
///     is still upserted so `email`/`display_name`/`organization_name`/
///     `seat_tier` stay current.
///   - unreadable / unparseable / no `oauthAccount` / no uuid ⇒ leave the
///     existing link untouched. This deliberately treats an EXPLICIT logout
///     (file parses fine, `oauthAccount` just isn't there) the same as a
///     failed read: we can't tell "the user logged out" apart from "a
///     partial write of ~/.claude.json (claude was mid-rewrite when we
///     read it)" from this file alone, and flapping the link off on every
///     partial-write race would be worse than briefly showing usage under
///     an account the user has since left. See PR discussion: showing
///     stale usage beats flapping.
///
/// This is `local`'s ONLY automatic account-discovery path. A remote host
/// gets its account captured when the user runs `add_host` (see `add_host`
/// above) and then re-read every reconcile pass over ssh
/// (`TmuxExec::read_oauth_account` → [`sync_host_account`]) — but `local`
/// never goes through either flow: it is auto-created by
/// `reconcile_sessions_with`'s `Store::upsert_host("local")` (see
/// `service::sessions::reconcile`), which only ever touches `reachable`.
/// Before this function existed, NOTHING ever probed `local`'s account
/// automatically — the ONLY way to populate (or update) it was the user
/// manually clicking the small "Re-probe" icon on the `local` row in
/// Settings ⇒ Hosts (`probe_host` below, wired to `HostsTable.svelte`'s
/// `onProbe`). Called once per reconcile pass (see `ReconcileDeps::local_home`),
/// so a login, logout-then-login-elsewhere, or account switch is picked up
/// within one tick without any user action.
pub(crate) async fn sync_local_account(
    store: &Mutex<Store>,
    home: std::path::PathBuf,
) -> Result<(), IpcError> {
    // Off the async worker thread: probe_local_account_in does a blocking fs
    // read.
    let probe = tokio::task::spawn_blocking(move || probe_local_account_in(&home))
        .await
        .unwrap_or(LocalAccountProbe::Unavailable);
    let account = match probe {
        LocalAccountProbe::LoggedIn(a) => Some(a),
        // Failed read or explicit logout: never touch an existing link (see
        // the doc comment above).
        LocalAccountProbe::LoggedOut | LocalAccountProbe::Unavailable => None,
    };
    let s = lock(store)?;
    sync_host_account(&s, "local", account.as_ref()).map(|_| ())
}

/// Host-agnostic core of [`sync_local_account`], shared with the reconcile
/// pass for REMOTE hosts (`service::sessions::reconcile::reconcile_write_one_host`,
/// fed by `TmuxExec::read_oauth_account`). Same rules as documented there:
///
///   - `Some(account)` with a uuid that DIFFERS from the host's stored
///     `account_uuid` ⇒ upsert the account row and relink the host.
///   - `Some(account)` with the SAME uuid ⇒ the link is untouched, the
///     account row's fields are refreshed.
///   - `None` (unreadable, logged out, or the executor cannot tell) ⇒ the
///     existing link is left alone. Never clears.
///
/// Returns the host's account uuid AFTER the sync (the fresh one when it
/// relinked, otherwise whatever was stored), so a caller that snapshotted
/// the host row before the probe can attribute newly-discovered sessions to
/// the account the host is logged into NOW rather than the one it left.
/// Takes the store guard the caller already holds — never `.await`s.
pub(crate) fn sync_host_account(
    s: &Store,
    alias: &str,
    account: Option<&OauthAccount>,
) -> Result<Option<String>, IpcError> {
    let stored_uuid = s
        .list_hosts()?
        .into_iter()
        .find(|h| h.alias == alias)
        .and_then(|h| h.account_uuid);
    let Some(row) = probed_account_row(s, account, now_unix())? else {
        return Ok(stored_uuid);
    };
    // Refresh the account row's fields (email/org/seat_tier) whether or not
    // the link itself is changing.
    s.upsert_account(&row)?;
    if stored_uuid.as_deref() != Some(row.uuid.as_str()) {
        s.set_host_account(alias, Some(&row.uuid))?;
    }
    Ok(Some(row.uuid))
}

/// Record a host's login profiles from this pass's read and return each
/// profile's account uuid by name. `Some(profiles)`: every logged-in
/// profile's account row is upserted (so the Accounts view and the usage
/// poll know it) and the host's list is replaced. `None` (could not tell):
/// nothing is written and the stored list answers. Takes the store guard
/// the caller already holds — never `.await`s.
pub(crate) fn sync_host_profiles(
    s: &Store,
    alias: &str,
    profiles: Option<&[crate::tmux::HostProfile]>,
) -> Result<std::collections::HashMap<String, Option<String>>, IpcError> {
    let rows: Vec<crate::store::HostProfileRow> = match profiles {
        Some(profiles) => {
            let now = now_unix();
            let mut rows = Vec::with_capacity(profiles.len());
            for p in profiles {
                let account = probed_account_row(s, p.account.as_ref(), now)?;
                let account_credential = account.as_ref().and(
                    p.account
                        .as_ref()
                        .and_then(crate::service::add_account::credential_of),
                );
                if let Some(a) = account.as_ref() {
                    s.upsert_account(a)?;
                }
                rows.push(crate::store::HostProfileRow {
                    name: p.name.clone(),
                    account_uuid: account.as_ref().map(|a| a.uuid.clone()),
                    email: account.and_then(|a| a.email),
                    credential: account_credential,
                });
            }
            s.set_host_profiles(alias, &rows)?;
            rows
        }
        None => s
            .get_host_row(alias)?
            .and_then(|h| h.claude_profiles)
            .unwrap_or_default(),
    };
    Ok(rows.into_iter().map(|r| (r.name, r.account_uuid)).collect())
}

pub(crate) fn parse_tmux_version(line: &str) -> Option<String> {
    // `tmux 3.6a` → "3.6a"
    line.strip_prefix("tmux ")
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

pub(crate) fn parse_claude_version(line: &str) -> Option<String> {
    // `2.1.144 (Claude Code)` → "2.1.144"
    line.split_whitespace()
        .next()
        .map(|v| v.to_string())
        .filter(|v| !v.is_empty())
}

/// Subset of `~/.claude.json`'s `oauthAccount` we care about. All fields
/// optional so a partial JSON shape (e.g., older claude versions, missing
/// org fields) still parses cleanly.
#[derive(serde::Deserialize, serde::Serialize, Default, Debug, Clone)]
pub struct OauthAccount {
    #[serde(rename = "accountUuid")]
    pub uuid: Option<String>,
    #[serde(rename = "emailAddress")]
    pub email: Option<String>,
    #[serde(rename = "displayName")]
    pub display_name: Option<String>,
    #[serde(rename = "organizationName")]
    pub organization_name: Option<String>,
    #[serde(rename = "organizationUuid")]
    pub organization_uuid: Option<String>,
    #[serde(rename = "seatTier")]
    pub seat_tier: Option<String>,
    /// Whether hitting a usage limit spends pay-as-you-go money instead of
    /// blocking the account (migration 028).
    #[serde(rename = "hasExtraUsageEnabled")]
    pub has_extra_usage_enabled: Option<bool>,
    /// What signs a profile in when it is not a `/login`: `setup_token`
    /// for a `claude setup-token` token fleet wrote
    /// (`service::add_account`). Only in a `.fleet-account.json`, never in
    /// Claude Code's own `oauthAccount`.
    #[serde(
        rename = "fleetCredential",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub fleet_credential: Option<String>,
}

/// Parse the third probe section. Empty / "null" / "{}" → None.
/// Treats account-without-uuid as None (we use uuid as PK).
pub(crate) fn parse_oauth_account(line: &str) -> Option<OauthAccount> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed == "{}" || trimmed == "null" {
        return None;
    }
    serde_json::from_str::<OauthAccount>(trimmed)
        .ok()
        .filter(|a| a.uuid.is_some())
}

/// Convert a probed `OauthAccount` into a storable `AccountRow`, dropping
/// records without a uuid (can't be primary-keyed). `nickname` is always
/// `None` here — it is never read from a probe, and `Store::upsert_account`
/// never writes it from this field anyway (see its doc comment).
fn account_row_from(a: &OauthAccount, now: i64) -> Option<crate::store::AccountRow> {
    let uuid = a.uuid.clone()?;
    Some(crate::store::AccountRow {
        uuid,
        email: a.email.clone(),
        display_name: a.display_name.clone(),
        organization_name: a.organization_name.clone(),
        organization_uuid: a.organization_uuid.clone(),
        seat_tier: a.seat_tier.clone(),
        last_seen_at: Some(now),
        nickname: None,
        has_extra_usage: a.has_extra_usage_enabled.unwrap_or(false),
        forbidden_project_ids: Vec::new(),
        forbidden_org_ids: Vec::new(),
    })
}

/// [`account_row_from`] over what the store already knows (review r16): a
/// field this probe's `oauthAccount` leaves out keeps the stored value, so
/// two logins of one account that report different fields do not rewrite
/// the row (and emit `account:upserted`) back and forth on every probe.
fn probed_account_row(
    s: &Store,
    a: Option<&OauthAccount>,
    now: i64,
) -> Result<Option<crate::store::AccountRow>, IpcError> {
    let Some(mut row) = a.and_then(|a| account_row_from(a, now)) else {
        return Ok(None);
    };
    if let Some(prior) = s.get_account_by_uuid(&row.uuid)? {
        merge_known_account_fields(&mut row, a.and_then(|a| a.has_extra_usage_enabled), &prior);
    }
    Ok(Some(row))
}

/// PURE: fill `row`'s absent fields from `prior`. `extra` is the probe's
/// own `hasExtraUsageEnabled`, `None` when it did not say.
fn merge_known_account_fields(
    row: &mut crate::store::AccountRow,
    extra: Option<bool>,
    prior: &crate::store::AccountRow,
) {
    let keep = |new: &mut Option<String>, old: &Option<String>| {
        if new.is_none() {
            new.clone_from(old);
        }
    };
    keep(&mut row.email, &prior.email);
    keep(&mut row.display_name, &prior.display_name);
    keep(&mut row.organization_name, &prior.organization_name);
    keep(&mut row.organization_uuid, &prior.organization_uuid);
    keep(&mut row.seat_tier, &prior.seat_tier);
    if extra.is_none() {
        row.has_extra_usage = prior.has_extra_usage;
    }
}

use crate::store::now_unix;

#[cfg(test)]
mod tests {
    use super::*;

    /// A visible, reachable ssh host row with nothing else set.
    fn bare_host(alias: &str) -> HostRow {
        HostRow {
            alias: alias.to_string(),
            ssh_alias: None,
            reachable: true,
            claude_version: None,
            tmux_version: None,
            hidden: false,
            last_pinged_at: None,
            account_uuid: None,
            provisioned: false,
            transport: "ssh".to_string(),
            org_id: None,
            claude_version_at: None,
            disk_home_free_kb: None,
            disk_home_total_kb: None,
            disk_tmp_free_kb: None,
            load_1m: None,
            mem_avail_kb: None,
            uptime_secs: None,
            health_at: None,
            last_hook_at: None,
            agent_version: None,
            provisioned_at: None,
            provision_stale: false,
            unclaimed_sessions: None,
            provision_warning: None,
            auth_overrides: None,
            claude_profiles: None,
            cpu_count: None,
            mem_total_kb: None,
            boot_at: None,
            latency_ms: None,
            worktree_kb: None,
            worktree_at: None,
            agents_on_path: None,
            last_reachable_at: None,
            last_probe_error_code: None,
            last_probe_error: None,
            cpu_pct: None,
            mem_pressure: None,
            mem_low: false,
            cpu_saturated: false,
            signed_out_logins: Vec::new(),
            login_split: None,
            login_fingerprints: Vec::new(),
            harnesses: None,
        }
    }

    #[test]
    fn active_hosts_drops_hidden_rows_and_local_when_the_hub_disabled_it() {
        let mut rows = vec![
            bare_host("local"),
            bare_host("mac"),
            bare_host("stale"),
            bare_host("trn"),
        ];
        rows[2].hidden = true;
        rows[3].reachable = false;
        let names = |v: Vec<HostRow>| v.into_iter().map(|h| h.alias).collect::<Vec<_>>();
        assert_eq!(
            names(active_hosts(rows.clone(), true)),
            vec!["local", "mac", "trn"],
            "reachability is the caller's business, hidden is not"
        );
        assert_eq!(names(active_hosts(rows.clone(), false)), vec!["mac", "trn"]);

        // `is_active` is the one predicate behind it.
        assert!(!is_active(&rows[2], true), "hidden is never active");
        assert!(!is_active(&rows[0], false), "local without a local host");
        assert!(is_active(&rows[0], true), "local with a local host");
        assert!(is_active(&rows[3], false), "unreachable is still active");
    }

    #[tokio::test]
    async fn agent_status_lists_every_agent_host_connected_or_not() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        {
            let s = store.lock().unwrap();
            for (alias, transport) in [("laptop", "agent"), ("desk", "agent"), ("mefistos", "ssh")]
            {
                s.insert_host(alias, Some(alias)).unwrap();
                s.set_host_transport(alias, transport).unwrap();
            }
        }
        let reg = crate::agent::AgentRegistry::new();
        let _agent = crate::agent::fake::FakeAgent::connect(
            &reg,
            "laptop",
            crate::agent::fake::answer_exit(0),
        );

        let report = agent_status(&store, Some(&reg)).unwrap();
        assert!(report.enabled);
        let aliases: Vec<_> = report.hosts.iter().map(|h| h.alias.as_str()).collect();
        assert_eq!(aliases, ["desk", "laptop"], "agent hosts only, by alias");
        let laptop = &report.hosts[1];
        assert!(laptop.connected);
        assert!(laptop.connected_at.is_some());
        assert_eq!(laptop.agent_version.as_deref(), Some("9.9.9"));
        assert_eq!(laptop.host_name.as_deref(), Some("fake-host"));
        let desk = &report.hosts[0];
        assert!(!desk.connected);
        assert_eq!(
            (desk.connected_at, desk.agent_version.as_deref()),
            (None, None)
        );
        assert_eq!(laptop.duplicate, None, "one agent is no duplicate");
        let json = serde_json::to_value(laptop).unwrap();
        assert!(json.get("duplicate").is_none(), "absent, not null: {json}");

        // Review w14-1: two more agents on laptop's token take it in turn.
        let _b = crate::agent::fake::FakeAgent::connect(
            &reg,
            "laptop",
            crate::agent::fake::answer_exit(0),
        );
        let _c = crate::agent::fake::FakeAgent::connect(
            &reg,
            "laptop",
            crate::agent::fake::answer_exit(0),
        );
        let report = agent_status(&store, Some(&reg)).unwrap();
        let dup = report.hosts[1].duplicate.as_ref().expect("flagged");
        assert_eq!(dup.takeovers, 2);
        assert_eq!(report.hosts[0].duplicate, None);

        // The desktop routes nothing: the agent hosts are still listed, all
        // offline, and it says it is not accepting agents at all.
        let desktop = agent_status(&store, None).unwrap();
        assert!(!desktop.enabled);
        assert!(desktop.hosts.iter().all(|h| !h.connected));
        assert_eq!(desktop.hosts.len(), 2);
    }

    #[test]
    fn probe_sections_split_on_whole_lines_and_skip_banners() {
        let (t, c, o) = probe_sections(
            "Welcome!\ntmux 3.4\n---\n2.1.144 (Claude Code)\n---\n\
             {\"accountUuid\":\"acc-1\",\"displayName\":\"A --- B\"}\n",
        );
        assert_eq!(parse_tmux_version(&t).as_deref(), Some("3.4"));
        assert_eq!(parse_claude_version(&c).as_deref(), Some("2.1.144"));
        assert_eq!(
            parse_oauth_account(&o).and_then(|a| a.uuid).as_deref(),
            Some("acc-1")
        );
        // A host without tmux, claude or an account degrades to empty.
        assert_eq!(
            probe_sections("---\n---\n"),
            (String::new(), String::new(), String::new())
        );
        assert_eq!(
            probe_sections(""),
            (String::new(), String::new(), String::new())
        );
    }

    #[test]
    fn parse_tmux_version_extracts_version() {
        assert_eq!(parse_tmux_version("tmux 3.6a").as_deref(), Some("3.6a"));
        assert_eq!(parse_tmux_version("tmux 3.5"), Some("3.5".into()));
        assert_eq!(parse_tmux_version(""), None);
        assert_eq!(parse_tmux_version("not a version"), None);
    }

    #[test]
    fn parse_claude_version_extracts_first_token() {
        assert_eq!(
            parse_claude_version("2.1.144 (Claude Code)").as_deref(),
            Some("2.1.144")
        );
        assert_eq!(parse_claude_version("  2.1.12  "), Some("2.1.12".into()));
        assert_eq!(parse_claude_version(""), None);
    }

    #[test]
    fn parse_oauth_account_handles_full_json() {
        let line = r#"{"accountUuid":"abc","emailAddress":"a@b.com","displayName":"A B","organizationName":"32bit","organizationUuid":"org-1","seatTier":"max"}"#;
        let a = parse_oauth_account(line).unwrap();
        assert_eq!(a.uuid.as_deref(), Some("abc"));
        assert_eq!(a.email.as_deref(), Some("a@b.com"));
        assert_eq!(a.display_name.as_deref(), Some("A B"));
        assert_eq!(a.organization_name.as_deref(), Some("32bit"));
        assert_eq!(a.organization_uuid.as_deref(), Some("org-1"));
        assert_eq!(a.seat_tier.as_deref(), Some("max"));
    }

    #[test]
    fn parse_oauth_account_tolerates_missing_optional_fields() {
        let line = r#"{"accountUuid":"abc","emailAddress":"a@b.com"}"#;
        let a = parse_oauth_account(line).unwrap();
        assert_eq!(a.uuid.as_deref(), Some("abc"));
        assert_eq!(a.email.as_deref(), Some("a@b.com"));
        assert!(a.display_name.is_none());
        assert!(a.organization_name.is_none());
        assert!(a.seat_tier.is_none());
    }

    #[test]
    fn parse_oauth_account_parses_has_extra_usage_enabled_true_false_and_absent() {
        let true_line =
            r#"{"accountUuid":"abc","emailAddress":"a@b.com","hasExtraUsageEnabled":true}"#;
        assert_eq!(
            parse_oauth_account(true_line)
                .unwrap()
                .has_extra_usage_enabled,
            Some(true)
        );
        let false_line =
            r#"{"accountUuid":"abc","emailAddress":"a@b.com","hasExtraUsageEnabled":false}"#;
        assert_eq!(
            parse_oauth_account(false_line)
                .unwrap()
                .has_extra_usage_enabled,
            Some(false)
        );
        let absent_line = r#"{"accountUuid":"abc","emailAddress":"a@b.com"}"#;
        assert_eq!(
            parse_oauth_account(absent_line)
                .unwrap()
                .has_extra_usage_enabled,
            None
        );
    }

    /// Review r16: two logins of one account reporting different
    /// `oauthAccount` fields do not rewrite each other's known values.
    #[test]
    fn an_absent_probe_field_keeps_the_stored_value() {
        let s = Store::open_in_memory().unwrap();
        let full = OauthAccount {
            uuid: Some("acc".into()),
            email: Some("a@x".into()),
            organization_name: Some("Org".into()),
            has_extra_usage_enabled: Some(true),
            ..Default::default()
        };
        let row = probed_account_row(&s, Some(&full), 100).unwrap().unwrap();
        s.upsert_account(&row).unwrap();
        let sparse = OauthAccount {
            uuid: Some("acc".into()),
            email: Some("a@x".into()),
            ..Default::default()
        };
        let row = probed_account_row(&s, Some(&sparse), 101).unwrap().unwrap();
        assert_eq!(row.organization_name.as_deref(), Some("Org"));
        assert!(row.has_extra_usage, "absent is not false");
        let said_no = OauthAccount {
            has_extra_usage_enabled: Some(false),
            ..sparse
        };
        let row = probed_account_row(&s, Some(&said_no), 102)
            .unwrap()
            .unwrap();
        assert!(
            !row.has_extra_usage,
            "a probe that says so still changes it"
        );
    }

    #[test]
    fn account_row_from_maps_has_extra_usage_true_false_and_absent_to_false() {
        let mut a = OauthAccount {
            uuid: Some("u1".into()),
            has_extra_usage_enabled: Some(true),
            ..Default::default()
        };
        assert!(account_row_from(&a, 0).unwrap().has_extra_usage);
        a.has_extra_usage_enabled = Some(false);
        assert!(!account_row_from(&a, 0).unwrap().has_extra_usage);
        a.has_extra_usage_enabled = None;
        assert!(
            !account_row_from(&a, 0).unwrap().has_extra_usage,
            "absent defaults to false"
        );
    }

    #[test]
    fn parse_oauth_account_returns_none_for_empty_or_null_or_empty_obj() {
        assert!(parse_oauth_account("").is_none());
        assert!(parse_oauth_account("   ").is_none());
        assert!(parse_oauth_account("{}").is_none());
        assert!(parse_oauth_account("null").is_none());
    }

    #[test]
    fn parse_oauth_account_returns_none_when_uuid_missing() {
        let line = r#"{"emailAddress":"a@b.com","seatTier":"max"}"#;
        assert!(parse_oauth_account(line).is_none());
    }

    #[test]
    fn parse_oauth_account_returns_none_for_malformed_json() {
        assert!(parse_oauth_account("{not-json").is_none());
        assert!(parse_oauth_account("not even an object").is_none());
    }

    // ── set_account_nickname (service layer) ────────────────────────────────

    #[test]
    fn set_account_nickname_service_notfound_and_invalid() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        store
            .lock()
            .unwrap()
            .upsert_account(&crate::store::AccountRow {
                uuid: "u1".into(),
                email: Some("a@b.com".into()),
                display_name: None,
                organization_name: None,
                organization_uuid: None,
                seat_tier: None,
                last_seen_at: None,
                nickname: None,
                has_extra_usage: false,
                forbidden_project_ids: Vec::new(),
                forbidden_org_ids: Vec::new(),
            })
            .unwrap();

        let err = set_account_nickname(
            SetAccountNicknameArgs {
                uuid: "nope".into(),
                nickname: Some("Home".into()),
            },
            &store,
        )
        .unwrap_err();
        assert_eq!(err.code, "E_NOTFOUND");

        let err = set_account_nickname(
            SetAccountNicknameArgs {
                uuid: "u1".into(),
                nickname: Some("x".repeat(33)),
            },
            &store,
        )
        .unwrap_err();
        assert_eq!(err.code, "E_INVALID");

        let row = set_account_nickname(
            SetAccountNicknameArgs {
                uuid: "u1".into(),
                nickname: Some("  Home  ".into()),
            },
            &store,
        )
        .unwrap();
        assert_eq!(row.nickname.as_deref(), Some("Home"));
    }

    // ── probe_local_in / sync_local_account ─────────────────────────────────

    fn write_claude_json(dir: &std::path::Path, oauth_account_json: &str) {
        std::fs::write(
            dir.join(".claude.json"),
            format!(r#"{{"oauthAccount":{oauth_account_json}}}"#),
        )
        .unwrap();
    }

    /// `.claude.json` with no `oauthAccount` key at all — an explicit logout.
    fn write_logged_out_claude_json(dir: &std::path::Path) {
        std::fs::write(dir.join(".claude.json"), r#"{}"#).unwrap();
    }

    fn seed_existing_account(store: &Mutex<Store>, uuid: &str, email: &str) {
        let s = store.lock().unwrap();
        s.upsert_host("local").unwrap();
        s.upsert_account(&crate::store::AccountRow {
            uuid: uuid.into(),
            email: Some(email.into()),
            display_name: None,
            organization_name: None,
            organization_uuid: None,
            seat_tier: None,
            last_seen_at: None,
            nickname: None,
            has_extra_usage: false,
            forbidden_project_ids: Vec::new(),
            forbidden_org_ids: Vec::new(),
        })
        .unwrap();
        s.set_host_account("local", Some(uuid)).unwrap();
    }

    #[test]
    fn probe_local_in_reads_oauth_account_from_the_given_home_and_tolerates_null_seat_tier() {
        // Reproduces the evidence gathered from a real `~/.claude.json`:
        // `seatTier` present but JSON `null`. `OauthAccount`'s fields are all
        // `Option<String>`, so this must parse cleanly, not silently drop
        // the whole account.
        let dir = tempfile::tempdir().unwrap();
        write_claude_json(
            dir.path(),
            r#"{"accountUuid":"796436ed-fd1f-436d-bc15-ad1a81f78a71","emailAddress":"mj-janci@users.noreply.github.com","seatTier":null}"#,
        );
        let (reachable, _claude_ver, _tmux_ver, account) = probe_local_in(dir.path());
        assert!(reachable);
        let account = account.expect("oauthAccount must parse despite seatTier: null");
        assert_eq!(
            account.uuid.as_deref(),
            Some("796436ed-fd1f-436d-bc15-ad1a81f78a71")
        );
        assert_eq!(
            account.email.as_deref(),
            Some("mj-janci@users.noreply.github.com")
        );
        assert!(account.seat_tier.is_none());
    }

    #[test]
    fn claude_json_dir_prefers_a_non_empty_config_dir() {
        let home = std::path::Path::new("/home/u");
        assert_eq!(claude_json_dir(home, None), home);
        assert_eq!(claude_json_dir(home, Some("".into())), home);
        assert_eq!(
            claude_json_dir(home, Some("/home/u/.claude-work".into())),
            std::path::Path::new("/home/u/.claude-work")
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_oauth_account_script_reads_the_config_dir_login_when_set() {
        // Two logins on one host: the default one under $HOME and a second
        // under CLAUDE_CONFIG_DIR. The script must follow the variable.
        let home = tempfile::tempdir().unwrap();
        let work = home.path().join(".claude-work");
        std::fs::create_dir(&work).unwrap();
        write_claude_json(home.path(), r#"{"accountUuid":"personal"}"#);
        write_claude_json(&work, r#"{"accountUuid":"work"}"#);
        let run = |config_dir: Option<&std::path::Path>| {
            let mut cmd = std::process::Command::new("bash");
            cmd.args(["-c", OAUTH_ACCOUNT_SCRIPT])
                .env("HOME", home.path())
                .env_remove("CLAUDE_CONFIG_DIR");
            if let Some(d) = config_dir {
                cmd.env("CLAUDE_CONFIG_DIR", d);
            }
            let out = cmd.output().unwrap();
            parse_oauth_account(&String::from_utf8_lossy(&out.stdout)).and_then(|a| a.uuid)
        };
        if run(None).is_none() {
            // Neither jq nor python3 on this machine: nothing to compare.
            return;
        }
        assert_eq!(run(None).as_deref(), Some("personal"));
        assert_eq!(run(Some(&work)).as_deref(), Some("work"));
    }

    /// Review w20-12: a tool that hangs is given up on (and killed), not waited for.
    #[cfg(unix)]
    #[test]
    fn a_local_tool_that_hangs_is_given_up_on() {
        let short = std::time::Duration::from_millis(200);
        let t0 = std::time::Instant::now();
        assert_eq!(local_version_within("sleep", "30", short), None);
        assert!(t0.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(
            local_version_within("echo", "tmux 3.4", std::time::Duration::from_secs(5)).as_deref(),
            Some("tmux 3.4")
        );
        assert_eq!(local_version_within("false", "x", short), None);
    }

    #[test]
    fn probe_local_in_returns_no_account_without_a_claude_json() {
        let dir = tempfile::tempdir().unwrap();
        let (reachable, _, _, account) = probe_local_in(dir.path());
        assert!(reachable, "local is always reachable to itself");
        assert!(account.is_none());
    }

    #[tokio::test]
    async fn sync_local_account_links_from_home_when_unknown() {
        // Mirrors exactly what `reconcile_sessions_with` does in production:
        // `local` is auto-created via `Store::upsert_host`, which never
        // probes anything — before `sync_local_account` existed, nothing
        // else ever populated its account either (see its doc comment).
        let store = Mutex::new(Store::open_in_memory().unwrap());
        store.lock().unwrap().upsert_host("local").unwrap();
        let dir = tempfile::tempdir().unwrap();
        write_claude_json(
            dir.path(),
            r#"{"accountUuid":"acc-1","emailAddress":"a@b.c","seatTier":null}"#,
        );

        sync_local_account(&store, dir.path().to_path_buf())
            .await
            .unwrap();

        let row = host_row(&store, "local").expect("local row exists");
        assert_eq!(row.account_uuid.as_deref(), Some("acc-1"));
        let accounts = store.lock().unwrap().list_accounts().unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].uuid, "acc-1");
        assert_eq!(accounts[0].email.as_deref(), Some("a@b.c"));
    }

    #[tokio::test]
    async fn sync_local_account_is_a_noop_without_a_claude_json() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        store.lock().unwrap().upsert_host("local").unwrap();
        let dir = tempfile::tempdir().unwrap(); // no .claude.json inside

        sync_local_account(&store, dir.path().to_path_buf())
            .await
            .unwrap();

        assert!(host_row(&store, "local").unwrap().account_uuid.is_none());
        assert!(store.lock().unwrap().list_accounts().unwrap().is_empty());
    }

    #[tokio::test]
    async fn sync_local_account_relinks_on_a_different_uuid() {
        // The user logged out and into a DIFFERENT account: this must
        // relink (and upsert the new account row), unlike the old
        // fill-blank-only behaviour — otherwise per-account usage on `local`
        // would keep attributing to the account the user left.
        let store = Mutex::new(Store::open_in_memory().unwrap());
        seed_existing_account(&store, "existing-acc", "existing@x.com");
        let dir = tempfile::tempdir().unwrap();
        write_claude_json(
            dir.path(),
            r#"{"accountUuid":"different-acc","emailAddress":"new@x.com"}"#,
        );

        sync_local_account(&store, dir.path().to_path_buf())
            .await
            .unwrap();

        let row = host_row(&store, "local").unwrap();
        assert_eq!(
            row.account_uuid.as_deref(),
            Some("different-acc"),
            "a different uuid in ~/.claude.json must relink local"
        );
        let accounts = store.lock().unwrap().list_accounts().unwrap();
        assert!(accounts.iter().any(|a| a.uuid == "different-acc"));
    }

    #[tokio::test]
    async fn sync_local_account_refreshes_fields_when_the_uuid_is_unchanged() {
        // Same account: the link is a no-op, but the account row's fields
        // (email here) still get refreshed.
        let store = Mutex::new(Store::open_in_memory().unwrap());
        seed_existing_account(&store, "acc-1", "old@x.com");
        let dir = tempfile::tempdir().unwrap();
        write_claude_json(
            dir.path(),
            r#"{"accountUuid":"acc-1","emailAddress":"new@x.com"}"#,
        );

        sync_local_account(&store, dir.path().to_path_buf())
            .await
            .unwrap();

        let row = host_row(&store, "local").unwrap();
        assert_eq!(row.account_uuid.as_deref(), Some("acc-1"));
        let accounts = store.lock().unwrap().list_accounts().unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(
            accounts[0].email.as_deref(),
            Some("new@x.com"),
            "the account row's fields must refresh even when the link doesn't change"
        );
    }

    #[tokio::test]
    async fn sync_local_account_leaves_the_link_intact_when_the_file_is_missing() {
        // A failed read (missing file here; unreadable/unparseable are the
        // same code path via `LocalAccountProbe::Unavailable`) must NEVER
        // clear or change an existing link — a transient glitch reading
        // `~/.claude.json` is not evidence the user logged out.
        let store = Mutex::new(Store::open_in_memory().unwrap());
        seed_existing_account(&store, "existing-acc", "existing@x.com");
        let dir = tempfile::tempdir().unwrap(); // no .claude.json inside

        sync_local_account(&store, dir.path().to_path_buf())
            .await
            .unwrap();

        let row = host_row(&store, "local").unwrap();
        assert_eq!(
            row.account_uuid.as_deref(),
            Some("existing-acc"),
            "an already-linked account must survive a failed read"
        );
    }

    #[tokio::test]
    async fn sync_local_account_leaves_the_link_intact_on_an_explicit_logout() {
        // The file parses fine but has no `oauthAccount` at all: this is the
        // deliberately ambiguous case (real logout vs. a partial write of
        // ~/.claude.json mid-rewrite) — we keep the existing link rather
        // than flap it, per `sync_local_account`'s doc comment.
        let store = Mutex::new(Store::open_in_memory().unwrap());
        seed_existing_account(&store, "existing-acc", "existing@x.com");
        let dir = tempfile::tempdir().unwrap();
        write_logged_out_claude_json(dir.path());

        sync_local_account(&store, dir.path().to_path_buf())
            .await
            .unwrap();

        let row = host_row(&store, "local").unwrap();
        assert_eq!(
            row.account_uuid.as_deref(),
            Some("existing-acc"),
            "an explicit logout must not clear the existing link"
        );
    }

    // ── probe script: ssh argv-join + login-shell re-tokenization ─────────────

    /// Review w13-6: the probe looks where sessions find their tools too.
    #[test]
    fn the_probe_looks_in_homebrew_and_local_bin_too() {
        assert!(PROBE_SCRIPT.starts_with(crate::ssh::TOOL_PATH_PREFIX));
        assert!(
            crate::service::host_check::check_script().starts_with(crate::ssh::TOOL_PATH_PREFIX)
        );
    }

    #[test]
    fn probe_script_runs_as_one_program_when_quoted() {
        // The real PROBE_SCRIPT, single-quoted exactly as `probe_with_token`
        // now does, must survive the ssh argv space-join + the remote login
        // shell's re-tokenization and run as ONE `bash -lc` program — exiting 0
        // and emitting its two `---` section separators. The `|| true` guards
        // make this deterministic whether or not tmux / claude / jq /
        // ~/.claude.json are present, so it holds on CI too.
        use std::process::Command;
        let out = Command::new("sh")
            .args(["-c", &format!("bash -lc {}", quote(PROBE_SCRIPT))])
            .output()
            .expect("run sh");
        assert!(
            out.status.success(),
            "quoted probe must exit 0, stderr: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.matches("---").count() >= 2,
            "quoted probe must emit its two section separators, got: {stdout:?}"
        );
    }

    #[test]
    fn probe_script_must_be_quoted_to_survive_login_shell_retokenization() {
        // Why `probe_with_token` must `quote` the script: a RAW multi-line
        // `bash -lc <script>` is re-tokenized by the (remote login) shell —
        // only the first word stays the bash program, its operands are eaten as
        // $0/$1, and later lines run in the login shell, not under `bash -lc`.
        // The probe's leading `tmux -V` degrades exactly this way (it collapses
        // to `bash -lc tmux` with `-V` swallowed, so the version never reaches
        // stdout). We reproduce the re-tokenization locally with `sh -c` and a
        // shell builtin so the test is PATH- and login-profile-independent.
        use std::process::Command;
        let script = "echo VER_MARKER tail\necho ---\necho SECOND";
        let section1 = |stdout: &[u8]| -> String {
            String::from_utf8_lossy(stdout)
                .split("---")
                .next()
                .unwrap_or("")
                .to_string()
        };

        // RAW (the bug): `echo VER_MARKER tail` collapses to `bash -lc echo`
        // (VER_MARKER → $0, tail → $1), so the marker never reaches stdout.
        let raw = Command::new("sh")
            .args(["-c", &format!("bash -lc {script}")])
            .output()
            .expect("run sh raw");
        assert!(
            !section1(&raw.stdout).contains("VER_MARKER"),
            "raw script must LOSE section-1 content, got: {:?}",
            String::from_utf8_lossy(&raw.stdout)
        );

        // QUOTED (the fix): the whole script crosses as one word; bash runs it
        // intact and section 1 keeps its content.
        let quoted = Command::new("sh")
            .args(["-c", &format!("bash -lc {}", quote(script))])
            .output()
            .expect("run sh quoted");
        assert!(
            section1(&quoted.stdout).contains("VER_MARKER"),
            "quoted script must PRESERVE section-1 content, got: {:?} stderr: {:?}",
            String::from_utf8_lossy(&quoted.stdout),
            String::from_utf8_lossy(&quoted.stderr)
        );
    }

    // ── end-to-end through the real service functions over `FakeSsh` ────────

    use crate::ssh_fake::{FakeSsh, Match, Reply};

    /// What a healthy host's probe script prints: the three `---`-separated
    /// sections `probe_with_token` parses.
    const HEALTHY_PROBE: &str = "tmux 3.4\n---\n2.1.144 (Claude Code)\n---\n{\"accountUuid\":\"acc-1\",\"emailAddress\":\"a@b.c\",\"organizationName\":\"32bit\"}\n";

    fn fake_fleet() -> FakeSsh {
        let fake = FakeSsh::new();
        fake.on(Match::script(PROBE_SCRIPT), Reply::ok(HEALTHY_PROBE));
        fake
    }

    fn host_row(store: &Mutex<Store>, alias: &str) -> Option<HostRow> {
        store
            .lock()
            .unwrap()
            .list_hosts()
            .unwrap()
            .into_iter()
            .find(|h| h.alias == alias)
    }

    #[tokio::test]
    async fn add_host_persists_the_parsed_probe_and_links_the_account() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let fake = fake_fleet();
        let row = add_host(
            AddHostArgs {
                alias: "alpha".into(),
                ssh_alias: "alpha.example".into(),
                transport: None,
            },
            &store,
            &fake,
        )
        .await
        .expect("reachable host is added");
        assert!(row.reachable);
        assert_eq!(row.ssh_alias.as_deref(), Some("alpha.example"));
        assert_eq!(row.tmux_version.as_deref(), Some("3.4"));
        assert_eq!(row.claude_version.as_deref(), Some("2.1.144"));
        assert_eq!(row.account_uuid.as_deref(), Some("acc-1"));
        assert_eq!(row.transport, "ssh", "the default transport");
        assert!(row.last_pinged_at.is_some());
        let accounts = store.lock().unwrap().list_accounts().unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].email.as_deref(), Some("a@b.c"));

        // Exactly one round trip, against the ssh alias (not the fleet
        // alias), as `bash -lc` with the WHOLE probe script as one quoted
        // word — the re-tokenisation bug the quoting fixed.
        let calls = fake.calls();
        assert_eq!(calls.len(), 1, "probe is a single round trip: {calls:?}");
        assert_eq!(calls[0].host, "alpha.example");
        assert_eq!(&calls[0].args[..2], ["bash", "-lc"]);
        assert_eq!(calls[0].script().as_deref(), Some(PROBE_SCRIPT));
    }

    /// The feature's headline case: a laptop behind NAT. The hub cannot dial
    /// it — that is *why* it needs an agent — so an SSH probe must not be the
    /// price of admission. Nor can the agent dial in first: the per-host
    /// token it authenticates with is minted against the row this call
    /// creates. So an agent host is persisted unprobed and `reachable=false`,
    /// and its reachability comes from the agent registry (through the
    /// router, which needs the row to exist) on the first `probe_host` or
    /// reconcile pass after the agent connects.
    #[tokio::test]
    async fn add_host_persists_an_agent_host_the_hub_cannot_reach() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let fake = fake_fleet();
        fake.unreachable("gamma.example");
        let row = add_host(
            AddHostArgs {
                alias: "gamma".into(),
                ssh_alias: "gamma.example".into(),
                transport: Some("agent".into()),
            },
            &store,
            &fake,
        )
        .await
        .expect("an agent host is added without an SSH probe");
        assert_eq!(row.transport, "agent");
        assert!(!row.reachable, "no agent has connected yet");
        assert!(
            row.last_pinged_at.is_some(),
            "the add is still a probe stamp"
        );
        assert!(
            fake.calls().is_empty(),
            "an agent host is never SSH-probed: {:?}",
            fake.calls()
        );
        assert!(host_row(&store, "gamma").is_some(), "the row is persisted");
    }

    /// Review w13-3: a fleet name in use for another machine is refused, not
    /// silently moved to the new one with the old one's token and state.
    #[tokio::test]
    async fn add_host_never_moves_an_existing_name_to_another_machine() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        {
            let s = store.lock().unwrap();
            s.insert_host("dev", Some("dev-old")).unwrap();
            s.set_host_provisioned("dev", true).unwrap();
        }
        let fake = fake_fleet();
        let err = add_host(
            AddHostArgs {
                alias: "dev".into(),
                ssh_alias: "box2".into(),
                transport: None,
            },
            &store,
            &fake,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, codes::E_CONFLICT, "{err:?}");
        assert!(err.message.contains("dev-old"), "{}", err.message);
        assert!(fake.calls().is_empty(), "refused before any probe");
        let row = host_row(&store, "dev").unwrap();
        assert_eq!(row.ssh_alias.as_deref(), Some("dev-old"));
        assert!(row.provisioned);
        // Review w03-1: an agent host is not re-pointed either.
        store
            .lock()
            .unwrap()
            .set_host_transport("dev", "agent")
            .unwrap();
        let err = add_host(
            AddHostArgs {
                alias: "dev".into(),
                ssh_alias: "box2".into(),
                transport: Some("agent".into()),
            },
            &store,
            &fake,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, codes::E_CONFLICT, "{err:?}");
        let row = host_row(&store, "dev").unwrap();
        assert_eq!(row.ssh_alias.as_deref(), Some("dev-old"));
    }

    /// Review r18 A6: re-adding a connected agent host as an agent host
    /// keeps what its agent last reported, rather than reading offline (and
    /// with no account) until the next probe.
    #[tokio::test]
    async fn re_adding_a_connected_agent_host_keeps_its_reachability_and_account() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let fake = fake_fleet();
        let args = || AddHostArgs {
            alias: "gamma".into(),
            ssh_alias: "gamma.example".into(),
            transport: Some("agent".into()),
        };
        add_host(args(), &store, &fake).await.unwrap();
        {
            let s = store.lock().unwrap();
            s.update_host_probe("gamma", true, Some("2.1.0"), Some("3.4"), 7)
                .unwrap();
            s.upsert_account(&crate::store::AccountRow {
                uuid: "acct-1".into(),
                email: None,
                display_name: None,
                organization_name: None,
                organization_uuid: None,
                seat_tier: None,
                last_seen_at: Some(7),
                nickname: None,
                has_extra_usage: false,
                forbidden_project_ids: Vec::new(),
                forbidden_org_ids: Vec::new(),
            })
            .unwrap();
            s.set_host_account("gamma", Some("acct-1")).unwrap();
        }
        let row = add_host(args(), &store, &fake).await.unwrap();
        assert!(row.reachable, "still connected");
        assert_eq!(row.claude_version.as_deref(), Some("2.1.0"));
        assert_eq!(row.account_uuid.as_deref(), Some("acct-1"));
        assert_eq!(row.last_pinged_at, Some(7));
        assert!(fake.calls().is_empty(), "never SSH-probed");
    }

    #[tokio::test]
    async fn add_host_rejects_an_unknown_transport() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let fake = fake_fleet();
        let err = add_host(
            AddHostArgs {
                alias: "delta".into(),
                ssh_alias: "delta.example".into(),
                transport: Some("carrier-pigeon".into()),
            },
            &store,
            &fake,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "E_INVALID");
        // A rejected add_host must persist nothing — the same invariant
        // add_host_unreachable_is_e_probe_and_persists_nothing protects.
        // Before the fix, validation ran after insert_host had already
        // committed and emitted host_added, leaving a ghost row behind.
        assert!(
            host_row(&store, "delta").is_none(),
            "no row for a rejected transport"
        );
        assert!(fake.calls().is_empty(), "validation runs before the probe");
    }

    /// insert_host is an upsert, so re-adding an existing alias is a
    /// supported update path. `transport: None` means "unspecified", not
    /// "reset to ssh" — re-adding an agent host without naming a transport
    /// must leave it on "agent", not silently downgrade it to "ssh".
    #[tokio::test]
    async fn add_host_without_a_transport_does_not_downgrade_an_existing_agent_host() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let fake = fake_fleet();
        add_host(
            AddHostArgs {
                alias: "eps".into(),
                ssh_alias: "eps.example".into(),
                transport: Some("agent".into()),
            },
            &store,
            &fake,
        )
        .await
        .expect("first add");
        let row = add_host(
            AddHostArgs {
                alias: "eps".into(),
                ssh_alias: "eps.example".into(),
                transport: None,
            },
            &store,
            &fake,
        )
        .await
        .expect("re-add without a transport");
        assert_eq!(
            row.transport, "agent",
            "re-adding without a transport must not downgrade an agent host"
        );
    }

    #[tokio::test]
    async fn add_host_unreachable_is_e_probe_and_persists_nothing() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let fake = fake_fleet();
        fake.unreachable("down.example");
        let err = add_host(
            AddHostArgs {
                alias: "down".into(),
                ssh_alias: "down.example".into(),
                transport: None,
            },
            &store,
            &fake,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "E_PROBE");
        assert!(
            err.message.contains("connect to host") && !err.message.contains("Some("),
            "ssh's own diagnostic must survive: {}",
            err.message
        );
        assert!(
            host_row(&store, "down").is_none(),
            "no row for a host we can't reach"
        );
        assert!(store.lock().unwrap().list_accounts().unwrap().is_empty());
    }

    #[tokio::test]
    async fn add_host_host_key_failure_carries_the_classified_kind() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let fake = fake_fleet();
        fake.on_host(
            "hk.example",
            Match::Any,
            Reply::fail(255, "Host key verification failed.\r\n"),
        );
        let err = add_host(
            AddHostArgs {
                alias: "hk".into(),
                ssh_alias: "hk.example".into(),
                transport: None,
            },
            &store,
            &fake,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, "E_PROBE");
        assert!(
            err.message.contains("host key not in known_hosts"),
            "summary in the message: {}",
            err.message
        );
        assert!(
            err.message.contains("Host key verification failed."),
            "ssh's own line survives: {}",
            err.message
        );
        let failure = &err.details.as_ref().expect("details")["ssh_failure"];
        assert_eq!(failure["kind"], "host_key_unknown");
        assert_eq!(failure["ssh_alias"], "hk.example");
    }

    #[tokio::test]
    async fn probe_host_marks_a_now_unreachable_host_and_keeps_its_row() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        {
            let s = store.lock().unwrap();
            s.insert_host("beta", Some("beta.example")).unwrap();
            s.update_host_probe("beta", true, Some("2.1.0"), Some("3.4"), 1)
                .unwrap();
            s.conn_ref()
                .execute("INSERT INTO accounts (uuid) VALUES ('acc-1')", [])
                .unwrap();
            s.set_host_account("beta", Some("acc-1")).unwrap();
        }
        let fake = fake_fleet();
        fake.unreachable("beta.example");
        let reg = CancellationRegistry::new();
        let row = probe_host(
            HostAliasArgs {
                alias: "beta".into(),
            },
            &store,
            &fake,
            &reg,
        )
        .await
        .expect("lenient probe never errors on an unreachable host");
        assert!(!row.reachable);
        assert_eq!(row.alias, "beta");
        assert_eq!(row.ssh_alias.as_deref(), Some("beta.example"));
        assert!(row.last_pinged_at.unwrap() > 1, "probe time stamped");
        assert!(host_row(&store, "beta").is_some_and(|h| !h.reachable));
        // A host that does not answer keeps what is known about it: placement
        // and the health checks read these until the next probe that answers.
        assert_eq!(row.claude_version.as_deref(), Some("2.1.0"));
        assert_eq!(row.tmux_version.as_deref(), Some("3.4"));
        assert_eq!(row.account_uuid.as_deref(), Some("acc-1"));
        assert!(row.last_probe_error.is_some(), "and says why");
        assert_eq!(fake.calls_for("beta.example").len(), 1);
        // The registry slot was released (CancelGuard) — nothing to cancel.
        reg.cancel(0);
    }

    #[tokio::test]
    async fn probe_host_reachable_again_flips_the_row_back() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        store
            .lock()
            .unwrap()
            .insert_host("alpha", Some("alpha.example"))
            .unwrap();
        assert!(!host_row(&store, "alpha").unwrap().reachable);
        let fake = fake_fleet();
        let reg = CancellationRegistry::new();
        let row = probe_host(
            HostAliasArgs {
                alias: "alpha".into(),
            },
            &store,
            &fake,
            &reg,
        )
        .await
        .unwrap();
        assert!(row.reachable);
        assert_eq!(row.tmux_version.as_deref(), Some("3.4"));
        assert_eq!(row.account_uuid.as_deref(), Some("acc-1"));
    }

    #[tokio::test]
    async fn hanging_host_is_bounded_by_the_wall_clock() {
        // The ssh layer's wall clock (E_SSH_TIMEOUT) is the only thing that
        // gets a probe out of a black-holed host. The fake applies the same
        // bound the real client does; shortened here so the test is fast.
        let bound = Duration::from_millis(100);
        let fake = fake_fleet();
        fake.hanging("slow.example").set_wall_clock(bound);
        let reg = CancellationRegistry::new();

        // Strict probe (AddHostPicker preview): E_PROBE wrapping the timeout.
        let start = std::time::Instant::now();
        let err = probe_ssh_alias(
            ProbeSshAliasArgs {
                ssh_alias: "slow.example".into(),
                call_id: Some(7),
            },
            &fake,
            &reg,
        )
        .await
        .unwrap_err();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "bounded by the wall clock"
        );
        assert_eq!(err.code, "E_PROBE");
        assert!(
            err.message.contains("wall clock"),
            "timeout diagnostic must surface: {}",
            err.message
        );

        // Lenient probe (re-probe of a known host): row marked unreachable.
        let store = Mutex::new(Store::open_in_memory().unwrap());
        {
            let s = store.lock().unwrap();
            s.insert_host("slow", Some("slow.example")).unwrap();
            s.update_host_probe("slow", true, None, None, 1).unwrap();
        }
        let start = std::time::Instant::now();
        let row = probe_host(
            HostAliasArgs {
                alias: "slow".into(),
            },
            &store,
            &fake,
            &reg,
        )
        .await
        .unwrap();
        assert!(start.elapsed() < Duration::from_secs(5));
        assert!(!row.reachable);
    }

    #[tokio::test]
    async fn probe_ssh_alias_is_cancellable_through_the_registry() {
        let fake = fake_fleet();
        fake.hanging("slow.example")
            .set_wall_clock(Duration::from_secs(60));
        let reg = CancellationRegistry::new();
        let reg_for_cancel = Arc::clone(&reg);
        let canceller = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            reg_for_cancel.cancel(42);
        });
        let start = std::time::Instant::now();
        let err = probe_ssh_alias(
            ProbeSshAliasArgs {
                ssh_alias: "slow.example".into(),
                call_id: Some(42),
            },
            &fake,
            &reg,
        )
        .await
        .unwrap_err();
        canceller.await.unwrap();
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "cancel beats the 60s wall clock"
        );
        assert_eq!(err.code, "E_PROBE");
        assert!(err.message.contains("cancelled"), "{}", err.message);
    }

    #[tokio::test]
    async fn probe_ssh_alias_preview_does_not_persist() {
        let fake = fake_fleet();
        let reg = CancellationRegistry::new();
        let preview = probe_ssh_alias(
            ProbeSshAliasArgs {
                ssh_alias: "alpha.example".into(),
                call_id: None,
            },
            &fake,
            &reg,
        )
        .await
        .unwrap();
        assert!(preview.reachable);
        assert_eq!(preview.claude_version.as_deref(), Some("2.1.144"));
        assert_eq!(preview.tmux_version.as_deref(), Some("3.4"));
        assert_eq!(
            preview.account.as_ref().and_then(|a| a.uuid.as_deref()),
            Some("acc-1")
        );
    }

    #[tokio::test]
    async fn probe_tolerates_a_host_without_tmux_claude_or_account() {
        // Each probe section is `|| true`-guarded on the remote, so a bare
        // host yields empty sections — reachable, but nothing known.
        let fake = FakeSsh::new();
        fake.on(Match::script(PROBE_SCRIPT), Reply::ok("\n---\n\n---\n\n"));
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let row = add_host(
            AddHostArgs {
                alias: "bare".into(),
                ssh_alias: "bare.example".into(),
                transport: None,
            },
            &store,
            &fake,
        )
        .await
        .unwrap();
        assert!(row.reachable);
        assert!(row.tmux_version.is_none());
        assert!(row.claude_version.is_none());
        assert!(row.account_uuid.is_none());
    }

    #[tokio::test]
    #[ignore = "requires network + a reachable 'mefistos' ssh host with claude logged in"]
    async fn probe_mefistos_end_to_end() {
        // Exercises the REAL probe path (probe → ssh `bash -lc` → mefistos).
        // Before the quoting fix the multi-line script was re-tokenized by the
        // remote login shell, so the first line collapsed to `bash -lc tmux`
        // (with `-V` swallowed as $0) and the tmux version came back empty —
        // a degraded/partial probe. After the fix the whole script runs as one
        // bash program and every section is populated. Run with:
        //   cargo test -- --ignored probe_mefistos_end_to_end --nocapture
        let ssh = crate::ssh::SshClient::new();
        let (reachable, claude_v, tmux_v, account) =
            probe(&ssh, "mefistos").await.expect("probe mefistos");
        eprintln!("reachable={reachable} claude={claude_v:?} tmux={tmux_v:?} account={account:?}");
        assert!(reachable, "mefistos must be reachable");
        // The tmux version is the field the re-tokenization bug dropped — it
        // must be present once the script is `quote`'d.
        assert!(
            tmux_v.is_some(),
            "tmux version must parse (was empty before the quoting fix)"
        );
        assert!(claude_v.is_some(), "claude version must parse");
        let acct = account.expect("oauthAccount must parse");
        assert!(acct.uuid.is_some(), "parsed account must carry a uuid");
    }

    /// Removing or merging away a host stops its reverse tunnel; before,
    /// the supervisor re-dialled the gone alias until a restart. Hiding one
    /// keeps it: its sessions may still be running and calling the hub.
    #[tokio::test]
    async fn a_removed_or_merged_host_loses_its_tunnel() {
        let tunnels = TunnelSupervisor::with_spawner(
            Arc::new(|_argv| Box::pin(std::future::pending())),
            Duration::from_secs(3600),
        );
        let store = Mutex::new(Store::open_in_memory().unwrap());
        for h in ["gone", "old", "into", "quiet"] {
            store.lock().unwrap().upsert_host(h).unwrap();
            tunnels.ensure(h, 4180, 4180);
        }
        let ssh = Arc::new(crate::ssh_fake::FakeSsh::new());
        let tmux = crate::tmux::RemoteTmux {
            client: Arc::clone(&ssh),
            host: "gone".into(),
        };
        remove_host_with(
            RemoveHostArgs {
                alias: "gone".into(),
                delete_credentials: false,
                delete_login_profiles: false,
            },
            &store,
            &tunnels,
            &tmux,
        )
        .await
        .unwrap();
        assert!(ssh.calls().is_empty(), "no SSH unless asked");
        merge_host(
            MergeHostArgs {
                from: "old".into(),
                into: "into".into(),
                confirm_nonce: None,
            },
            &store,
            &tunnels,
        )
        .unwrap();
        hide_host(
            HideHostArgs {
                alias: "quiet".into(),
                hidden: true,
            },
            &store,
        )
        .unwrap();
        let mut up: Vec<String> = tunnels.snapshot().into_keys().collect();
        up.sort();
        assert_eq!(up, vec!["into".to_string(), "quiet".to_string()]);
        assert!(!tunnels.health().contains_key("gone"));
    }

    /// w06-3: a merge that gives `into` the org of `from` moves into's own
    /// sessions to that org; they are announced, with a new org generation.
    #[tokio::test]
    async fn a_merge_announces_into_s_sessions_that_changed_org() {
        let tunnels = TunnelSupervisor::with_spawner(
            Arc::new(|_argv| Box::pin(std::future::pending())),
            Duration::from_secs(3600),
        );
        let bus = Arc::new(crate::events::RecordingEventBus::new());
        let store = Mutex::new(Store::open_with_bus_in_memory(bus.clone()).unwrap());
        let sid = {
            let s = store.lock().unwrap();
            s.upsert_host("mac").unwrap();
            s.upsert_host("mac-old").unwrap();
            let acme = s.add_org("Acme", None, false).unwrap();
            s.set_host_org("mac-old", Some(acme.id)).unwrap();
            s.upsert_session("dev", "mac", None, None, 1, 1, "running", None)
                .unwrap()
        };
        let generation = crate::service::orgs::org_generation();
        bus.take();
        merge_host(
            MergeHostArgs {
                from: "mac-old".into(),
                into: "mac".into(),
                confirm_nonce: None,
            },
            &store,
            &tunnels,
        )
        .unwrap();
        assert!(crate::service::orgs::org_generation() > generation);
        let seen = bus.take();
        assert!(seen.contains(&format!("session:updated:{sid}")), "{seen:?}");
        let row = store
            .lock()
            .unwrap()
            .get_session_by_id(sid)
            .unwrap()
            .unwrap();
        assert!(row.org_id.is_some());
    }

    /// Review w13-5: the settings that name a host follow a merge and are
    /// dropped by a removal.
    #[tokio::test]
    async fn the_settings_that_name_a_host_follow_it() {
        use crate::service::settings;
        let tunnels = TunnelSupervisor::with_spawner(
            Arc::new(|_argv| Box::pin(std::future::pending())),
            Duration::from_secs(3600),
        );
        let store = Mutex::new(Store::open_in_memory().unwrap());
        {
            let s = store.lock().unwrap();
            for h in ["mac", "mbp", "vps"] {
                s.upsert_host(h).unwrap();
            }
            settings::set(
                &s,
                settings::PROJECTS_BASE_PATH,
                r#"{"mac":"~/code","vps":"~/src"}"#,
            )
            .unwrap();
            settings::set(&s, settings::DECIDE_HAIKU_HOST, "mac").unwrap();
        }
        merge_host(
            MergeHostArgs {
                from: "mac".into(),
                into: "mbp".into(),
                confirm_nonce: None,
            },
            &store,
            &tunnels,
        )
        .unwrap();
        {
            let s = store.lock().unwrap();
            let map = settings::base_path_map(&s);
            assert_eq!(map.get("mbp").map(String::as_str), Some("~/code"));
            assert!(!map.contains_key("mac"), "{map:?}");
            assert_eq!(settings::get_string(&s, settings::DECIDE_HAIKU_HOST), "mbp");
        }
        let ssh = Arc::new(crate::ssh_fake::FakeSsh::new());
        for alias in ["vps", "mbp"] {
            let tmux = crate::tmux::RemoteTmux {
                client: Arc::clone(&ssh),
                host: alias.into(),
            };
            remove_host_with(
                RemoveHostArgs {
                    alias: alias.into(),
                    delete_credentials: false,
                    delete_login_profiles: false,
                },
                &store,
                &tunnels,
                &tmux,
            )
            .await
            .unwrap();
        }
        let s = store.lock().unwrap();
        assert!(settings::base_path_map(&s).is_empty());
        assert_eq!(settings::get_string(&s, settings::DECIDE_HAIKU_HOST), "");
    }

    /// Review w11-7 (b): Remove host may also delete fleet's token and key
    /// files there, best effort: a host that does not answer is removed all
    /// the same and the result says so. The made-up accounts its logins
    /// held go with it.
    #[tokio::test]
    async fn remove_host_may_delete_fleets_tokens_there_best_effort() {
        use crate::ssh_fake::{FakeSsh, Match, Reply};
        let tunnels = TunnelSupervisor::with_spawner(
            Arc::new(|_argv| Box::pin(std::future::pending())),
            Duration::from_secs(3600),
        );
        let store = Mutex::new(Store::open_in_memory().unwrap());
        {
            let s = store.lock().unwrap();
            for h in ["mac", "down"] {
                s.upsert_host(h).unwrap();
            }
            s.upsert_account(&crate::store::AccountRow {
                uuid: "setuptoken-0123456789abcdef".into(),
                email: None,
                display_name: Some("Setup token · ci".into()),
                organization_name: None,
                organization_uuid: None,
                seat_tier: None,
                last_seen_at: Some(1),
                nickname: None,
                has_extra_usage: false,
                forbidden_project_ids: Vec::new(),
                forbidden_org_ids: Vec::new(),
            })
            .unwrap();
            s.set_host_profiles(
                "mac",
                &[crate::store::HostProfileRow {
                    name: "ci".into(),
                    account_uuid: Some("setuptoken-0123456789abcdef".into()),
                    email: None,
                    credential: Some("setup_token".into()),
                }],
            )
            .unwrap();
        }
        let ssh = Arc::new(FakeSsh::new());
        ssh.on_host(
            "mac",
            Match::script_contains(".fleet-oauth-token"),
            Reply::ok("__fleet_ok__\n"),
        );
        ssh.on_host(
            "down",
            Match::script_contains(".fleet-oauth-token"),
            Reply::Unreachable,
        );
        let tmux = |h: &str| crate::tmux::RemoteTmux {
            client: Arc::clone(&ssh),
            host: h.into(),
        };
        let args = |a: &str| RemoveHostArgs {
            alias: a.into(),
            delete_credentials: true,
            delete_login_profiles: false,
        };
        let out = remove_host_with(args("mac"), &store, &tunnels, &tmux("mac"))
            .await
            .unwrap();
        assert_eq!(
            out.credentials,
            Some(CredentialsCleanup {
                deleted: true,
                error: None
            })
        );
        assert_eq!(out.accounts_removed, vec!["setuptoken-0123456789abcdef"]);
        let v = serde_json::to_value(&out).unwrap();
        assert_eq!(v["alias"], "mac", "the row's fields stay at the top: {v}");
        let script = ssh.calls_for("mac")[0].script().unwrap();
        for f in [
            ".fleet-oauth-token",
            ".fleet-api-key",
            ".fleet-account.json",
        ] {
            assert!(script.contains(f), "{script}");
        }
        assert!(!script.contains("rm -rf"), "only fleet's files: {script}");

        let out = remove_host_with(args("down"), &store, &tunnels, &tmux("down"))
            .await
            .unwrap();
        let c = out.credentials.unwrap();
        assert!(!c.deleted && c.error.is_some(), "{c:?}");
        let s = store.lock().unwrap();
        assert!(s.get_host_row("down").unwrap().is_none(), "removed anyway");
        assert!(s.get_host_row("mac").unwrap().is_none());
        assert!(s
            .get_account_by_uuid("setuptoken-0123456789abcdef")
            .unwrap()
            .is_none());
    }

    /// Review w03-7: Remove host may also remove the login profiles fleet
    /// lists there, as Remove login takes each (asked for explicitly: it
    /// signs those subscription logins out). Best effort, reported.
    #[tokio::test]
    async fn remove_host_may_remove_fleets_login_profiles_there() {
        use crate::ssh_fake::{FakeSsh, Match, Reply};
        let tunnels = TunnelSupervisor::with_spawner(
            Arc::new(|_argv| Box::pin(std::future::pending())),
            Duration::from_secs(3600),
        );
        let store = Mutex::new(Store::open_in_memory().unwrap());
        {
            let s = store.lock().unwrap();
            s.upsert_host("mac").unwrap();
            let p = |name: &str| crate::store::HostProfileRow {
                name: name.into(),
                account_uuid: None,
                email: None,
                credential: None,
            };
            s.set_host_profiles("mac", &[p("work"), p("ci")]).unwrap();
        }
        let ssh = Arc::new(FakeSsh::new());
        // The last matching rule answers.
        ssh.on_host(
            "mac",
            Match::script_contains(".claude-profiles/"),
            Reply::ok("__fleet_ok__\n"),
        );
        ssh.on_host("mac", Match::script_contains("p='ci'"), Reply::Unreachable);
        let tmux = crate::tmux::RemoteTmux {
            client: Arc::clone(&ssh),
            host: "mac".into(),
        };
        let out = remove_host_with(
            RemoveHostArgs {
                alias: "mac".into(),
                delete_credentials: false,
                delete_login_profiles: true,
            },
            &store,
            &tunnels,
            &tmux,
        )
        .await
        .unwrap();
        let c = out.login_profiles.expect("reported");
        assert_eq!(c.removed, vec!["work".to_string()]);
        assert!(c.error.is_some_and(|e| e.starts_with("profile ci")));
        let scripts: Vec<String> = ssh
            .calls_for("mac")
            .iter()
            .filter_map(|c| c.script())
            .collect();
        assert!(
            scripts
                .iter()
                .any(|s| s.contains("p='work'") && s.contains("[ -L")),
            "{scripts:?}"
        );
        assert!(store.lock().unwrap().get_host_row("mac").unwrap().is_none());
    }

    /// Review w46-4: a host with session env files the sweep has not reached
    /// yet has them deleted on removal, reported; one with none is not asked.
    #[tokio::test]
    async fn remove_host_deletes_the_env_files_the_sweep_has_not_reached() {
        use crate::ssh_fake::{FakeSsh, Match, Reply};
        let tunnels = TunnelSupervisor::with_spawner(
            Arc::new(|_argv| Box::pin(std::future::pending())),
            Duration::from_secs(3600),
        );
        let store = Mutex::new(Store::open_in_memory().unwrap());
        {
            let s = store.lock().unwrap();
            s.upsert_host("box").unwrap();
            s.upsert_host("quiet").unwrap();
            s.set_setting(crate::service::env::ENV_FILES_HOSTS_KEY, r#"{"box": 100}"#)
                .unwrap();
        }
        let ssh = Arc::new(FakeSsh::new());
        ssh.on_host(
            "box",
            Match::script_contains(".claude-fleet/env"),
            Reply::ok("__fleet_env_ok__\n"),
        );
        let args = |alias: &str| RemoveHostArgs {
            alias: alias.into(),
            delete_credentials: false,
            delete_login_profiles: false,
        };
        let tmux = |host: &str| crate::tmux::RemoteTmux {
            client: Arc::clone(&ssh),
            host: host.into(),
        };
        let out = remove_host_with(args("box"), &store, &tunnels, &tmux("box"))
            .await
            .unwrap();
        let env = out.env_files.expect("reported");
        assert!(env.deleted, "{env:?}");
        let scripts: Vec<String> = ssh
            .calls_for("box")
            .iter()
            .filter_map(|c| c.script())
            .collect();
        assert!(
            scripts.iter().any(|s| s.contains("-mmin +0")),
            "{scripts:?}"
        );
        let out = remove_host_with(args("quiet"), &store, &tunnels, &tmux("quiet"))
            .await
            .unwrap();
        assert!(out.env_files.is_none());
        assert!(ssh.calls_for("quiet").is_empty());
    }

    /// w01-5: a profile a live session still runs under is not removed with
    /// the host (Remove login refuses it the same way); it is named in the
    /// report and the rest go.
    #[tokio::test]
    async fn remove_host_keeps_a_login_profile_a_live_session_uses() {
        use crate::ssh_fake::{FakeSsh, Match, Reply};
        let tunnels = TunnelSupervisor::with_spawner(
            Arc::new(|_argv| Box::pin(std::future::pending())),
            Duration::from_secs(3600),
        );
        let store = Mutex::new(Store::open_in_memory().unwrap());
        {
            let s = store.lock().unwrap();
            s.upsert_host("mac").unwrap();
            let p = |name: &str| crate::store::HostProfileRow {
                name: name.into(),
                account_uuid: None,
                email: None,
                credential: None,
            };
            s.set_host_profiles("mac", &[p("work"), p("ci")]).unwrap();
            let id = s
                .upsert_session("dev-1", "mac", None, None, 1, 1, "running", None)
                .unwrap();
            s.set_session_profile(id, Some("work")).unwrap();
        }
        let ssh = Arc::new(FakeSsh::new());
        ssh.on_host(
            "mac",
            Match::script_contains(".claude-profiles/"),
            Reply::ok("__fleet_ok__\n"),
        );
        let tmux = crate::tmux::RemoteTmux {
            client: Arc::clone(&ssh),
            host: "mac".into(),
        };
        let out = remove_host_with(
            RemoveHostArgs {
                alias: "mac".into(),
                delete_credentials: false,
                delete_login_profiles: true,
            },
            &store,
            &tunnels,
            &tmux,
        )
        .await
        .unwrap();
        let c = out.login_profiles.expect("reported");
        assert_eq!(c.removed, vec!["ci".to_string()]);
        assert_eq!(c.error.as_deref(), Some("work: in use by dev-1"));
        let scripts: Vec<String> = ssh
            .calls_for("mac")
            .iter()
            .filter_map(|c| c.script())
            .collect();
        assert!(
            !scripts
                .iter()
                .any(|s| s.contains(".claude-profiles/\"'work'")),
            "{scripts:?}"
        );
    }
}

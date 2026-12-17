//! Eligibility, execution and the apply → re-scan step.

use super::sync::{sync_with, Judge, Scope, SyncOutcome};
use super::{detector_of, scan_all, Finding, FindingBody, Fix, FixPlan, Safety, ScanCx};
use crate::ipc_error::{codes, lock, IpcError};
use crate::service::playbooks::PressEnterOutcome;
use crate::service::settings;
use crate::ssh::SshClient;
use crate::store::{AdminEvent, AutofixBudget, AutofixRow, Store};
use std::sync::{Arc, Mutex};

/// Minimum gap between two automatic attempts on one episode.
pub const AUTOFIX_RETRY_SECS: i64 = 600;

/// How long after an attempt a manual apply on a `verifying` row is refused,
/// because that fix may still be running. Only the fallback, for a fix
/// started by a process that has since gone (a hub restart): within one
/// process the claim in [`FIXES_IN_FLIGHT`] says exactly when a fix ends.
pub const AUTOFIX_INFLIGHT_SECS: i64 = 60;

/// The fixes running in this process, as `(store, kind, subject)`: a fix
/// for a `(kind, subject)` is never started while another is still going,
/// however long that takes (a provision or an agent update outlives any
/// fixed window). Keyed by the store's address as well, so that two
/// stores in one process (tests) do not see each other's claims; a hub
/// has one.
static FIXES_IN_FLIGHT: std::sync::LazyLock<Mutex<std::collections::BTreeSet<FixKey>>> =
    std::sync::LazyLock::new(Default::default);
type FixKey = (usize, String, String);

/// RAII claim on one target ([`target_of`]) in [`FIXES_IN_FLIGHT`], held from
/// the attempt's mark to the end of the re-scan.
struct FixClaim(FixKey);

impl FixClaim {
    /// `None` while another fix runs on the same target ([`target_of`]):
    /// two findings about one host (stale files, silent hooks) carry the
    /// same provision, and it runs once at a time (r11-1).
    fn take(store: &Mutex<Store>, plan: &FixPlan) -> Option<FixClaim> {
        let (what, target) = target_of(plan);
        let key = (std::ptr::from_ref(store) as usize, what.to_string(), target);
        // `then`, not `then_some`: a claim built on a refusal would be
        // dropped at once, under this guard (a deadlock) and removing the
        // running fix's own key.
        let taken = FIXES_IN_FLIGHT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key.clone());
        taken.then(|| FixClaim(key))
    }
}

/// PURE: what a plan acts on, as the claim's key: a host, a session, or
/// the hub itself.
fn target_of(plan: &FixPlan) -> (&'static str, String) {
    match plan {
        FixPlan::ProvisionContent { host }
        | FixPlan::UpdateAgent { host }
        | FixPlan::RewriteMcpEntry { host }
        | FixPlan::RestartAgent { host } => ("host", host.clone()),
        FixPlan::PressEnter { session_id, .. }
        | FixPlan::Recreate { session_id }
        | FixPlan::SwitchLogin { session_id, .. }
        | FixPlan::AiRecreate { session_id, .. } => ("session", session_id.to_string()),
        FixPlan::BindOperator | FixPlan::Unknown => ("hub", String::new()),
    }
}

impl Drop for FixClaim {
    fn drop(&mut self) {
        FIXES_IN_FLIGHT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

/// `now`, moved on by the time that passed since `since`: what a step
/// after a slow fix stamps and judges with. (tokio's clock, so a test with
/// a paused one can make a fix "slow".)
fn later(now: i64, since: tokio::time::Instant) -> i64 {
    now + i64::try_from(since.elapsed().as_secs()).unwrap_or(0)
}

/// The window `autofix.max_attempts` counts over, across every episode of
/// one `(kind, subject)`: a state that clears and comes back each pass
/// opens a new row each time, and must not get a fresh budget each time.
pub const AUTOFIX_BUDGET_WINDOW_SECS: i64 = 86_400;

/// How long a cleared episode is kept as history.
pub const AUTOFIX_RETENTION_SECS: i64 = 30 * 86_400;

/// Who applied a fix, for the `autofix.apply` admin event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Actor {
    pub label: String,
    pub person: Option<i64>,
    pub device: Option<i64>,
}

impl Actor {
    /// The runner's own apply.
    pub fn auto() -> Self {
        Actor {
            label: "auto".into(),
            person: None,
            device: None,
        }
    }

    /// The desktop the hub runs in (standalone mode).
    pub fn desktop() -> Self {
        Actor {
            label: "desktop".into(),
            person: None,
            device: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub auto_safe: bool,
    pub max_attempts: i64,
    pub detectors_off: Vec<&'static str>,
}

impl Config {
    pub fn read(s: &Store) -> Config {
        let mut off = Vec::new();
        if !settings::get_bool(s, settings::AUTOFIX_DETECTOR_OPERATOR) {
            off.push("operator_unbound");
        }
        // One answer for both host detectors: a host's stale files and a
        // host fleet cannot reach are the same "watch my hosts".
        if !settings::get_bool(s, settings::AUTOFIX_DETECTOR_HOST) {
            off.push("host");
            off.push(super::host_unreachable::KIND);
        }
        if !settings::get_bool(s, settings::AUTOFIX_DETECTOR_MCP_ENTRY) {
            off.push("host_mcp_entry");
        }
        if !settings::get_bool(s, settings::AUTOFIX_DETECTOR_STUCK) {
            off.push("stuck");
        }
        Config {
            auto_safe: settings::get_bool(s, settings::AUTOFIX_AUTO_SAFE),
            max_attempts: settings::get_string(s, settings::AUTOFIX_MAX_ATTEMPTS)
                .parse()
                .unwrap_or(3),
            detectors_off: off,
        }
    }

    pub fn detector_on(&self, kind: &str) -> bool {
        detector_of(kind).is_some_and(|d| !self.detectors_off.contains(&d.id))
    }
}

/// Every finding of the detectors the settings leave on.
pub fn scan_enabled(cx: &ScanCx, cfg: &Config) -> Vec<Finding> {
    only_enabled(scan_all(cx), cfg)
}

fn only_enabled(found: Vec<Finding>, cfg: &Config) -> Vec<Finding> {
    found
        .into_iter()
        .filter(|f| cfg.detector_on(&f.kind))
        .collect()
}

/// Whether the runner may apply `fix` by itself now. `budget` is the
/// attempts on every episode of the row's `(kind, subject)` within
/// [`AUTOFIX_BUDGET_WINDOW_SECS`], this row's included
/// ([`Store::autofix_budget`]), so a flapping state shares one budget.
pub fn auto_eligible(
    row: &AutofixRow,
    fix: &Fix,
    cfg: &Config,
    budget: &AutofixBudget,
    now: i64,
) -> bool {
    auto_next_at(row, fix, cfg, budget, now).is_some_and(|t| t <= now)
}

/// When the runner will next try `fix` by itself: `now` when it is due on
/// the next pass, later while the retry gap runs, `None` when it will not
/// (not a safe automatic fix, automatic fixes off, the detector off, the
/// row not open, or the attempt budget for the last 24 h spent).
pub fn auto_next_at(
    row: &AutofixRow,
    fix: &Fix,
    cfg: &Config,
    budget: &AutofixBudget,
    now: i64,
) -> Option<i64> {
    let attempts = budget.attempts.max(row.attempts);
    let last = budget.last_attempt_at.max(row.last_attempt_at);
    let will = fix.safety == Safety::Safe
        && fix.auto
        && cfg.auto_safe
        && cfg.detector_on(&row.kind)
        && matches!(row.state.as_str(), "open" | "apply_failed")
        && attempts < cfg.max_attempts;
    will.then(|| last.map_or(now, |t| (t + AUTOFIX_RETRY_SECS).max(now)))
}

/// [`auto_next_at`] for a stored row, `None` while automation is paused.
pub fn auto_next_at_of(s: &Store, row: &AutofixRow, now: i64) -> Result<Option<i64>, IpcError> {
    let Some(fix) = body_of(row).ok().and_then(|b| b.fix) else {
        return Ok(None);
    };
    if crate::service::loops::paused(s) {
        return Ok(None);
    }
    let cfg = Config::read(s);
    Ok(auto_next_at(row, &fix, &cfg, &budget_of(s, row, now)?, now))
}

/// Sync a whole scan of `cx`: rows on a host no detector could reach are
/// left as they are, and rows whose detector is off or whose host or
/// session is gone are retired rather than cleared (they were not fixed).
pub fn sync_scan(
    s: &Store,
    cx: &ScanCx,
    cfg: &Config,
    found: &[Finding],
    now: i64,
) -> Result<SyncOutcome, IpcError> {
    let retire = |r: &AutofixRow| !cfg.detector_on(&r.kind) || subject_gone(cx, &r.subject);
    sync_with(s, found, Scope::All, &judge_of(cx, &retire), now)
}

/// What a sync of a scan of `cx` may not conclude: nothing about an
/// unreachable host, and nothing from the MCP-entry detector about a host
/// it has no reading of (after a hub restart, or while its probe fails) or,
/// when the hub's own URL cannot be read, about any host. A row that was
/// not looked for was not fixed.
fn judge_of<'a>(cx: &'a ScanCx, retire: &'a dyn Fn(&AutofixRow) -> bool) -> Judge<'a> {
    const MCP: &str = "host_mcp_entry";
    Judge {
        unjudged_hosts: cx
            .health
            .iter()
            .filter(|h| !h.reachable)
            .map(|h| h.alias.as_str())
            .collect(),
        unjudged_for: cx
            .host_token_shas
            .iter()
            .map(|(h, _)| h.as_str())
            .filter(|h| !cx.mcp_probes.iter().any(|p| p.alias == *h))
            .map(|h| (MCP, h))
            .collect(),
        unjudged_detectors: cx.mcp_url.is_none().then_some(MCP).into_iter().collect(),
        retire: Some(retire),
    }
}

/// Whether what a subject names is no longer there to judge: a host or a
/// session that no longer exists, or a session that is not running in a
/// pane any more (it stopped, or was lost: no detector reports it, and
/// that is not its finding being fixed).
fn subject_gone(cx: &ScanCx, subject: &str) -> bool {
    match subject.split_once(':') {
        Some(("host", alias)) => !cx.hosts.iter().any(|h| h.alias == alias),
        Some(("session", id)) => id.parse::<i64>().is_ok_and(|id| {
            !cx.sessions
                .iter()
                .any(|r| r.id == id && r.status == "running" && !crate::store::has_no_pane(&r.kind))
        }),
        _ => false,
    }
}

fn budget_of(s: &Store, row: &AutofixRow, now: i64) -> Result<AutofixBudget, IpcError> {
    Ok(s.autofix_budget(
        row.id,
        &row.kind,
        &row.subject,
        now - AUTOFIX_BUDGET_WINDOW_SECS,
    )?)
}

#[async_trait::async_trait]
pub trait FixExec: Send + Sync {
    async fn provision_content(&self, host: &str) -> Result<(), IpcError>;
    async fn update_agent(&self, host: &str) -> Result<(), IpcError>;
    /// Rewrite the host's `claude-fleet` entry, then probe it again so the
    /// re-scan reads the entry as it now is.
    async fn rewrite_mcp_entry(&self, host: &str) -> Result<(), IpcError>;
    async fn press_enter(&self, host: &str, tmux_name: &str)
        -> Result<PressEnterOutcome, IpcError>;
    /// Answer the folder-trust dialog in the pane with its yes row
    /// (`playbooks::accept_trust_on`): never a bare Enter, which answers
    /// whichever row is focused.
    async fn accept_trust(
        &self,
        host: &str,
        tmux_name: &str,
    ) -> Result<PressEnterOutcome, IpcError>;
    async fn recreate(&self, session_id: i64) -> Result<(), IpcError>;
    /// Whether a person is attached to the pane (or the probe cannot tell).
    async fn attached(&self, _host: &str, _tmux_name: &str) -> Result<bool, IpcError> {
        Ok(false)
    }
    /// Resume the session under `profile` (`""` = the host's own login):
    /// `restart_session { profile }`.
    async fn switch_login(
        &self,
        host: &str,
        tmux_name: &str,
        profile: &str,
    ) -> Result<(), IpcError>;
    /// Restart `host`'s `fleet-agent` service over SSH, past the agent
    /// transport (`host_unreachable::RESTART_AGENT_SCRIPT`). `ssh_target`
    /// is the host's `ssh_alias`, where the agent was installed from and
    /// where `probe_host` connects: the fleet alias is a name of fleet's
    /// own, and may be nothing, or another machine, to ssh.
    async fn restart_agent(&self, host: &str, ssh_target: &str) -> Result<(), IpcError>;
    /// Whether `host`'s agent is connected right now, by the live registry
    /// (the host row lags it by a probe).
    fn agent_connected(&self, _host: &str) -> bool {
        false
    }
}

/// The connected agents as `(alias, agent version)`, for the re-scan.
pub fn live_agents(ssh: &SshClient) -> Vec<(String, String)> {
    ssh.agent_registry()
        .map(|r| {
            r.snapshot()
                .into_iter()
                .map(|a| (a.alias, a.agent_version))
                .collect()
        })
        .unwrap_or_default()
}

pub struct SshFixExec<'a> {
    pub store: &'a Mutex<Store>,
    pub ssh: &'a Arc<SshClient>,
}

#[async_trait::async_trait]
impl FixExec for SshFixExec<'_> {
    async fn provision_content(&self, host: &str) -> Result<(), IpcError> {
        let base = {
            let s = lock(self.store)?;
            crate::service::hub::HubBase::read(&s)?
        };
        crate::service::provision::provision_content_only(
            self.store,
            self.ssh.as_ref(),
            host,
            &base,
        )
        .await?;
        Ok(())
    }

    async fn update_agent(&self, host: &str) -> Result<(), IpcError> {
        use crate::service::update;
        let now = crate::store::now_unix();
        let r = update::update_now(
            self.store,
            "agent",
            &agent_target(host),
            None,
            &update::trusted_keys(),
            now,
        )?;
        if r.agents.is_empty() {
            return Err(IpcError::new(
                codes::E_NOTFOUND,
                format!("{host} has no agent updater to wake"),
            ));
        }
        let script = crate::shell::quote(update::AGENT_POKE_SCRIPT);
        for alias in &r.agents {
            let poked = match self
                .ssh
                .run(
                    alias,
                    &["bash", "-c", &script],
                    std::time::Duration::from_secs(10),
                )
                .await
            {
                Ok(out) => poke_result(&out),
                Err(e) => Err(e),
            };
            poked.map_err(|e| pinned_but_not_woken(alias, &r.pin.version, &e))?;
        }
        Ok(())
    }

    async fn rewrite_mcp_entry(&self, host: &str) -> Result<(), IpcError> {
        use super::mcp_entry;
        let (base, token) = {
            let s = lock(self.store)?;
            let base = crate::service::hub::HubBase::read(&s)?;
            let token = s.get_host_token(host)?.map(|t| t.token).ok_or_else(|| {
                IpcError::new(
                    codes::E_NOTFOUND,
                    format!("{host} has no stored token; provision it first"),
                )
            })?;
            (base, token)
        };
        crate::service::provision::rewrite_mcp_entry(self.ssh.as_ref(), host, &base, &token)
            .await?;
        // Each login profile's `.claude.json` carries its own copy of the
        // entry: the same fix there, or sessions under a second login keep
        // the old URL or header (review w33-2). Best effort.
        match crate::service::provision::refresh_profile_entries(
            self.ssh.as_ref(),
            host,
            &base,
            &token,
        )
        .await
        {
            Ok(None) => {}
            Ok(Some(w)) => tracing::warn!(host, "[autofix] {w}"),
            Err(e) => {
                tracing::warn!(host, error = %e.message, "[autofix] login profiles not refreshed")
            }
        }
        // A re-probe that cannot judge keeps the earlier reading (the row
        // stays `verifying`, never `cleared` unseen) and is due again on the
        // next pass.
        match mcp_entry::probe(self.ssh.as_ref(), host).await {
            Ok(Some(p)) => mcp_entry::remember(host, crate::store::now_unix(), Some(p)),
            _ => mcp_entry::mark_due(host),
        }
        Ok(())
    }

    async fn press_enter(
        &self,
        host: &str,
        tmux_name: &str,
    ) -> Result<PressEnterOutcome, IpcError> {
        crate::service::playbooks::press_enter_on(self.ssh.as_ref(), host, tmux_name).await
    }

    async fn attached(&self, host: &str, tmux_name: &str) -> Result<bool, IpcError> {
        crate::service::playbooks::pane_attached_on(self.ssh.as_ref(), host, tmux_name).await
    }

    async fn accept_trust(
        &self,
        host: &str,
        tmux_name: &str,
    ) -> Result<PressEnterOutcome, IpcError> {
        crate::service::playbooks::accept_trust_on(self.ssh.as_ref(), host, tmux_name).await
    }

    async fn recreate(&self, session_id: i64) -> Result<(), IpcError> {
        crate::service::sessions::recreate_session(
            crate::service::sessions::RecreateSessionArgs {
                session_id,
                force: false,
            },
            self.store,
            self.ssh,
        )
        .await
        .map(|_| ())
    }

    async fn switch_login(
        &self,
        host: &str,
        tmux_name: &str,
        profile: &str,
    ) -> Result<(), IpcError> {
        crate::service::sessions::restart_session(
            crate::service::sessions::RestartSessionArgs {
                host_alias: host.to_string(),
                name: tmux_name.to_string(),
                force: false,
                profile: Some(profile.to_string()),
                model: None,
                effort: None,
            },
            self.store,
            self.ssh,
        )
        .await
        .map(|_| ())
    }

    async fn restart_agent(&self, host: &str, ssh_target: &str) -> Result<(), IpcError> {
        let script = crate::shell::quote(super::host_unreachable::RESTART_AGENT_SCRIPT);
        // `run_over_ssh` never goes through the agent router: the one call
        // that reaches a host whose agent is the thing that is down.
        let out = self
            .ssh
            .run_over_ssh(
                ssh_target,
                &["bash", "-c", &script],
                std::time::Duration::from_secs(10),
                std::time::Duration::from_secs(30),
            )
            .await?;
        restart_result(host, &out)
    }

    fn agent_connected(&self, host: &str) -> bool {
        self.ssh.agent_registry().is_some_and(|r| r.connected(host))
    }
}

/// The restart worked only when the script exited 0 and printed
/// `restarted` (it prints why not, and still exits 0, on a host that runs
/// the agent with no service).
fn restart_result(host: &str, out: &std::process::Output) -> Result<(), IpcError> {
    let stdout = String::from_utf8_lossy(&out.stdout);
    if out.status.success() && stdout.lines().any(|l| l.trim() == "restarted") {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let said = format!("{} {}", stdout.trim(), stderr.trim());
    Err(IpcError::new(
        codes::E_INTERNAL,
        format!(
            "the fleet agent on {host} was not restarted: {}",
            said.trim()
        ),
    ))
}

/// `(host, address)` for every host the hub's ssh config gives a HostName,
/// and the ssh alias itself for the rest (an alias no config block names is
/// the name ssh resolves); and the hosts whose block has a ProxyJump /
/// ProxyCommand. Read at most once in [`ADDRESSES_TTL`]: the scan
/// runs under the store's guard, and the file changes when a person edits it.
fn host_addresses(hosts: &[crate::store::HostRow]) -> (Vec<(String, String)>, Vec<String>) {
    use std::sync::LazyLock;
    use std::time::{Duration, Instant};
    const ADDRESSES_TTL: Duration = Duration::from_secs(300);
    type Cached = Option<(Instant, Vec<crate::ssh_config::SshHost>)>;
    static CONFIG: LazyLock<Mutex<Cached>> = LazyLock::new(|| Mutex::new(None));
    // A test never reads the machine's own ssh config.
    let config = if cfg!(test) {
        Vec::new()
    } else {
        let Ok(mut c) = CONFIG.lock() else {
            return (Vec::new(), Vec::new());
        };
        match c.as_ref() {
            Some((at, hosts)) if at.elapsed() < ADDRESSES_TTL => hosts.clone(),
            _ => {
                let read = crate::ssh_config::load_user_config();
                *c = Some((Instant::now(), read.clone()));
                read
            }
        }
    };
    let mut proxied = Vec::new();
    let addresses = hosts
        .iter()
        .filter_map(|h| {
            let ssh_alias = h.ssh_alias.as_deref().filter(|a| !a.is_empty())?;
            let block = config.iter().find(|c| c.alias == ssh_alias);
            if block.is_some_and(|c| c.proxied) {
                proxied.push(h.alias.clone());
            }
            let address = block
                .and_then(|c| c.hostname.clone())
                .unwrap_or_else(|| ssh_alias.to_string());
            Some((h.alias.clone(), address))
        })
        .collect();
    (addresses, proxied)
}

/// The agent was pinned (it installs at its next update check) but its
/// updater could not be woken now: a partial success, worded as one.
fn pinned_but_not_woken(host: &str, version: &str, e: &IpcError) -> IpcError {
    IpcError::new(
        &e.code,
        format!(
            "pinned the agent on {host} to {version}, but could not wake its updater ({}); \
             it installs at its next update check, or apply again to retry the wake-up",
            e.message
        ),
    )
}

/// The `update_now` target for one agent host.
fn agent_target(host: &str) -> String {
    format!("agent:{host}")
}

/// A poke worked only when the script exited 0 and printed `poked`
/// (`update::AGENT_POKE_SCRIPT` prints a reason and still exits 0 otherwise).
fn poke_result(out: &std::process::Output) -> Result<(), IpcError> {
    let stdout = String::from_utf8_lossy(&out.stdout);
    if out.status.success() && stdout.contains("poked") {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let said = format!("{} {}", stdout.trim(), stderr.trim());
    Err(IpcError::new(
        codes::E_INTERNAL,
        format!("the agent updater was not woken: {}", said.trim()),
    ))
}

/// Everything detectors read, under the caller's guard.
pub fn gather(s: &Store, live_agents: &[(String, String)], now: i64) -> Result<ScanCx, IpcError> {
    use crate::service::health;
    let hosts = s.list_hosts()?;
    let sessions = s.list_all_sessions()?;
    let version = crate::app_version::get();
    let mut rows = health::hosts_health(
        &hosts,
        &sessions,
        &health::host_thresholds(s),
        live_agents,
        version,
        now,
    );
    health::overlay_agents(&mut rows, live_agents, version);
    // `hosts_health` copies the stored `reachable`, which the next reconcile
    // pass writes: an agent that is connected now is reachable now (w05-4).
    for row in rows.iter_mut() {
        if live_agents.iter().any(|(a, _)| a == &row.alias) {
            row.reachable = true;
        }
    }
    let (host_addresses, proxied_hosts) = host_addresses(&hosts);
    // When this process first saw each silent host fail (w05-3). A test
    // never reads the process-wide table (another test's host of the same
    // name is in it): there the row's own `last_reachable_at` counts.
    let host_down_since = hosts
        .iter()
        .filter(|h| !h.reachable)
        .filter_map(|h| {
            let since = if cfg!(test) {
                Some(i64::MIN)
            } else {
                crate::service::sessions::host_down_since(&h.alias)
            };
            since.map(|t| (h.alias.clone(), t))
        })
        .collect();
    // What a login switch must know (w12-4), read only when a session
    // sits at the sign-in menu.
    let mut barred_accounts = Vec::new();
    let mut over_line_accounts = Vec::new();
    let at_menu = |r: &&crate::store::SessionRow| r.stuck_kind.as_deref() == Some("auth_menu");
    if sessions.iter().any(|r| at_menu(&r)) {
        use crate::service::account_limits;
        let pause_at = account_limits::pause_at_pct(s);
        for snap in s.latest_usage_snapshots()? {
            let used = account_limits::used_pct_on(&snap.usage, Some(snap.fetched_at), now, None);
            if let Some(u) = used.filter(|u| *u >= pause_at) {
                over_line_accounts.push((snap.account_uuid.clone(), u));
            }
        }
        for r in sessions.iter().filter(at_menu) {
            let Some(host) = hosts.iter().find(|h| h.alias == r.host_alias) else {
                continue;
            };
            let mut barred = crate::service::project_accounts::forbidden_accounts_on(
                s,
                r.project_id,
                &r.host_alias,
            )?;
            for l in account_limits::host_logins(host, &[], now) {
                if !barred.contains(&l.account_uuid)
                    && account_limits::daily_spent(s, &l.account_uuid, now)
                {
                    barred.push(l.account_uuid);
                }
            }
            if !barred.is_empty() {
                barred_accounts.push((r.id, barred));
            }
        }
    }
    let operator = crate::service::operator::operator_ref(s).map(|r| (r.host_alias, r.tmux_name));
    let (client_tokens, revoked_client_tokens) = s
        .list_client_tokens(true)?
        .into_iter()
        .partition(|t| t.revoked_at.is_none());
    let ai_triage = ai_triage_of(s, &sessions);
    Ok(ScanCx {
        now,
        owner: s.personal_owner_id()?,
        client_tokens,
        host_addresses,
        proxied_hosts,
        host_down_since,
        operator,
        barred_accounts,
        over_line_accounts,
        hosts,
        health: rows,
        sessions,
        controller: s.get_controller()?,
        ai_triage,
        playbooks: crate::service::playbooks::PlaybookConfig::from_store(s),
        mcp_url: crate::service::hub::HubBase::read(s)
            .ok()
            .map(|b| b.mcp_url()),
        mcp_probes: super::mcp_entry::cached(),
        hook_urls: super::mcp_entry::hook_urls(),
        host_token_shas: s
            .list_host_tokens()?
            .into_iter()
            .map(|t| (t.host_alias, crate::mcp::auth::sha256_hex(&t.token)))
            .collect(),
        revoked_client_tokens,
        operator_sha: s.get_setting(crate::service::operator::SETTING_OPERATOR_TOKEN_SHA)?,
    })
}

/// Whether `r` is a session J2 read as stuck that no pane rule knows: the
/// ones `stuck.ai` speaks about.
pub(super) fn ai_stuck(r: &crate::store::SessionRow) -> bool {
    r.status == "running"
        && !crate::store::has_no_pane(&r.kind)
        && r.stuck_kind.is_none()
        && r.turn_outcome.as_deref() == Some("stuck")
        && r.claude_status
            .as_deref()
            .is_some_and(|st| crate::store::IDLE_STATUSES.contains(&st))
}

/// The decision model's usable answer for each [`ai_stuck`] session's
/// current turn. A read that fails says nothing (the finding then offers
/// no fix), never fails the pass. Nothing once a person turned the
/// decision model or the feature off: an answer it gave before is not
/// offered after (r13-6).
fn ai_triage_of(
    s: &Store,
    sessions: &[crate::store::SessionRow],
) -> Vec<crate::service::decide::stuck_triage::Triage> {
    use crate::service::decide::{Feature, FeatureMode};
    if !settings::get_bool(s, settings::DECIDE_JEV_ENABLED)
        || FeatureMode::of(s, Feature::StuckTriage) != FeatureMode::Assist
    {
        return Vec::new();
    }
    sessions
        .iter()
        .filter(|r| ai_stuck(r))
        // The answer came from the screen: an org that withdrew its
        // consent since is not shown it (r16-3).
        .filter(|r| crate::service::decide::consents(s, Feature::StuckTriage, r.org_id))
        .filter_map(|r| {
            crate::service::decide::stuck_triage::answer_for(s, r.id, r.turn_seq)
                .ok()
                .flatten()
        })
        .collect()
}

pub fn body_of(row: &AutofixRow) -> Result<FindingBody, IpcError> {
    serde_json::from_str(&row.body).map_err(|e| {
        IpcError::new(
            codes::E_INTERNAL,
            format!("finding {} has an unreadable body: {e}", row.id),
        )
    })
}

/// Why a fix did not go through.
#[derive(Debug)]
enum Stop {
    /// Refused before anything was done (the pane is attached, the agent
    /// is back, the session moved on or is Control's own): no attempt was
    /// made, so none is counted and the row is not `apply_failed`.
    Refused(IpcError),
    /// The fix ran and failed.
    Failed(IpcError),
}

impl Stop {
    fn error(&self) -> &IpcError {
        match self {
            Stop::Refused(e) | Stop::Failed(e) => e,
        }
    }
}

fn refused(code: &str, message: impl Into<String>) -> Stop {
    Stop::Refused(IpcError::new(code, message))
}

async fn execute(store: &Mutex<Store>, exec: &dyn FixExec, plan: &FixPlan) -> Result<(), Stop> {
    match plan {
        FixPlan::BindOperator => {
            let bind = || -> Result<(), IpcError> {
                let s = lock(store)?;
                let owner = s.personal_owner_id()?.ok_or_else(|| {
                    IpcError::new(
                        codes::E_NOTFOUND,
                        "this hub has no owner to link the token to",
                    )
                })?;
                s.set_client_person(crate::service::operator::OPERATOR_CLIENT_NAME, Some(owner))?;
                Ok(())
            };
            bind().map_err(Stop::Failed)
        }
        FixPlan::ProvisionContent { host } => {
            exec.provision_content(host).await.map_err(Stop::Failed)
        }
        FixPlan::UpdateAgent { host } => exec.update_agent(host).await.map_err(Stop::Failed),
        FixPlan::RewriteMcpEntry { host } => {
            exec.rewrite_mcp_entry(host).await.map_err(Stop::Failed)
        }
        FixPlan::PressEnter {
            session_id,
            host,
            tmux_name,
            stuck_kind,
        } => {
            // The keys go to the pane the checks just ran on: a plan made
            // before a rename (or a move) names a pane that may now be
            // someone else's, so it is refused rather than followed.
            let row = still_stuck(store, *session_id, stuck_kind).map_err(Stop::Refused)?;
            if row.host_alias != *host || row.tmux_name != *tmux_name {
                return Err(refused(
                    codes::E_INVALID,
                    format!(
                        "that session is now {} on {}, not the {tmux_name} on {host} this \
                         finding named; nothing was sent (the next pass refreshes it)",
                        row.tmux_name, row.host_alias
                    ),
                ));
            }
            // Enter alone answers the trust dialog's FOCUSED row, which is
            // `No, exit` on a current Claude Code: that fix reads the pane
            // and chooses the yes row (a plan stored before this build is
            // the same `press_enter`, so it takes this path too).
            let sent = if stuck_kind == "trust_prompt" {
                exec.accept_trust(&row.host_alias, &row.tmux_name).await
            } else {
                exec.press_enter(&row.host_alias, &row.tmux_name).await
            };
            match sent.map_err(Stop::Failed)? {
                PressEnterOutcome::Sent => Ok(()),
                PressEnterOutcome::SkippedAttached => Err(refused(
                    codes::E_INVALID,
                    "someone is attached to that session, so nothing was typed into it; \
                     answer the prompt there, or apply again once they detach",
                )),
            }
        }
        FixPlan::Recreate { session_id } => {
            let row = still_stuck(store, *session_id, "oom").map_err(Stop::Refused)?;
            if row.claude_status.as_deref() == Some("working") {
                return Err(refused(
                    codes::E_INVALID,
                    "that session is running a turn: the out-of-memory text is old, so it was not recreated",
                ));
            }
            exec.recreate(*session_id).await.map_err(Stop::Failed)
        }
        FixPlan::SwitchLogin {
            session_id,
            host,
            tmux_name,
            profile,
        } => {
            // As for the keystrokes: the plan names a pane, and it is
            // followed only while that pane is still this session's and
            // still shows the sign-in menu.
            let row = still_stuck(store, *session_id, "auth_menu").map_err(Stop::Refused)?;
            if row.host_alias != *host || row.tmux_name != *tmux_name {
                return Err(refused(
                    codes::E_INVALID,
                    format!(
                        "that session is now {} on {}, not the {tmux_name} on {host} this \
                         finding named; it was not restarted (the next pass refreshes it)",
                        row.tmux_name, row.host_alias
                    ),
                ));
            }
            exec.switch_login(&row.host_alias, &row.tmux_name, profile)
                .await
                .map_err(Stop::Failed)
        }
        FixPlan::AiRecreate {
            session_id,
            turn_seq,
            ..
        } => {
            let row = still_ai_stuck(store, *session_id, *turn_seq).map_err(Stop::Refused)?;
            if row.claude_status.as_deref() == Some("working") {
                return Err(refused(
                    codes::E_INVALID,
                    "that session is running a turn again, so it was not restarted",
                ));
            }
            // A person looking at the pane would have it torn down under
            // them, and is likely already on it (r16-4).
            if exec
                .attached(&row.host_alias, &row.tmux_name)
                .await
                .map_err(Stop::Failed)?
            {
                return Err(refused(
                    codes::E_INVALID,
                    "a terminal is attached to that session (this app's own view of it \
                     counts), so it was not restarted; close the terminal, or restart it \
                     from the session itself",
                ));
            }
            exec.recreate(*session_id).await.map_err(Stop::Failed)
        }
        FixPlan::Unknown => Err(refused(
            codes::E_INVALID,
            "this fix was written by a newer hub; update this app or the hub to run it",
        )),
        FixPlan::RestartAgent { host } => {
            // Re-read under the guard: an agent that redialled while the
            // finding waited needs no restart, and one would drop the calls
            // it is carrying. The host row lags the agent by a probe, so
            // the live registry is asked too.
            let ssh_target = {
                let s = lock(store).map_err(Stop::Refused)?;
                let row = s
                    .get_host_row(host)
                    .map_err(|e| Stop::Refused(e.into()))?
                    .ok_or_else(|| refused(codes::E_NOTFOUND, format!("no host {host}")))?;
                if row.reachable || exec.agent_connected(host) {
                    return Err(refused(
                        codes::E_INVALID,
                        format!("{host} answers again; its agent was not restarted"),
                    ));
                }
                row.ssh_alias.filter(|a| !a.is_empty()).ok_or_else(|| {
                    refused(
                        codes::E_INVALID,
                        format!(
                            "{host} has no SSH alias to sign in at; its agent was not restarted"
                        ),
                    )
                })?
            };
            exec.restart_agent(host, &ssh_target)
                .await
                .map_err(Stop::Failed)
        }
    }
}

/// The session a keystroke, recreate or login-switch fix targets, re-read
/// under the guard: refused when it is gone, no longer shows `stuck_kind`,
/// or is one fleet never steers by itself: the registered controller or
/// Control's own operator session (`operator::is_self_steering`).
fn still_stuck(
    store: &Mutex<Store>,
    session_id: i64,
    stuck_kind: &str,
) -> Result<crate::store::SessionRow, IpcError> {
    let s = lock(store)?;
    let row = s
        .list_all_sessions()?
        .into_iter()
        .find(|r| r.id == session_id)
        .ok_or_else(|| IpcError::new(codes::E_NOTFOUND, format!("no session {session_id}")))?;
    if crate::service::operator::is_self_steering(&s, &row.host_alias, &row.tmux_name)? {
        return Err(IpcError::new(
            codes::E_FORBIDDEN,
            "fleet never types into Control's own session",
        ));
    }
    if row.stuck_kind.as_deref() != Some(stuck_kind) {
        return Err(IpcError::new(
            codes::E_INVALID,
            format!("that session no longer shows {stuck_kind}; nothing was sent"),
        ));
    }
    Ok(row)
}

/// The session an AI-proposed fix targets ([`FixPlan::AiRecreate`]), re-read under the guard: refused when it is
/// gone, is one fleet never steers (Control's own, the controller), began
/// another turn than the one the model read, is no longer read as stuck,
/// or a pane rule now knows its screen (that finding has its own fix).
fn still_ai_stuck(
    store: &Mutex<Store>,
    session_id: i64,
    turn_seq: i64,
) -> Result<crate::store::SessionRow, IpcError> {
    let s = lock(store)?;
    let row = s
        .get_session_by_id(session_id)?
        .ok_or_else(|| IpcError::new(codes::E_NOTFOUND, format!("no session {session_id}")))?;
    if crate::service::operator::is_self_steering(&s, &row.host_alias, &row.tmux_name)? {
        return Err(IpcError::new(
            codes::E_FORBIDDEN,
            "fleet never types into Control's own session",
        ));
    }
    if row.turn_seq != turn_seq || !ai_stuck(&row) {
        return Err(IpcError::new(
            codes::E_INVALID,
            "that session moved on since its screen was read; nothing was sent",
        ));
    }
    Ok(row)
}

/// Run one finding's fix on a person's say-so, re-scan its detector, and
/// return the row as it now stands: `cleared` when the state is gone,
/// `verifying` when it still shows (the next passes decide), `apply_failed`
/// when the fix itself errored, and as it was before (with why in
/// `last_error`) when the fix was refused before it did anything. When the
/// episode ended while the fix ran and the re-scan still finds the state,
/// the row returned is the new live episode of the same `(kind, subject)`.
pub async fn apply_one(
    store: &Mutex<Store>,
    exec: &dyn FixExec,
    id: i64,
    actor: &Actor,
    live_agents: &[(String, String)],
    now: i64,
) -> Result<AutofixRow, IpcError> {
    apply_scanned(store, exec, id, actor, live_agents, now, false).await
}

async fn apply_scanned(
    store: &Mutex<Store>,
    exec: &dyn FixExec,
    id: i64,
    actor: &Actor,
    live_agents: &[(String, String)],
    now: i64,
    auto: bool,
) -> Result<AutofixRow, IpcError> {
    let started = tokio::time::Instant::now();
    apply_with(store, exec, id, actor, now, auto, &|s| {
        // The time the re-scan runs at, not the one the fix started at: a
        // detector with a silence threshold judges by it.
        Ok(scan_enabled(
            &gather(s, live_agents, later(now, started))?,
            &Config::read(s),
        ))
    })
    .await
}

/// `apply_one` with the re-scan supplied, so tests can say what it finds.
///
/// `auto` is the runner's own apply: under the same guard as the attempt is
/// marked, it re-reads the settings and refuses unless the row is still
/// eligible (not dismissed or already tried since, automation not paused).
/// Either kind of apply is refused while a fix for the same
/// `(kind, subject)` is running in this process ([`FIXES_IN_FLIGHT`]); a
/// manual one also within [`AUTOFIX_INFLIGHT_SECS`] of an attempt nobody
/// here holds a claim for.
async fn apply_with(
    store: &Mutex<Store>,
    exec: &dyn FixExec,
    id: i64,
    actor: &Actor,
    now: i64,
    auto: bool,
    scan: &(dyn Fn(&Store) -> Result<Vec<Finding>, IpcError> + Sync),
) -> Result<AutofixRow, IpcError> {
    let started = tokio::time::Instant::now();
    let (row, fix, _claim) = {
        let s = lock(store)?;
        let row = s
            .autofix_finding(id)?
            .ok_or_else(|| IpcError::new(codes::E_NOTFOUND, format!("no finding {id}")))?;
        if !matches!(
            row.state.as_str(),
            "open" | "apply_failed" | "dismissed" | "verifying"
        ) {
            return Err(IpcError::new(
                codes::E_INVALID,
                format!("finding {id} is {}, there is nothing to fix", row.state),
            ));
        }
        let fix = body_of(&row)?.fix.ok_or_else(|| {
            IpcError::new(
                codes::E_INVALID,
                format!("finding {id} has no automatic fix; its explanation says what to do"),
            )
        })?;
        if auto {
            let cfg = Config::read(&s);
            let budget = budget_of(&s, &row, now)?;
            if crate::service::loops::paused(&s) || !auto_eligible(&row, &fix, &cfg, &budget, now) {
                return Err(IpcError::new(
                    codes::E_INVALID,
                    format!("finding {id} is no longer eligible to fix by itself"),
                ));
            }
        } else if row.state == "verifying"
            && row
                .last_attempt_at
                .is_some_and(|t| now - t < AUTOFIX_INFLIGHT_SECS)
        {
            return Err(IpcError::new(
                codes::E_INVALID,
                "a fix for this finding is already running; try again in a minute",
            ));
        }
        // Taken under the guard that marks the attempt, released when this
        // call returns: no second fix of this state starts in between.
        let Some(claim) = FixClaim::take(store, &fix.plan) else {
            return Err(IpcError::new(
                codes::E_INVALID,
                "a fix for this finding, or another on the same host or session, is already \
                 running; try again when it has finished",
            ));
        };
        // The checks above and this mark share one guard, so nothing can
        // change the row between them.
        if !s.mark_autofix_attempt(id, now)? {
            return s
                .autofix_finding(id)?
                .ok_or_else(|| IpcError::new(codes::E_NOTFOUND, format!("no finding {id}")));
        }
        (row, fix, claim)
    };
    let result = execute(store, exec, &fix.plan).await;
    // The fix may have taken minutes: what follows is stamped and judged
    // with the time it is, not the time the fix started.
    let now = later(now, started);
    let s = lock(store)?;
    s.record_admin_event_or_log(&AdminEvent {
        actor_person: actor.person,
        actor_device: actor.device,
        action: "autofix.apply",
        resource_type: "autofix_finding",
        resource_id: &id.to_string(),
        representation: serde_json::json!({
            "kind": row.kind,
            "subject": row.subject,
            "actor": actor.label,
            "plan": fix.plan,
            "ok": result.is_ok(),
            "refused": matches!(result, Err(Stop::Refused(_))),
            "error": result.as_ref().err().map(|e| e.error().message.clone()),
        }),
    });
    match result {
        Err(Stop::Refused(e)) => {
            // Nothing was done, so nothing was tried: the attempt goes
            // back and the row is as it was, with why.
            // The caller hears why (r17-1): an OK answer read as "applied".
            s.refuse_autofix_attempt_keeping(
                id,
                &row.state,
                row.last_error.as_deref(),
                (!auto).then_some(row.last_attempt_at),
                &e.message,
            )?;
            return Err(e);
        }
        Err(Stop::Failed(e)) => {
            // Only a row still `verifying` fails: one a person dismissed, or
            // a sync resolved, while the fix ran stays as that left it.
            s.fail_autofix_attempt(id, &e.message, now)?;
        }
        Ok(()) => {
            let detector = detector_of(&row.kind).map(|d| d.id).unwrap_or("");
            let found: Vec<_> = scan(&s)?
                .into_iter()
                .filter(|f| detector_of(&f.kind).is_some_and(|d| d.id == detector))
                .collect();
            // Judged as a full pass is (w40-3): a row nothing could look
            // for stays as it is, and one whose detector is off or whose
            // host or session is gone is retired, never `cleared` as fixed.
            // Without the live agent list an agent host reads unreachable
            // here, which only leaves its rows alone.
            let cx = gather(&s, &[], now)?;
            let cfg = Config::read(&s);
            let retire =
                |r: &AutofixRow| !cfg.detector_on(&r.kind) || subject_gone(&cx, &r.subject);
            sync_with(
                &s,
                &found,
                Scope::Detector(detector),
                &judge_of(&cx, &retire),
                now,
            )?;
            // A fix the decision model proposed is judged on the session's
            // next turn (`stuck_triage::follow_up`), not here: a restart
            // clears the stuck read, so this re-scan always looks fixed
            // (r16-1).
            //
            // The episode ended while the fix ran (a pass missed the state
            // once) and the re-scan opened it again: that live row is the
            // answer, not the closed one, and the closed one was never
            // fixed, so it is retired rather than listed as fixed (r17-3).
            if let Some(live) = s.live_autofix_finding_of(&row.kind, &row.subject)? {
                if live.id != id {
                    s.retire_cleared_autofix_finding(id, now)?;
                }
                return Ok(live);
            }
        }
    }
    s.autofix_finding(id)?
        .ok_or_else(|| IpcError::new(codes::E_NOTFOUND, format!("no finding {id}")))
}

#[derive(Debug, Clone, Default)]
pub struct PassOutcome {
    pub sync: super::sync::SyncOutcome,
    pub applied: Vec<i64>,
}

/// One autofix pass: scan, sync findings, then apply every safe fix that is
/// eligible to run by itself. Approval fixes are never touched here.
pub async fn run_pass(
    store: &Mutex<Store>,
    exec: &dyn FixExec,
    live_agents: &[(String, String)],
    now: i64,
) -> Result<PassOutcome, IpcError> {
    run_pass_with(store, exec, live_agents, now, scan_all).await
}

/// [`run_pass`] with the scan injectable, for tests.
pub(crate) async fn run_pass_with(
    store: &Mutex<Store>,
    exec: &dyn FixExec,
    live_agents: &[(String, String)],
    now: i64,
    scan: impl Fn(&ScanCx) -> Vec<Finding>,
) -> Result<PassOutcome, IpcError> {
    // The guard lives only in this block: never held across an await. Each
    // apply below re-checks eligibility under its own guard, so a dismissal
    // or a pause made while an earlier fix runs is honoured.
    let (synced, due) = {
        let s = lock(store)?;
        let cfg = Config::read(&s);
        let cx = gather(&s, live_agents, now)?;
        let found = only_enabled(scan(&cx), &cfg);
        let synced = sync_scan(&s, &cx, &cfg, &found, now)?;
        s.prune_autofix_findings(now - AUTOFIX_RETENTION_SECS)?;
        let due: Vec<i64> = if crate::service::loops::paused(&s) {
            Vec::new()
        } else {
            let mut due = Vec::new();
            for r in s.live_autofix_findings()? {
                let Some(f) = body_of(&r).ok().and_then(|b| b.fix) else {
                    continue;
                };
                if auto_eligible(&r, &f, &cfg, &budget_of(&s, &r, now)?, now) {
                    due.push(r.id);
                }
            }
            due
        };
        (synced, due)
    };
    let mut applied = Vec::new();
    let started = tokio::time::Instant::now();
    for id in due {
        // Each fix is stamped with the time it starts: an earlier one in
        // this pass may have run for minutes.
        let now = later(now, started);
        match apply_scanned(store, exec, id, &Actor::auto(), live_agents, now, true).await {
            Ok(_) => applied.push(id),
            Err(e) => {
                tracing::warn!(id, code = %e.code, "[autofix] automatic fix refused: {}", e.message)
            }
        }
    }
    Ok(PassOutcome {
        sync: synced,
        applied,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::autofix::sync::{sync, Scope};
    use crate::service::autofix::Severity;
    use crate::service::operator::OPERATOR_CLIENT_NAME;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn test_actor() -> Actor {
        Actor {
            label: "test".into(),
            person: Some(1),
            device: Some(2),
        }
    }

    /// r17-1: a refused apply answers its reason; the row is as it was.
    fn refused_row(store: &Mutex<Store>, id: i64, r: Result<AutofixRow, IpcError>) -> AutofixRow {
        let e = r.expect_err("a refusal answers an error");
        let row = store.lock().unwrap().autofix_finding(id).unwrap().unwrap();
        assert_eq!(row.last_error.as_deref(), Some(e.message.as_str()), "{e:?}");
        row
    }

    type Hook<'a> = Box<dyn Fn() + Send + Sync + 'a>;

    #[derive(Default)]
    struct FakeExec<'a> {
        provisions: AtomicUsize,
        updates: AtomicUsize,
        rewrites: AtomicUsize,
        presses: AtomicUsize,
        trusts: AtomicUsize,
        recreates: AtomicUsize,
        switches: Mutex<Vec<String>>,
        attached: bool,
        fail: bool,
        /// The live registry says the agent is connected.
        connected: bool,
        /// Run while a provision is "on the wire": what a person or a
        /// tick's pass does to the store meanwhile.
        during: Option<Hook<'a>>,
        /// A provision says it started on `.0`, then waits for `.1`.
        gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
        /// How long a provision takes (tokio's clock).
        takes_secs: u64,
    }
    #[async_trait::async_trait]
    impl FixExec for FakeExec<'_> {
        async fn attached(&self, _host: &str, _tmux: &str) -> Result<bool, IpcError> {
            Ok(self.attached)
        }
        async fn provision_content(&self, _host: &str) -> Result<(), IpcError> {
            self.provisions.fetch_add(1, Ordering::SeqCst);
            if let Some(during) = &self.during {
                during();
            }
            if let Some((started, release)) = &self.gate {
                started.notify_one();
                release.notified().await;
            }
            if self.takes_secs > 0 {
                tokio::time::sleep(std::time::Duration::from_secs(self.takes_secs)).await;
            }
            if self.fail {
                Err(IpcError::new(codes::E_SSH, "boom"))
            } else {
                Ok(())
            }
        }
        async fn update_agent(&self, _host: &str) -> Result<(), IpcError> {
            self.updates.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn rewrite_mcp_entry(&self, _host: &str) -> Result<(), IpcError> {
            self.rewrites.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn press_enter(
            &self,
            _host: &str,
            _tmux: &str,
        ) -> Result<PressEnterOutcome, IpcError> {
            self.presses.fetch_add(1, Ordering::SeqCst);
            Ok(if self.attached {
                PressEnterOutcome::SkippedAttached
            } else {
                PressEnterOutcome::Sent
            })
        }
        async fn accept_trust(
            &self,
            _host: &str,
            _tmux: &str,
        ) -> Result<PressEnterOutcome, IpcError> {
            self.trusts.fetch_add(1, Ordering::SeqCst);
            Ok(if self.attached {
                PressEnterOutcome::SkippedAttached
            } else {
                PressEnterOutcome::Sent
            })
        }
        async fn recreate(&self, _session_id: i64) -> Result<(), IpcError> {
            self.recreates.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn switch_login(
            &self,
            host: &str,
            tmux_name: &str,
            profile: &str,
        ) -> Result<(), IpcError> {
            self.switches
                .lock()
                .unwrap()
                .push(format!("{host}/{tmux_name}/{profile}"));
            Ok(())
        }
        async fn restart_agent(&self, host: &str, ssh_target: &str) -> Result<(), IpcError> {
            self.switches
                .lock()
                .unwrap()
                .push(format!("restart-agent/{host}@{ssh_target}"));
            Ok(())
        }
        fn agent_connected(&self, _host: &str) -> bool {
            self.connected
        }
    }

    fn safe_fix(auto: bool) -> Fix {
        Fix {
            summary: "s".into(),
            changes: vec![],
            safety: Safety::Safe,
            reversible: true,
            auto,
            plan: FixPlan::ProvisionContent { host: "h1".into() },
        }
    }

    fn open_row(attempts: i64, last: Option<i64>) -> AutofixRow {
        AutofixRow {
            id: 1,
            kind: "host.hooks_silent".into(),
            subject: "host:h1".into(),
            host_alias: Some("h1".into()),
            severity: "degraded".into(),
            body: "{}".into(),
            state: "open".into(),
            first_seen_at: 0,
            last_seen_at: 0,
            dismissed_until: None,
            attempts,
            last_attempt_at: last,
            last_error: None,
        }
    }

    fn cfg() -> Config {
        Config {
            auto_safe: true,
            max_attempts: 3,
            detectors_off: vec![],
        }
    }

    fn eligible(row: &AutofixRow, fix: &Fix, cfg: &Config, now: i64) -> bool {
        auto_eligible(row, fix, cfg, &AutofixBudget::default(), now)
    }

    #[test]
    fn only_safe_auto_fixes_within_budget_are_eligible() {
        assert!(eligible(&open_row(0, None), &safe_fix(true), &cfg(), 1000));
        assert!(
            !eligible(&open_row(0, None), &safe_fix(false), &cfg(), 1000),
            "auto: false"
        );
        let mut approval = safe_fix(true);
        approval.safety = Safety::NeedsApproval;
        assert!(
            !eligible(&open_row(0, None), &approval, &cfg(), 1000),
            "never auto"
        );
        assert!(!eligible(
            &open_row(0, None),
            &safe_fix(true),
            &Config {
                auto_safe: false,
                ..cfg()
            },
            1000
        ));
        assert!(!eligible(
            &open_row(0, None),
            &safe_fix(true),
            &Config {
                detectors_off: vec!["host"],
                ..cfg()
            },
            1000
        ));
        assert!(
            !eligible(&open_row(3, Some(0)), &safe_fix(true), &cfg(), 100_000),
            "budget spent"
        );
        assert!(
            !eligible(&open_row(1, Some(900)), &safe_fix(true), &cfg(), 1000),
            "retry backoff"
        );
        let mut dismissed = open_row(0, None);
        dismissed.state = "dismissed".into();
        assert!(!eligible(&dismissed, &safe_fix(true), &cfg(), 1000));
    }

    /// A state that clears and comes back opens a new episode each time; the
    /// attempts of the earlier ones in the window still count.
    #[tokio::test]
    async fn a_flapping_state_shares_one_attempt_budget_across_episodes() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let exec = FakeExec::default();
        let mut now = 10;
        for _ in 0..3 {
            run_pass_with(&store, &exec, &[], now, |_| vec![hooks_silent_finding()])
                .await
                .unwrap();
            // The fix "worked": the state is gone on the next pass…
            now += AUTOFIX_RETRY_SECS;
            run_pass_with(&store, &exec, &[], now, |_| vec![])
                .await
                .unwrap();
            now += AUTOFIX_RETRY_SECS;
        }
        assert_eq!(exec.provisions.load(Ordering::SeqCst), 3);
        // …and back again: a fourth episode, but the budget is spent.
        let out = run_pass_with(&store, &exec, &[], now, |_| vec![hooks_silent_finding()])
            .await
            .unwrap();
        assert!(out.applied.is_empty(), "{out:?}");
        assert_eq!(exec.provisions.load(Ordering::SeqCst), 3);
        // A day later the earlier attempts fall out of the window.
        let later = now + AUTOFIX_BUDGET_WINDOW_SECS;
        let out = run_pass_with(&store, &exec, &[], later, |_| vec![hooks_silent_finding()])
            .await
            .unwrap();
        assert_eq!(out.applied.len(), 1);
    }

    #[tokio::test]
    async fn a_pass_prunes_cleared_episodes_past_retention() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let old = {
            let s = store.lock().unwrap();
            let id = sync(&s, &[hooks_silent_finding()], Scope::All, 10)
                .unwrap()
                .opened[0];
            sync(&s, &[], Scope::All, 20).unwrap();
            id
        };
        let exec = FakeExec::default();
        run_pass_with(&store, &exec, &[], 20 + AUTOFIX_RETENTION_SECS, |_| vec![])
            .await
            .unwrap();
        assert!(store
            .lock()
            .unwrap()
            .autofix_finding(old)
            .unwrap()
            .is_some());
        run_pass_with(&store, &exec, &[], 21 + AUTOFIX_RETENTION_SECS, |_| vec![])
            .await
            .unwrap();
        assert!(store
            .lock()
            .unwrap()
            .autofix_finding(old)
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn the_admin_event_names_the_person_and_device_that_applied() {
        let (store, id) = seed(safe_fix(true), "host.hooks_silent");
        apply_with(
            &store,
            &FakeExec::default(),
            id,
            &test_actor(),
            20,
            false,
            &|_| Ok(vec![]),
        )
        .await
        .unwrap();
        let s = store.lock().unwrap();
        let ev = s
            .admin_events(&crate::store::AdminEventQuery {
                resource_type: Some("autofix_finding".into()),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(ev.len(), 1);
        assert_eq!((ev[0].actor_person, ev[0].actor_device), (Some(1), Some(2)));
        assert_eq!(ev[0].action, "autofix.apply");
    }

    /// A store with one session `work-1` on h1, stuck on `kind`, and its
    /// finding opened by the real detector. h1 answered its last probe: the
    /// post-fix re-scan judges only reachable hosts' rows (w40-3).
    fn stuck_seed(kind: &str, plan: impl Fn(i64) -> FixPlan) -> (Mutex<Store>, i64, i64) {
        let s = Store::open_in_memory().unwrap();
        s.insert_host("h1", Some("h1")).unwrap();
        s.update_host_probe("h1", true, None, None, 5).unwrap();
        let sid = s
            .upsert_session("work-1", "h1", None, None, 0, 0, "running", None)
            .unwrap();
        s.set_session_stuck_for_test(sid, Some(kind), None);
        let mut fix = safe_fix(true);
        fix.plan = plan(sid);
        let id = sync(
            &s,
            &[finding_with(fix, &format!("stuck.{kind}"))],
            Scope::All,
            10,
        )
        .unwrap()
        .opened[0];
        // A stuck finding names its session, as the detector's do.
        s.conn_ref()
            .execute(
                "UPDATE autofix_findings SET subject = ?2 WHERE id = ?1",
                rusqlite::params![id, format!("session:{sid}")],
            )
            .unwrap();
        (Mutex::new(s), id, sid)
    }

    fn press_plan(kind: &'static str) -> impl Fn(i64) -> FixPlan {
        move |sid| FixPlan::PressEnter {
            session_id: sid,
            host: "h1".into(),
            tmux_name: "work-1".into(),
            stuck_kind: kind.into(),
        }
    }

    #[tokio::test]
    async fn pressing_enter_clears_a_reconnect_once_the_pane_moves_on() {
        let (store, id, sid) = stuck_seed("reconnect", press_plan("reconnect"));
        let exec = FakeExec::default();
        // The re-scan sees the pane as reconcile left it after the key.
        let row = apply_with(&store, &exec, id, &test_actor(), 20, false, &|s| {
            s.set_session_stuck_for_test(sid, None, None);
            Ok(scan_all(&gather(s, &[], 20)?))
        })
        .await
        .unwrap();
        assert_eq!(exec.presses.load(Ordering::SeqCst), 1);
        assert_eq!(row.state, "cleared");
    }

    /// 2026-11-17: Enter in the trust dialog answers its focused row, and
    /// Claude Code 2.1.326 focuses `No, exit`. A trust fix (one stored
    /// before this build too: its plan is the same `press_enter`) goes
    /// through the executor that reads the pane, and never presses a bare
    /// Enter.
    #[tokio::test]
    async fn a_trust_prompt_is_answered_through_the_pane_reader_never_a_bare_enter() {
        let (store, id, sid) = stuck_seed("trust_prompt", press_plan("trust_prompt"));
        let exec = FakeExec::default();
        let row = apply_with(&store, &exec, id, &test_actor(), 20, false, &|_| {
            let mut f = finding_with(safe_fix(true), "stuck.trust_prompt");
            f.subject = format!("session:{sid}");
            Ok(vec![f])
        })
        .await
        .unwrap();
        assert_eq!(exec.presses.load(Ordering::SeqCst), 0, "no bare Enter");
        assert_eq!(exec.trusts.load(Ordering::SeqCst), 1);
        // Still showing after the answer: it stays `verifying`.
        assert_eq!(row.state, "verifying");
    }

    #[tokio::test]
    async fn an_attached_pane_gets_no_keys_and_says_why() {
        let (store, id, _) = stuck_seed("reconnect", press_plan("reconnect"));
        let exec = FakeExec {
            attached: true,
            ..Default::default()
        };
        let row = refused_row(
            &store,
            id,
            apply_with(&store, &exec, id, &test_actor(), 20, false, &still_there).await,
        );
        assert_eq!(
            (row.state.as_str(), row.attempts),
            ("open", 0),
            "refused before anything was sent: no attempt spent"
        );
        assert!(row.last_error.unwrap().contains("attached"));
    }

    #[tokio::test]
    async fn the_controller_is_never_sent_keys_even_by_a_stale_finding() {
        let (store, id, _) = stuck_seed("reconnect", press_plan("reconnect"));
        store
            .lock()
            .unwrap()
            .set_controller("h1", "work-1")
            .unwrap();
        let exec = FakeExec::default();
        let row = refused_row(
            &store,
            id,
            apply_with(&store, &exec, id, &test_actor(), 20, false, &still_there).await,
        );
        assert_eq!(exec.presses.load(Ordering::SeqCst), 0);
        assert_eq!(
            (row.state.as_str(), row.attempts),
            ("open", 0),
            "refused before anything was sent: no attempt spent"
        );
        assert!(row.last_error.unwrap().contains("Control"));
    }

    #[tokio::test]
    async fn a_session_no_longer_stuck_gets_no_keys() {
        let (store, id, sid) = stuck_seed("reconnect", press_plan("reconnect"));
        store
            .lock()
            .unwrap()
            .set_session_stuck_for_test(sid, Some("press_enter"), None);
        let exec = FakeExec::default();
        let row = refused_row(
            &store,
            id,
            apply_with(&store, &exec, id, &test_actor(), 20, false, &still_there).await,
        );
        assert_eq!(exec.presses.load(Ordering::SeqCst), 0);
        assert_eq!(
            (row.state.as_str(), row.attempts),
            ("open", 0),
            "refused before anything was sent: no attempt spent"
        );
    }

    #[tokio::test]
    async fn a_renamed_session_gets_no_keys_from_a_plan_naming_its_old_pane() {
        let (store, id, sid) = stuck_seed("trust_prompt", press_plan("trust_prompt"));
        {
            let s = store.lock().unwrap();
            s.rename_session_row("h1", "work-1", "work-2", 15).unwrap();
            // A new session takes the old name: the plan's pane is now its.
            s.upsert_session("work-1", "h1", None, None, 0, 0, "running", None)
                .unwrap();
            assert!(s
                .list_all_sessions()
                .unwrap()
                .iter()
                .any(|r| r.id == sid && r.tmux_name == "work-2"));
        }
        let exec = FakeExec::default();
        let row = refused_row(
            &store,
            id,
            apply_with(&store, &exec, id, &test_actor(), 20, false, &still_there).await,
        );
        assert_eq!(exec.presses.load(Ordering::SeqCst), 0);
        assert_eq!(
            (row.state.as_str(), row.attempts),
            ("open", 0),
            "refused before anything was sent: no attempt spent"
        );
        assert!(row.last_error.unwrap().contains("nothing was sent"));
    }

    #[tokio::test]
    async fn recreating_an_oom_session_clears_it() {
        let (store, id, sid) = stuck_seed("oom", |sid| FixPlan::Recreate { session_id: sid });
        let exec = FakeExec::default();
        let row = apply_with(&store, &exec, id, &test_actor(), 20, false, &|s| {
            s.set_session_stuck_for_test(sid, None, None);
            Ok(scan_all(&gather(s, &[], 20)?))
        })
        .await
        .unwrap();
        assert_eq!(exec.recreates.load(Ordering::SeqCst), 1);
        assert_eq!(row.state, "cleared");
    }

    fn switch_plan(sid: i64) -> FixPlan {
        FixPlan::SwitchLogin {
            session_id: sid,
            host: "h1".into(),
            tmux_name: "work-1".into(),
            profile: "spare".into(),
        }
    }

    #[tokio::test]
    async fn a_session_at_the_sign_in_menu_is_resumed_under_the_named_login() {
        let (store, id, sid) = stuck_seed("auth_menu", switch_plan);
        let exec = FakeExec::default();
        let row = apply_with(&store, &exec, id, &test_actor(), 20, false, &|s| {
            s.set_session_stuck_for_test(sid, None, None);
            Ok(scan_all(&gather(s, &[], 20)?))
        })
        .await
        .unwrap();
        assert_eq!(*exec.switches.lock().unwrap(), ["h1/work-1/spare"]);
        assert_eq!(row.state, "cleared");
    }

    #[tokio::test]
    async fn a_session_past_the_sign_in_menu_is_not_restarted() {
        // Someone signed in between the scan and the apply: the menu is
        // gone, and a restart would cut off the turn they started.
        let (store, id, sid) = stuck_seed("auth_menu", switch_plan);
        store
            .lock()
            .unwrap()
            .set_session_stuck_for_test(sid, None, None);
        let exec = FakeExec::default();
        let row = refused_row(
            &store,
            id,
            apply_with(&store, &exec, id, &test_actor(), 20, false, &|_| Ok(vec![])).await,
        );
        assert!(exec.switches.lock().unwrap().is_empty());
        assert_eq!(
            (row.state.as_str(), row.attempts),
            ("open", 0),
            "refused before anything was sent: no attempt spent"
        );
    }

    #[tokio::test]
    async fn the_controller_is_never_switched() {
        let (store, id, _sid) = stuck_seed("auth_menu", switch_plan);
        store
            .lock()
            .unwrap()
            .set_controller("h1", "work-1")
            .unwrap();
        let exec = FakeExec::default();
        let row = refused_row(
            &store,
            id,
            apply_with(&store, &exec, id, &test_actor(), 20, false, &|_| Ok(vec![])).await,
        );
        assert!(exec.switches.lock().unwrap().is_empty());
        assert_eq!(
            (row.state.as_str(), row.attempts),
            ("open", 0),
            "refused before anything was sent: no attempt spent"
        );
    }

    /// A live `host_unreachable` finding for agent host `h1`, with the
    /// restart fix; the host row says `reachable`.
    fn agent_down_seed(reachable: bool) -> (Mutex<Store>, i64) {
        let s = Store::open_in_memory().unwrap();
        s.insert_host("h1", Some("h1")).unwrap();
        s.update_host_probe("h1", reachable, None, None, 5).unwrap();
        let mut fix = safe_fix(true);
        fix.plan = FixPlan::RestartAgent { host: "h1".into() };
        let id = sync(&s, &[finding_with(fix, "host_unreachable")], Scope::All, 10)
            .unwrap()
            .opened[0];
        (Mutex::new(s), id)
    }

    #[tokio::test]
    async fn an_offline_agent_is_restarted_and_the_row_waits_for_it_to_dial_in() {
        let (store, id) = agent_down_seed(false);
        let exec = FakeExec::default();
        // The agent has not redialled by the re-scan: still found.
        let row = apply_with(&store, &exec, id, &test_actor(), 20, false, &|s| {
            let mut fix = safe_fix(true);
            fix.plan = FixPlan::RestartAgent { host: "h1".into() };
            let _ = s;
            Ok(vec![finding_with(fix, "host_unreachable")])
        })
        .await
        .unwrap();
        assert_eq!(*exec.switches.lock().unwrap(), ["restart-agent/h1@h1"]);
        assert_eq!(row.state, "verifying");
    }

    /// Review w05-2: ssh signs in to the host's `ssh_alias`, not its fleet
    /// alias.
    #[tokio::test]
    async fn the_agent_restart_signs_in_to_the_hosts_ssh_alias() {
        let s = Store::open_in_memory().unwrap();
        s.insert_host("h1", Some("h1-ext")).unwrap();
        s.update_host_probe("h1", false, None, None, 5).unwrap();
        let mut fix = safe_fix(true);
        fix.plan = FixPlan::RestartAgent { host: "h1".into() };
        let id = sync(&s, &[finding_with(fix, "host_unreachable")], Scope::All, 10)
            .unwrap()
            .opened[0];
        let store = Mutex::new(s);
        let exec = FakeExec::default();
        apply_with(&store, &exec, id, &test_actor(), 20, false, &|_| Ok(vec![]))
            .await
            .unwrap();
        assert_eq!(*exec.switches.lock().unwrap(), ["restart-agent/h1@h1-ext"]);
    }

    /// Review w05-9: a plan this build does not know decodes, and is
    /// refused.
    #[tokio::test]
    async fn a_plan_from_a_newer_hub_decodes_and_is_never_applied() {
        let plan: FixPlan = serde_json::from_str(r#"{"op":"reticulate","host":"h1"}"#).unwrap();
        assert_eq!(plan, FixPlan::Unknown);
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let e = match execute(&store, &FakeExec::default(), &plan).await {
            Err(Stop::Refused(e)) => e,
            other => panic!("refused, not run: {:?}", other.is_ok()),
        };
        assert_eq!(e.code, codes::E_INVALID);
    }

    #[tokio::test]
    async fn an_agent_that_came_back_is_not_restarted() {
        let (store, id) = agent_down_seed(true);
        let exec = FakeExec::default();
        let row = refused_row(
            &store,
            id,
            apply_with(&store, &exec, id, &test_actor(), 20, false, &|_| Ok(vec![])).await,
        );
        assert!(exec.switches.lock().unwrap().is_empty());
        assert_eq!(
            (row.state.as_str(), row.attempts),
            ("open", 0),
            "refused before anything was sent: no attempt spent"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_restart_counts_only_when_the_script_says_restarted() {
        use std::os::unix::process::ExitStatusExt;
        let out = |code: i32, stdout: &str| std::process::Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: Vec::new(),
        };
        assert!(restart_result("h1", &out(0, "restarted\n")).is_ok());
        let e =
            restart_result("h1", &out(0, "no fleet-agent service here: start it\n")).unwrap_err();
        assert!(
            e.message.contains("no fleet-agent service here"),
            "{}",
            e.message
        );
        assert!(restart_result("h1", &out(1, "restarted\n")).is_err());
    }

    #[test]
    fn the_host_toggle_switches_both_host_detectors() {
        let s = Store::open_in_memory().unwrap();
        let cfg = Config::read(&s);
        assert!(cfg.detector_on("host.hooks_silent"));
        assert!(cfg.detector_on("host_unreachable"));
        s.set_setting(settings::AUTOFIX_DETECTOR_HOST, "false")
            .unwrap();
        let cfg = Config::read(&s);
        assert!(!cfg.detector_on("host.hooks_silent"));
        assert!(!cfg.detector_on("host_unreachable"));
        assert!(cfg.detector_on("stuck.auth_menu"));
    }

    #[tokio::test]
    async fn a_working_session_is_not_recreated() {
        let (store, id, sid) = stuck_seed("oom", |sid| FixPlan::Recreate { session_id: sid });
        store
            .lock()
            .unwrap()
            .set_session_stuck_for_test(sid, Some("oom"), Some("working"));
        let exec = FakeExec::default();
        let row = refused_row(
            &store,
            id,
            apply_with(&store, &exec, id, &test_actor(), 20, false, &still_there).await,
        );
        assert_eq!(exec.recreates.load(Ordering::SeqCst), 0);
        assert_eq!(
            (row.state.as_str(), row.attempts),
            ("open", 0),
            "refused before anything was sent: no attempt spent"
        );
        assert!(row.last_error.unwrap().contains("running a turn"));
    }

    #[tokio::test]
    async fn rewriting_the_mcp_entry_clears_its_finding() {
        let mut fix = safe_fix(true);
        fix.plan = FixPlan::RewriteMcpEntry { host: "h1".into() };
        let (store, id) = seed(fix, "host_mcp_entry.header");
        {
            // The host exists and answered: a row whose host is gone, or
            // was never reached, is not `cleared` by the re-scan (w40-3).
            let s = store.lock().unwrap();
            s.insert_host("h1", Some("h1")).unwrap();
            s.update_host_probe("h1", true, None, None, 5).unwrap();
            // And the hub's own URL can be read: without it the detector
            // judges nothing (r01-5).
            s.set_setting(crate::mcp::SETTING_PORT, "4180").unwrap();
            s.set_setting(crate::mcp::SETTING_TOKEN, "tok").unwrap();
        }
        let exec = FakeExec::default();
        let row = apply_with(&store, &exec, id, &test_actor(), 20, false, &|_| Ok(vec![]))
            .await
            .unwrap();
        assert_eq!(exec.rewrites.load(Ordering::SeqCst), 1);
        assert_eq!(row.state, "cleared");
    }

    /// w40-3: the re-scan after a fix judges like a full pass. Another
    /// host's row of the same detector stays live while that host is
    /// unreachable (its detector reports nothing for it), and a row whose
    /// host is gone is retired, never shown as fixed.
    #[tokio::test]
    async fn a_fix_leaves_an_unreachable_hosts_rows_alone_and_retires_a_gone_hosts() {
        let (store, id, sid) = stuck_seed("reconnect", press_plan("reconnect"));
        let (offline, gone) = {
            let s = store.lock().unwrap();
            s.insert_host("h2", Some("h2")).unwrap();
            s.update_host_probe("h2", false, None, None, 5).unwrap();
            let sid2 = s
                .upsert_session("work-2", "h2", None, None, 0, 0, "running", None)
                .unwrap();
            s.set_session_stuck_for_test(sid2, Some("reconnect"), None);
            let mut on_h2 = finding_with(safe_fix(false), "stuck.reconnect");
            on_h2.subject = format!("session:{sid2}");
            on_h2.host_alias = Some("h2".into());
            let mut on_h3 = finding_with(safe_fix(false), "stuck.reconnect");
            on_h3.subject = "session:999999".into();
            on_h3.host_alias = Some("h3".into());
            // Opened alongside h1's row, which `stuck_seed` already holds.
            let h1_row = s.autofix_finding(id).unwrap().unwrap();
            let mut on_h1 = finding_with(safe_fix(true), &h1_row.kind);
            on_h1.subject = h1_row.subject.clone();
            let opened = sync(&s, &[on_h1, on_h2, on_h3], Scope::All, 10)
                .unwrap()
                .opened;
            assert_eq!(opened.len(), 2);
            (opened[0], opened[1])
        };
        let exec = FakeExec::default();
        let row = apply_with(&store, &exec, id, &test_actor(), 20, false, &|s| {
            s.set_session_stuck_for_test(sid, None, None);
            Ok(scan_all(&gather(s, &[], 20)?))
        })
        .await
        .unwrap();
        assert_eq!(row.state, "cleared", "the fixed row on reachable h1");
        let s = store.lock().unwrap();
        let offline = s.autofix_finding(offline).unwrap().unwrap();
        assert_eq!(offline.state, "open", "unreachable h2 was not judged");
        let gone = s.autofix_finding(gone).unwrap().unwrap();
        assert_eq!(gone.state, "retired", "h3 and its session are gone");
    }

    #[tokio::test]
    async fn a_rewrite_whose_probe_still_shows_the_problem_stays_verifying() {
        let mut fix = safe_fix(true);
        fix.plan = FixPlan::RewriteMcpEntry { host: "h1".into() };
        let (store, id) = seed(fix.clone(), "host_mcp_entry.token");
        let exec = FakeExec::default();
        let row = apply_with(&store, &exec, id, &test_actor(), 20, false, &|_| {
            Ok(vec![finding_with(fix.clone(), "host_mcp_entry.token")])
        })
        .await
        .unwrap();
        assert_eq!(row.state, "verifying");
    }

    /// The runner auto-applies a missing entry (Safe) and never the token
    /// variant (NeedsApproval), from the real detector over a probe.
    #[tokio::test]
    async fn a_pass_rewrites_a_missing_entry_but_leaves_a_wrong_token_for_a_person() {
        use crate::service::autofix::mcp_entry::{EntryProbe, HostProbe};
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let probes = |cx: &ScanCx| {
            let mut cx = cx.clone();
            cx.mcp_url = Some("https://hub/mcp".into());
            cx.health = vec![
                crate::service::health::HostHealthRow {
                    alias: "h1".into(),
                    reachable: true,
                    ..Default::default()
                },
                crate::service::health::HostHealthRow {
                    alias: "h2".into(),
                    reachable: true,
                    ..Default::default()
                },
            ];
            cx.host_token_shas = vec![("h1".into(), "a".repeat(64)), ("h2".into(), "b".repeat(64))];
            cx.mcp_probes = vec![
                HostProbe {
                    alias: "h1".into(),
                    at: 0,
                    probe: EntryProbe::Missing,
                },
                HostProbe {
                    alias: "h2".into(),
                    at: 0,
                    probe: EntryProbe::Entry {
                        url: Some("https://hub/mcp".into()),
                        has_pane: true,
                        bearer_sha: "a".repeat(64),
                    },
                },
            ];
            crate::service::autofix::mcp_entry::scan(&cx)
        };
        let exec = FakeExec::default();
        let out = run_pass_with(&store, &exec, &[], 10, probes).await.unwrap();
        assert_eq!(out.applied.len(), 1);
        assert_eq!(exec.rewrites.load(Ordering::SeqCst), 1);
        let s = store.lock().unwrap();
        let token = out
            .sync
            .opened
            .iter()
            .map(|id| s.autofix_finding(*id).unwrap().unwrap())
            .find(|r| r.kind == "host_mcp_entry.token")
            .unwrap();
        assert_eq!(
            token.attempts, 0,
            "a wrong token is never rewritten by itself"
        );
    }

    #[test]
    fn a_pinned_agent_whose_updater_did_not_wake_says_both() {
        let e = pinned_but_not_woken(
            "h1",
            "1.2.3",
            &IpcError::new(
                codes::E_INTERNAL,
                "the agent updater was not woken: no trigger",
            ),
        );
        assert!(
            e.message.contains("pinned the agent on h1 to 1.2.3"),
            "{}",
            e.message
        );
        assert!(e.message.contains("no trigger"), "{}", e.message);
        assert!(e.message.contains("next update check"), "{}", e.message);
    }

    #[tokio::test]
    async fn binding_the_operator_clears_its_finding_at_once() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let id = {
            let s = store.lock().unwrap();
            s.insert_client_token(OPERATOR_CLIENT_NAME, "aa11", "full")
                .unwrap();
            let cx = gather(&s, &[], 10).unwrap();
            sync(&s, &crate::service::autofix::scan_all(&cx), Scope::All, 10)
                .unwrap()
                .opened[0]
        };
        let row = apply_one(&store, &FakeExec::default(), id, &test_actor(), &[], 20)
            .await
            .unwrap();
        assert_eq!(row.state, "cleared");
        let s = store.lock().unwrap();
        let t = s
            .active_client_tokens()
            .unwrap()
            .into_iter()
            .find(|t| t.name == OPERATOR_CLIENT_NAME)
            .unwrap();
        assert_eq!(t.person_id, s.personal_owner_id().unwrap());
    }

    #[tokio::test]
    async fn a_failed_fix_records_the_error() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let id = {
            let s = store.lock().unwrap();
            let f = Finding {
                kind: "host.hooks_silent".into(),
                subject: "host:h1".into(),
                host_alias: Some("h1".into()),
                severity: Severity::Degraded,
                body: FindingBody {
                    title: "t".into(),
                    explanation: "e".into(),
                    evidence: vec![],
                    fix: Some(safe_fix(true)),
                    action: None,
                },
            };
            sync(&s, &[f], Scope::All, 10).unwrap().opened[0]
        };
        let exec = FakeExec {
            fail: true,
            ..Default::default()
        };
        let row = apply_one(&store, &exec, id, &test_actor(), &[], 20)
            .await
            .unwrap();
        assert_eq!(row.state, "apply_failed");
        assert!(row.last_error.unwrap().contains("boom"));
        assert_eq!(exec.provisions.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_finding_without_a_fix_is_refused() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let id = {
            let s = store.lock().unwrap();
            let f = Finding {
                kind: "host.claude_behind".into(),
                subject: "host:h1".into(),
                host_alias: Some("h1".into()),
                severity: Severity::Info,
                body: FindingBody {
                    title: "t".into(),
                    explanation: "e".into(),
                    evidence: vec![],
                    fix: None,
                    action: None,
                },
            };
            sync(&s, &[f], Scope::All, 10).unwrap().opened[0]
        };
        let err = apply_one(&store, &FakeExec::default(), id, &test_actor(), &[], 20)
            .await
            .unwrap_err();
        assert_eq!(err.code, codes::E_INVALID);
    }

    #[test]
    fn agent_target_names_the_component() {
        assert_eq!(agent_target("h1"), "agent:h1");
    }

    fn output(code: i32, stdout: &str, stderr: &str) -> std::process::Output {
        std::process::Output {
            status: crate::agent::transport::exit_status(code),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn a_poke_counts_only_when_it_printed_poked_and_exited_zero() {
        assert!(poke_result(&output(0, "poked\n", "")).is_ok());
        let e = poke_result(&output(
            0,
            "no update trigger: re-run fleet-agent install --auto-update\n",
            "",
        ))
        .unwrap_err();
        assert!(e.message.contains("no update trigger"), "{}", e.message);
        let e = poke_result(&output(1, "poked", "denied")).unwrap_err();
        assert!(e.message.contains("denied"), "{}", e.message);
    }

    fn finding_with(fix: Fix, kind: &str) -> Finding {
        Finding {
            kind: kind.into(),
            subject: "host:h1".into(),
            host_alias: Some("h1".into()),
            severity: Severity::Degraded,
            body: FindingBody {
                title: "t".into(),
                explanation: "e".into(),
                evidence: vec![],
                fix: Some(fix),
                action: None,
            },
        }
    }

    fn seed(fix: Fix, kind: &str) -> (Mutex<Store>, i64) {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let id = {
            let s = store.lock().unwrap();
            sync(&s, &[finding_with(fix, kind)], Scope::All, 10)
                .unwrap()
                .opened[0]
        };
        (store, id)
    }

    #[tokio::test]
    async fn a_provision_fix_that_ran_but_still_shows_ends_verifying() {
        let (store, id) = seed(safe_fix(true), "host.hooks_silent");
        let exec = FakeExec::default();
        let row = apply_with(&store, &exec, id, &test_actor(), 20, false, &|_| {
            Ok(vec![finding_with(safe_fix(true), "host.hooks_silent")])
        })
        .await
        .unwrap();
        assert_eq!(exec.provisions.load(Ordering::SeqCst), 1);
        assert_eq!(row.state, "verifying");
    }

    #[tokio::test]
    async fn an_agent_update_fix_runs_the_executor() {
        let mut fix = safe_fix(true);
        fix.plan = FixPlan::UpdateAgent { host: "h1".into() };
        let (store, id) = seed(fix, "host.agent_behind");
        let exec = FakeExec::default();
        apply_one(&store, &exec, id, &test_actor(), &[], 20)
            .await
            .unwrap();
        assert_eq!(exec.updates.load(Ordering::SeqCst), 1);
        assert_eq!(exec.provisions.load(Ordering::SeqCst), 0);
    }

    fn hooks_silent_finding() -> Finding {
        Finding {
            kind: "host.hooks_silent".into(),
            subject: "host:h1".into(),
            host_alias: Some("h1".into()),
            severity: Severity::Degraded,
            body: FindingBody {
                title: "t".into(),
                explanation: "e".into(),
                evidence: vec![],
                fix: Some(safe_fix(true)),
                action: None,
            },
        }
    }

    #[tokio::test]
    async fn a_pass_applies_safe_fixes_and_leaves_approval_ones() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        {
            let s = store.lock().unwrap();
            s.insert_client_token(OPERATOR_CLIENT_NAME, "aa11", "full")
                .unwrap();
        }
        let exec = FakeExec::default();
        let out = run_pass_with(&store, &exec, &[], 10, |cx| {
            let mut f = scan_all(cx);
            f.push(hooks_silent_finding());
            f
        })
        .await
        .unwrap();
        assert_eq!(out.applied.len(), 1, "only the safe one");
        assert_eq!(exec.provisions.load(Ordering::SeqCst), 1);
        let s = store.lock().unwrap();
        let op = s
            .live_autofix_findings()
            .unwrap()
            .into_iter()
            .find(|r| r.kind == "operator_unbound")
            .unwrap();
        assert_eq!(op.state, "open", "approval fixes never run by themselves");
    }

    #[tokio::test]
    async fn pause_all_stops_autofix() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        {
            let s = store.lock().unwrap();
            crate::service::settings::set(&s, crate::service::settings::AUTOMATION_PAUSED, "true")
                .unwrap();
        }
        let exec = FakeExec::default();
        let out = run_pass_with(&store, &exec, &[], 10, |_| vec![hooks_silent_finding()])
            .await
            .unwrap();
        assert!(out.applied.is_empty());
        assert_eq!(exec.provisions.load(Ordering::SeqCst), 0);
    }

    fn still_there(_: &Store) -> Result<Vec<Finding>, IpcError> {
        Ok(vec![hooks_silent_finding()])
    }

    #[tokio::test]
    async fn an_auto_apply_honours_a_dismissal_made_after_the_pass_decided() {
        let (store, id) = seed(safe_fix(true), "host.hooks_silent");
        {
            let s = store.lock().unwrap();
            assert!(s.dismiss_autofix_finding(id, 10_000).unwrap());
        }
        let exec = FakeExec::default();
        let err = apply_with(&store, &exec, id, &Actor::auto(), 20, true, &still_there)
            .await
            .unwrap_err();
        assert_eq!(err.code, codes::E_INVALID);
        assert_eq!(exec.provisions.load(Ordering::SeqCst), 0);
        let row = store.lock().unwrap().autofix_finding(id).unwrap().unwrap();
        assert_eq!(row.state, "dismissed");
        assert_eq!(row.attempts, 0);
    }

    #[tokio::test]
    async fn an_auto_apply_stops_when_automation_was_paused_mid_pass() {
        let (store, id) = seed(safe_fix(true), "host.hooks_silent");
        {
            let s = store.lock().unwrap();
            crate::service::settings::set(&s, crate::service::settings::AUTOMATION_PAUSED, "true")
                .unwrap();
        }
        let exec = FakeExec::default();
        let err = apply_with(&store, &exec, id, &Actor::auto(), 20, true, &still_there)
            .await
            .unwrap_err();
        assert_eq!(err.code, codes::E_INVALID);
        assert_eq!(exec.provisions.load(Ordering::SeqCst), 0);
        assert_eq!(
            store
                .lock()
                .unwrap()
                .autofix_finding(id)
                .unwrap()
                .unwrap()
                .state,
            "open"
        );
    }

    /// Clears the row (and opens a new episode for the same state) while the
    /// fix runs, then fails, as a tick's sync might during a long SSH apply.
    struct ClearingExec<'a> {
        store: &'a Mutex<Store>,
        id: i64,
    }
    #[async_trait::async_trait]
    impl FixExec for ClearingExec<'_> {
        async fn provision_content(&self, _host: &str) -> Result<(), IpcError> {
            {
                let s = self.store.lock().unwrap();
                s.set_autofix_state(self.id, "cleared", None, 15).unwrap();
                sync(&s, &[hooks_silent_finding()], Scope::All, 16).unwrap();
            }
            Err(IpcError::new(codes::E_SSH, "boom"))
        }
        async fn update_agent(&self, _host: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn rewrite_mcp_entry(&self, _host: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn press_enter(
            &self,
            _host: &str,
            _tmux: &str,
        ) -> Result<PressEnterOutcome, IpcError> {
            Ok(PressEnterOutcome::Sent)
        }
        async fn accept_trust(
            &self,
            _host: &str,
            _tmux: &str,
        ) -> Result<PressEnterOutcome, IpcError> {
            Ok(PressEnterOutcome::Sent)
        }
        async fn recreate(&self, _session_id: i64) -> Result<(), IpcError> {
            Ok(())
        }
        async fn switch_login(&self, _h: &str, _t: &str, _p: &str) -> Result<(), IpcError> {
            Ok(())
        }
        async fn restart_agent(&self, _host: &str, _ssh: &str) -> Result<(), IpcError> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_row_cleared_while_its_fix_ran_stays_cleared() {
        let (store, id) = seed(safe_fix(true), "host.hooks_silent");
        let exec = ClearingExec { store: &store, id };
        let row = apply_with(&store, &exec, id, &test_actor(), 20, false, &still_there)
            .await
            .unwrap();
        assert_eq!(row.id, id);
        assert_eq!(row.state, "cleared");
        let s = store.lock().unwrap();
        let live = s.live_autofix_findings().unwrap();
        assert_eq!(live.len(), 1, "the new episode is untouched");
        assert_ne!(live[0].id, id);
        assert_eq!(live[0].state, "open");
    }

    #[test]
    fn a_disabled_detector_finds_nothing_in_a_scan() {
        let s = Store::open_in_memory().unwrap();
        s.insert_client_token(OPERATOR_CLIENT_NAME, "aa11", "full")
            .unwrap();
        s.insert_host("h1", Some("h1")).unwrap();
        s.set_host_provisioned("h1", true).unwrap();
        let mut h = s
            .list_hosts()
            .unwrap()
            .into_iter()
            .find(|h| h.alias == "h1")
            .unwrap();
        h.reachable = true;
        let mut cx = gather(&s, &[], 10).unwrap();
        cx.hosts = vec![h];
        cx.health = vec![crate::service::health::HostHealthRow {
            alias: "h1".into(),
            reachable: true,
            hooks_silent: true,
            ..Default::default()
        }];
        let on = scan_enabled(&cx, &cfg());
        assert!(on.iter().any(|f| f.kind.starts_with("host.")), "{on:?}");
        let off = scan_enabled(
            &cx,
            &Config {
                detectors_off: vec!["host"],
                ..cfg()
            },
        );
        assert!(!off.is_empty(), "the operator detector still runs");
        assert!(off.iter().all(|f| !f.kind.starts_with("host.")), "{off:?}");
    }

    /// Check now (the tool's `scan`) syncs like the tick: a row on a host
    /// that cannot be reached is left live, not cleared as fixed.
    #[test]
    fn a_full_scan_sync_leaves_an_unreachable_hosts_rows_alone() {
        let s = Store::open_in_memory().unwrap();
        s.insert_host("h1", Some("h1")).unwrap();
        let id = sync(&s, &[hooks_silent_finding()], Scope::All, 10)
            .unwrap()
            .opened[0];
        assert!(s.mark_autofix_attempt(id, 15).unwrap());
        let mut cx = gather(&s, &[], 20).unwrap();
        cx.health = vec![crate::service::health::HostHealthRow {
            alias: "h1".into(),
            reachable: false,
            ..Default::default()
        }];
        let o = sync_scan(&s, &cx, &cfg(), &[], 20).unwrap();
        assert!(o.cleared.is_empty(), "{o:?}");
        assert_eq!(s.autofix_finding(id).unwrap().unwrap().state, "verifying");
        cx.health[0].reachable = true;
        let o = sync_scan(&s, &cx, &cfg(), &[], 30).unwrap();
        assert_eq!(o.cleared, vec![id], "judged and gone: cleared");
    }

    #[test]
    fn auto_next_at_says_when_fleet_tries_again_or_that_it_will_not() {
        let b = AutofixBudget::default();
        let fix = safe_fix(true);
        assert_eq!(
            auto_next_at(&open_row(0, None), &fix, &cfg(), &b, 1000),
            Some(1000)
        );
        assert_eq!(
            auto_next_at(&open_row(1, Some(900)), &fix, &cfg(), &b, 1000),
            Some(900 + AUTOFIX_RETRY_SECS),
            "the retry gap"
        );
        assert_eq!(
            auto_next_at(&open_row(3, Some(0)), &fix, &cfg(), &b, 100_000),
            None,
            "tries spent"
        );
        let off = Config {
            auto_safe: false,
            ..cfg()
        };
        assert_eq!(auto_next_at(&open_row(0, None), &fix, &off, &b, 1000), None);
    }

    /// Review w09-2: a row dropped because its detector was switched off, or
    /// because its host is gone, was not fixed and must not say so.
    #[tokio::test]
    async fn a_switched_off_detector_or_removed_host_retires_rows_instead_of_fixing_them() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        {
            let s = store.lock().unwrap();
            s.insert_host("h1", Some("h1")).unwrap();
        }
        let exec = FakeExec {
            fail: true,
            ..Default::default()
        };
        run_pass_with(&store, &exec, &[], 10, |_| vec![hooks_silent_finding()])
            .await
            .unwrap();
        assert_eq!(exec.provisions.load(Ordering::SeqCst), 1, "tried once");
        {
            let s = store.lock().unwrap();
            crate::service::settings::set(&s, settings::AUTOFIX_DETECTOR_HOST, "false").unwrap();
        }
        // The detector is off: the scan reports nothing for it.
        let out = run_pass_with(&store, &exec, &[], 20, |_| vec![])
            .await
            .unwrap();
        assert!(out.sync.cleared.is_empty(), "{out:?}");
        {
            let s = store.lock().unwrap();
            assert!(s.live_autofix_findings().unwrap().is_empty());
            assert!(s.recently_fixed_autofix_findings(0).unwrap().is_empty());
            crate::service::settings::set(&s, settings::AUTOFIX_DETECTOR_HOST, "true").unwrap();
        }
        // The host is removed: its subject is gone.
        run_pass_with(&store, &exec, &[], 30, |_| vec![hooks_silent_finding()])
            .await
            .unwrap();
        store.lock().unwrap().delete_host("h1").unwrap();
        let out = run_pass_with(&store, &exec, &[], 40, |_| vec![])
            .await
            .unwrap();
        assert!(out.sync.cleared.is_empty(), "{out:?}");
        let s = store.lock().unwrap();
        assert!(s.live_autofix_findings().unwrap().is_empty());
        assert!(s.recently_fixed_autofix_findings(0).unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_manual_apply_waits_while_a_fix_is_still_running() {
        let (store, id) = seed(safe_fix(true), "host.hooks_silent");
        {
            let s = store.lock().unwrap();
            assert!(s.mark_autofix_attempt(id, 100).unwrap());
        }
        let exec = FakeExec::default();
        let err = apply_with(
            &store,
            &exec,
            id,
            &test_actor(),
            100 + AUTOFIX_INFLIGHT_SECS - 1,
            false,
            &still_there,
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, codes::E_INVALID);
        assert!(err.message.contains("already running"), "{}", err.message);
        assert_eq!(exec.provisions.load(Ordering::SeqCst), 0);
        let row = apply_with(
            &store,
            &exec,
            id,
            &test_actor(),
            100 + AUTOFIX_INFLIGHT_SECS,
            false,
            &still_there,
        )
        .await
        .unwrap();
        assert_eq!(exec.provisions.load(Ordering::SeqCst), 1);
        assert_eq!(row.attempts, 2);
    }

    // ---- 2026-12-16 review rounds ----

    /// r01-1 / r10-2: Later, pressed while the fix runs, outlives the fix's
    /// failure, and the runner does not then run what the person put off.
    #[tokio::test]
    async fn a_dismissal_made_while_the_fix_ran_survives_its_failure() {
        let (store, id) = seed(safe_fix(true), "host.hooks_silent");
        let exec = FakeExec {
            fail: true,
            during: Some(Box::new(|| {
                let s = store.lock().unwrap();
                assert!(s.dismiss_autofix_finding(id, 10_000).unwrap());
            })),
            ..Default::default()
        };
        let row = apply_with(&store, &exec, id, &test_actor(), 20, false, &still_there)
            .await
            .unwrap();
        assert_eq!(
            (row.state.as_str(), row.dismissed_until, row.attempts),
            ("dismissed", Some(10_000), 1)
        );
        assert_eq!(row.last_error.as_deref(), Some("boom"));
        {
            let s = store.lock().unwrap();
            assert_eq!(auto_next_at_of(&s, &row, 20).unwrap(), None);
        }
        let later_exec = FakeExec::default();
        let out = run_pass_with(&store, &later_exec, &[], 20 + AUTOFIX_RETRY_SECS, |_| {
            vec![hooks_silent_finding()]
        })
        .await
        .unwrap();
        assert!(out.applied.is_empty(), "{out:?}");
        assert_eq!(later_exec.provisions.load(Ordering::SeqCst), 0);
    }

    /// r11-1: two findings about one host carry the same provision; the
    /// second waits for the first instead of running beside it.
    #[tokio::test]
    async fn a_second_fix_on_the_same_host_waits_for_the_first() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let (hooks, stale) = {
            let s = store.lock().unwrap();
            let o = sync(
                &s,
                &[
                    finding_with(safe_fix(true), "host.hooks_silent"),
                    Finding {
                        subject: "host:h1".into(),
                        ..finding_with(safe_fix(false), "host.provision_stale")
                    },
                ],
                Scope::All,
                10,
            )
            .unwrap();
            (o.opened[0], o.opened[1])
        };
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let exec = FakeExec {
            gate: Some((Arc::clone(&started), Arc::clone(&release))),
            ..Default::default()
        };
        let actor = test_actor();
        let first = apply_with(&store, &exec, hooks, &actor, 100, false, &still_there);
        let second = async {
            started.notified().await;
            let e = apply_with(
                &store,
                &exec,
                stale,
                &test_actor(),
                101,
                false,
                &still_there,
            )
            .await
            .unwrap_err();
            release.notify_one();
            e
        };
        let (first, e) = tokio::join!(first, second);
        first.unwrap();
        assert!(e.message.contains("already"), "{}", e.message);
        assert_eq!(exec.provisions.load(Ordering::SeqCst), 1);
        let row = store
            .lock()
            .unwrap()
            .autofix_finding(stale)
            .unwrap()
            .unwrap();
        assert_eq!(row.attempts, 0);
    }

    /// r13-4: a plan a newer hub wrote still reads, and is refused.
    #[test]
    fn an_unknown_plan_reads_and_is_refused() {
        let plan: FixPlan = serde_json::from_str(r#"{"op":"reboot_moon","x":1}"#).unwrap();
        assert_eq!(plan, FixPlan::Unknown);
        assert_eq!(target_of(&plan).0, "hub");
    }

    /// r01-2 / r10-3: while a fix runs, however long, no second fix of the
    /// same state starts: not a person's, 65 s on, and not the runner's.
    #[tokio::test]
    async fn a_second_apply_is_refused_while_the_same_fix_is_still_running() {
        let (store, id) = seed(safe_fix(true), "host.hooks_silent");
        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let exec = FakeExec {
            gate: Some((Arc::clone(&started), Arc::clone(&release))),
            ..Default::default()
        };
        let actor = test_actor();
        let first = apply_with(&store, &exec, id, &actor, 100, false, &still_there);
        let second = async {
            started.notified().await;
            let manual = apply_with(
                &store,
                &exec,
                id,
                &test_actor(),
                100 + AUTOFIX_INFLIGHT_SECS + 5,
                false,
                &still_there,
            )
            .await
            .unwrap_err();
            // Eligible by every stored fact a day on (the budget window
            // moved past the running try); only the claim says no.
            {
                let s = store.lock().unwrap();
                s.set_autofix_state(id, "open", None, 101).unwrap();
            }
            let auto = apply_with(
                &store,
                &exec,
                id,
                &Actor::auto(),
                100 + AUTOFIX_RETRY_SECS,
                true,
                &still_there,
            )
            .await
            .unwrap_err();
            release.notify_one();
            (manual, auto)
        };
        let (first, (manual, auto)) = tokio::join!(first, second);
        first.unwrap();
        for e in [manual, auto] {
            assert_eq!(e.code, codes::E_INVALID);
            assert!(e.message.contains("already running"), "{}", e.message);
        }
        assert_eq!(exec.provisions.load(Ordering::SeqCst), 1, "ran once");
        let row = store.lock().unwrap().autofix_finding(id).unwrap().unwrap();
        assert_eq!(row.attempts, 1, "the refused applies counted nothing");
        // The claim ends with the fix.
        release.notify_one();
        apply_with(
            &store,
            &exec,
            id,
            &test_actor(),
            100 + AUTOFIX_RETRY_SECS,
            false,
            &still_there,
        )
        .await
        .unwrap();
        assert_eq!(exec.provisions.load(Ordering::SeqCst), 2);
    }

    /// r01-2: each fix of a pass is stamped with the time it starts, not the
    /// time the pass did: the first here takes 90 s.
    #[tokio::test(start_paused = true)]
    async fn a_pass_stamps_each_fix_with_the_time_it_started() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        {
            // h2 exists and does not answer, so the re-scan after h1's fix
            // (the real detectors, which report neither) leaves its row.
            let s = store.lock().unwrap();
            s.insert_host("h2", Some("h2")).unwrap();
            s.update_host_probe("h2", false, None, None, 5).unwrap();
        }
        let exec = FakeExec {
            takes_secs: 90,
            ..Default::default()
        };
        let mut on_h2 = hooks_silent_finding();
        on_h2.subject = "host:h2".into();
        on_h2.host_alias = Some("h2".into());
        let found = vec![hooks_silent_finding(), on_h2];
        let out = run_pass_with(&store, &exec, &[], 1000, |_| found.clone())
            .await
            .unwrap();
        assert_eq!(out.applied.len(), 2);
        let s = store.lock().unwrap();
        let at = |id: i64| s.autofix_finding(id).unwrap().unwrap().last_attempt_at;
        assert_eq!(at(out.applied[0]), Some(1000));
        assert_eq!(at(out.applied[1]), Some(1090));
    }

    /// r01-3: an agent that redialled before its restart cost no attempt,
    /// did not fail, and is not something fleet fixed once it clears.
    #[tokio::test]
    async fn a_refused_fix_spends_no_attempt_and_is_never_listed_as_fixed() {
        let (store, id) = agent_down_seed(true);
        let exec = FakeExec::default();
        let row = refused_row(
            &store,
            id,
            apply_with(&store, &exec, id, &Actor::auto(), 20, true, &|_| Ok(vec![])).await,
        );
        assert_eq!((row.state.as_str(), row.attempts), ("open", 0));
        assert!(row.last_error.unwrap().contains("answers again"));
        let s = store.lock().unwrap();
        // The refused try still spaces the next one.
        assert_eq!(
            auto_next_at_of(&s, &s.autofix_finding(id).unwrap().unwrap(), 30).unwrap(),
            Some(20 + AUTOFIX_RETRY_SECS)
        );
        let o = sync(&s, &[], Scope::All, 40).unwrap();
        assert_eq!(o.cleared, vec![id]);
        assert!(s.recently_fixed_autofix_findings(0).unwrap().is_empty());
        let events = s
            .admin_events(&crate::store::AdminEventQuery {
                resource_type: Some("autofix_finding".into()),
                limit: 10,
                ..Default::default()
            })
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].representation["refused"], true);
        assert_eq!(events[0].representation["ok"], false);
    }

    /// r01-3: a row that had failed before stays `apply_failed` when a later
    /// try is refused, with the earlier try still counted.
    #[tokio::test]
    async fn a_refusal_puts_a_failed_row_back_as_it_was() {
        let (store, id, _) = stuck_seed("reconnect", press_plan("reconnect"));
        {
            let s = store.lock().unwrap();
            s.mark_autofix_attempt(id, 12).unwrap();
            s.fail_autofix_attempt(id, "boom", 13).unwrap();
        }
        let exec = FakeExec {
            attached: true,
            ..Default::default()
        };
        let e = apply_with(&store, &exec, id, &test_actor(), 20, false, &still_there)
            .await
            .unwrap_err();
        assert!(e.message.contains("attached"), "{e:?}");
        let row = store.lock().unwrap().autofix_finding(id).unwrap().unwrap();
        assert_eq!((row.state.as_str(), row.attempts), ("apply_failed", 1));
        // The failure's own reason stays: a refusal is not a failure (r17-1).
        assert_eq!(row.last_error.as_deref(), Some("boom"));
    }

    /// r01-5: after a hub restart the MCP-entry detector has no reading of a
    /// host: its rows there are not "fixed". Nor is any, while the hub's
    /// own URL cannot be read.
    #[test]
    fn mcp_entry_rows_stay_while_their_detector_has_no_reading() {
        let s = Store::open_in_memory().unwrap();
        s.insert_host("r015-host", Some("r015-host")).unwrap();
        let mut f = finding_with(safe_fix(true), "host_mcp_entry.missing");
        f.subject = "host:r015-host".into();
        f.host_alias = Some("r015-host".into());
        let id = sync(&s, &[f], Scope::All, 10).unwrap().opened[0];
        let mut cx = gather(&s, &[], 20).unwrap();
        cx.health = vec![crate::service::health::HostHealthRow {
            alias: "r015-host".into(),
            reachable: true,
            ..Default::default()
        }];
        cx.mcp_url = Some("https://hub/mcp".into());
        cx.host_token_shas = vec![("r015-host".into(), "sha".into())];
        cx.mcp_probes = vec![];
        let o = sync_scan(&s, &cx, &cfg(), &[], 20).unwrap();
        assert!(o.cleared.is_empty(), "no reading: {o:?}");
        assert_eq!(s.autofix_finding(id).unwrap().unwrap().state, "open");
        // A reading, but no URL to hold it against.
        cx.mcp_probes = vec![crate::service::autofix::mcp_entry::HostProbe {
            alias: "r015-host".into(),
            at: 20,
            probe: crate::service::autofix::mcp_entry::EntryProbe::Missing,
        }];
        cx.mcp_url = None;
        let o = sync_scan(&s, &cx, &cfg(), &[], 30).unwrap();
        assert!(o.cleared.is_empty(), "no hub URL: {o:?}");
        // Both there, and the scan reports nothing: now it is gone.
        cx.mcp_url = Some("https://hub/mcp".into());
        let o = sync_scan(&s, &cx, &cfg(), &[], 40).unwrap();
        assert_eq!(o.cleared, vec![id]);
    }

    /// r01-9: a pass missed the state once while the fix ran and closed the
    /// episode; the re-scan finds it again. The answer is that live row.
    #[tokio::test]
    async fn an_apply_answers_with_the_live_episode_when_its_own_was_closed_meanwhile() {
        let (store, id) = seed(safe_fix(true), "host.hooks_silent");
        let exec = FakeExec {
            during: Some(Box::new(|| {
                let s = store.lock().unwrap();
                s.set_autofix_state(id, "cleared", None, 15).unwrap();
            })),
            ..Default::default()
        };
        let row = apply_with(&store, &exec, id, &test_actor(), 20, false, &still_there)
            .await
            .unwrap();
        assert_ne!(row.id, id);
        assert_eq!(
            (row.state.as_str(), row.kind.as_str(), row.subject.as_str()),
            ("open", "host.hooks_silent", "host:h1")
        );
        // r18-1: the closed one was never fixed: retired, not listed.
        let s = store.lock().unwrap();
        assert_eq!(s.autofix_finding(id).unwrap().unwrap().state, "retired");
        assert!(s.recently_fixed_autofix_findings(0).unwrap().is_empty());
    }

    /// r10-4: the relaunch after a login switch died. No detector reports a
    /// session that is not running, and that is not its finding fixed.
    #[tokio::test]
    async fn a_stuck_finding_whose_session_stopped_is_retired_not_fixed() {
        let (store, id, sid) = stuck_seed("auth_menu", switch_plan);
        let exec = FakeExec::default();
        let row = apply_with(&store, &exec, id, &test_actor(), 20, false, &|s| {
            s.conn_ref()
                .execute("UPDATE sessions SET status = 'lost' WHERE id = ?1", [sid])
                .unwrap();
            Ok(scan_all(&gather(s, &[], 20)?))
        })
        .await
        .unwrap();
        assert_eq!(exec.switches.lock().unwrap().len(), 1);
        assert_eq!(row.state, "retired");
        let s = store.lock().unwrap();
        assert!(s.recently_fixed_autofix_findings(0).unwrap().is_empty());
    }

    /// r10-4, between two passes.
    #[tokio::test]
    async fn a_pass_retires_a_stuck_finding_whose_session_stopped() {
        let (store, id, sid) = stuck_seed("auth_menu", switch_plan);
        {
            let s = store.lock().unwrap();
            s.mark_autofix_attempt(id, 12).unwrap();
            s.conn_ref()
                .execute("UPDATE sessions SET status = 'lost' WHERE id = ?1", [sid])
                .unwrap();
        }
        let out = run_pass(&store, &FakeExec::default(), &[], 20)
            .await
            .unwrap();
        assert!(out.sync.cleared.is_empty(), "{out:?}");
        let s = store.lock().unwrap();
        assert_eq!(s.autofix_finding(id).unwrap().unwrap().state, "retired");
        assert!(s.recently_fixed_autofix_findings(0).unwrap().is_empty());
    }

    fn make_operator(store: &Mutex<Store>) {
        crate::service::operator::set_operator_ref(
            &store.lock().unwrap(),
            &crate::service::operator::OperatorRef {
                host_alias: "h1".into(),
                tmux_name: "work-1".into(),
            },
        )
        .unwrap();
    }

    /// r07-1: an AI-suggested restart goes to the turn the AI read, and to
    /// nothing else: a new turn, a screen no longer read as stuck, or a
    /// rule that now knows it refuses it, with no attempt spent.
    #[tokio::test]
    async fn an_ai_suggested_restart_is_refused_once_the_session_moved_on() {
        let plan = |sid| FixPlan::AiRecreate {
            session_id: sid,
            turn_seq: 0,
            run_id: 1,
        };
        let ai_stuck_row = |store: &Mutex<Store>, sid: i64| {
            let s = store.lock().unwrap();
            s.set_session_stuck_for_test(sid, None, Some("idle"));
            s.conn_ref()
                .execute(
                    "UPDATE sessions SET turn_outcome = 'stuck' WHERE id = ?1",
                    [sid],
                )
                .unwrap();
        };
        // Still the same stuck screen: it is restarted.
        let (store, id, sid) = stuck_seed("reconnect", plan);
        ai_stuck_row(&store, sid);
        let exec = FakeExec::default();
        apply_with(&store, &exec, id, &test_actor(), 20, false, &still_there)
            .await
            .unwrap();
        assert_eq!(exec.recreates.load(Ordering::SeqCst), 1);
        // A new turn since: refused, nothing sent, nothing spent.
        let (store, id, sid) = stuck_seed("reconnect", plan);
        ai_stuck_row(&store, sid);
        store
            .lock()
            .unwrap()
            .conn_ref()
            .execute("UPDATE sessions SET turn_seq = 3 WHERE id = ?1", [sid])
            .unwrap();
        let exec = FakeExec::default();
        let row = refused_row(
            &store,
            id,
            apply_with(&store, &exec, id, &test_actor(), 20, false, &still_there).await,
        );
        assert_eq!(exec.recreates.load(Ordering::SeqCst), 0);
        assert_eq!((row.state.as_str(), row.attempts), ("open", 0));
        assert!(row.last_error.unwrap().contains("moved on"));
        // A rule now knows the screen: refused too.
        let (store, id, sid) = stuck_seed("reconnect", plan);
        ai_stuck_row(&store, sid);
        store
            .lock()
            .unwrap()
            .set_session_stuck_for_test(sid, Some("reconnect"), Some("idle"));
        let exec = FakeExec::default();
        apply_with(&store, &exec, id, &test_actor(), 20, false, &still_there)
            .await
            .unwrap_err();
        assert_eq!(exec.recreates.load(Ordering::SeqCst), 0);
        // r16-4: someone attached to the pane: not torn down under them.
        let (store, id, sid) = stuck_seed("reconnect", plan);
        ai_stuck_row(&store, sid);
        let exec = FakeExec {
            attached: true,
            ..Default::default()
        };
        let row = refused_row(
            &store,
            id,
            apply_with(&store, &exec, id, &test_actor(), 20, false, &still_there).await,
        );
        assert_eq!(exec.recreates.load(Ordering::SeqCst), 0);
        assert_eq!(row.attempts, 0);
        assert!(row.last_error.unwrap().contains("attached"));
    }

    /// r05-3: Control's own operator session is never the registered
    /// controller, so the guard has to know it by itself. No keystroke, no
    /// trust answer, no recreate, no login switch.
    #[tokio::test]
    async fn the_operator_session_is_never_steered_by_a_fix() {
        type PlanOf = Box<dyn Fn(i64) -> FixPlan>;
        let plans: [(&str, PlanOf); 4] = [
            ("reconnect", Box::new(press_plan("reconnect"))),
            ("trust_prompt", Box::new(press_plan("trust_prompt"))),
            ("oom", Box::new(|sid| FixPlan::Recreate { session_id: sid })),
            ("auth_menu", Box::new(switch_plan)),
        ];
        for (kind, plan) in plans {
            let (store, id, _) = stuck_seed(kind, plan);
            make_operator(&store);
            assert!(store.lock().unwrap().get_controller().unwrap().is_none());
            let exec = FakeExec::default();
            let row = refused_row(
                &store,
                id,
                apply_with(&store, &exec, id, &test_actor(), 20, false, &still_there).await,
            );
            let sent = exec.presses.load(Ordering::SeqCst)
                + exec.trusts.load(Ordering::SeqCst)
                + exec.recreates.load(Ordering::SeqCst)
                + exec.switches.lock().unwrap().len();
            assert_eq!(sent, 0, "{kind}");
            assert_eq!((row.state.as_str(), row.attempts), ("open", 0), "{kind}");
            assert!(row.last_error.unwrap().contains("Control"), "{kind}");
        }
    }

    /// r03-1: the restart signs in where the agent was installed from (the
    /// host's ssh alias), never at the fleet alias.
    #[tokio::test]
    async fn an_agent_is_restarted_at_the_hosts_ssh_alias() {
        let (store, id) = agent_down_seed(false);
        store
            .lock()
            .unwrap()
            .conn_ref()
            .execute(
                "UPDATE hosts SET ssh_alias = 'laptop.example' WHERE alias = 'h1'",
                [],
            )
            .unwrap();
        let exec = FakeExec::default();
        apply_with(&store, &exec, id, &test_actor(), 20, false, &|_| Ok(vec![]))
            .await
            .unwrap();
        assert_eq!(
            *exec.switches.lock().unwrap(),
            ["restart-agent/h1@laptop.example"]
        );
    }

    #[tokio::test]
    async fn an_agent_host_without_an_ssh_alias_is_not_restarted() {
        let (store, id) = agent_down_seed(false);
        store
            .lock()
            .unwrap()
            .conn_ref()
            .execute("UPDATE hosts SET ssh_alias = NULL WHERE alias = 'h1'", [])
            .unwrap();
        let exec = FakeExec::default();
        let row = refused_row(
            &store,
            id,
            apply_with(&store, &exec, id, &test_actor(), 20, false, &|_| Ok(vec![])).await,
        );
        assert!(exec.switches.lock().unwrap().is_empty());
        assert_eq!((row.state.as_str(), row.attempts), ("open", 0));
        assert!(row.last_error.unwrap().contains("no SSH alias"));
    }

    /// r03-6: the host row still says unreachable (it lags by a probe), but
    /// the agent has dialled in again: a restart would drop its calls.
    #[tokio::test]
    async fn an_agent_the_live_registry_holds_is_not_restarted() {
        let (store, id) = agent_down_seed(false);
        let exec = FakeExec {
            connected: true,
            ..Default::default()
        };
        let row = refused_row(
            &store,
            id,
            apply_with(&store, &exec, id, &test_actor(), 20, false, &|_| Ok(vec![])).await,
        );
        assert!(exec.switches.lock().unwrap().is_empty());
        assert_eq!((row.state.as_str(), row.attempts), ("open", 0));
        assert!(row.last_error.unwrap().contains("answers again"));
    }

    // r10-5: refusals in `execute` nothing covered.

    /// The one plan with no host/pane re-check of its own: the guard in
    /// `still_stuck` is all that keeps a recreate off the controller.
    #[tokio::test]
    async fn the_controller_is_never_recreated() {
        let (store, id, _) = stuck_seed("oom", |sid| FixPlan::Recreate { session_id: sid });
        store
            .lock()
            .unwrap()
            .set_controller("h1", "work-1")
            .unwrap();
        let exec = FakeExec::default();
        let row = refused_row(
            &store,
            id,
            apply_with(&store, &exec, id, &test_actor(), 20, false, &still_there).await,
        );
        assert_eq!(exec.recreates.load(Ordering::SeqCst), 0);
        assert_eq!((row.state.as_str(), row.attempts), ("open", 0));
        assert!(row.last_error.unwrap().contains("Control"));
    }

    #[tokio::test]
    async fn a_renamed_session_is_not_switched_onto_another_login() {
        let (store, id, _) = stuck_seed("auth_menu", switch_plan);
        {
            let s = store.lock().unwrap();
            s.rename_session_row("h1", "work-1", "work-2", 15).unwrap();
            s.upsert_session("work-1", "h1", None, None, 0, 0, "running", None)
                .unwrap();
        }
        let exec = FakeExec::default();
        let row = refused_row(
            &store,
            id,
            apply_with(&store, &exec, id, &test_actor(), 20, false, &still_there).await,
        );
        assert!(exec.switches.lock().unwrap().is_empty());
        assert_eq!((row.state.as_str(), row.attempts), ("open", 0));
        assert!(row.last_error.unwrap().contains("not restarted"));
    }

    #[tokio::test]
    async fn an_attached_pane_gets_no_trust_keys() {
        let (store, id, _) = stuck_seed("trust_prompt", press_plan("trust_prompt"));
        let exec = FakeExec {
            attached: true,
            ..Default::default()
        };
        let row = refused_row(
            &store,
            id,
            apply_with(&store, &exec, id, &test_actor(), 20, false, &still_there).await,
        );
        // The trust path was asked (it is what reads the pane and finds
        // someone attached); a bare Enter never was.
        assert_eq!(exec.trusts.load(Ordering::SeqCst), 1);
        assert_eq!(exec.presses.load(Ordering::SeqCst), 0);
        assert_eq!((row.state.as_str(), row.attempts), ("open", 0));
        assert!(row.last_error.unwrap().contains("attached"));
    }

    #[tokio::test]
    async fn a_session_deleted_before_its_fix_gets_nothing() {
        let (store, id, sid) = stuck_seed("reconnect", press_plan("reconnect"));
        store.lock().unwrap().delete_session(sid).unwrap();
        let exec = FakeExec::default();
        let row = refused_row(
            &store,
            id,
            apply_with(&store, &exec, id, &test_actor(), 20, false, &still_there).await,
        );
        assert_eq!(exec.presses.load(Ordering::SeqCst), 0);
        assert_eq!((row.state.as_str(), row.attempts), ("open", 0));
        assert!(row.last_error.unwrap().contains("no session"));
    }

    #[tokio::test]
    async fn binding_the_operator_without_an_owner_fails_and_changes_nothing() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        let id = {
            let s = store.lock().unwrap();
            s.insert_client_token(OPERATOR_CLIENT_NAME, "aa11", "full")
                .unwrap();
            let cx = gather(&s, &[], 10).unwrap();
            let id = sync(&s, &crate::service::autofix::scan_all(&cx), Scope::All, 10)
                .unwrap()
                .opened[0];
            s.conn_ref()
                .execute("UPDATE people SET is_personal_owner = 0", [])
                .unwrap();
            id
        };
        let row = apply_with(
            &store,
            &FakeExec::default(),
            id,
            &test_actor(),
            20,
            false,
            &|_| Ok(vec![]),
        )
        .await
        .unwrap();
        assert_eq!(row.state, "apply_failed");
        assert!(row.last_error.unwrap().contains("no owner"));
        let s = store.lock().unwrap();
        let t = s
            .active_client_tokens()
            .unwrap()
            .into_iter()
            .find(|t| t.name == OPERATOR_CLIENT_NAME)
            .unwrap();
        assert_eq!(t.person_id, None);
    }

    #[tokio::test]
    async fn a_restart_for_a_removed_host_is_refused() {
        let (store, id) = agent_down_seed(false);
        store.lock().unwrap().delete_host("h1").unwrap();
        let exec = FakeExec::default();
        let row = refused_row(
            &store,
            id,
            apply_with(&store, &exec, id, &test_actor(), 20, false, &|_| Ok(vec![])).await,
        );
        assert!(exec.switches.lock().unwrap().is_empty());
        assert_eq!((row.state.as_str(), row.attempts), ("open", 0));
        assert!(row.last_error.unwrap().contains("no host h1"));
    }
}

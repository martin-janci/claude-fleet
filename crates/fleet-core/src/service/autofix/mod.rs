//! Autofix: detect known broken states, explain them in plain language, and
//! offer (or, for safe ones, apply) a fix. Spec:
//! `docs/superpowers/specs/2026-10-17-autofix-design.md`.
//!
//! Detectors are PURE over a [`ScanCx`] the runner gathers under one brief
//! lock. A fix is a [`FixPlan`] the hub wrote itself; `apply::FixExec` runs it.

pub mod api;
pub mod apply;
pub mod host_stale;
pub mod host_unreachable;
pub mod mcp_entry;
pub mod operator_unbound;
pub mod owner;
pub mod stuck;
pub mod sync;
pub mod tick;

use crate::service::health::HostHealthRow;
use crate::service::playbooks::PlaybookConfig;
use crate::store::{ClientTokenRow, HostRow, SessionRow};

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Severity {
    Blocking,
    Degraded,
    Info,
}

impl Severity {
    pub fn as_str(self) -> &'static str {
        match self {
            Severity::Blocking => "blocking",
            Severity::Degraded => "degraded",
            Severity::Info => "info",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Safety {
    Safe,
    /// Also what an unknown value from a newer hub reads as (w29-2): it
    /// waits for a person.
    #[serde(other)]
    NeedsApproval,
}

/// What a fix does, as data the hub wrote. Never built from a caller's input.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FixPlan {
    BindOperator,
    ProvisionContent {
        host: String,
    },
    UpdateAgent {
        host: String,
    },
    /// Rewrite the host's `claude-fleet` entry in `~/.claude.json` with the
    /// hub's URL and the host's own stored token (`merge_mcp_entry`).
    RewriteMcpEntry {
        host: String,
    },
    /// Press Enter in a stuck session's pane, through the playbook
    /// executor (which skips a pane a person is attached to). Refused for
    /// the controller, and when the session no longer shows `stuck_kind`.
    /// For `trust_prompt` it is not a bare Enter (that answers the focused
    /// row, `No, exit` on a current Claude Code): the pane is read and the
    /// yes row chosen (`playbooks::accept_trust_on`).
    PressEnter {
        session_id: i64,
        host: String,
        tmux_name: String,
        stuck_kind: String,
    },
    /// Recreate a session that ran out of memory (the `oom` playbook's
    /// action). Refused for the controller and while a turn is running.
    Recreate {
        session_id: i64,
    },
    /// Resume a session that stopped at Claude Code's sign-in menu under
    /// another login on its host that is signed in (`restart_session {
    /// profile }`, the Switch account button's call). `profile` is a login
    /// profile's name, or `""` for the host's own login. Refused for the
    /// controller, and when the session no longer shows `auth_menu`.
    SwitchLogin {
        session_id: i64,
        host: String,
        tmux_name: String,
        profile: String,
    },
    /// Restart a session whose screen J2 read as stuck and no pane rule
    /// knows, because the decision model said Claude Code crashed or is
    /// wedged (`decide::stuck_triage`, run `run_id`). Always a person's
    /// press. Refused when the session is Control's own, started another
    /// turn (`turn_seq`), is no longer read as stuck, a rule now knows the
    /// screen, or a turn is running. (The model's "press Enter" stays words
    /// on the finding: the screen read hides an unsent draft, r13-1.)
    AiRecreate {
        session_id: i64,
        turn_seq: i64,
        run_id: i64,
    },
    /// Restart the `fleet-agent` service of an agent host whose agent is
    /// not connected, over SSH (`host_unreachable::RESTART_AGENT_SCRIPT`):
    /// the one fix that reaches a host past its own transport. Refused once
    /// the agent is connected again.
    RestartAgent {
        host: String,
    },
    /// A plan this build does not know (a newer hub wrote it). Read so the
    /// finding still lists; applying it is refused.
    #[serde(other)]
    Unknown,
}

/// A step the app takes for a finding that has no fix fleet can run: a
/// login on a host (the `error` card's `login` next step).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ClientAction {
    Login {
        host: String,
    },
    /// A value a newer hub sends that this build does not know (w29-2):
    /// read as this, so the whole answer still decodes.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Fix {
    pub summary: String,
    pub changes: Vec<String>,
    pub safety: Safety,
    pub reversible: bool,
    /// Whether the runner may apply it by itself when `safety` is Safe.
    pub auto: bool,
    pub plan: FixPlan,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FindingBody {
    pub title: String,
    pub explanation: String,
    pub evidence: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<Fix>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<ClientAction>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    /// Detector id, or `<id>.<variant>`.
    pub kind: String,
    /// `token:<name>`, `host:<alias>`, `session:<id>` or `hub`.
    pub subject: String,
    pub host_alias: Option<String>,
    pub severity: Severity,
    pub body: FindingBody,
}

/// Everything a detector may read. Gathered by [`apply::gather`].
#[derive(Debug, Clone, Default)]
pub struct ScanCx {
    pub now: i64,
    pub owner: Option<i64>,
    pub client_tokens: Vec<ClientTokenRow>,
    pub hosts: Vec<HostRow>,
    pub health: Vec<HostHealthRow>,
    /// Every session row (detector 3 reads `stuck_kind`).
    pub sessions: Vec<SessionRow>,
    /// The registered controller `(host, tmux_name)`: never sent keys.
    pub controller: Option<(String, String)>,
    /// Control's own operator session `(host, tmux_name)`
    /// (`operator::operator_ref`): never sent keys, restarted or switched
    /// to another login by a fix either. Its sign-in is
    /// `operator_account`'s: no login switch is offered for it.
    pub operator: Option<(String, String)>,
    pub playbooks: PlaybookConfig,
    /// Detector 3: the decision model's usable answers about sessions J2
    /// read as stuck that no pane rule knows (`decide::stuck_triage`), one
    /// per such session's current turn.
    pub ai_triage: Vec<crate::service::decide::stuck_triage::Triage>,
    /// Detector 2: the hub's MCP URL, `None` when it cannot be read.
    pub mcp_url: Option<String>,
    /// Detector 2: the last probe of each host's global MCP entry.
    pub mcp_probes: Vec<mcp_entry::HostProbe>,
    /// Detectors 2 and 4: `(host, URL)` of fleet's hook block in each
    /// probed host's `~/.claude/settings.json`, when it has one
    /// ([`mcp_entry::hook_urls`]).
    pub hook_urls: Vec<(String, String)>,
    /// Detector 2: `(host, sha256 of its stored token)`.
    pub host_token_shas: Vec<(String, String)>,
    /// Detector 2: revoked client tokens, to name a stale bearer.
    pub revoked_client_tokens: Vec<ClientTokenRow>,
    /// Detector 2: the operator's token hash (`operator.token_sha`).
    pub operator_sha: Option<String>,
    /// Detector 5: `(host, the address the hub signs in to it at)`, from
    /// the hub's ssh config (`apply::host_addresses`); a host it does not
    /// name is reached at its ssh alias.
    pub host_addresses: Vec<(String, String)>,
    /// Detector 5: the hosts the hub's ssh config reaches through a
    /// ProxyJump / ProxyCommand; no VPN hint for those.
    pub proxied_hosts: Vec<String>,
    /// Detector 5: `(host, when this process first saw it fail its probe in
    /// the outage it is in)` (`reconcile::host_down_since`). A host absent
    /// here has not been seen failing by this process yet.
    pub host_down_since: Vec<(String, i64)>,
    /// Detector 3, per session at the sign-in menu: `(session id, accounts
    /// a login switch must not land on)`: the ones its project forbids on
    /// its host and the ones whose daily limit is spent
    /// (`restart_session` refuses both).
    pub barred_accounts: Vec<(i64, Vec<String>)>,
    /// Detector 3: `(account, percent used)` of every account with a
    /// reading at or past `accounts.pause_at`.
    pub over_line_accounts: Vec<(String, f64)>,
}

impl ScanCx {
    /// The other fleet `alias` reports to, as its wiring says: its MCP
    /// entry's URL (`entry_url`) or its hook block's, when either names a
    /// base that is neither this process's own nor loopback
    /// ([`owner::foreign_base`]). An automatic fix never rewrites such a
    /// host; a person may take it over.
    pub fn foreign_owner(&self, alias: &str, entry_url: Option<&str>) -> Option<String> {
        let ours: Vec<&str> = self.mcp_url.as_deref().into_iter().collect();
        let hook = self
            .hook_urls
            .iter()
            .find(|(h, _)| h == alias)
            .map(|(_, u)| u.as_str());
        let entry = entry_url.or_else(|| {
            self.mcp_probes
                .iter()
                .find(|p| p.alias == alias)
                .and_then(|p| match &p.probe {
                    mcp_entry::EntryProbe::Entry { url, .. } => url.as_deref(),
                    _ => None,
                })
        });
        [entry, hook]
            .into_iter()
            .flatten()
            .find(|u| owner::foreign_base(u, &ours))
            .map(str::to_string)
    }
}

pub struct Detector {
    pub id: &'static str,
    pub scan: fn(&ScanCx) -> Vec<Finding>,
}

pub const DETECTORS: &[Detector] = &[
    Detector {
        id: "operator_unbound",
        scan: operator_unbound::scan,
    },
    Detector {
        id: "host",
        scan: host_stale::scan,
    },
    Detector {
        id: "host_mcp_entry",
        scan: mcp_entry::scan,
    },
    Detector {
        id: "stuck",
        scan: stuck::scan,
    },
    Detector {
        id: host_unreachable::KIND,
        scan: host_unreachable::scan,
    },
];

pub fn scan_all(cx: &ScanCx) -> Vec<Finding> {
    DETECTORS.iter().flat_map(|d| (d.scan)(cx)).collect()
}

/// The detector that owns `kind` (`id` or `id.variant`).
pub fn detector_of(kind: &str) -> Option<&'static Detector> {
    DETECTORS
        .iter()
        .find(|d| kind == d.id || kind.strip_prefix(d.id).is_some_and(|r| r.starts_with('.')))
}

/// A token as evidence may name it: its name and a 12-char hash prefix.
pub(crate) fn token_label(name: &str, sha: &str) -> String {
    format!("{name} (sha256 {}…)", &sha[..sha.len().min(12)])
}

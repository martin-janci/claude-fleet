//! `work_admin` (work graph M3.1): add, configure, test and remove trackers.
//!
//! Master-only on the MCP surface, so on a paired desktop every command that
//! reaches here is `LocalOnly` ("configure on the hub", review C17); the hub's
//! operator has `fleet-hub tracker …`, which calls this same tool over
//! loopback. The credential arrives as `secret` (never echoed: the audit
//! summary drops the key, [`WorkAdminArgs`]'s `Debug` masks it) or as a
//! `credential_ref` the hub reads at use.
//!
//! No `.await` holds the store lock: each action reads what it needs, drops
//! the guard, talks to the tracker, then locks again to write.

use super::{needs_credential, provider_for, TrackerError, TrackerNet};
use crate::ipc_error::{codes, lock, IpcError};
use crate::store::{Store, TrackerRow};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::sync::Mutex;

#[derive(Clone, Default, Serialize, Deserialize, rmcp::schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars", rename = "WorkAdminParams")]
pub struct WorkAdminArgs {
    /// list|add|update|set_credential|test|remove|status|list_orgs|add_org|update_org|remove_org|add_rule|remove_rule|assign_host|unassign_host|assign_tracker|assign_client|sweep_now|usage|bucket_create|bucket_update|bucket_close|bucket_delete|bucket_adopt|bucket_unadopt|ticket_prefixes|set_ticket_prefix
    pub action: String,
    /// Tracker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tracker_id: Option<i64>,
    /// jira|github|asana|linear|jira_dc (default: from the URL)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Display name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Site or any ticket URL on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub site_url: Option<String>,
    /// basic|bearer
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_kind: Option<String>,
    /// Account email.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// API token; never returned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
    /// env:NAME|file:/path
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_ref: Option<String>,
    /// direct|via_host:HOST|via_cli:HOST
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    /// Provider settings object.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<serde_json::Value>,
    /// For remove.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirm_nonce: Option<String>,
    /// Org.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub org_id: Option<i64>,
    /// Hex colour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// D7.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolate_sessions: Option<bool>,
    /// Rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_prefix: Option<String>,
    /// Rule or host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_alias: Option<String>,
    /// Rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule_id: Option<i64>,
    /// on|off|inherit
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_tidy: Option<String>,
    /// Org Jev consent: on|off
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jev: Option<String>,
    /// Org reply-text consent (D48, J2): on|off
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jev_reply: Option<String>,
    /// D31: bound clients see unassigned.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound_sees_unassigned: Option<bool>,
    /// usage window, 1-365 (30)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days: Option<i64>,
    /// Bucket.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bucket_id: Option<i64>,
    /// sprint|release
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// Unix; 0 clears.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub starts_at: Option<i64>,
    /// End/target; 0 clears.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ends_at: Option<i64>,
    /// Sprint goal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    /// active|released
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    /// Tag or URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shipped_ref: Option<String>,
    /// Version seen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_version: Option<i64>,
    /// Close: next sprint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carry_to: Option<i64>,
    /// Close: items (all open).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub carry: Option<Vec<i64>>,
    /// Tracker's sprint/version name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    /// Ticket space (set_ticket_prefix).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_id: Option<i64>,
    /// Project (set_ticket_prefix).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<i64>,
    /// Ticket key prefix, e.g. FLT.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
}

impl fmt::Debug for WorkAdminArgs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkAdminArgs")
            .field("action", &self.action)
            .field("tracker_id", &self.tracker_id)
            .field("provider", &self.provider)
            .field("name", &self.name)
            .field("site_url", &self.site_url)
            .field("auth_kind", &self.auth_kind)
            .field("username", &self.username)
            .field(
                "secret",
                &self.secret.as_ref().map(|_| crate::logging::REDACTED),
            )
            .field("credential_ref", &self.credential_ref)
            .field("transport", &self.transport)
            .field("settings", &self.settings)
            .field("org_id", &self.org_id)
            .field("color", &self.color)
            .field("isolate_sessions", &self.isolate_sessions)
            .field("owner", &self.owner)
            .field("repo", &self.repo)
            .field("path_prefix", &self.path_prefix)
            .field("host_alias", &self.host_alias)
            .field("rule_id", &self.rule_id)
            .field("auto_tidy", &self.auto_tidy)
            .field("jev", &self.jev)
            .field("jev_reply", &self.jev_reply)
            .field("bound_sees_unassigned", &self.bound_sees_unassigned)
            .field("days", &self.days)
            .field("bucket_id", &self.bucket_id)
            .field("kind", &self.kind)
            .field("state", &self.state)
            .field("carry_to", &self.carry_to)
            .field("external_id", &self.external_id)
            .field("space_id", &self.space_id)
            .field("project_id", &self.project_id)
            .field("prefix", &self.prefix)
            .finish()
    }
}

impl WorkAdminArgs {
    /// The one-line audit summary: never the secret, not even its length.
    pub fn audit_summary(&self) -> String {
        format!(
            "action={} tracker_id={:?} provider={:?} site_url={:?} auth_kind={:?} \
             credential_ref={:?} transport={:?} settings={} secret={} org_id={:?} \
             rule_id={:?} host_alias={:?} owner={:?} repo={:?} path_prefix={:?} \
             isolate_sessions={:?} auto_tidy={:?} jev={:?} jev_reply={:?} bound_sees_unassigned={:?} days={:?} \
             bucket_id={:?} kind={:?} state={:?} carry_to={:?} external_id={:?} \
             space_id={:?} project_id={:?} prefix={:?}",
            self.action,
            self.tracker_id,
            self.provider,
            self.site_url,
            self.auth_kind,
            self.credential_ref,
            self.transport,
            if self.settings.is_some() {
                "set"
            } else {
                "unset"
            },
            if self.secret.is_some() {
                "set"
            } else {
                "unset"
            },
            self.org_id,
            self.rule_id,
            self.host_alias,
            self.owner,
            self.repo,
            self.path_prefix,
            self.isolate_sessions,
            self.auto_tidy,
            self.jev,
            self.jev_reply,
            self.bound_sees_unassigned,
            self.days,
            self.bucket_id,
            self.kind,
            self.state,
            self.carry_to,
            self.external_id,
            self.space_id,
            self.project_id,
            self.prefix,
        )
    }

    fn tracker(&self) -> Result<i64, IpcError> {
        self.tracker_id.ok_or_else(|| {
            IpcError::new(
                codes::E_INVALID,
                format!("{} needs tracker_id", self.action),
            )
        })
    }
}

/// The `work_admin` actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdminAction {
    List,
    Add,
    Update,
    SetCredential,
    Test,
    Remove,
    /// Work graph M11.4: the sync's per-tracker counters for its last pass
    /// (in memory, reset on restart). On the MCP surface M12.3 adds the
    /// retention status beside them (`service::work::retention::status`).
    Status,
    /// Work graph M5: org administration (`service::orgs::admin`).
    Org(crate::service::orgs::OrgAction),
    /// Work graph M12.3: one retention sweep now.
    SweepNow,
    /// Work graph M13.2: counts of how the work graph is used over `days`
    /// (`service::work::usage`). Read-only.
    Usage,
    /// Sprints and releases (design 2026-09-28 §7,
    /// `service::work::buckets`).
    Bucket(crate::service::work::buckets::BucketAction),
    /// Fleet's ticket keys (`store::ticket_keys`): every space and project
    /// with its prefix. Read-only.
    TicketPrefixes,
    /// Set or rename a space's (or a project's) prefix, Jira-like.
    SetTicketPrefix,
}

impl AdminAction {
    /// The actions on trackers themselves, which the hub owner's trusted
    /// phone may take (`work_admin` from a device); the rest is the
    /// operator's.
    pub fn is_tracker_action(&self) -> bool {
        matches!(
            self,
            Self::List | Self::Add | Self::Update | Self::SetCredential | Self::Test | Self::Remove
        )
    }

    /// Every action name `parse` accepts (aliases aside), for the isolation
    /// matrix and the error sentence.
    pub const NAMES: &'static [&'static str] = &[
        "list",
        "add",
        "update",
        "set_credential",
        "test",
        "remove",
        "status",
        "list_orgs",
        "add_org",
        "update_org",
        "remove_org",
        "add_rule",
        "remove_rule",
        "assign_host",
        "unassign_host",
        "assign_tracker",
        "assign_client",
        "sweep_now",
        "usage",
        "bucket_create",
        "bucket_update",
        "bucket_close",
        "bucket_delete",
        "bucket_adopt",
        "bucket_unadopt",
        "ticket_prefixes",
        "set_ticket_prefix",
    ];

    /// Actions that destroy something and pass the confirmation gate.
    pub fn is_removal(self) -> bool {
        matches!(
            self,
            AdminAction::Remove
                | AdminAction::Org(crate::service::orgs::OrgAction::RemoveOrg)
                | AdminAction::Org(crate::service::orgs::OrgAction::RemoveRule)
                | AdminAction::Bucket(crate::service::work::buckets::BucketAction::Delete)
        )
    }

    pub fn parse(s: &str) -> Result<Self, IpcError> {
        if let Some(o) = crate::service::orgs::OrgAction::parse(s) {
            return Ok(AdminAction::Org(o));
        }
        if let Some(b) = crate::service::work::buckets::BucketAction::parse(s) {
            return Ok(AdminAction::Bucket(b));
        }
        Ok(match s {
            "list" | "list_trackers" => AdminAction::List,
            "add" | "add_tracker" => AdminAction::Add,
            "update" | "update_tracker" => AdminAction::Update,
            "set_credential" => AdminAction::SetCredential,
            "test" => AdminAction::Test,
            "remove" | "remove_tracker" => AdminAction::Remove,
            "status" | "sync_status" => AdminAction::Status,
            "sweep_now" => AdminAction::SweepNow,
            "usage" => AdminAction::Usage,
            "ticket_prefixes" => AdminAction::TicketPrefixes,
            "set_ticket_prefix" => AdminAction::SetTicketPrefix,
            other => {
                return Err(IpcError::new(
                    codes::E_INVALID,
                    format!(
                        "unknown work_admin action {other:?}; one of {}",
                        AdminAction::NAMES.join(", ")
                    ),
                ))
            }
        })
    }
}

/// `test`'s answer: the tracker as it now stands, and what the probe found.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TestReport {
    pub tracker: TrackerRow,
    pub ok: bool,
    #[serde(default)]
    pub error: Option<String>,
    /// The views a sync will run.
    #[serde(default)]
    pub views: Vec<String>,
}

/// The provider a pasted URL names, by its host (M6.6's "paste any ticket
/// URL"): `*.atlassian.net` Jira Cloud, `github.com` GitHub,
/// `app.asana.com` Asana, `linear.app` Linear.
pub fn infer_provider(raw: &str) -> Option<&'static str> {
    let rest = raw.trim().split_once("://")?.1;
    let host = rest
        .split(['/', '?', '#'])
        .next()?
        .rsplit('@')
        .next()?
        .to_ascii_lowercase();
    match host.as_str() {
        h if h.ends_with(".atlassian.net") => Some("jira"),
        "github.com" | "www.github.com" => Some("github"),
        "app.asana.com" => Some("asana"),
        "linear.app" => Some("linear"),
        _ => None,
    }
}

/// A site URL, or any ticket URL on the site ("connect by paste").
pub fn site_from_input(provider: &str, raw: &str) -> Result<String, IpcError> {
    if provider == "jira" {
        if let Some((site, _)) = super::jira::parse_ticket_url(raw) {
            return Ok(site);
        }
    }
    crate::store::normalize_provider_site(provider, raw)
}

/// The name a new tracker gets when none is given.
fn default_name(provider: &str, site: &str) -> String {
    let host_path = site.trim_start_matches("https://");
    match provider {
        "jira" => host_path.trim_end_matches(".atlassian.net").to_string(),
        "github" => match crate::store::github_site(site) {
            Some((None, Some(o))) => format!("{o} (GitHub)"),
            Some((Some(h), Some(o))) => format!("{o} ({h})"),
            Some((Some(h), None)) => format!("GitHub {h}"),
            _ => "GitHub".into(),
        },
        "asana" => "Asana".into(),
        "linear" => host_path
            .strip_prefix("linear.app/")
            .map(|w| format!("{w} (Linear)"))
            .unwrap_or_else(|| "Linear".into()),
        _ => host_path.to_string(),
    }
}

/// What a provider may be reached through: GitHub only through `gh` on a
/// host (fleet never holds a GitHub token); a CLI only where one is known.
fn check_transport(provider: &str, transport: &str) -> Result<(), IpcError> {
    let cli = transport.starts_with("via_cli:");
    match provider {
        "github" if !cli => Err(IpcError::new(
            codes::E_INVALID,
            "GitHub is read through gh on a host with its own login: \
             pass transport via_cli:<host with gh>",
        )),
        "github" => Ok(()),
        p if cli => Err(IpcError::new(
            codes::E_INVALID,
            format!("no trusted CLI is known for {p} trackers; use direct or via_host:<host>"),
        )),
        _ => Ok(()),
    }
}

/// A GitHub tracker's `settings.hostname` held to its site (M11.4): an
/// enterprise site (`https://<host>[/<owner>]`) always has one, whose host
/// part is the site's — the one given, else the one it had (an update that
/// resends `repos` alone keeps it), else the site's host; a github.com site
/// never has one.
fn github_hostname(
    site: &str,
    settings: &mut crate::store::TrackerSettings,
    had: Option<&str>,
) -> Result<(), IpcError> {
    let site_host = crate::store::github_site(site).and_then(|(h, _)| h);
    let hostname = settings
        .hostname
        .clone()
        .or_else(|| had.map(str::to_string));
    settings.hostname =
        match (site_host, hostname) {
            (None, None) => None,
            (None, Some(_)) => return Err(IpcError::new(
                codes::E_INVALID,
                "hostname is for a GitHub Enterprise Server site; a github.com tracker has none",
            )),
            (Some(h), None) => Some(crate::store::validate_ghes_hostname(&h)?),
            (Some(h), Some(given)) => {
                let given = crate::store::validate_ghes_hostname(&given)?;
                if crate::store::ghes_host_part(&given) != h {
                    return Err(IpcError::new(
                        codes::E_INVALID,
                        format!(
                            "hostname {given} is not the site's host {h}; an enterprise tracker's \
                         site is https://<hostname without port>[/<owner>]"
                        ),
                    ));
                }
                Some(given)
            }
        };
    Ok(())
}

/// `settings` as a person sent it → validated for `provider`.
fn parse_settings(
    provider: &str,
    v: &serde_json::Value,
) -> Result<crate::store::TrackerSettings, IpcError> {
    let s: crate::store::TrackerSettings = serde_json::from_value(v.clone())
        .map_err(|e| IpcError::new(codes::E_INVALID, format!("settings: {e}")))?;
    crate::store::validate_tracker_settings(provider, s)
}

/// The non-network actions. `Test` is [`test_tracker`]; `Remove` is here
/// once the caller has passed its confirmation gate.
pub fn admin_sync(
    args: &WorkAdminArgs,
    store: &Mutex<Store>,
) -> Result<serde_json::Value, IpcError> {
    let s = lock(store)?;
    match AdminAction::parse(&args.action)? {
        AdminAction::List => json(&s.list_trackers()?),
        AdminAction::Add => {
            let raw = args
                .site_url
                .as_deref()
                .ok_or_else(|| IpcError::new(codes::E_INVALID, "add needs site_url"))?;
            // An enterprise hostname says GitHub: its URL's host cannot.
            let ghes = args
                .settings
                .as_ref()
                .is_some_and(|v| v.get("hostname").is_some());
            let provider = match args.provider.as_deref() {
                Some(p) => p,
                None if ghes => "github",
                None => infer_provider(raw).unwrap_or("jira"),
            };
            let site = site_from_input(provider, raw)?;
            let transport = args
                .transport
                .as_deref()
                .map(crate::store::validate_tracker_transport)
                .transpose()?;
            check_transport(provider, transport.as_deref().unwrap_or("direct"))?;
            let mut settings = args
                .settings
                .as_ref()
                .map(|v| parse_settings(provider, v))
                .transpose()?;
            if provider == "github" {
                let mut st = settings.take().unwrap_or_default();
                github_hostname(&site, &mut st, None)?;
                settings = (!st.is_default()).then_some(st);
            }
            let name = args
                .name
                .clone()
                .unwrap_or_else(|| default_name(provider, &site));
            let mut row = s.add_tracker(provider, &name, &site)?;
            if let Some(t) = transport {
                row = s.set_tracker_transport(row.id, &t)?;
            }
            if let Some(st) = settings {
                s.set_tracker_settings(row.id, &st)?;
                row = s.require_tracker(row.id)?;
            }
            s.emit_tracker(row.id)?;
            json(&row)
        }
        AdminAction::Update => update_locked(args, &s),
        AdminAction::SetCredential => {
            let id = args.tracker()?;
            let row = s.set_tracker_credential(
                id,
                args.auth_kind.as_deref().unwrap_or("basic"),
                args.username.as_deref(),
                args.secret.as_deref(),
                args.credential_ref.as_deref(),
            )?;
            s.emit_tracker(id)?;
            json(&row)
        }
        AdminAction::Remove => {
            let id = args.tracker()?;
            let removed = s.remove_tracker(id)?;
            if !removed {
                return Err(IpcError::new(
                    codes::E_NOTFOUND,
                    format!("tracker {id} not found"),
                ));
            }
            s.emit_tracker_removed(id);
            json(&serde_json::json!({ "removed": id }))
        }
        AdminAction::Status => {
            let ids: Vec<i64> = s.list_trackers()?.iter().map(|t| t.id).collect();
            drop(s);
            json(&super::sync::metrics_for(&ids))
        }
        AdminAction::Usage => {
            let days = crate::service::work::usage::parse_days(args.days)?;
            json(&crate::service::work::usage::usage(
                &s,
                days,
                crate::service::catalog::now_secs(),
                &super::sync::metrics_for,
            )?)
        }
        AdminAction::Test => Err(IpcError::new(
            codes::E_INTERNAL,
            "test is asynchronous; use test_tracker",
        )),
        AdminAction::TicketPrefixes => json(&s.ticket_prefix_overview()?),
        AdminAction::SetTicketPrefix => {
            let prefix = args
                .prefix
                .as_deref()
                .ok_or_else(|| IpcError::new(codes::E_INVALID, "set_ticket_prefix needs prefix"))?;
            s.set_ticket_prefix(args.space_id, args.project_id, prefix)?;
            json(&s.ticket_prefix_overview()?)
        }
        // One short lock per batch, never this whole function's.
        AdminAction::SweepNow => Err(IpcError::new(
            codes::E_INTERNAL,
            "retention runs outside the admin lock; use service::work::retention",
        )),
        AdminAction::Org(o) => {
            let out = crate::service::orgs::admin(o, args, &s)?;
            if let Some((resource_type, resource_id)) = org_audit_target(o, args) {
                s.record_admin_event_or_log(&crate::store::AdminEvent {
                    actor_person: None,
                    actor_device: None,
                    action: args.action.as_str(),
                    resource_type,
                    resource_id: &resource_id,
                    representation: org_audit_representation(args),
                });
            }
            Ok(out)
        }
        AdminAction::Bucket(b) => crate::service::work::buckets::admin(b, args, &s),
    }
}

/// Which resource a `work_admin` org WRITE is recorded against: the same
/// mapping `org_admin::audited_resource` uses for the same actions, so the
/// two paths to one write log one shape. `None` for a read.
fn org_audit_target(
    action: crate::service::orgs::OrgAction,
    args: &WorkAdminArgs,
) -> Option<(&'static str, String)> {
    use crate::service::orgs::OrgAction;
    let name = args
        .name
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let org = || match args.org_id {
        Some(i) => i.to_string(),
        None => name.clone(),
    };
    Some(match action {
        OrgAction::ListOrgs => return None,
        OrgAction::AddOrg => ("org", name.clone()),
        OrgAction::AddRule => ("org_rule", org()),
        OrgAction::RemoveRule => (
            "org_rule",
            args.rule_id.map(|i| i.to_string()).unwrap_or_default(),
        ),
        // A device, as `org_admin::audited_resource` records a bind.
        OrgAction::AssignClient => ("device", name.clone()),
        OrgAction::UpdateOrg
        | OrgAction::RemoveOrg
        | OrgAction::AssignHost
        | OrgAction::UnassignHost
        | OrgAction::AssignTracker => ("org", org()),
    })
}

/// What an org write says, for the log: only the org actions' own fields.
/// `WorkAdminArgs` also carries a tracker `secret` and `credential_ref`; an
/// allowlist keeps them out whatever `scrub` would later do, and `by` names
/// the path (the master's `work_admin`, not a person).
fn org_audit_representation(args: &WorkAdminArgs) -> serde_json::Value {
    const KEYS: &[&str] = &[
        "action",
        "name",
        "org_id",
        "color",
        "isolate_sessions",
        "owner",
        "repo",
        "path_prefix",
        "host_alias",
        "rule_id",
        "auto_tidy",
        "jev",
        "jev_reply",
        "bound_sees_unassigned",
        "tracker_id",
    ];
    let mut rep = serde_json::to_value(args).unwrap_or_default();
    if let Some(m) = rep.as_object_mut() {
        m.retain(|k, _| KEYS.contains(&k.as_str()));
        m.insert("by".into(), "master".into());
    }
    rep
}

/// `work_admin { action: update }` on a store the caller has locked: the
/// same validation, event and `status_map` follow-up as through
/// [`admin_sync`]. For a caller that must read and write under one lock
/// (`status_map::decide_proposal`: the settings it merges into are the
/// ones it replaces).
pub(crate) fn update_locked(
    args: &WorkAdminArgs,
    s: &Store,
) -> Result<serde_json::Value, IpcError> {
    let id = args.tracker()?;
    let row = s.require_tracker(id)?;
    if args.name.is_none() && args.transport.is_none() && args.settings.is_none() {
        return Err(IpcError::new(
            codes::E_INVALID,
            "update needs name, transport or settings",
        ));
    }
    let mut settings = args
        .settings
        .as_ref()
        .map(|v| parse_settings(&row.provider, v))
        .transpose()?;
    if let (Some(st), "github") = (settings.as_mut(), row.provider.as_str()) {
        github_hostname(&row.site_url, st, row.settings.hostname.as_deref())?;
    }
    if let Some(n) = args.name.as_deref() {
        s.rename_tracker(id, n)?;
    }
    if let Some(t) = args.transport.as_deref() {
        let t = crate::store::validate_tracker_transport(t)?;
        check_transport(&row.provider, &t)?;
        s.set_tracker_transport(id, &t)?;
    }
    let changed_settings = settings.is_some();
    if let Some(st) = settings {
        s.set_tracker_settings(id, &st)?;
    }
    s.emit_tracker(id)?;
    let updated = s.require_tracker(id)?;
    if !row.settings.write_back.pr_remote_link && updated.settings.write_back.pr_remote_link {
        // Turned on: the PRs already open on linked sessions would wait for
        // their signals to change. Never fails the update.
        if let Err(e) = super::write_back::on_enabled(s, id) {
            tracing::debug!(
                tracker_id = id,
                "[write-back] not queued on enable: {}",
                e.message
            );
        }
    }
    // Turned off (review w50-4): what is queued under the setting is given
    // up with the reason, so the task or comment says why, a person can
    // promote again, and nothing is sent months later when it is turned on
    // again. Both writes are visible at the tracker and not idempotent; a
    // PR link is, and `on_enabled` queues those afresh. Never fails the
    // update.
    let (was, now) = (&row.settings.write_back, &updated.settings.write_back);
    for (op, label, off) in [
        (
            crate::store::WRITE_OP_CREATE_ITEM,
            "Create tickets",
            was.create_tickets && !now.create_tickets,
        ),
        (
            crate::store::WRITE_OP_COMMENT,
            "Post comments",
            was.comments && !now.comments,
        ),
    ] {
        if !off {
            continue;
        }
        let why = format!("{label} was turned off for {}", updated.name);
        match s.fail_pending_writes(id, op, &why) {
            Ok(urls) => {
                for url in urls {
                    if let Err(e) = s.emit_comment_write(&url) {
                        tracing::debug!(tracker_id = id, "[write-back] {}", e.message);
                    }
                }
            }
            Err(e) => tracing::debug!(
                tracker_id = id,
                "[write-back] queued writes not given up: {}",
                e.message
            ),
        }
    }
    if changed_settings {
        // J3: a person's section map is the reference the
        // `status_map` proposals are measured against. Never fails
        // the update.
        if let Err(e) = crate::service::decide::status_map::record_followups(
            s,
            &updated,
            crate::store::now_unix(),
        ) {
            tracing::debug!(
                tracker_id = id,
                "[decide] status_map follow-up not recorded: {}",
                e.message
            );
        }
    }
    json(&updated)
}

/// `work_admin { action: test }`: probe the site, store what it learned
/// (instance id, account, key prefixes, sprint projects, views) and the
/// resulting state. The tracker row comes back either way; `ok` says which.
pub async fn test_tracker(
    id: i64,
    store: &Mutex<Store>,
    net: &TrackerNet,
) -> Result<TestReport, IpcError> {
    let (row, cred) = {
        let s = lock(store)?;
        (s.require_tracker(id)?, s.resolve_tracker_credential(id)?)
    };
    let probed = async {
        if cred.is_none() && needs_credential(&row) {
            return Err(TrackerError::Unconfigured);
        }
        let provider = provider_for(&row, cred, net)?;
        let info = provider.probe().await?;
        let views = provider.views(&info.config).await?;
        Ok((info, views))
    }
    .await;
    let s = lock(store)?;
    let report = match probed {
        Ok((info, views)) => {
            let mut changed = s.set_tracker_probe(id, info.instance_id.as_deref(), &info.config)?;
            s.sync_tracker_views(
                id,
                &views
                    .iter()
                    .map(|v| (v.id.clone(), v.label.clone(), v.query.clone()))
                    .collect::<Vec<_>>(),
            )?;
            // A view the sync disabled on a 403 runs again after a person
            // tests the tracker: nothing else ever re-enables it.
            changed |= s.enable_tracker_views(id)?;
            // The tracker answered: a 429 back-off still on the row is over.
            s.set_tracker_not_before(id, None)?;
            changed |= s.set_tracker_state(id, "ok", None)?;
            if changed {
                s.emit_tracker(id)?;
            }
            TestReport {
                tracker: s.require_tracker(id)?,
                ok: true,
                error: None,
                views: views.into_iter().map(|v| v.label).collect(),
            }
        }
        Err(e) => {
            record_failure(&s, id, &e)?;
            TestReport {
                tracker: s.require_tracker(id)?,
                ok: false,
                error: Some(crate::logging::redact(&e.explain()).into_owned()),
                views: Vec::new(),
            }
        }
    };
    Ok(report)
}

/// Store the state a failure leaves the tracker in (and emit on change).
pub(crate) fn record_failure(s: &Store, id: i64, e: &TrackerError) -> Result<(), IpcError> {
    let state = e.state().unwrap_or("ok");
    if s.set_tracker_state(id, state, Some(&e.explain()))? {
        s.emit_tracker(id)?;
    }
    Ok(())
}

fn json<T: Serialize>(v: &T) -> Result<serde_json::Value, IpcError> {
    serde_json::to_value(v).map_err(|e| IpcError::new(codes::E_SERIALIZE, e.to_string()))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::net::https::{FakeTransport, Method, Response};
    use serde_json::json;
    use std::sync::Arc;

    const TOKEN: &str = "ATATT3xFfGF0-admin-test-token-not-real";

    fn args(action: &str) -> WorkAdminArgs {
        WorkAdminArgs {
            action: action.into(),
            ..Default::default()
        }
    }

    /// Every org WRITE through `work_admin` (the master's path, and the one
    /// `fleet-hub org rule|host|tracker` and `client bind` take) records one
    /// admin event; a read records none (TASK-264).
    #[test]
    fn work_admin_org_writes_record_one_admin_event_each() {
        let st = Mutex::new(Store::open_in_memory().unwrap());
        let call = |action: &str, extra: serde_json::Value| {
            let mut v = json!({ "action": action });
            v.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let a: WorkAdminArgs = serde_json::from_value(v).unwrap();
            admin_sync(&a, &st).unwrap()
        };
        let events = || {
            st.lock()
                .unwrap()
                .admin_events(&crate::store::AdminEventQuery {
                    limit: 50,
                    ..Default::default()
                })
                .unwrap()
        };
        call("list_orgs", json!({}));
        assert!(events().is_empty(), "a read records nothing");
        let out = call(
            "add_org",
            json!({
                "name": "acme",
                "secret": "s3cret",
                "credential_ref": "vault:acme",
                "site_url": "https://acme.example",
            }),
        );
        let org = out["id"].as_i64().unwrap();
        let ev = events();
        assert_eq!(ev.len(), 1);
        for key in ["secret", "credential_ref", "site_url"] {
            assert!(ev[0].representation.get(key).is_none(), "{key} leaked");
        }
        assert_eq!(
            (
                ev[0].action.as_str(),
                ev[0].resource_type.as_str(),
                ev[0].resource_id.as_str()
            ),
            ("add_org", "org", "acme")
        );
        assert_eq!((ev[0].actor_person, ev[0].actor_device), (None, None));
        assert_eq!(ev[0].representation["by"], "master");
        st.lock()
            .unwrap()
            .insert_client_token("phone", "h", "full")
            .unwrap();
        call("assign_client", json!({ "name": "phone", "org_id": org }));
        let ev = events();
        assert_eq!(ev.len(), 2);
        assert_eq!(ev[0].action, "assign_client");
        assert_eq!(
            (ev[0].resource_type.as_str(), ev[0].resource_id.as_str()),
            ("device", "phone")
        );
        let rule = call("add_rule", json!({ "org_id": org, "owner": "acme" }));
        let rid = rule["id"].as_i64().unwrap();
        let ev = events();
        assert_eq!(
            (ev[0].action.as_str(), ev[0].resource_type.as_str()),
            ("add_rule", "org_rule")
        );
        assert_eq!(ev[0].resource_id, org.to_string());
        call("remove_rule", json!({ "rule_id": rid }));
        let ev = events();
        assert_eq!(ev.len(), 4);
        assert_eq!(ev[0].resource_id, rid.to_string());
        // A failed write records nothing.
        let bad: WorkAdminArgs =
            serde_json::from_value(json!({ "action": "remove_rule", "rule_id": 9999 })).unwrap();
        assert!(admin_sync(&bad, &st).is_err());
        assert_eq!(events().len(), 4);
    }

    fn fixture(name: &str) -> serde_json::Value {
        let p = format!(
            "{}/src/service/trackers/testdata/jira/{name}",
            env!("CARGO_MANIFEST_DIR")
        );
        serde_json::from_str(&std::fs::read_to_string(p).unwrap()).unwrap()
    }

    fn added() -> (Mutex<Store>, i64) {
        let st = Mutex::new(Store::open_in_memory().unwrap());
        let v = admin_sync(
            &WorkAdminArgs {
                site_url: Some("https://acme.atlassian.net/browse/ABC-1".into()),
                ..args("add")
            },
            &st,
        )
        .unwrap();
        let id = v["id"].as_i64().unwrap();
        admin_sync(
            &WorkAdminArgs {
                tracker_id: Some(id),
                username: Some("dev@example.com".into()),
                secret: Some(TOKEN.into()),
                ..args("set_credential")
            },
            &st,
        )
        .unwrap();
        (st, id)
    }

    #[test]
    fn add_infers_the_site_from_a_ticket_url_and_no_answer_carries_the_secret() {
        let (st, id) = added();
        let listed = admin_sync(&args("list"), &st).unwrap();
        let text = listed.to_string();
        assert!(text.contains("https://acme.atlassian.net"));
        assert!(text.contains("\"name\":\"acme\""));
        assert!(!text.contains(TOKEN), "{text}");
        assert!(text.contains("\"has_credential\":true"));
        let dbg = format!(
            "{:?}",
            WorkAdminArgs {
                secret: Some(TOKEN.into()),
                ..args("set_credential")
            }
        );
        assert!(!dbg.contains(TOKEN), "{dbg}");
        let audit = WorkAdminArgs {
            secret: Some(TOKEN.into()),
            ..args("set_credential")
        }
        .audit_summary();
        assert!(
            !audit.contains(TOKEN) && audit.contains("secret=set"),
            "{audit}"
        );
        // Rename; remove.
        let v = admin_sync(
            &WorkAdminArgs {
                tracker_id: Some(id),
                name: Some("Acme Jira".into()),
                ..args("update")
            },
            &st,
        )
        .unwrap();
        assert_eq!(v["name"], "Acme Jira");
        let v = admin_sync(
            &WorkAdminArgs {
                tracker_id: Some(id),
                ..args("remove")
            },
            &st,
        )
        .unwrap();
        assert_eq!(v["removed"], id);
        assert_eq!(
            admin_sync(
                &WorkAdminArgs {
                    tracker_id: Some(id),
                    ..args("remove")
                },
                &st
            )
            .unwrap_err()
            .code,
            codes::E_NOTFOUND
        );
    }

    /// A host reached through fleet-agent runs curl or gh with the request
    /// on stdin like any SSH host (CF-3: the agent transport pipes stdin),
    /// so `via_host` / `via_cli` on it is accepted at add and update time.
    #[test]
    fn a_host_side_transport_on_a_fleet_agent_host_is_accepted() {
        let (st, id) = added();
        {
            let s = st.lock().unwrap();
            s.upsert_host("agentbox").unwrap();
            s.set_host_transport("agentbox", "agent").unwrap();
        }
        admin_sync(
            &WorkAdminArgs {
                site_url: Some("https://beta.atlassian.net".into()),
                transport: Some("via_host:agentbox".into()),
                ..args("add")
            },
            &st,
        )
        .expect("add on an agent host");
        assert_eq!(
            admin_sync(&args("list"), &st)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let v = admin_sync(
            &WorkAdminArgs {
                tracker_id: Some(id),
                transport: Some("via_host:agentbox".into()),
                ..args("update")
            },
            &st,
        )
        .expect("update to an agent host");
        assert_eq!(v["transport"], "via_host:agentbox");
        assert_eq!(
            st.lock().unwrap().require_tracker(id).unwrap().transport,
            "via_host:agentbox"
        );
    }

    /// The other direction holds too: a host a tracker already runs curl
    /// or gh on may be switched to fleet-agent — `add_host` re-adding it
    /// with `transport: agent` writes the row, and the tracker keeps its
    /// transport.
    #[tokio::test]
    async fn switching_a_tracker_host_to_fleet_agent_is_accepted() {
        use crate::service::hosts::{add_host, AddHostArgs};
        let (st, id) = added();
        st.lock().unwrap().upsert_host("sshbox").unwrap();
        admin_sync(
            &WorkAdminArgs {
                tracker_id: Some(id),
                transport: Some("via_host:sshbox".into()),
                ..args("update")
            },
            &st,
        )
        .unwrap();
        let fake = crate::ssh_fake::FakeSsh::new();
        add_host(
            AddHostArgs {
                alias: "sshbox".into(),
                ssh_alias: "sshbox".into(),
                transport: Some("agent".into()),
            },
            &st,
            &fake,
        )
        .await
        .expect("a tracker host may become an agent host");
        let s = st.lock().unwrap();
        let host = s
            .list_hosts()
            .unwrap()
            .into_iter()
            .find(|h| h.alias == "sshbox")
            .unwrap();
        assert_eq!(host.transport, "agent");
        assert_eq!(s.require_tracker(id).unwrap().transport, "via_host:sshbox");
    }

    #[test]
    fn the_site_fence_holds_on_add() {
        let st = Mutex::new(Store::open_in_memory().unwrap());
        for url in [
            "https://intranet.corp/browse/ABC-1",
            "http://acme.atlassian.net",
            "https://169.254.169.254/latest/meta-data",
        ] {
            let e = admin_sync(
                &WorkAdminArgs {
                    site_url: Some(url.into()),
                    ..args("add")
                },
                &st,
            )
            .unwrap_err();
            assert_eq!(e.code, codes::E_INVALID, "{url}");
        }
        assert_eq!(
            admin_sync(&args("nope"), &st).unwrap_err().code,
            codes::E_INVALID
        );
    }

    /// One successful Jira Cloud probe: identity, tenant, projects, fields,
    /// sprint check, favourite filters.
    pub(crate) fn probe_ok(f: &FakeTransport) {
        f.once(
            Method::Get,
            "/myself",
            Ok(Response::json(200, &fixture("myself.json"))),
        )
        .once(
            Method::Get,
            "/_edge/tenant_info",
            Ok(Response::json(200, &fixture("tenant_info.json"))),
        )
        .once(
            Method::Get,
            "startAt=0",
            Ok(Response::json(200, &fixture("project_search_p2.json"))),
        )
        .once(
            Method::Get,
            "/rest/api/3/field",
            Ok(Response::json(200, &fixture("fields.json"))),
        )
        .once(
            Method::Post,
            "/search/jql",
            Ok(Response::json(200, &json!({"issues": [], "isLast": true}))),
        )
        .once(
            Method::Get,
            "/filter/favourite",
            Ok(Response::json(200, &fixture("filter_favourite.json"))),
        );
    }

    #[tokio::test]
    async fn test_stores_the_probe_and_views_and_marks_the_tracker_ok() {
        let (st, id) = added();
        let f = FakeTransport::new();
        probe_ok(&f);
        let r = test_tracker(id, &st, &TrackerNet::fake(Arc::new(f.clone())))
            .await
            .unwrap();
        assert!(r.ok, "{:?}", r.error);
        assert_eq!(r.tracker.state, "ok");
        assert_eq!(r.tracker.config.key_prefixes, vec!["TEAM"]);
        assert_eq!(
            r.views,
            vec!["My work", "Recent", "Team bugs", "Release blockers"],
            "no project has an open sprint: no sprint view"
        );
        assert_eq!(st.lock().unwrap().list_tracker_views(id).unwrap().len(), 4);
    }

    /// A view the sync disabled on a 403 is not disabled for good: a
    /// successful test enables it again (a failed one leaves it alone).
    #[tokio::test]
    async fn a_successful_test_enables_the_views_a_403_disabled() {
        let (st, id) = added();
        {
            let s = st.lock().unwrap();
            s.sync_tracker_views(
                id,
                &[
                    ("mine".into(), "My work".into(), "assignee = me".into()),
                    ("filter:9".into(), "Secret".into(), "filter = 9".into()),
                ],
            )
            .unwrap();
            assert!(s.set_tracker_view_enabled(id, "mine", false).unwrap());
        }
        let disabled = |st: &Mutex<Store>| -> Vec<String> {
            st.lock()
                .unwrap()
                .list_tracker_views(id)
                .unwrap()
                .into_iter()
                .filter(|v| !v.enabled)
                .map(|v| v.view_id)
                .collect()
        };
        let f = FakeTransport::new();
        f.once(Method::Get, "/myself", Ok(Response::new(401, "")));
        let r = test_tracker(id, &st, &TrackerNet::fake(Arc::new(f)))
            .await
            .unwrap();
        assert!(!r.ok);
        assert_eq!(disabled(&st), vec!["mine"], "a failed test changes nothing");
        let f = FakeTransport::new();
        probe_ok(&f);
        let r = test_tracker(id, &st, &TrackerNet::fake(Arc::new(f)))
            .await
            .unwrap();
        assert!(r.ok, "{:?}", r.error);
        let views = st.lock().unwrap().list_tracker_views(id).unwrap();
        assert!(
            views.iter().any(|v| v.view_id == "mine" && v.enabled),
            "{views:?}"
        );
        assert!(disabled(&st).is_empty(), "every view runs again");
    }

    #[tokio::test]
    async fn a_failed_test_records_the_state_and_a_redacted_reason() {
        let (st, id) = added();
        let f = FakeTransport::new();
        f.once(Method::Get, "/myself", Ok(Response::new(401, "")));
        let r = test_tracker(id, &st, &TrackerNet::fake(Arc::new(f)))
            .await
            .unwrap();
        assert!(!r.ok);
        assert_eq!(r.tracker.state, "auth_failed");
        let err = r.error.unwrap();
        assert!(err.contains("expire"), "{err}");
        assert!(!serde_json::to_string(&r.tracker).unwrap().contains(TOKEN));
    }
}

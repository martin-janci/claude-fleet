//! The login Control runs under, chosen by hand (Martin, 2026-12-12:
//! "I want to choose by hand where the fleet operator signs in, or which
//! account").
//!
//! By default fleet chooses ([`operator_account`]): a Control born on a
//! host takes the best signed-in login with headroom there, and one whose
//! account runs out is resumed under another. A person can instead pin a
//! host and a login ([`SETTING_OPERATOR_LOGIN`]):
//!
//! * **Choosing** one ([`set`]) restarts Control under it at once: on its
//!   own host by `restart_session { profile }`, which resumes the same
//!   conversation; on another host by the operator move. Control gets a
//!   `[fleet]` note saying where it now runs. The choice is stored once
//!   that worked: a restart or move that fails leaves the previous one.
//! * **Births** (a press of the panel, `auto_restore`) land on the pinned
//!   host under the pinned login while that host can take Control; when it
//!   cannot, fleet's own choice stands in, so a pin never leaves the fleet
//!   without Control.
//! * **At its limit** a Control that runs on the pinned login stays where
//!   it is: the automatic switch (`control.switch_at_limit`) only moves a
//!   Control fleet placed, which includes one born elsewhere because the
//!   pinned host or login could not take it.
//!   The panel says "Paused · limit" as before; choosing another login, or
//!   Automatic, is the way on.
//! * **Automatic** ([`clear`]) removes the pin and moves nothing: fleet's
//!   choice applies from the next birth or switch.
//!
//! [`operator_account`]: crate::service::operator_account

use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::ipc_error::{codes, lock, IpcError};
use crate::service::operator_account::{OperatorAccount, SwitchExec};
use crate::service::placement::{Candidate, Excluded, Want};
use crate::store::Store;

/// `settings` key holding the pinned login as JSON (`{"host_alias": "mac",
/// "profile": "work"}`, `profile` `null` for the host's own). Unset = fleet
/// chooses. Internal state written only by [`set`] / [`clear`], never
/// registered as a setting.
pub const SETTING_OPERATOR_LOGIN: &str = "operator.login";

/// A host and a login on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, rmcp::schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars")]
pub struct PinnedLogin {
    pub host_alias: String,
    /// The login profile; `null` = the host's own login.
    #[serde(default)]
    pub profile: Option<String>,
}

/// The pinned login, if a person chose one. A value that does not parse
/// reads as none: fleet chooses.
pub fn pinned(s: &Store) -> Option<PinnedLogin> {
    let raw = s.get_setting(SETTING_OPERATOR_LOGIN).ok().flatten()?;
    serde_json::from_str::<PinnedLogin>(&raw)
        .ok()
        .filter(|p| !p.host_alias.trim().is_empty())
}

/// Drop the pin when it names `host` and, with `profile` given, that login
/// on it (`Some(None)` = the host's own): a removed host or login, or a
/// host given to an org, is no choice to keep (reviews w12-3, w21, w26
/// leftovers). Births already step past such a pin; this keeps the clients
/// from showing it as the person's choice. Best effort.
pub(crate) fn forget_pin_on(s: &Store, host: &str, profile: Option<Option<&str>>) {
    let Some(pin) = pinned(s) else { return };
    let named = pin.host_alias == host && profile.is_none_or(|p| pin.profile.as_deref() == p);
    if named {
        if let Err(e) = s.delete_setting(SETTING_OPERATOR_LOGIN) {
            tracing::warn!(host, error = %e, "[operator-login] the pin was not cleared");
        }
    }
}

/// A merge folded `from` into `into` (the same machine, the same login
/// profiles): a pin on `from` names `into` now, unless `into` is in an org
/// after the merge, where Control does not run and the pin goes (review
/// w41-4). Best effort.
pub(crate) fn rehome_pin(s: &Store, from: &str, into: &str) {
    let Some(mut pin) = pinned(s) else { return };
    if pin.host_alias == from {
        pin.host_alias = into.to_string();
        let stored = serde_json::to_string(&pin)
            .map_err(|e| e.to_string())
            .and_then(|v| {
                s.set_setting(SETTING_OPERATOR_LOGIN, &v)
                    .map_err(|e| e.to_string())
            });
        if let Err(e) = stored {
            tracing::warn!(from, into, error = %e, "[operator-login] the pin did not follow the merge");
        }
    }
    let in_org = s
        .get_host_row(into)
        .ok()
        .flatten()
        .is_some_and(|h| h.org_id.is_some());
    if in_org {
        forget_pin_on(s, into, None);
    }
}

/// What the clients show: the choice, where Control runs now, and the
/// logins it could run under.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OperatorLoginView {
    /// The login a person chose; `null` = Automatic (fleet chooses).
    pub pinned: Option<PinnedLogin>,
    /// Where Control runs now; `null` without a session.
    pub current: Option<OperatorAccount>,
    /// Logins Control can be moved to, best first (`suggest_placement`'s
    /// ranking, on hosts Control may live on).
    pub choices: Vec<Candidate>,
    /// Logins it cannot take now, and why (at the limit, signed out,
    /// forbidden for Control's project, host down).
    pub unavailable: Vec<Excluded>,
    /// Whether this caller may `set` / `auto`. The MCP tool fills it in per
    /// caller (Control itself and a device that is not the fleet admin's
    /// read only); a hub that predates the field means yes.
    #[serde(default = "yes")]
    pub can_choose: bool,
}

fn yes() -> bool {
    true
}

/// The clients' tool's arguments.
#[derive(Debug, Clone, Serialize, Deserialize, rmcp::schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars", rename = "OperatorLoginParams")]
pub struct OperatorLoginArgs {
    /// list (the choice and the logins), set (pin host_alias + profile and
    /// restart Control under it) or auto (fleet chooses again).
    pub action: String,
    /// set: the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_alias: Option<String>,
    /// set: the login profile; empty or absent = the host's own login.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
}

/// PURE: whether Control may be homed on `alias` by a person's choice: a
/// host it could be born on (`operator::home_usable`) that belongs to no
/// org (its token is fleet-wide), or `local`.
pub(crate) fn may_home(hosts: &[crate::store::HostRow], alias: &str, local_enabled: bool) -> bool {
    let row = hosts.iter().find(|h| h.alias == alias);
    crate::service::operator::home_usable(row, alias, local_enabled)
        && row.is_none_or(|h| h.org_id.is_none())
}

/// [`list`] with `local_enabled` injected.
pub(crate) fn list_with(
    s: &Store,
    local_enabled: bool,
    now: i64,
) -> Result<OperatorLoginView, IpcError> {
    let row = crate::service::operator::operator_ref(s)
        .and_then(|r| s.get_session(&r.tmux_name, &r.host_alias).ok().flatten());
    let current = row
        .as_ref()
        .and_then(|r| crate::service::operator_account::account_of(s, r, now));
    let want = Want {
        model: row
            .as_ref()
            .and_then(|r| s.session_launch(r.id).ok())
            .and_then(|(m, _, _)| m),
        // Control needs no checkout: a host it never ran on is a choice
        // too (reviews w12-1, w16-1).
        any_repo: true,
        ..Default::default()
    };
    let placement = crate::service::placement::suggest_with(
        s,
        crate::service::operator_account::operator_project_id(s, row.as_ref()),
        &want,
        local_enabled,
        now,
    )?;
    let hosts = s
        .list_hosts()
        .map_err(|e| IpcError::new(codes::E_SQLITE, format!("list hosts: {e}")))?;
    let (choices, mut away): (Vec<Candidate>, Vec<Candidate>) = placement
        .candidates
        .into_iter()
        .partition(|c| may_home(&hosts, &c.host_alias, local_enabled));
    let mut unavailable = placement.excluded;
    unavailable.extend(away.drain(..).map(|c| Excluded {
        why: "Control does not run on a host that belongs to an org".into(),
        host_alias: c.host_alias,
        profile: c.profile,
        host: false,
    }));
    Ok(OperatorLoginView {
        pinned: pinned(s),
        current,
        choices,
        unavailable,
        can_choose: true,
    })
}

/// `operator_login list`.
pub fn list(store: &Mutex<Store>) -> Result<OperatorLoginView, IpcError> {
    let s = lock(store)?;
    list_with(
        &s,
        crate::service::hub::local_host_enabled(),
        crate::store::now_unix(),
    )
}

/// `operator_login auto`: fleet chooses again. Nothing is restarted.
/// Under [`serial`], so an Automatic pressed while a chosen login is being
/// applied is the last word, not overwritten when that one stores its pin
/// (reviews w21-5, w26-3).
pub async fn clear(store: &Mutex<Store>) -> Result<OperatorLoginView, IpcError> {
    let _serial = serial().lock().await;
    {
        let s = lock(store)?;
        s.delete_setting(SETTING_OPERATOR_LOGIN)
            .map_err(|e| IpcError::new(codes::E_SQLITE, format!("clear Control's login: {e}")))?;
    }
    list(store)
}

/// PURE: the note Control gets after a person moved it.
pub fn moved_note(host: &str, profile: Option<&str>, moved_host: bool) -> String {
    let login = match profile {
        Some(p) => format!("login profile {p}"),
        None => "the host's own login".to_string(),
    };
    if moved_host {
        format!(
            "[fleet] The person chose where you run: you were started again on {host} under \
             {login}. Your earlier conversation stays on the host you left. Check what you \
             were following (fleet_status, your missions), then carry on."
        )
    } else {
        format!(
            "[fleet] The person chose where you run: you were resumed on {host} under {login}. \
             It is the same conversation: carry on."
        )
    }
}

/// What [`set`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Applied {
    /// Control already ran there, or has no session yet (its next birth
    /// lands there).
    Stored,
    /// Restarted under the login on its own host.
    Restarted,
    /// Started on the chosen host, leaving the old one.
    Moved,
}

/// Serialises a person's choice with the automatic switch
/// (`operator_account::run_with`) and with a second choice: both restart
/// Control across awaits, and interleaved the pin would name one login
/// while Control ran under another (review w01-5). Its own lock, not the
/// birth lock: the move re-enters `ensure_operator_with`, which takes that.
pub(crate) fn serial() -> &'static tokio::sync::Mutex<()> {
    static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    &LOCK
}

/// `operator_login set` with the side effects injected: validate the
/// choice, restart or move a live Control onto it, and store it once
/// Control is there. A restart or move that fails leaves the previous
/// choice in place (reviews w01-3, w12-3): the restart and the move name
/// the login themselves, so nothing needs the pin before they are done.
pub async fn set_with(
    store: &Mutex<Store>,
    exec: &dyn SwitchExec,
    host_alias: &str,
    profile: Option<&str>,
    local_enabled: bool,
    now: i64,
) -> Result<Applied, IpcError> {
    let host_alias = host_alias.trim();
    crate::validate::host_alias_syntax(host_alias)?;
    let profile = profile.map(str::trim).filter(|p| !p.is_empty());
    if let Some(p) = profile {
        crate::validate::claude_profile(p)?;
    }
    let pin = PinnedLogin {
        host_alias: host_alias.to_string(),
        profile: profile.map(str::to_string),
    };
    let _serial = serial().lock().await;
    // A birth in flight (a person pressed Start on a killed Control) has
    // chosen its host already: wait for it, so `live` below is that
    // Control and not the killed row (review w26-1).
    crate::service::operator::wait_for_birth(store).await?;
    let keep = || -> Result<(), IpcError> {
        lock(store)?
            .set_setting(
                SETTING_OPERATOR_LOGIN,
                &serde_json::to_string(&pin).map_err(|e| {
                    IpcError::new(codes::E_INTERNAL, format!("Control's login: {e}"))
                })?,
            )
            .map_err(|e| IpcError::new(codes::E_SQLITE, format!("store Control's login: {e}")))
    };
    // Where Control runs now: its row's host, tmux name and login.
    let live = {
        let s = lock(store)?;
        let hosts = s
            .list_hosts()
            .map_err(|e| IpcError::new(codes::E_SQLITE, format!("list hosts: {e}")))?;
        if !may_home(&hosts, host_alias, local_enabled) {
            return Err(IpcError::new(
                codes::E_INVALID_STATE,
                format!(
                    "Control cannot run on {host_alias}: the host must be reachable and \
                     belong to no org"
                ),
            ));
        }
        // The login must be one Control could start under now: signed in,
        // with headroom, not forbidden for Control's project.
        let view = list_with(&s, local_enabled, now)?;
        let offered = view
            .choices
            .iter()
            .any(|c| c.host_alias == pin.host_alias && c.profile == pin.profile);
        if !offered {
            let why = view
                .unavailable
                .iter()
                .find(|x| x.host_alias == pin.host_alias && (x.host || x.profile == pin.profile))
                .map(|x| x.why.clone())
                .unwrap_or_else(|| "it is not signed in there".to_string());
            let login = profile.map_or("its own login".to_string(), |p| format!("login {p}"));
            return Err(IpcError::new(
                codes::E_INVALID_STATE,
                format!("Control cannot run on {host_alias} under {login}: {why}"),
            ));
        }
        crate::service::operator::operator_ref(&s)
            .and_then(|r| s.get_session(&r.tmux_name, &r.host_alias).ok().flatten())
            // A Control a person killed is not restarted on another login
            // (`restart_session` refuses): the choice is stored and its
            // next birth lands there. A kill is a ghost row with the
            // reason, never a status (review w01-7).
            .filter(|row| !(row.status == "ghost" && row.lost_reason.as_deref() == Some("killed")))
            .map(|row| {
                let current = s.session_launch(row.id).ok().and_then(|(_, _, p)| p);
                (row, current)
            })
    };
    let Some((row, current)) = live else {
        keep()?;
        return Ok(Applied::Stored);
    };
    let same_host = row.host_alias == pin.host_alias;
    if same_host && current == pin.profile && row.lost_at.is_none() {
        keep()?;
        return Ok(Applied::Stored);
    }
    let (id, applied) = if same_host {
        let id = exec
            .restart(
                &row.host_alias,
                &row.tmux_name,
                pin.profile.as_deref().unwrap_or(""),
            )
            .await?;
        (id, Applied::Restarted)
    } else {
        let moved = exec
            .move_to(&pin.host_alias, pin.profile.as_deref(), &row.host_alias)
            .await?;
        // The birth falls back to another home when the chosen one stopped
        // being usable between the check above and the start: say where
        // Control went rather than that it is on the chosen host, and keep
        // the previous choice (review w01-7).
        if moved.host_alias != pin.host_alias {
            return Err(IpcError::new(
                codes::E_INVALID_STATE,
                format!(
                    "Control could not be started on {}: it runs on {} now. Choose again once {} answers",
                    pin.host_alias, moved.host_alias, pin.host_alias
                ),
            ));
        }
        (moved.id, Applied::Moved)
    };
    keep()?;
    // On the timeline as a switch that went through, which is also what
    // starts the automatic switch's backoff over (review w01-6).
    {
        let detail = serde_json::json!({
            "operator": true,
            "by": "person",
            "to_host": pin.host_alias,
            "profile": pin.profile,
            "moved": applied == Applied::Moved,
        })
        .to_string();
        // The row Control runs in now: its own after a restart, the new
        // one after a move.
        let sid = if applied == Applied::Moved {
            id
        } else {
            row.id
        };
        let _ = lock(store)?.insert_session_event(
            sid,
            crate::service::account_switch::EVENT_SWITCHED,
            Some(&detail),
        );
    }
    let note = moved_note(
        &pin.host_alias,
        pin.profile.as_deref(),
        applied == Applied::Moved,
    );
    if let Err(e) = exec.queue_note(id, note).await {
        tracing::warn!(error = %e.message, "[operator-login] note not queued");
    }
    tracing::info!(host = %pin.host_alias, "[operator-login] Control moved to the login a person chose");
    Ok(applied)
}

/// `operator_login`: list, set or auto.
pub async fn act(
    store: &Arc<Mutex<Store>>,
    ssh: &Arc<crate::ssh::SshClient>,
    args: &OperatorLoginArgs,
) -> Result<OperatorLoginView, IpcError> {
    match args.action.as_str() {
        "list" => list(store),
        "auto" => clear(store).await,
        "set" => {
            let Some(host) = args.host_alias.as_deref() else {
                return Err(IpcError::new(codes::E_VALIDATE, "set needs host_alias"));
            };
            let exec = crate::service::operator_account::RealSwitchExec {
                store: Arc::clone(store),
                ssh: Arc::clone(ssh),
            };
            set_with(
                store,
                &exec,
                host,
                args.profile.as_deref(),
                crate::service::hub::local_host_enabled(),
                crate::store::now_unix(),
            )
            .await?;
            list(store)
        }
        other => Err(IpcError::new(
            codes::E_VALIDATE,
            format!("unknown action {other:?}: list, set or auto"),
        )),
    }
}

#[cfg(test)]
#[path = "operator_login_tests.rs"]
mod tests;

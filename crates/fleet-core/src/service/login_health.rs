//! Login health (Control review F6): which Claude logins on which hosts are
//! signed out, kept on the host row (`hosts.signed_out_logins`, migration
//! 197) so placement leaves them out, Control's chat shows one card per
//! login and the operator feed tells Control once.
//!
//! **Where the facts come from.** Fleet holds no token and cannot ask a
//! login whether it is signed in without using it, so it records what it
//! sees:
//! * the usage poll (`account_usage_poll::fetch_and_emit`): every source it
//!   tried for an account says either "login expired" / "token rejected"
//!   (signed out) or answered (signed in). [`observations_from_usage`]
//!   reads them off the snapshot.
//! * a headless `claude -p` run refused for want of a login
//!   (`claude_print::signed_out_error`, the planner's "Login expired · Run
//!   /login"): [`note_signed_out`] queues it and the next poll pass records
//!   it ([`drain_noted`]).
//!
//! A usage poll stops at the first source that answers, so a signed-out
//! login ranked after a working one is not looked at again by itself:
//! [`recheck_due`] names one such login per pass, at most every
//! [`RECHECK_EVERY_SECS`], and the poll asks that login alone.
//!
//! **What it never does.** Sign anything in: only a person can, with
//! [`login_command`] on that host.

use std::sync::Mutex;

use crate::ipc_error::IpcError;
use crate::service::account_usage::{parse_source, AccountUsageSnapshot, UsageOutcomeKind};
use crate::store::{HostRow, SignedOutLogin, Store};

/// A signed-out login is looked at again at most this often.
pub const RECHECK_EVERY_SECS: i64 = 3600;
/// Signed-out notes from headless runs kept for the next pass, at most.
const NOTED_MAX: usize = 64;

/// One look at one login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub host_alias: String,
    /// `None` = the host's own login.
    pub profile: Option<String>,
    pub signed_out: bool,
}

/// The note text the usage fetch writes for a source whose login is gone
/// (`UsageOutcomeKind::describe` of `LoginExpired` / `TokenRejected`).
const SIGNED_OUT_NOTES: [&str; 2] = ["login expired", "token rejected"];

/// PURE: what one usage snapshot says about its sources' logins. Every
/// source the fetch skipped is noted `"<source>: <why>"` in `detail`; a
/// "login expired" or "token rejected" there is signed out. The source that
/// answered (`Ok`, or rate limited: the token was accepted) is signed in.
pub fn observations_from_usage(snap: &AccountUsageSnapshot) -> Vec<Observation> {
    let mut out = Vec::new();
    let mut push = |label: &str, signed_out: bool| {
        let (alias, profile) = parse_source(label.trim());
        if alias.is_empty() {
            return;
        }
        let o = Observation {
            host_alias: alias.to_string(),
            profile: profile.map(str::to_string),
            signed_out,
        };
        if !out.contains(&o) {
            out.push(o);
        }
    };
    for note in snap.detail.as_deref().unwrap_or("").split("; ") {
        if let Some((label, why)) = note.rsplit_once(": ") {
            if SIGNED_OUT_NOTES.contains(&why.trim()) {
                push(label, true);
            }
        }
    }
    // A poll where every source failed signs nobody in: its notes already
    // name each source whose login is gone.
    if matches!(
        snap.status,
        UsageOutcomeKind::Ok | UsageOutcomeKind::RateLimited
    ) {
        if let Some(src) = snap.source_host.as_deref() {
            push(src, false);
        }
    }
    out
}

/// PURE: the host's signed-out list after `obs` (this host's only) at
/// `now`: a login seen signed out joins (since now) or stays (since kept,
/// `checked_at` now); one seen signed in leaves.
pub fn apply(current: &[SignedOutLogin], obs: &[Observation], now: i64) -> Vec<SignedOutLogin> {
    let mut out: Vec<SignedOutLogin> = current.to_vec();
    for o in obs {
        let at = out.iter().position(|l| l.profile == o.profile);
        match (o.signed_out, at) {
            (true, Some(i)) => out[i].checked_at = now,
            (true, None) => out.push(SignedOutLogin {
                profile: o.profile.clone(),
                since: now,
                checked_at: now,
            }),
            (false, Some(i)) => {
                out.remove(i);
            }
            (false, None) => {}
        }
    }
    out
}

/// PURE: whether the login `profile` (`None` = the host's own) on `host`
/// is known to be signed out.
pub fn is_signed_out(host: &HostRow, profile: Option<&str>) -> bool {
    host.signed_out_logins
        .iter()
        .any(|l| l.profile.as_deref() == profile)
}

/// PURE: the login a plain restart of a session on `profile` moves to by
/// itself, when fleet knows `profile` is signed out on `host`: another login
/// there, not known signed out, signed in to the session's own `account`
/// (the login's account when the row has none), a setup token before a
/// `/login`, the host's order among equals. `Some(None)` is the host's own
/// login. Another account is never picked: who pays would change, which is
/// a person's call (autofix offers it, `autofix::stuck`).
pub fn signed_in_stand_in(
    host: &HostRow,
    profile: Option<&str>,
    account: Option<&str>,
) -> Option<Option<String>> {
    if !is_signed_out(host, profile) {
        return None;
    }
    let account = account.or(match profile {
        None => host.account_uuid.as_deref(),
        Some(p) => host
            .claude_profiles
            .iter()
            .flatten()
            .find(|x| x.name == p)
            .and_then(|x| x.account_uuid.as_deref()),
    })?;
    crate::service::account_limits::host_logins(host, &[], 0)
        .into_iter()
        .filter(|l| l.profile.as_deref() != profile && !l.signed_out && l.account_uuid == account)
        .min_by_key(|l| !is_setup_token(host, l.profile.as_deref()))
        .map(|l| l.profile)
}

/// Why the login `profile` on `host` cannot take automation's run (a
/// routine, a mission step), when fleet knows it
/// is signed out (`hosts.signed_out_logins`): "the login … is signed out
/// since Aug 9 · ssh … claude /login".
pub fn signed_out_reason(
    s: &crate::store::Store,
    host: &str,
    profile: Option<&str>,
) -> Result<Option<String>, crate::ipc_error::IpcError> {
    let Some(row) = s.get_host_row(host)? else {
        return Ok(None);
    };
    let token = is_setup_token(&row, profile);
    Ok(row
        .signed_out_logins
        .iter()
        .find(|l| l.profile.as_deref() == profile)
        .map(|l| {
            let who = match profile {
                Some(p) => format!("profile {p} on {host}"),
                None => format!("{host}'s own login"),
            };
            format!(
                "{who} is signed out since {} · {}",
                day_label(l.since),
                relogin_command(host, profile, token)
            )
        }))
}

/// PURE: whether the login `profile` on `h` holds a setup token fleet
/// wrote (`service::add_account`) rather than a `/login`. The host's own
/// login (`None`) never does.
pub fn is_setup_token(h: &HostRow, profile: Option<&str>) -> bool {
    let Some(p) = profile else {
        return false;
    };
    h.claude_profiles.iter().flatten().any(|x| {
        x.name == p
            && x.credential.as_deref() == Some(crate::service::add_account::SETUP_TOKEN_CREDENTIAL)
    })
}

/// PURE: whether the login `profile` on `h` is a setup token or an API key:
/// a credential fleet exports into the pane when it starts, so a running
/// `claude` keeps the one it was started with.
pub fn exports_credential(h: &HostRow, profile: Option<&str>) -> bool {
    let Some(p) = profile else {
        return false;
    };
    h.claude_profiles.iter().flatten().any(|x| {
        x.name == p
            && (x.credential.as_deref()
                == Some(crate::service::add_account::SETUP_TOKEN_CREDENTIAL)
                || x.account_uuid
                    .as_deref()
                    .is_some_and(crate::service::add_account::is_api_key_account))
    })
}

/// PURE: what a person types to sign the login in again.
pub fn login_command(host_alias: &str, profile: Option<&str>) -> String {
    match profile {
        Some(p) => {
            format!("ssh {host_alias} then CLAUDE_CONFIG_DIR=~/.claude-profiles/{p} claude /login")
        }
        None => format!("ssh {host_alias} then claude /login"),
    }
}

/// PURE: [`login_command`], or for a setup-token profile (`token`) the way
/// to renew it: `/login` does not touch the token fleet exports, so a new
/// token is the only sign-in again.
pub fn relogin_command(host_alias: &str, profile: Option<&str>, token: bool) -> String {
    match profile {
        Some(p) if token => format!(
            "make a new token with `claude setup-token`, then + Add account → Setup token on {host_alias}, profile {p}"
        ),
        _ => login_command(host_alias, profile),
    }
}

/// PURE: the one-line card text: "Claude login expired on htz (since Aug 9)
/// · ssh htz then claude /login". `since` is a calendar day (UTC); `token`
/// = the login is a setup-token profile ([`is_setup_token`]).
pub fn card_text(host_alias: &str, login: &SignedOutLogin, token: bool) -> String {
    let whose = match &login.profile {
        Some(p) => format!("{host_alias} (profile {p})"),
        None => host_alias.to_string(),
    };
    let what = if token { "setup token" } else { "login" };
    format!(
        "Claude {what} expired on {whose} (since {}) · {}",
        day_label(login.since),
        relogin_command(host_alias, login.profile.as_deref(), token)
    )
}

/// PURE: "Aug 9" for a unix second (UTC).
pub fn day_label(at: i64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    // Civil-from-days (Howard Hinnant), proleptic Gregorian, UTC.
    let z = at.div_euclid(86_400) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{} {d}", MONTHS[(m - 1) as usize])
}

/// Write `obs` into the host rows, one write per host whose list changed.
/// Returns the logins that became signed out (for a log line).
pub fn record(s: &Store, obs: &[Observation], now: i64) -> Result<Vec<Observation>, IpcError> {
    let mut hosts: Vec<&str> = obs.iter().map(|o| o.host_alias.as_str()).collect();
    hosts.sort_unstable();
    hosts.dedup();
    let mut went_out = Vec::new();
    for alias in hosts {
        let Some(row) = s.get_host_row(alias)? else {
            continue;
        };
        let mine: Vec<Observation> = obs
            .iter()
            .filter(|o| o.host_alias == alias)
            .cloned()
            .collect();
        let next = apply(&row.signed_out_logins, &mine, now);
        for o in mine.iter().filter(|o| o.signed_out) {
            if !is_signed_out(&row, o.profile.as_deref()) {
                went_out.push(o.clone());
            }
        }
        // A login seen signed in after it was signed out (on the row, or
        // noted and not yet recorded): panes whose last turn ended before
        // now still show the old error, and must not note it again. Only
        // such a login is marked; a login that was never out has no stale
        // pane to forget (review w01-1).
        for o in mine.iter().filter(|o| !o.signed_out) {
            let profile = o.profile.as_deref();
            let noted = with_noted(|q| {
                q.iter().any(|n| {
                    n.obs.host_alias == o.host_alias && n.obs.profile.as_deref() == profile
                })
            });
            if is_signed_out(&row, profile) || noted {
                mark_cleared(
                    s,
                    &o.host_alias,
                    profile,
                    now,
                    exports_credential(&row, profile),
                );
            }
        }
        s.set_host_signed_out_logins(alias, &next)?;
    }
    for o in &went_out {
        tracing::warn!(
            host = %o.host_alias,
            profile = o.profile.as_deref().unwrap_or(""),
            "[login-health] a Claude login is signed out"
        );
    }
    Ok(went_out)
}

/// One queued signed-out note: the login, and when the turn that showed
/// it ended (`i64::MAX` for a headless run refused just now).
#[derive(Debug, Clone)]
struct Noted {
    obs: Observation,
    turn_ended_at: i64,
    /// The session whose pane showed it (`None` for a headless run).
    session: Option<i64>,
}

#[cfg(not(test))]
static NOTED: Mutex<Vec<Noted>> = Mutex::new(Vec::new());

/// Run `f` over the queue [`note_signed_out`] fills. Process-wide in the
/// app; per thread under test (libtest runs each test on a thread of its
/// own), so a test that builds a signed-out error never leaks a note into
/// another test's poll.
fn with_noted<R>(f: impl FnOnce(&mut Vec<Noted>) -> R) -> R {
    #[cfg(not(test))]
    {
        f(&mut NOTED.lock().unwrap_or_else(|e| e.into_inner()))
    }
    #[cfg(test)]
    {
        thread_local! {
            static NOTED: Mutex<Vec<Noted>> = const { Mutex::new(Vec::new()) };
        }
        NOTED.with(|q| f(&mut q.lock().unwrap_or_else(|e| e.into_inner())))
    }
}

fn push_noted(host_alias: &str, profile: Option<&str>, turn_ended_at: i64, session: Option<i64>) {
    let o = Observation {
        host_alias: host_alias.to_string(),
        profile: profile.map(str::to_string),
        signed_out: true,
    };
    with_noted(|q| {
        // A pane keeps showing its error every reconcile pass until the
        // next turn: one note per login and pane is enough (the latest
        // turn kept).
        if let Some(n) = q.iter_mut().find(|n| n.obs == o && n.session == session) {
            n.turn_ended_at = n.turn_ended_at.max(turn_ended_at);
            return;
        }
        if q.len() >= NOTED_MAX {
            q.remove(0);
        }
        q.push(Noted {
            obs: o,
            turn_ended_at,
            session,
        });
    });
}

/// A headless run on `host_alias` under `profile` was refused for want of a
/// login: remember it for the next pass ([`drain_noted`]). No store at hand
/// where that is found, so it waits here; bounded, the oldest dropped.
pub fn note_signed_out(host_alias: &str, profile: Option<&str>) {
    push_noted(host_alias, profile, i64::MAX, None);
}

/// The settings key holding when each login was last seen signed in again
/// after it was signed out ([`record`]): a JSON list of
/// `[host, profile|null, at]`. In the store rather than in memory, so a
/// restart does not forget it and let a pane's old error line sign the
/// login out again (review w01-1: a setup-token or API-key login is never
/// rechecked, so nothing would ever clear that).
pub const CLEARED_KEY: &str = "login_health.cleared";
/// Cleared marks kept, at most (the oldest dropped).
const CLEARED_MAX: usize = 256;

type Cleared = Vec<(String, Option<String>, i64)>;

fn read_cleared(s: &Store) -> Cleared {
    s.get_setting(CLEARED_KEY)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default()
}

/// When the login `profile` on `host_alias` was last signed in again.
fn cleared_at(s: &Store, host_alias: &str, profile: Option<&str>) -> Option<i64> {
    read_cleared(s)
        .into_iter()
        .find(|(h, p, _)| h == host_alias && p.as_deref() == profile)
        .map(|(_, _, at)| at)
}

/// The login `profile` on `host_alias` was signed in again at `at` (Sign
/// in again, a new token or key, a usage read): remember it, and drop the
/// notes queued for it before then.
fn mark_cleared(s: &Store, host_alias: &str, profile: Option<&str>, at: i64, exported: bool) {
    if exported {
        mark_stale_sessions(s, host_alias, profile, at);
    }
    let mut c = read_cleared(s);
    c.retain(|(h, p, _)| !(h == host_alias && p.as_deref() == profile));
    c.push((host_alias.to_string(), profile.map(str::to_string), at));
    if c.len() > CLEARED_MAX {
        c.drain(..c.len() - CLEARED_MAX);
    }
    match serde_json::to_string(&c) {
        Ok(json) => {
            if let Err(e) = s.set_setting(CLEARED_KEY, &json) {
                tracing::debug!(error = %e, "[login-health] cleared mark not stored");
            }
        }
        Err(e) => tracing::debug!(error = %e, "[login-health] cleared mark not encoded"),
    }
    with_noted(|q| {
        q.retain(|n| !(n.obs.host_alias == host_alias && n.obs.profile.as_deref() == profile))
    });
}

/// The settings key holding the sessions that still run on a credential
/// their login has since replaced: a JSON list of `[session id, at]`. A
/// setup token or an API key is exported when the pane starts
/// (`tmux::PROFILE_API_KEY`), so a `claude` started before the new one was
/// saved keeps failing on the old one, turn after turn, until it is
/// relaunched. Its pane says nothing about the new credential, and such a
/// login is never rechecked, so a note from it would stay for good (review
/// w07-1).
pub const STALE_SESSIONS_KEY: &str = "login_health.stale_sessions";
/// Stale sessions kept, at most (the oldest dropped).
const STALE_MAX: usize = 512;

fn read_stale(s: &Store) -> Vec<(i64, i64)> {
    s.get_setting(STALE_SESSIONS_KEY)
        .ok()
        .flatten()
        .and_then(|v| serde_json::from_str(&v).ok())
        .unwrap_or_default()
}

fn write_stale(s: &Store, stale: &[(i64, i64)]) {
    match serde_json::to_string(stale) {
        Ok(json) => {
            if let Err(e) = s.set_setting(STALE_SESSIONS_KEY, &json) {
                tracing::debug!(error = %e, "[login-health] stale sessions not stored");
            }
        }
        Err(e) => tracing::debug!(error = %e, "[login-health] stale sessions not encoded"),
    }
}

/// The login `profile` on `host_alias` got a new exported credential at
/// `at`: the sessions live under it now still run on the old one.
fn mark_stale_sessions(s: &Store, host_alias: &str, profile: Option<&str>, at: i64) {
    let live: Vec<i64> = match s.list_sessions_for_host(host_alias) {
        Ok(rows) => rows
            .into_iter()
            .filter(|r| {
                r.claude_profile.as_deref() == profile
                    && r.status == "running"
                    && r.lost_at.is_none()
            })
            .map(|r| r.id)
            .collect(),
        Err(e) => {
            tracing::debug!(error = %e, "[login-health] sessions under the login not read");
            return;
        }
    };
    if live.is_empty() {
        return;
    }
    let mut stale = read_stale(s);
    stale.retain(|(id, _)| !live.contains(id));
    stale.extend(live.into_iter().map(|id| (id, at)));
    if stale.len() > STALE_MAX {
        stale.drain(..stale.len() - STALE_MAX);
    }
    write_stale(s, &stale);
}

/// A person saved a new key or token on `profile` (review w14-2): every
/// session live under it still exports the old one, whether or not the
/// login was signed out when it was replaced. A key rotated before the old
/// one was revoked otherwise never marked them, and their first 401 signed
/// the new key out.
pub(crate) fn note_credential_replaced(s: &Store, host_alias: &str, profile: &str, at: i64) {
    mark_stale_sessions(s, host_alias, Some(profile), at);
}

/// The login `profile` on `host_alias` was removed (review w14-5): drop
/// its queued notes and its cleared mark, so the next pass does not bring
/// back a signed-out card for a profile that no longer exists.
pub fn forget(s: &Store, host_alias: &str, profile: Option<&str>) {
    with_noted(|q| {
        q.retain(|n| !(n.obs.host_alias == host_alias && n.obs.profile.as_deref() == profile))
    });
    let mut c = read_cleared(s);
    let before = c.len();
    c.retain(|(h, p, _)| !(h == host_alias && p.as_deref() == profile));
    if c.len() != before {
        match serde_json::to_string(&c) {
            Ok(json) => {
                if let Err(e) = s.set_setting(CLEARED_KEY, &json) {
                    tracing::debug!(error = %e, "[login-health] cleared mark not dropped");
                }
            }
            Err(e) => tracing::debug!(error = %e, "[login-health] cleared marks not encoded"),
        }
    }
}

/// Session `session_id`'s `claude` was relaunched (restart, recreate,
/// repair, Switch account): it runs on its login's current credential.
pub fn note_relaunched(s: &Store, session_id: i64) {
    let mut stale = read_stale(s);
    let before = stale.len();
    stale.retain(|(id, _)| *id != session_id);
    if stale.len() != before {
        write_stale(s, &stale);
    }
}

/// Whether `session_id` still runs on a credential its login replaced: it
/// was live when the new one was saved and has not been relaunched since.
/// (A row created after the mark is another session that took the id.)
fn runs_on_replaced_credential(s: &Store, stale: &[(i64, i64)], session_id: i64) -> bool {
    stale
        .iter()
        .find(|(id, _)| *id == session_id)
        .is_some_and(|(_, at)| {
            s.get_session_by_id(session_id)
                .ok()
                .flatten()
                .is_some_and(|r| r.created_at <= *at)
        })
}

/// A session's pane shows that its last turn failed for want of a login
/// (`sessions::reconcile`). `turn_ended_at` is when that turn ended (its
/// last Stop hook, else the pane's last output). A pane keeps its error
/// line until its next turn, so after a person signed the login in again
/// the old line would mark it signed out again on the next pass (review
/// w11-2): [`drain_noted`] drops a note whose turn ended before the login
/// was last signed in again, and one from `session_id` while that session
/// still runs on a token or key its login has replaced (review w07-1).
pub fn note_signed_out_from_pane(
    host_alias: &str,
    profile: Option<&str>,
    turn_ended_at: i64,
    session_id: Option<i64>,
) {
    push_noted(host_alias, profile, turn_ended_at, session_id);
}

/// Record what [`note_signed_out`] queued, less the notes from a turn that
/// ended before its login was last signed in again.
pub fn drain_noted(s: &Store, now: i64) {
    let noted: Vec<Noted> = with_noted(std::mem::take);
    if noted.is_empty() {
        return;
    }
    let stale = read_stale(s);
    let obs: Vec<Observation> = noted
        .into_iter()
        .filter(|n| {
            !n.session
                .is_some_and(|id| runs_on_replaced_credential(s, &stale, id))
        })
        .filter(|n| {
            cleared_at(s, &n.obs.host_alias, n.obs.profile.as_deref())
                .is_none_or(|at| n.turn_ended_at > at)
        })
        .map(|n| n.obs)
        .collect();
    if obs.is_empty() {
        return;
    }
    if let Err(e) = record(s, &obs, now) {
        tracing::debug!(error = %e.message, "[login-health] noted logins not recorded");
    }
}

/// Record a recheck of the login `profile` on `host_alias`: what it saw,
/// and — when it saw nothing of that login (an SSH timeout, a parse
/// failure, a missing binary) — that it was looked at all, so the login
/// waits [`RECHECK_EVERY_SECS`] like any other instead of being picked
/// again every poll ahead of the account's other signed-out logins.
pub fn record_recheck(
    s: &Store,
    host_alias: &str,
    profile: Option<&str>,
    obs: &[Observation],
    now: i64,
) -> Result<(), IpcError> {
    record(s, obs, now)?;
    let seen = obs
        .iter()
        .any(|o| o.host_alias == host_alias && o.profile.as_deref() == profile);
    if seen {
        return Ok(());
    }
    let Some(row) = s.get_host_row(host_alias)? else {
        return Ok(());
    };
    let mut next = row.signed_out_logins;
    let Some(l) = next.iter_mut().find(|l| l.profile.as_deref() == profile) else {
        return Ok(());
    };
    l.checked_at = now;
    s.set_host_signed_out_logins(host_alias, &next)?;
    Ok(())
}

/// PURE: the signed-out login on `hosts` to ask again now, if any: one on
/// account `account_uuid`, on a reachable host, not looked at for
/// [`RECHECK_EVERY_SECS`]; the longest unchecked first. Returned as a host
/// row narrowed to that one login, so a usage fetch over it asks that
/// login alone, with the login's profile (`None` = the host's own).
pub fn recheck_due(
    hosts: &[HostRow],
    account_uuid: &str,
    now: i64,
) -> Option<(HostRow, Option<String>)> {
    hosts
        .iter()
        .filter(|h| h.reachable && !h.hidden)
        .flat_map(|h| h.signed_out_logins.iter().map(move |l| (h, l)))
        .filter(|(_, l)| now - l.checked_at >= RECHECK_EVERY_SECS)
        // A usage fetch cannot read a setup token's state (inference-only).
        .filter(|(h, l)| !is_setup_token(h, l.profile.as_deref()))
        .filter(|(h, l)| login_account(h, l.profile.as_deref()) == Some(account_uuid))
        .min_by_key(|(_, l)| l.checked_at)
        .map(|(h, l)| (narrowed(h, l.profile.as_deref()), l.profile.clone()))
}

/// The account the login `profile` on `h` is on.
fn login_account<'a>(h: &'a HostRow, profile: Option<&str>) -> Option<&'a str> {
    match profile {
        None => h.account_uuid.as_deref(),
        Some(p) => h
            .claude_profiles
            .iter()
            .flatten()
            .find(|x| x.name == p)
            .and_then(|x| x.account_uuid.as_deref()),
    }
}

/// `h` with only the login `profile` left on it.
fn narrowed(h: &HostRow, profile: Option<&str>) -> HostRow {
    let mut out = h.clone();
    match profile {
        None => out.claude_profiles = None,
        Some(p) => {
            out.account_uuid = None;
            out.claude_profiles = h
                .claude_profiles
                .as_ref()
                .map(|v| v.iter().filter(|x| x.name == p).cloned().collect());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host whose own login is on account `a`, with the given profiles as
    /// `(name, account, setup token)` and the given logins signed out.
    fn stand_in_host(profiles: &[(&str, &str, bool)], out: &[Option<&str>]) -> HostRow {
        use crate::store::HostProfileRow;
        let s = Store::open_in_memory().unwrap();
        s.insert_host("h1", Some("h1")).unwrap();
        let mut h = s.list_hosts().unwrap().remove(0);
        h.account_uuid = Some("a".into());
        h.claude_profiles = Some(
            profiles
                .iter()
                .map(|(name, account, token)| HostProfileRow {
                    name: (*name).into(),
                    account_uuid: Some((*account).into()),
                    email: None,
                    credential: token.then(|| "setup_token".to_string()),
                })
                .collect(),
        );
        h.signed_out_logins = out
            .iter()
            .map(|p| SignedOutLogin {
                profile: p.map(str::to_string),
                since: 1,
                checked_at: 1,
            })
            .collect();
        h
    }

    #[test]
    fn a_restart_on_a_signed_out_login_moves_to_its_own_accounts_signed_in_one() {
        // 2026-12-10: Control's operator was restarted onto its signed-out
        // login and came back at the sign-in menu, a token of its account
        // signed in beside it.
        let h = stand_in_host(
            &[
                ("other", "b", true),
                ("mine", "a", false),
                ("tok", "a", true),
            ],
            &[None],
        );
        assert_eq!(
            signed_in_stand_in(&h, None, None),
            Some(Some("tok".into())),
            "its own account, a setup token before a /login"
        );
        // The row's account wins over the login's.
        assert_eq!(
            signed_in_stand_in(&h, None, Some("b")),
            Some(Some("other".into()))
        );
    }

    #[test]
    fn a_restart_keeps_a_signed_in_login_and_never_changes_account() {
        let h = stand_in_host(&[("mine", "a", false)], &[]);
        assert_eq!(signed_in_stand_in(&h, None, None), None, "not signed out");
        let h = stand_in_host(&[("other", "b", true)], &[None]);
        assert_eq!(
            signed_in_stand_in(&h, None, None),
            None,
            "only another account"
        );
        let h = stand_in_host(&[("mine", "a", false)], &[None, Some("mine")]);
        assert_eq!(signed_in_stand_in(&h, None, None), None, "all signed out");
    }

    #[test]
    fn a_restart_on_a_signed_out_profile_can_land_on_the_hosts_own_login() {
        let h = stand_in_host(&[("mine", "a", false)], &[Some("mine")]);
        assert_eq!(signed_in_stand_in(&h, Some("mine"), None), Some(None));
    }

    fn snap(
        status: UsageOutcomeKind,
        source: Option<&str>,
        detail: Option<&str>,
    ) -> AccountUsageSnapshot {
        AccountUsageSnapshot {
            status,
            source_host: source.map(str::to_string),
            detail: detail.map(str::to_string),
            ..AccountUsageSnapshot::never_fetched("A")
        }
    }

    fn obs(host: &str, profile: Option<&str>, out: bool) -> Observation {
        Observation {
            host_alias: host.into(),
            profile: profile.map(str::to_string),
            signed_out: out,
        }
    }

    #[test]
    fn a_skipped_source_with_a_gone_login_is_signed_out_and_the_answer_signed_in() {
        let s = snap(
            UsageOutcomeKind::Ok,
            Some("mac"),
            Some("htz: login expired; mini (work): token rejected; pi: no credentials file"),
        );
        assert_eq!(
            observations_from_usage(&s),
            vec![
                obs("htz", None, true),
                obs("mini", Some("work"), true),
                obs("mac", None, false),
            ]
        );
    }

    #[test]
    fn a_failed_poll_signs_nobody_in() {
        let s = snap(
            UsageOutcomeKind::LoginExpired,
            Some("htz"),
            Some("htz: login expired"),
        );
        assert_eq!(observations_from_usage(&s), vec![obs("htz", None, true)]);
        let s = snap(UsageOutcomeKind::Unavailable, Some("mac"), None);
        assert!(observations_from_usage(&s).is_empty());
    }

    #[test]
    fn a_login_keeps_its_first_sighting_and_leaves_when_seen_signed_in() {
        let first = apply(&[], &[obs("h", None, true)], 100);
        assert_eq!(
            first,
            vec![SignedOutLogin {
                profile: None,
                since: 100,
                checked_at: 100
            }]
        );
        let again = apply(&first, &[obs("h", None, true)], 500);
        assert_eq!((again[0].since, again[0].checked_at), (100, 500));
        assert!(apply(&again, &[obs("h", None, false)], 600).is_empty());
        let other = apply(&again, &[obs("h", Some("w"), false)], 600);
        assert_eq!(other, again, "another login's answer leaves this one");
    }

    #[test]
    fn a_login_is_noted_once_however_often_it_is_seen() {
        for _ in 0..5 {
            note_signed_out("nh", Some("work"));
        }
        note_signed_out("nh", None);
        assert_eq!(with_noted(|q| q.len()), 2);
        with_noted(std::mem::take);
    }

    /// w11-2: after Sign in again, a pane still showing the old error does
    /// not mark the login signed out again; a turn after it does.
    #[test]
    fn a_pane_from_before_the_sign_in_again_does_not_sign_the_login_out() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_host("nh").unwrap();
        s.set_host_signed_out_logins(
            "nh",
            &[SignedOutLogin {
                profile: Some("work".into()),
                since: 100,
                checked_at: 100,
            }],
        )
        .unwrap();
        // Queued before the person signed in again: dropped with the note.
        note_signed_out_from_pane("nh", Some("work"), 90, None);
        record(&s, &[obs("nh", Some("work"), false)], 1_000).unwrap();
        assert_eq!(with_noted(|q| q.len()), 0);
        // The old pane, the next pass: its turn ended at 90.
        note_signed_out_from_pane("nh", Some("work"), 90, None);
        drain_noted(&s, 1_010);
        let row = s.get_host_row("nh").unwrap().unwrap();
        assert!(!is_signed_out(&row, Some("work")));
        // Another login on the host is not covered by the mark.
        note_signed_out_from_pane("nh", None, 90, None);
        assert_eq!(with_noted(|q| q.len()), 1);
        with_noted(std::mem::take);
        // A new turn that failed after the sign-in counts.
        note_signed_out_from_pane("nh", Some("work"), 1_500, None);
        drain_noted(&s, 1_510);
        let row = s.get_host_row("nh").unwrap().unwrap();
        assert!(is_signed_out(&row, Some("work")));
    }

    /// w01-1: the sign-in-again mark is in the store, so a restart (the
    /// note queue empty, nothing in memory) does not let the old pane line
    /// sign the login out again; and only a login that was out is marked.
    #[test]
    fn a_sign_in_again_outlives_a_restart() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_host("nh").unwrap();
        s.set_host_signed_out_logins(
            "nh",
            &[SignedOutLogin {
                profile: Some("tok".into()),
                since: 100,
                checked_at: 100,
            }],
        )
        .unwrap();
        record(&s, &[obs("nh", Some("tok"), false)], 1_000).unwrap();
        // A login never seen signed out is not marked.
        record(&s, &[obs("nh", None, false)], 1_000).unwrap();
        assert_eq!(cleared_at(&s, "nh", None), None);
        assert_eq!(cleared_at(&s, "nh", Some("tok")), Some(1_000));
        // "Restart": whatever was in memory is gone.
        with_noted(std::mem::take);
        note_signed_out_from_pane("nh", Some("tok"), 90, None);
        drain_noted(&s, 1_010);
        let row = s.get_host_row("nh").unwrap().unwrap();
        assert!(!is_signed_out(&row, Some("tok")));
    }

    /// w07-1: a setup token (or API key) is exported when the pane starts,
    /// so a session started before the new one was saved keeps failing on
    /// the old one. Its turns AFTER the clear must not mark the login
    /// signed out again (nothing rechecks such a login); once the session
    /// is relaunched, its pane counts again.
    /// w14-2: a key rotated while the old one still worked marks the
    /// sessions on it, so their later 401 does not sign the new key out.
    /// w14-5: a removed login's queued notes go with it.
    #[test]
    fn a_rotated_key_and_a_removed_login_leave_no_signed_out_card() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_host("nh").unwrap();
        let old = s
            .upsert_session("old", "nh", None, None, 1, 1, "running", None)
            .unwrap();
        s.set_session_profile(old, Some("api")).unwrap();
        let out =
            |s: &Store, p: &str| is_signed_out(&s.get_host_row("nh").unwrap().unwrap(), Some(p));
        note_credential_replaced(&s, "nh", "api", 1_000);
        note_signed_out_from_pane("nh", Some("api"), 1_500, Some(old));
        drain_noted(&s, 1_510);
        assert!(
            !out(&s, "api"),
            "the old session's 401 is about the old key"
        );

        note_signed_out_from_pane("nh", Some("gone"), 1_600, None);
        forget(&s, "nh", Some("gone"));
        drain_noted(&s, 1_610);
        assert!(!out(&s, "gone"), "a removed login's note went with it");
    }

    #[test]
    fn a_session_still_on_the_replaced_token_does_not_sign_the_login_out() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_host("nh").unwrap();
        s.set_host_profiles(
            "nh",
            &[crate::store::HostProfileRow {
                name: "tok".into(),
                account_uuid: Some("acct-tok".into()),
                email: None,
                credential: Some(crate::service::add_account::SETUP_TOKEN_CREDENTIAL.into()),
            }],
        )
        .unwrap();
        let old = s
            .upsert_session("old", "nh", None, None, 1, 1, "running", None)
            .unwrap();
        s.set_session_profile(old, Some("tok")).unwrap();
        s.set_host_signed_out_logins(
            "nh",
            &[SignedOutLogin {
                profile: Some("tok".into()),
                since: 100,
                checked_at: 100,
            }],
        )
        .unwrap();
        // The person pastes a new token.
        record(&s, &[obs("nh", Some("tok"), false)], 1_000).unwrap();
        let out = |s: &Store| is_signed_out(&s.get_host_row("nh").unwrap().unwrap(), Some("tok"));
        // "continue" typed into the old session: a turn after the clear,
        // failing on the old token.
        note_signed_out_from_pane("nh", Some("tok"), 1_500, Some(old));
        drain_noted(&s, 1_510);
        assert!(!out(&s), "the old process says nothing about the new token");
        // A session started after the clear runs on the new token: counted.
        let new = s
            .upsert_session("new", "nh", None, None, 1, 1, "running", None)
            .unwrap();
        s.set_session_profile(new, Some("tok")).unwrap();
        note_signed_out_from_pane("nh", Some("tok"), 1_600, Some(new));
        drain_noted(&s, 1_610);
        assert!(out(&s));
        // Cleared again; the old session is relaunched, then fails: counted.
        record(&s, &[obs("nh", Some("tok"), false)], 2_000).unwrap();
        note_signed_out_from_pane("nh", Some("tok"), 2_100, Some(old));
        drain_noted(&s, 2_110);
        assert!(!out(&s));
        note_relaunched(&s, old);
        note_signed_out_from_pane("nh", Some("tok"), 2_200, Some(old));
        drain_noted(&s, 2_210);
        assert!(out(&s));
        // A subscription login is read from its file by a running claude:
        // no session of it is ever stale.
        let own = s
            .upsert_session("own", "nh", None, None, 1, 1, "running", None)
            .unwrap();
        s.set_host_signed_out_logins(
            "nh",
            &[SignedOutLogin {
                profile: None,
                since: 100,
                checked_at: 100,
            }],
        )
        .unwrap();
        record(&s, &[obs("nh", None, false)], 3_000).unwrap();
        note_signed_out_from_pane("nh", None, 3_100, Some(own));
        drain_noted(&s, 3_110);
        assert!(is_signed_out(&s.get_host_row("nh").unwrap().unwrap(), None));
    }

    #[test]
    fn the_card_names_the_host_the_day_and_the_command() {
        // 2026-08-09 12:00 UTC.
        let l = SignedOutLogin {
            profile: None,
            since: 1_786_276_800,
            checked_at: 0,
        };
        assert_eq!(
            card_text("htz", &l, false),
            "Claude login expired on htz (since Aug 9) · ssh htz then claude /login"
        );
        let p = SignedOutLogin {
            profile: Some("work".into()),
            ..l
        };
        assert!(card_text("htz", &p, false)
            .ends_with("ssh htz then CLAUDE_CONFIG_DIR=~/.claude-profiles/work claude /login"));
        assert_eq!(
            card_text("htz", &p, true),
            "Claude setup token expired on htz (profile work) (since Aug 9) · make a new token \
             with `claude setup-token`, then + Add account → Setup token on htz, profile work"
        );
        assert_eq!(day_label(0), "Jan 1");
    }

    #[test]
    fn a_recheck_asks_one_stale_login_alone() {
        let mut h = crate::service::placement::tests_support::host("htz");
        h.account_uuid = Some("A".into());
        h.claude_profiles = Some(vec![crate::store::HostProfileRow {
            name: "work".into(),
            account_uuid: Some("B".into()),
            email: None,
            credential: None,
        }]);
        h.signed_out_logins = vec![SignedOutLogin {
            profile: Some("work".into()),
            since: 0,
            checked_at: 0,
        }];
        assert!(recheck_due(std::slice::from_ref(&h), "A", 10_000).is_none());
        let (n, profile) = recheck_due(std::slice::from_ref(&h), "B", 10_000).expect("due");
        assert_eq!(profile.as_deref(), Some("work"));
        assert_eq!(n.account_uuid, None);
        assert_eq!(n.claude_profiles.as_ref().map(Vec::len), Some(1));
        assert!(
            recheck_due(std::slice::from_ref(&h), "B", 100).is_none(),
            "checked recently"
        );
    }

    /// A recheck that saw nothing of its login still counts as a look, so
    /// the next poll asks the account's other signed-out login.
    #[test]
    fn an_inconclusive_recheck_moves_on_to_the_next_login() {
        let s = Store::open_in_memory().unwrap();
        s.insert_host("htz", Some("htz")).unwrap();
        record(
            &s,
            &[obs("htz", None, true), obs("htz", Some("work"), true)],
            0,
        )
        .unwrap();
        record(&s, &[obs("htz", Some("work"), true)], 10).unwrap();
        let mut h = s.get_host_row("htz").unwrap().unwrap();
        h.reachable = true;
        h.hidden = false;
        h.account_uuid = Some("A".into());
        h.claude_profiles = Some(vec![crate::store::HostProfileRow {
            name: "work".into(),
            account_uuid: Some("A".into()),
            email: None,
            credential: None,
        }]);
        let now = 10_000;
        let (_, first) = recheck_due(std::slice::from_ref(&h), "A", now).expect("due");
        assert_eq!(first, None, "the longest unchecked first");
        // The fetch failed for another reason: no observation at all.
        record_recheck(&s, "htz", first.as_deref(), &[], now).unwrap();
        h.signed_out_logins = s.get_host_row("htz").unwrap().unwrap().signed_out_logins;
        let own = h
            .signed_out_logins
            .iter()
            .find(|l| l.profile.is_none())
            .unwrap();
        assert_eq!((own.since, own.checked_at), (0, now), "still signed out");
        let (_, next) = recheck_due(std::slice::from_ref(&h), "A", now).expect("due");
        assert_eq!(next.as_deref(), Some("work"));
    }

    /// The F6 path end to end: a headless run refused for want of a login
    /// is on its host row after the next pass drains the notes.
    #[test]
    fn a_refused_headless_run_is_recorded_on_its_host_row() {
        let s = Store::open_in_memory().unwrap();
        s.insert_host("lh-refused", Some("lh-refused")).unwrap();
        let e = crate::service::claude_print::signed_out_error("lh-refused", Some("work"));
        assert!(!e.message.is_empty());
        drain_noted(&s, 42);
        let row = s.get_host_row("lh-refused").unwrap().unwrap();
        assert!(is_signed_out(&row, Some("work")));
        assert_eq!(row.signed_out_logins[0].since, 42);
        // Drained: a second pass records nothing new.
        s.set_host_signed_out_logins("lh-refused", &[]).unwrap();
        drain_noted(&s, 50);
        assert!(s
            .get_host_row("lh-refused")
            .unwrap()
            .unwrap()
            .signed_out_logins
            .is_empty());
    }

    #[test]
    fn a_recorded_login_reaches_the_host_row() {
        let s = Store::open_in_memory().unwrap();
        s.insert_host("htz", Some("htz")).unwrap();
        let went = record(&s, &[obs("htz", None, true)], 50).unwrap();
        assert_eq!(went.len(), 1);
        let row = s.get_host_row("htz").unwrap().unwrap();
        assert!(is_signed_out(&row, None));
        assert!(record(&s, &[obs("htz", None, true)], 60)
            .unwrap()
            .is_empty());
        record(&s, &[obs("htz", None, false)], 70).unwrap();
        assert!(s
            .get_host_row("htz")
            .unwrap()
            .unwrap()
            .signed_out_logins
            .is_empty());
    }
}

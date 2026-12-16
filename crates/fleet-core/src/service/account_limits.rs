//! Limit handling (Orbit Fleet redesign step 4.4): how close a host login's
//! Claude account is to its usage limit, and which other login on the same
//! host has headroom.
//!
//! A session runs under one login on its host: the host's own (`profile:
//! None`) or a credential profile (`~/.claude-profiles/<name>`), each logged
//! in to one account. Starting a session on an account already past
//! `accounts.pause_at` would stall at the limit within the hour, so the New
//! session dialog asks first and offers the login with the most headroom;
//! a "Paused · limit" row's Switch account restarts under that login
//! (`restart_session { profile }`). This module answers the question and
//! holds the refusals the MCP / hub paths raise ([`refuse_over_limit`],
//! [`refuse_over_daily_limit`]); it never moves a session itself.
//!
//! On the desktop, usage comes from the same cache the Hosts view and the
//! Accounts page read (`service::account_usage`). On a hub it comes from what
//! the bus followed, the answers `account_usage` serves
//! ([`served_check_account_headroom`], hub contract 14), so a phone and a
//! paired desktop ask the hub.

use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::ipc_error::{codes, IpcError};
use crate::service::account_usage::{
    model_family, AccountUsage, AccountUsageSnapshot, ModelFamily, UsageCache, Window,
};
use crate::service::login_conflicts::Flagged;
use crate::service::settings;
use crate::store::{HostRow, Store};

/// `accounts.pause_at` when unset: past 90% used, a start asks first.
pub const DEFAULT_PAUSE_AT_PCT: f64 = 90.0;

/// The setting, as a percent used.
pub fn pause_at_pct(s: &Store) -> f64 {
    settings::get_string(s, settings::ACCOUNTS_PAUSE_AT)
        .parse::<f64>()
        .unwrap_or(DEFAULT_PAUSE_AT_PCT)
}

/// One login on a host and how much of its account's tighter window is used.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostLogin {
    /// `None` = the host's own login; else the credential profile's name.
    pub profile: Option<String>,
    pub account_uuid: String,
    /// Percent used of the account's tighter window that has not reset yet;
    /// `None` without a reading.
    pub used_pct: Option<f64>,
    /// When `used_pct` was read (unix seconds), so a client can say "read
    /// 4 d ago" instead of showing an old reading as today's (review
    /// w07-6). `None` without a reading, and from an older hub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_at: Option<i64>,
    /// Fleet knows this login is signed out (`hosts.signed_out_logins`):
    /// a start or switch onto it opens `/login`, whatever its last reading
    /// says (review w02-4).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub signed_out: bool,
    /// A login conflict names this login (`service::login_conflicts`: a
    /// copied login, the macOS Keychain and a file, two logins on one
    /// account): a pick ranks it last, so automation does not feed the
    /// sign-out loop, but it is still used when nothing else is left
    /// (review w09-9).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub conflicted: bool,
}

/// Mark each of `logins` on `host` that `flagged` names
/// ([`HostLogin::conflicted`]).
fn flag(mut logins: Vec<HostLogin>, host: &str, flagged: &Flagged) -> Vec<HostLogin> {
    for l in &mut logins {
        l.conflicted = flagged.has(host, l.profile.as_deref());
    }
    logins
}

/// The key a pick orders logins by: a login whose reading is older than
/// `account_switch::IDLE_TARGET_SECS` after every fresh one (a days-old
/// number is taken only when nothing fresh is left, review w07-6), then a
/// flagged login after every other (review w09-9), then the least used.
fn pick_key(l: &HostLogin, used: f64, now: i64) -> (bool, bool, f64) {
    let stale = l
        .read_at
        .is_some_and(|at| now - at > crate::service::account_switch::IDLE_TARGET_SECS);
    (stale, l.conflicted, used)
}

fn min_pick<'a>(it: impl Iterator<Item = (f64, &'a HostLogin)>, now: i64) -> Option<&'a HostLogin> {
    it.min_by(|(a, la), (b, lb)| {
        let (sa, ca, ua) = pick_key(la, *a, now);
        let (sb, cb, ub) = pick_key(lb, *b, now);
        sa.cmp(&sb).then(ca.cmp(&cb)).then(ua.total_cmp(&ub))
    })
    .map(|(_, l)| l)
}

/// The login a pick falls back to when no login has a reading under the
/// line: one with no reading at all (an API-key or setup-token account,
/// never polled), a flagged one last, the listed order kept. Placement
/// ranks such a login at [`crate::service::placement::UNKNOWN_HEADROOM`];
/// the same-host pickers used to never take it, and refused a start that
/// placement would have put there (review w08-4). Still after every login
/// measured under the line.
fn unmeasured_pick<'a>(mut it: impl Iterator<Item = &'a HostLogin>) -> Option<&'a HostLogin> {
    let mut flagged = None;
    for l in it.by_ref() {
        if l.used_pct.is_some() {
            continue;
        }
        if !l.conflicted {
            return Some(l);
        }
        flagged.get_or_insert(l);
    }
    flagged
}

/// The answer for one start or switch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Headroom {
    pub pause_at_pct: f64,
    /// The login asked about; `None` when it is not logged in to a known
    /// account (a fresh profile asks for `/login` in the pane).
    pub chosen: Option<HostLogin>,
    /// Whether the chosen login's account is at or past `pause_at_pct`.
    pub over: bool,
    /// The other login on the host with the most headroom, when the chosen
    /// one is over and one is under the line.
    pub suggestion: Option<HostLogin>,
    /// Every login on the host, the host's own first, for a picker.
    pub logins: Vec<HostLogin>,
    /// Why the login asked about may not take Claude work in the project
    /// at all (`run_login::stop`: an account the project forbids, a spent
    /// daily limit, a known sign-out), as the hub knows it. A paired
    /// desktop asks before a run of its own (the shell strip's Context
    /// help, review w19-4). Absent when it may, and from an older hub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<HeadroomRefusal>,
}

/// [`Headroom::refusal`]: the `E_*` code and words of the refusal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadroomRefusal {
    pub code: String,
    pub message: String,
}

/// Percent used of the account's tighter window at `now`: the larger of the
/// 5-hour and weekly use, counting only a window that has not reset yet
/// ([`Window::live_at`]).
pub fn used_pct(snap: Option<&AccountUsageSnapshot>, now: i64) -> Option<f64> {
    let snap = snap?;
    used_pct_of(snap.usage.as_ref()?, snap.fetched_at, now)
}

/// [`used_pct_of`] for a session or a start on the model `launch_model`
/// (`sessions.launch_model`, `claude --model`): the model's own weekly
/// window (`seven_day_opus` / `seven_day_sonnet`) counts too when the model
/// has one ([`model_family`], review w10-5). Any other model, or none (the
/// host's default), reads the account's two windows alone.
pub fn used_pct_on(
    usage: &AccountUsage,
    fetched_at: Option<i64>,
    now: i64,
    launch_model: Option<&str>,
) -> Option<f64> {
    used_pct_family(usage, fetched_at, now, model_family(launch_model))
}

/// [`used_pct_on`] for a model family already worked out.
pub fn used_pct_family(
    usage: &AccountUsage,
    fetched_at: Option<i64>,
    now: i64,
    family: Option<ModelFamily>,
) -> Option<f64> {
    use crate::service::account_usage::WEEK_SECS;
    let both = used_pct_of(usage, fetched_at, now);
    let model = family
        .and_then(|f| usage.model_window(f))
        .filter(|w| w.utilization.is_finite() && w.live_at(fetched_at, WEEK_SECS, now))
        .map(|w| w.utilization.clamp(0.0, 100.0));
    match (both, model) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// [`used_pct_on`] for ranking and showing a login: a reading whose windows
/// have all ended, one of them at a known reset, is `0.0`, not "no
/// reading". That is the usual spare login: nothing ran on it since, so no
/// newer reading came, and its windows reset (review w31-2). A reading that
/// lapsed only by its age (no reset time) stays `None`.
pub fn login_used_on(
    usage: &AccountUsage,
    fetched_at: Option<i64>,
    now: i64,
    launch_model: Option<&str>,
) -> Option<f64> {
    used_pct_on(usage, fetched_at, now, launch_model).or_else(|| {
        [&usage.five_hour, &usage.seven_day]
            .into_iter()
            .flatten()
            .any(|w| w.resets_at.is_some_and(|at| at <= now))
            .then_some(0.0)
    })
}

/// [`used_pct`] of one reading, fetched at `fetched_at`.
pub fn used_pct_of(usage: &AccountUsage, fetched_at: Option<i64>, now: i64) -> Option<f64> {
    let live = |w: &Option<Window>, len: i64| {
        w.as_ref()
            .filter(|w| w.utilization.is_finite() && w.live_at(fetched_at, len, now))
            .map(|w| w.utilization.clamp(0.0, 100.0))
    };
    use crate::service::account_usage::{FIVE_HOUR_SECS, WEEK_SECS};
    match (
        live(&usage.five_hour, FIVE_HOUR_SECS),
        live(&usage.seven_day, WEEK_SECS),
    ) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// Every login on `host` that is logged in to an account: its own, then each
/// profile, in the order the host lists them.
pub fn host_logins(host: &HostRow, usage: &[AccountUsageSnapshot], now: i64) -> Vec<HostLogin> {
    host_logins_on(host, usage, now, None)
}

/// [`host_logins`] for a start on `launch_model` ([`used_pct_on`]).
pub fn host_logins_on(
    host: &HostRow,
    usage: &[AccountUsageSnapshot],
    now: i64,
    launch_model: Option<&str>,
) -> Vec<HostLogin> {
    logins_with(host, |uuid| {
        let snap = usage.iter().find(|s| s.account_uuid == uuid)?;
        let used = login_used_on(snap.usage.as_ref()?, snap.fetched_at, now, launch_model)?;
        Some((used, snap.fetched_at))
    })
}

/// The logins `host` lists. `used` answers an account's reading: the
/// percent used and when it was read.
fn logins_with(
    host: &HostRow,
    used: impl Fn(&str) -> Option<(f64, Option<i64>)>,
) -> Vec<HostLogin> {
    let signed_out =
        |profile: Option<&str>| crate::service::login_health::is_signed_out(host, profile);
    let login = |profile: Option<&str>, uuid: &str| {
        let reading = used(uuid);
        HostLogin {
            profile: profile.map(str::to_string),
            account_uuid: uuid.to_string(),
            used_pct: reading.map(|r| r.0),
            read_at: reading.and_then(|r| r.1),
            signed_out: signed_out(profile),
            conflicted: false,
        }
    };
    let own = host.account_uuid.as_deref().map(|uuid| login(None, uuid));
    let profiles = host.claude_profiles.iter().flatten().filter_map(|p| {
        p.account_uuid
            .as_deref()
            .map(|uuid| login(Some(&p.name), uuid))
    });
    own.into_iter().chain(profiles).collect()
}

/// Whether starting under `profile` on `host` crosses `pause_at_pct`, and the
/// login with the most headroom to offer instead. A suggestion is on another
/// account (another login on the same account shares its limit) and has a
/// reading under the line; with none, the caller can only ask.
pub fn headroom(
    host: &HostRow,
    profile: Option<&str>,
    usage: &[AccountUsageSnapshot],
    pause_at_pct: f64,
    now: i64,
) -> Headroom {
    headroom_on(
        host,
        profile,
        usage,
        pause_at_pct,
        now,
        None,
        &Flagged::default(),
    )
}

/// [`headroom`] for a start on `launch_model` ([`used_pct_on`]), with the
/// logins `flagged` names marked [`HostLogin::conflicted`] and suggested
/// only when no other login has room (review w09-9).
pub fn headroom_on(
    host: &HostRow,
    profile: Option<&str>,
    usage: &[AccountUsageSnapshot],
    pause_at_pct: f64,
    now: i64,
    launch_model: Option<&str>,
    flagged: &Flagged,
) -> Headroom {
    let logins = flag(
        host_logins_on(host, usage, now, launch_model),
        &host.alias,
        flagged,
    );
    let profile = profile.map(str::trim).filter(|p| !p.is_empty());
    let chosen = logins
        .iter()
        .find(|l| l.profile.as_deref() == profile)
        .cloned();
    let over = chosen
        .as_ref()
        .and_then(|c| c.used_pct)
        .is_some_and(|u| u >= pause_at_pct);
    let suggestion = if over {
        let current = chosen.as_ref().map(|c| c.account_uuid.as_str());
        min_pick(
            logins
                .iter()
                .filter(|l| Some(l.account_uuid.as_str()) != current)
                // A signed-out login answers a start with `/login`, whatever
                // its last reading said.
                .filter(|l| {
                    !crate::service::login_health::is_signed_out(host, l.profile.as_deref())
                })
                .filter_map(|l| l.used_pct.filter(|u| *u < pause_at_pct).map(|u| (u, l))),
            now,
        )
        .or_else(|| {
            unmeasured_pick(logins.iter().filter(|l| {
                Some(l.account_uuid.as_str()) != current
                    && !crate::service::login_health::is_signed_out(host, l.profile.as_deref())
            }))
        })
        .cloned()
    } else {
        None
    };
    Headroom {
        pause_at_pct,
        chosen,
        over,
        suggestion,
        logins,
        refusal: None,
    }
}

/// A login automation found at or past `accounts.pause_at` (redesign 8.7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverLimit {
    pub host_alias: String,
    pub login: HostLogin,
    pub pause_at_pct: f64,
    /// Set when it is the account's daily spend limit (an API-key account,
    /// M15 step G2.9) that is spent, not its usage window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily: Option<DailyLimitHit>,
    /// The account's email, for the reason's words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// When the windows past the line have all reset (unix seconds), from
    /// the reading; `None` without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
}

impl OverLimit {
    /// Why a run was skipped, for a run row or a mission event (review
    /// w03-7: the account by name, plain words, and when it resets):
    /// "profile work on mac (ada@x) is 95% used, past the 90% pause line ·
    /// resets Oct 24 11:00 UTC; the next run goes then".
    pub fn reason(&self) -> String {
        match (self.daily.is_none(), self.resets_at) {
            (true, Some(_)) => format!("{}; the next run goes then", self.state()),
            _ => self.state(),
        }
    }

    /// Whose limit it is, the words [`Self::reason`] starts with: "profile
    /// work on mac (ada@x)", or "the account of …" for a daily limit. It
    /// holds still while the usage numbers after it move (w69-2).
    pub fn subject(&self) -> String {
        let who = match &self.login.profile {
            Some(p) => format!("profile {p} on {}", self.host_alias),
            None => format!("{}'s own login", self.host_alias),
        };
        let who = match &self.email {
            Some(e) => format!("{who} ({e})"),
            None => who,
        };
        if self.daily.is_some() {
            format!("the account of {who}")
        } else {
            who
        }
    }

    /// [`Self::reason`] without what it means for the next run: the login,
    /// how far past the line it is, and when it resets.
    pub fn state(&self) -> String {
        let who = self.subject();
        if let Some(d) = &self.daily {
            return format!("{who} {}", d.reason());
        }
        let reset = match self.resets_at {
            Some(at) => format!(" · resets {}", utc_stamp(at)),
            None => String::new(),
        };
        format!(
            "{who} is {:.0}% used, past the {:.0}% pause line{reset}",
            self.login.used_pct.unwrap_or_default(),
            self.pause_at_pct
        )
    }
}

/// "Oct 24 11:00 UTC": a server-side time in words that do not depend on
/// where the reader is.
pub(crate) fn utc_stamp(at: i64) -> String {
    let secs = at.rem_euclid(86_400);
    format!(
        "{} {:02}:{:02} UTC",
        crate::service::login_health::day_label(at),
        secs / 3600,
        (secs % 3600) / 60
    )
}

/// When every window of `usage` at or past `pause_at` has reset: the latest
/// of their `resets_at`; `None` when none is past the line or none says.
/// A start on `launch_model` counts that model's own weekly window too
/// ([`used_pct_on`]).
fn over_resets_at(
    usage: &AccountUsage,
    fetched_at: i64,
    pause_at: f64,
    now: i64,
    launch_model: Option<&str>,
) -> Option<i64> {
    use crate::service::account_usage::{FIVE_HOUR_SECS, WEEK_SECS};
    let model = model_family(launch_model).and_then(|f| usage.model_window(f));
    [
        (usage.five_hour.as_ref(), FIVE_HOUR_SECS),
        (usage.seven_day.as_ref(), WEEK_SECS),
        (model, WEEK_SECS),
    ]
    .into_iter()
    .filter_map(|(w, len)| {
        w.filter(|w| w.utilization >= pause_at && w.live_at(Some(fetched_at), len, now))
    })
    .map(|w| w.resets_at)
    .collect::<Option<Vec<i64>>>()
    .and_then(|v| v.into_iter().max())
}

/// The account a login bills, for automation that names it ("runs as … on
/// mac", redesign 8.7): from the store's newest usage snapshots, which the
/// usage poll writes wherever it runs (the hub included), so a loop needs no
/// cache.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoginAccount {
    pub host_alias: String,
    #[serde(flatten)]
    pub login: HostLogin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// At or past `accounts.pause_at`, or past its daily limit: automation
    /// leaves it alone.
    pub over: bool,
    /// The daily spend limit it hit, when that is why it is `over`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily: Option<DailyLimitHit>,
}

/// An API-key account that spent its daily limit today (UTC), M15 step
/// G2.9 (`service::add_account`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DailyLimitHit {
    pub limit_usd: f64,
    pub spent_usd: f64,
}

impl DailyLimitHit {
    /// "spent $12.30 today, its daily limit is $10.00".
    pub fn reason(&self) -> String {
        format!(
            "spent ${:.2} today, its daily limit is ${:.2}; it resets at 00:00 UTC",
            self.spent_usd, self.limit_usd
        )
    }
}

/// Whether `account_uuid` has a daily limit and spent it today (UTC, the
/// day `usage_daily_account` books under), from the store's LIVE spend.
pub fn daily_limit_hit(
    s: &Store,
    account_uuid: &str,
    now: i64,
) -> Result<Option<DailyLimitHit>, IpcError> {
    let Some(limit) = crate::service::add_account::daily_limit_usd(s, account_uuid) else {
        return Ok(None);
    };
    let today = now.div_euclid(86_400);
    let micros = s
        .account_live_cost_by_day(account_uuid, today)?
        .get(&today)
        .copied()
        .unwrap_or(0);
    let spent = micros as f64 / 1_000_000.0;
    Ok((spent >= limit).then_some(DailyLimitHit {
        limit_usd: limit,
        spent_usd: spent,
    }))
}

/// Refuse a start under the login `profile` on `host_alias` whose account
/// spent its daily limit today (`E_ACCOUNT_LIMIT`). Unlike
/// [`refuse_over_limit`] a person cannot start anyway: the limit is the
/// person's own cap, raised or cleared through `add_account` (review w49-1). A login with
/// no account or no limit is never refused.
pub fn refuse_over_daily_limit(
    s: &Store,
    host_alias: &str,
    profile: Option<&str>,
    now: i64,
) -> Result<(), IpcError> {
    let Some(host) = s.get_host_row(host_alias)? else {
        return Ok(());
    };
    let profile = profile.map(str::trim).filter(|p| !p.is_empty());
    let Some(login) = logins_with(&host, |_| None)
        .into_iter()
        .find(|l| l.profile.as_deref() == profile)
    else {
        return Ok(());
    };
    let Some(hit) = daily_limit_hit(s, &login.account_uuid, now)? else {
        return Ok(());
    };
    let who = match profile {
        Some(p) => format!("profile {p} on {host_alias}"),
        None => format!("{host_alias}'s own login"),
    };
    Err(IpcError::new(
        codes::E_ACCOUNT_LIMIT,
        format!(
            "the account of {who} {}; it resets at 00:00 UTC. To raise or clear the limit, \
             add the key to that profile again with a new daily limit (+ Add account → API key), \
             or ask Control to set it (add_account daily_limit)",
            hit.reason()
        ),
    )
    .with_details(serde_json::json!({
        "account_uuid": login.account_uuid,
        "daily_limit_usd": hit.limit_usd,
        "spent_usd": hit.spent_usd,
    })))
}

/// [`LoginAccount`] of the login `profile` on `host_alias` (`None` = the
/// host's own). `None` for an unknown host or a login not on a known
/// account.
pub fn login_account(
    s: &Store,
    host_alias: &str,
    profile: Option<&str>,
    now: i64,
) -> Result<Option<LoginAccount>, IpcError> {
    login_account_on(s, host_alias, profile, None, now)
}

/// [`login_account`] for a start on `launch_model` ([`used_pct_on`]).
pub fn login_account_on(
    s: &Store,
    host_alias: &str,
    profile: Option<&str>,
    launch_model: Option<&str>,
    now: i64,
) -> Result<Option<LoginAccount>, IpcError> {
    let profile = profile.map(str::trim).filter(|p| !p.is_empty());
    Ok(login_accounts_on(s, host_alias, launch_model, now)?
        .into_iter()
        .find(|l| l.login.profile.as_deref() == profile))
}

/// Every login on `host_alias` that is on a known account, the host's own
/// first, as [`LoginAccount`]s: the routine editor's Account picker (gap
/// plan G2.3). Empty for an unknown host.
pub fn login_accounts(
    s: &Store,
    host_alias: &str,
    now: i64,
) -> Result<Vec<LoginAccount>, IpcError> {
    login_accounts_on(s, host_alias, None, now)
}

/// [`login_accounts`] for a start on `launch_model` ([`used_pct_on`]).
pub fn login_accounts_on(
    s: &Store,
    host_alias: &str,
    launch_model: Option<&str>,
    now: i64,
) -> Result<Vec<LoginAccount>, IpcError> {
    let Some(host) = s.get_host_row(host_alias)? else {
        return Ok(Vec::new());
    };
    let snaps = s.latest_usage_snapshots()?;
    let pause_at = pause_at_pct(s);
    let logins = logins_with(&host, |uuid| {
        snaps.iter().find(|r| r.account_uuid == uuid).and_then(|r| {
            login_used_on(&r.usage, Some(r.fetched_at), now, launch_model)
                .map(|u| (u, Some(r.fetched_at)))
        })
    });
    if logins.is_empty() {
        return Ok(Vec::new());
    }
    let accounts = s.list_accounts()?;
    logins
        .into_iter()
        .map(|login| {
            let daily = daily_limit_hit(s, &login.account_uuid, now)?;
            Ok(LoginAccount {
                host_alias: host_alias.to_string(),
                over: login.used_pct.is_some_and(|u| u >= pause_at) || daily.is_some(),
                email: accounts
                    .iter()
                    .find(|a| a.uuid == login.account_uuid)
                    .and_then(|a| a.email.clone()),
                daily,
                login,
            })
        })
        .collect::<Result<Vec<_>, IpcError>>()
}

/// Whether automation (a routine, the mission loop) should leave the login
/// `profile` on `host_alias` alone: its account is at or past
/// `accounts.pause_at` ([`login_account`]). `None` when under the line,
/// without a reading, for a login that is not on a known account, or for an
/// unknown host: nothing here refuses what it cannot measure.
pub fn over_limit(
    s: &Store,
    host_alias: &str,
    profile: Option<&str>,
    now: i64,
) -> Result<Option<OverLimit>, IpcError> {
    over_limit_on(s, host_alias, profile, None, now)
}

/// [`over_limit`] for a start on `launch_model`: that model's own weekly
/// window counts too ([`used_pct_on`], review w10-5).
pub fn over_limit_on(
    s: &Store,
    host_alias: &str,
    profile: Option<&str>,
    launch_model: Option<&str>,
    now: i64,
) -> Result<Option<OverLimit>, IpcError> {
    let Some(a) = login_account_on(s, host_alias, profile, launch_model, now)?.filter(|a| a.over)
    else {
        return Ok(None);
    };
    let pause_at = pause_at_pct(s);
    let resets_at = s
        .latest_usage_snapshots()?
        .into_iter()
        .find(|r| r.account_uuid == a.login.account_uuid)
        .and_then(|r| over_resets_at(&r.usage, r.fetched_at, pause_at, now, launch_model));
    Ok(Some(OverLimit {
        host_alias: a.host_alias,
        login: a.login,
        pause_at_pct: pause_at,
        daily: a.daily,
        email: a.email,
        resets_at,
    }))
}

/// The login on `host_alias` with the most headroom on an account other than
/// `not_account`: signed in, with a reading under `accounts.pause_at` (from
/// the store's newest snapshots), and for work in `project_id` never one on
/// an account the project forbids (`service::project_accounts`). `None` when
/// no such login exists or the host is unknown.
pub fn freer_login_for(
    s: &Store,
    project_id: Option<i64>,
    host_alias: &str,
    not_account: &str,
    now: i64,
) -> Result<Option<HostLogin>, IpcError> {
    freer_login_on(s, project_id, host_alias, not_account, None, now)
}

/// [`freer_login_for`] for a start on `launch_model` ([`used_pct_on`]).
pub fn freer_login_on(
    s: &Store,
    project_id: Option<i64>,
    host_alias: &str,
    not_account: &str,
    launch_model: Option<&str>,
    now: i64,
) -> Result<Option<HostLogin>, IpcError> {
    let forbidden =
        crate::service::project_accounts::forbidden_accounts_on(s, project_id, host_alias)?;
    best_login(s, host_alias, now, false, launch_model, |l| {
        l.account_uuid != not_account && !forbidden.contains(&l.account_uuid)
    })
}

/// The signed-in login on `host_alias` that `keep` keeps with the most
/// headroom: under `accounts.pause_at` first; then one with no reading
/// whose account's daily limit is not spent ([`unmeasured_pick`]); with
/// `any_reading`, failing that, the least used of the rest. Within each, a login a conflict names
/// ([`HostLogin::conflicted`]) only when no other is kept (review w09-9).
/// Use is read for a start on `launch_model` ([`used_pct_on`]). `None`
/// when none is kept or the host is unknown.
fn best_login(
    s: &Store,
    host_alias: &str,
    now: i64,
    any_reading: bool,
    launch_model: Option<&str>,
    keep: impl Fn(&HostLogin) -> bool,
) -> Result<Option<HostLogin>, IpcError> {
    let Some(host) = s.get_host_row(host_alias)? else {
        return Ok(None);
    };
    let snaps = s.latest_usage_snapshots()?;
    let pause_at = pause_at_pct(s);
    let flagged = Flagged::in_store(s);
    let all = logins_with(&host, |uuid| {
        snaps.iter().find(|r| r.account_uuid == uuid).and_then(|r| {
            login_used_on(&r.usage, Some(r.fetched_at), now, launch_model)
                .map(|u| (u, Some(r.fetched_at)))
        })
    });
    let kept: Vec<HostLogin> = flag(all, host_alias, &flagged)
        .into_iter()
        .filter(|l| {
            keep(l) && !crate::service::login_health::is_signed_out(&host, l.profile.as_deref())
        })
        .collect();
    // A login with room is one whose account has not spent its daily limit
    // either: a reading whose windows reset reads 0% (w31-2), and the start
    // would still be refused on such an account (review w42-3).
    let least = |under: bool| {
        min_pick(
            kept.iter().filter_map(|l| {
                let u = l.used_pct.unwrap_or(100.0);
                (!under
                    || (l.used_pct.is_some_and(|u| u < pause_at)
                        && !daily_spent(s, &l.account_uuid, now)))
                .then_some((u, l))
            }),
            now,
        )
        .cloned()
    };
    // Then a login with no reading whose account has not spent its daily
    // limit, before one measured past the line (review w08-4).
    let unmeasured = || {
        unmeasured_pick(
            kept.iter()
                .filter(|l| l.used_pct.is_none() && !daily_spent(s, &l.account_uuid, now)),
        )
        .cloned()
    };
    Ok(least(true)
        .or_else(unmeasured)
        .or_else(|| if any_reading { least(false) } else { None }))
}

/// Whether `account_uuid` has spent its daily limit today: a login on it is
/// refused at the start whatever anyone says, so stepping off a forbidden or
/// signed-out login never lands on it. A failed read counts as spent.
pub(crate) fn daily_spent(s: &Store, account_uuid: &str, now: i64) -> bool {
    !daily_limit_hit(s, account_uuid, now).is_ok_and(|h| h.is_none())
}

/// The login a start that nobody chose a login for runs under on
/// `host_alias`: `profile` (`None` = the host's own), unless its account is
/// at or past `accounts.pause_at` ([`over_limit`]) and another login on the
/// host has headroom ([`freer_login_for`]), which it takes instead. Nothing
/// here refuses: with no freer login the start keeps `profile`, and the
/// start's own checks report a spent login. For work in `project_id`
/// (`None`: no project), a login on an account the project forbids
/// (`service::project_accounts`) gives way to the allowed login on the host
/// with the most headroom, under the line or not (a spent allowed login is
/// the start's to report, a forbidden one is refused outright); and a freer
/// login is never a forbidden one. With no allowed login on the host it
/// keeps `profile`, and the start refuses it.
pub fn login_with_headroom_for(
    s: &Store,
    project_id: Option<i64>,
    host_alias: &str,
    profile: Option<&str>,
    now: i64,
) -> Result<Option<String>, IpcError> {
    login_with_headroom_on(s, project_id, host_alias, profile, None, now)
}

/// [`login_with_headroom_for`] for a start on `launch_model`: use is read
/// with that model's own weekly window ([`used_pct_on`], review w10-5).
pub fn login_with_headroom_on(
    s: &Store,
    project_id: Option<i64>,
    host_alias: &str,
    profile: Option<&str>,
    launch_model: Option<&str>,
    now: i64,
) -> Result<Option<String>, IpcError> {
    let profile = profile.map(str::trim).filter(|p| !p.is_empty());
    // Host-aware (review w09-2 / w01-3): an org the host is filed under
    // forbids like the project's own, as `refuse_forbidden` counts it.
    let forbidden =
        crate::service::project_accounts::forbidden_accounts_on(s, project_id, host_alias)?;
    if !forbidden.is_empty() {
        let account = login_account(s, host_alias, profile, now)?.map(|a| a.login.account_uuid);
        if account.is_some_and(|a| forbidden.contains(&a)) {
            return Ok(best_login(s, host_alias, now, true, launch_model, |l| {
                !forbidden.contains(&l.account_uuid) && !daily_spent(s, &l.account_uuid, now)
            })?
            .map_or_else(|| profile.map(str::to_string), |l| l.profile));
        }
    }
    // A login fleet knows is signed out would start at `/login`: it gives
    // way to the signed-in, allowed login with the most headroom, under the
    // line or not, as a forbidden one does. With none signed in it is kept,
    // and the start reports it.
    if let Some(host) = s.get_host_row(host_alias)? {
        if crate::service::login_health::is_signed_out(&host, profile) {
            return Ok(best_login(s, host_alias, now, true, launch_model, |l| {
                !forbidden.contains(&l.account_uuid) && !daily_spent(s, &l.account_uuid, now)
            })?
            .map_or_else(|| profile.map(str::to_string), |l| l.profile));
        }
    }
    let Some(over) = over_limit_on(s, host_alias, profile, launch_model, now)? else {
        return Ok(profile.map(str::to_string));
    };
    Ok(freer_login_on(
        s,
        project_id,
        host_alias,
        &over.login.account_uuid,
        launch_model,
        now,
    )?
    .map_or_else(|| profile.map(str::to_string), |l| l.profile))
}

/// The login on `host` that stands for the login `profile`, which a rule or
/// a grant named for the host `named_for`, when the start lands on `host`
/// instead (a fallback host, the caller's host, the host of earlier work;
/// review w06-2 / w06-3). The login there on the same account, the same name
/// first; with the account not known at `named_for`, the same name when it
/// is signed in to a known account on `host`; else the login nobody named
/// would take ([`login_with_headroom_for`] from the host's own). Never a
/// name `host` does not list: `PROFILE_LINKS` would create it empty and the
/// session would wait at `/login`. Kept as named on the host it was named
/// for, and on a host whose logins fleet has not read yet.
pub fn login_carried_to(
    s: &Store,
    project_id: Option<i64>,
    named_for: &str,
    host: &str,
    profile: &str,
    now: i64,
) -> Result<Option<String>, IpcError> {
    let keep = || Ok(Some(profile.to_string()));
    if named_for == host {
        return keep();
    }
    let Some(row) = s.get_host_row(host)? else {
        return keep();
    };
    if row.claude_profiles.is_none() && row.account_uuid.is_none() {
        return keep();
    }
    let there: Vec<HostLogin> = login_accounts(s, host, now)?
        .into_iter()
        .map(|l| l.login)
        .filter(|l| !l.signed_out)
        .collect();
    let same_name = |l: &&HostLogin| l.profile.as_deref() == Some(profile);
    match login_account(s, named_for, Some(profile), now)?.map(|a| a.login.account_uuid) {
        Some(account) => {
            let mut on = there.iter().filter(|l| l.account_uuid == account);
            let first = on.clone().find(same_name).or_else(|| on.next());
            if let Some(l) = first {
                return Ok(l.profile.clone());
            }
        }
        // No account to map by: the same name is kept where the host
        // lists it, account read or not (review r5-01-4).
        None => {
            if login_listed_on(s, host, profile, now)? {
                return keep();
            }
        }
    }
    login_with_headroom_for(s, project_id, host, None, now)
}

/// Whether a start may name the login `profile` on `host`: the host lists
/// the profile and it is not signed out. A listed profile with no account
/// fleet can read (Bedrock, Vertex, an `apiKeyHelper`) cannot be judged
/// and counts as listed (review r5-01-4). `true` as well for a host fleet
/// has not read the logins of (or does not know).
pub fn login_listed_on(s: &Store, host: &str, profile: &str, now: i64) -> Result<bool, IpcError> {
    let Some(row) = s.get_host_row(host)? else {
        return Ok(true);
    };
    if row.claude_profiles.is_none() && row.account_uuid.is_none() {
        return Ok(true);
    }
    let profile = profile.trim();
    if !row
        .claude_profiles
        .iter()
        .flatten()
        .any(|p| p.name == profile)
    {
        return Ok(false);
    }
    Ok(match login_account(s, host, Some(profile), now)? {
        Some(l) => !l.login.signed_out,
        None => !row
            .signed_out_logins
            .iter()
            .any(|n| n.profile.as_deref() == Some(profile)),
    })
}

/// Step 4.4 on a start that did not come through the desktop's own dialog
/// (an MCP or hub `new_session`): refuse a login at or past
/// `accounts.pause_at` with `E_ACCOUNT_LIMIT`, naming its account and the
/// login on the host with the most headroom, unless the caller says the
/// person chose to start anyway (`over_limit_ok`). From the store's newest
/// usage readings, as [`over_limit`]: a login without a reading, or not on
/// a known account, is never refused.
pub fn refuse_over_limit(
    s: &Store,
    host_alias: &str,
    profile: Option<&str>,
    now: i64,
) -> Result<(), IpcError> {
    refuse_over_limit_for(s, None, host_alias, profile, now)
}

/// [`refuse_over_limit`] for a start in `project_id`: the login it names
/// instead is never one on an account the project forbids.
pub fn refuse_over_limit_for(
    s: &Store,
    project_id: Option<i64>,
    host_alias: &str,
    profile: Option<&str>,
    now: i64,
) -> Result<(), IpcError> {
    refuse_over_limit_on(s, project_id, host_alias, profile, None, now)
}

/// [`refuse_over_limit_for`] for a start on `launch_model`: that model's
/// own weekly window counts too ([`used_pct_on`], review w10-5), and the
/// login it names instead has room for that model.
pub fn refuse_over_limit_on(
    s: &Store,
    project_id: Option<i64>,
    host_alias: &str,
    profile: Option<&str>,
    launch_model: Option<&str>,
    now: i64,
) -> Result<(), IpcError> {
    let Some(over) = over_limit_on(s, host_alias, profile, launch_model, now)? else {
        return Ok(());
    };
    if over.daily.is_some() {
        // A spent daily limit is no question to answer: `over_limit_ok`
        // does not pass it (`sessions::new_session` refuses it too).
        return refuse_over_daily_limit(s, host_alias, profile, now);
    }
    let pause_at = over.pause_at_pct;
    let suggestion = freer_login_on(
        s,
        project_id,
        host_alias,
        &over.login.account_uuid,
        launch_model,
        now,
    )?;
    let email = |uuid: &str| {
        s.list_accounts()
            .ok()
            .and_then(|a| a.into_iter().find(|a| a.uuid == uuid))
            .and_then(|a| a.email)
            .unwrap_or_else(|| uuid.to_string())
    };
    let account = email(&over.login.account_uuid);
    // None on this host: the best login on another host (control review F5).
    let elsewhere = if suggestion.is_none() {
        let want = crate::service::placement::Want {
            not_account: Some(over.login.account_uuid.clone()),
            not_host: Some(host_alias.to_string()),
            model: launch_model.map(str::to_string),
            ..Default::default()
        };
        crate::service::placement::suggest_with(
            s,
            project_id,
            &want,
            crate::service::hub::local_host_enabled(),
            now,
        )
        .ok()
        .and_then(|p| p.candidates.into_iter().next())
    } else {
        None
    };
    let instead = match (&suggestion, &elsewhere) {
        (Some(l), _) => format!(
            "; {} has headroom ({:.0}% used): start with profile {}",
            email(&l.account_uuid),
            l.used_pct.unwrap_or_default(),
            match &l.profile {
                Some(p) => format!("\"{p}\""),
                None => "unset (the host's own login)".to_string(),
            }
        ),
        (None, Some(c)) => format!(
            "; no other login on this host has headroom, but {} on {} does ({}): start there with host_alias \"{}\" and profile {}",
            email(&c.account_uuid),
            c.host_alias,
            c.used_pct
                .map_or_else(|| "no reading".to_string(), |u| format!("{u:.0}% used")),
            c.host_alias,
            match &c.profile {
                Some(p) => format!("\"{p}\""),
                None => "unset (the host's own login)".to_string(),
            }
        ),
        (None, None) => "; no other login on this host or any other has headroom".to_string(),
    };
    Err(IpcError::new(
        codes::E_ACCOUNT_LIMIT,
        format!(
            "{}{instead}, or pass over_limit_ok: true once the person chose to start anyway",
            // The state names the account by email when it knows one.
            match &over.email {
                Some(_) => over.state(),
                None => format!("{account}: {}", over.state()),
            }
        ),
    )
    .with_details(serde_json::json!({
            "account_uuid": over.login.account_uuid,
            "used_pct": over.login.used_pct,
            "pause_at_pct": pause_at,
            "suggested_profile": suggestion.as_ref().map(|l| l.profile.clone().unwrap_or_default())
                .or_else(|| elsewhere.as_ref().map(|c| c.profile.clone().unwrap_or_default())),
            "suggested_account_uuid": suggestion.as_ref().map(|l| l.account_uuid.clone())
                .or_else(|| elsewhere.as_ref().map(|c| c.account_uuid.clone())),
            "suggested_host": suggestion.as_ref().map(|_| host_alias.to_string())
                .or_else(|| elsewhere.as_ref().map(|c| c.host_alias.clone())),
            // Review w16-2: the desktop builds its sentence from these
            // details, and names the login with room by its account.
            "suggested_email": suggestion.as_ref().map(|l| email(&l.account_uuid))
                .or_else(|| elsewhere.as_ref().map(|c| email(&c.account_uuid))),
    })))
}

/// Whether the account `account_uuid` is at its usage limit at `now`: a
/// live window (the `launch_model`'s own weekly one included) at 100%, what
/// pauses a session row (`Facts::limit_for`), not `accounts.pause_at`.
/// Send later's "when the limit resets" (M15 step G1.8) holds a prompt only
/// while this is known (review w07-4); `false` without a reading or once
/// the windows have reset.
pub fn account_at_limit_on(
    s: &Store,
    account_uuid: &str,
    now: i64,
    launch_model: Option<&str>,
) -> Result<bool, IpcError> {
    let used = s
        .latest_usage_snapshots()?
        .into_iter()
        .find(|r| r.account_uuid == account_uuid)
        .and_then(|r| used_pct_on(&r.usage, Some(r.fetched_at), now, launch_model));
    Ok(used.is_some_and(|u| u >= 100.0))
}

#[derive(Debug, Clone, Serialize, Deserialize, rmcp::schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars", rename = "CheckAccountHeadroomParams")]
pub struct CheckAccountHeadroomArgs {
    /// The host the session runs or will run on.
    pub host_alias: String,
    /// The login to start or switch to: a profile name, or `None` / `""`
    /// for the host's own.
    #[serde(default)]
    pub profile: Option<String>,
    /// The project the work is in: the suggestion is never a login on an
    /// account it forbids.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<i64>,
    /// The model the session runs or will run on (`claude --model`: an
    /// alias or an id): its own weekly window (`seven_day_opus` /
    /// `seven_day_sonnet`) counts toward every login's use. Omitted: the
    /// host's default model, which reads the 5-hour and weekly windows
    /// alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// [`Headroom::suggestion`] again without the accounts `forbidden` names:
/// a suggestion on one gives way to the next allowed login with room.
fn without_forbidden(mut h: Headroom, host: &HostRow, forbidden: &[String], now: i64) -> Headroom {
    if forbidden.is_empty()
        || h.suggestion
            .as_ref()
            .is_none_or(|l| !forbidden.contains(&l.account_uuid))
    {
        return h;
    }
    let current = h.chosen.as_ref().map(|c| c.account_uuid.clone());
    let pause_at = h.pause_at_pct;
    h.suggestion = min_pick(
        h.logins
            .iter()
            .filter(|l| Some(&l.account_uuid) != current.as_ref())
            .filter(|l| !forbidden.contains(&l.account_uuid))
            .filter(|l| !crate::service::login_health::is_signed_out(host, l.profile.as_deref()))
            .filter_map(|l| l.used_pct.filter(|u| *u < pause_at).map(|u| (u, l))),
        now,
    )
    .or_else(|| {
        unmeasured_pick(h.logins.iter().filter(|l| {
            Some(&l.account_uuid) != current.as_ref()
                && !forbidden.contains(&l.account_uuid)
                && !crate::service::login_health::is_signed_out(host, l.profile.as_deref())
        }))
    })
    .cloned();
    h
}

/// `check_account_headroom`: [`headroom`] for a host in the store, from the
/// usage cache, at the stored `accounts.pause_at`. `E_NOTFOUND` for an
/// unknown host.
pub fn check_account_headroom(
    args: &CheckAccountHeadroomArgs,
    store: &Mutex<Store>,
    cache: &Mutex<UsageCache>,
    now: i64,
) -> Result<Headroom, IpcError> {
    let ((host, pause_at, accounts), forbidden, flagged) = {
        let s = crate::ipc_error::lock(store)?;
        (
            host_and_line(&s, args)?,
            crate::service::project_accounts::forbidden_accounts_on(
                &s,
                args.project_id,
                &args.host_alias,
            )?,
            Flagged::in_store(&s),
        )
    };
    let usage: Vec<AccountUsageSnapshot> = {
        let c = cache.lock().unwrap_or_else(|e| e.into_inner());
        accounts.iter().map(|a| c.snapshot(&a.uuid)).collect()
    };
    let h = headroom_on(
        &host,
        args.profile.as_deref(),
        &usage,
        pause_at,
        now,
        args.model.as_deref(),
        &flagged,
    );
    Ok(without_forbidden(h, &host, &forbidden, now))
}

/// The hub's `check_account_headroom` (contract 14): [`headroom`] from what
/// the hub's bus followed, the same answers its `account_usage` tool serves,
/// so a phone can offer Switch to the login with headroom. An account the bus
/// has no answer for reads as unknown use, as an unfetched one does on the
/// desktop. `E_NOTFOUND` for an unknown host.
pub fn served_check_account_headroom(
    args: &CheckAccountHeadroomArgs,
    store: &Mutex<Store>,
    now: i64,
) -> Result<Headroom, IpcError> {
    let s = crate::ipc_error::lock(store)?;
    let (host, pause_at, _) = host_and_line(&s, args)?;
    let forbidden = crate::service::project_accounts::forbidden_accounts_on(
        &s,
        args.project_id,
        &args.host_alias,
    )?;
    let usage = s.bus_account_usage();
    let h = headroom_on(
        &host,
        args.profile.as_deref(),
        &usage,
        pause_at,
        now,
        args.model.as_deref(),
        &Flagged::in_store(&s),
    );
    let mut h = without_forbidden(h, &host, &forbidden, now);
    h.refusal = crate::service::run_login::stop(
        &s,
        args.project_id,
        &args.host_alias,
        args.profile.as_deref(),
        now,
    )?
    .map(|st| {
        let e = st.into_error();
        HeadroomRefusal {
            code: e.code,
            message: e.message,
        }
    });
    Ok(h)
}

fn host_and_line(
    s: &Store,
    args: &CheckAccountHeadroomArgs,
) -> Result<(HostRow, f64, Vec<crate::store::AccountRow>), IpcError> {
    crate::validate::host_alias(&args.host_alias)?;
    let host = s.get_host_row(&args.host_alias)?.ok_or_else(|| {
        IpcError::new(
            codes::E_NOTFOUND,
            format!("no host {} to check the accounts of", args.host_alias),
        )
    })?;
    Ok((host, pause_at_pct(s), s.list_accounts()?))
}

/// Test seam: mark `alias` reachable with a Claude Code that can take work.
#[cfg(test)]
pub(crate) fn ready_host(s: &Store, alias: &str) {
    s.conn_for_test()
        .execute(
            "UPDATE hosts SET reachable = 1, claude_version = '2.1' WHERE alias = ?1",
            [alias],
        )
        .unwrap();
}

/// Test seam: put `host_alias`'s login `profile` (its own for `None`) on
/// account `uuid`, with a stored reading of `pct` used in both windows.
#[cfg(test)]
pub(crate) fn seed_usage(
    s: &Store,
    host_alias: &str,
    profile: Option<&str>,
    uuid: &str,
    pct: f64,
    now: i64,
) {
    use crate::service::account_usage::AccountUsage;
    use crate::store::{AccountRow, UsageSnapshotRow};
    let _ = s.insert_host(host_alias, None);
    s.upsert_account(&AccountRow {
        uuid: uuid.into(),
        ..Default::default()
    })
    .unwrap();
    match profile {
        None => s.set_host_account(host_alias, Some(uuid)).unwrap(),
        Some(p) => {
            let mut list = s
                .get_host_row(host_alias)
                .unwrap()
                .and_then(|h| h.claude_profiles)
                .unwrap_or_default();
            list.retain(|x| x.name != p);
            list.push(crate::store::HostProfileRow {
                name: p.into(),
                account_uuid: Some(uuid.into()),
                email: None,
                credential: None,
            });
            s.set_host_profiles(host_alias, &list).unwrap();
        }
    }
    let w = Some(Window {
        utilization: pct,
        resets_at: Some(now + 3_600),
    });
    s.insert_usage_snapshot(&UsageSnapshotRow {
        account_uuid: uuid.into(),
        fetched_at: now - 60,
        usage: AccountUsage {
            five_hour: w.clone(),
            seven_day: w,
            seven_day_opus: None,
            seven_day_sonnet: None,
        },
        subscription: None,
        source_host: None,
    })
    .unwrap();
}

/// Test seam: give account `uuid` a daily limit of `limit_usd` and book
/// `spent_usd` of live spend on it today (UTC).
#[cfg(test)]
pub(crate) fn seed_daily_spend(s: &Store, uuid: &str, limit_usd: f64, spent_usd: f64, now: i64) {
    crate::service::add_account::set_daily_limit(s, uuid, Some(limit_usd)).unwrap();
    s.conn_for_test()
        .execute(
            "INSERT INTO usage_daily_account (day, account_uuid, model, backfill, cost_micros) \
             VALUES (?1, ?2, 'm', 0, ?3)",
            rusqlite::params![
                now.div_euclid(86_400),
                uuid,
                (spent_usd * 1_000_000.0) as i64
            ],
        )
        .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::account_usage::{AccountUsage, UsageOutcomeKind};
    use crate::store::HostProfileRow;

    const NOW: i64 = 1_000;

    /// Review w08-4: mac's own login is at 95%, its `api` profile is on an
    /// API-key account, which is never polled and so has no reading. A
    /// start that names mac takes `api` (placement would), unless that
    /// account's daily limit is spent; a login measured under the line
    /// still comes first.
    #[test]
    fn a_login_with_no_reading_is_taken_before_giving_up() {
        let s = Store::open_in_memory().unwrap();
        seed_usage(&s, "mac", None, "acct-full", 95.0, NOW);
        let mut list = s
            .get_host_row("mac")
            .unwrap()
            .and_then(|h| h.claude_profiles)
            .unwrap_or_default();
        list.push(HostProfileRow {
            name: "api".into(),
            account_uuid: Some("apikey-0123456789abcdef".into()),
            email: None,
            credential: None,
        });
        s.set_host_profiles("mac", &list).unwrap();
        assert_eq!(
            login_with_headroom_for(&s, None, "mac", None, NOW).unwrap(),
            Some("api".into())
        );
        let freer = freer_login_for(&s, None, "mac", "acct-full", NOW).unwrap();
        assert_eq!(freer.and_then(|l| l.profile).as_deref(), Some("api"));
        // A spent daily limit takes it out.
        seed_daily_spend(&s, "apikey-0123456789abcdef", 1.0, 2.0, NOW);
        assert_eq!(
            login_with_headroom_for(&s, None, "mac", None, NOW).unwrap(),
            None
        );
        // A measured login under the line beats it.
        seed_usage(&s, "mac", Some("work"), "acct-free", 20.0, NOW);
        assert_eq!(
            login_with_headroom_for(&s, None, "mac", None, NOW).unwrap(),
            Some("work".into())
        );
    }

    /// Review w42-3: a login with room by its windows (a reading whose
    /// windows reset reads 0%) whose account spent its daily limit is not
    /// the freer login: the start would be refused there.
    #[test]
    fn a_measured_login_whose_daily_limit_is_spent_is_not_the_freer_one() {
        let s = Store::open_in_memory().unwrap();
        seed_usage(&s, "mac", None, "acct-full", 95.0, NOW);
        seed_usage(&s, "mac", Some("spent"), "acct-spent", 0.0, NOW);
        seed_usage(&s, "mac", Some("room"), "acct-room", 40.0, NOW);
        let pick = |s: &Store| {
            freer_login_for(s, None, "mac", "acct-full", NOW)
                .unwrap()
                .and_then(|l| l.profile)
        };
        assert_eq!(pick(&s).as_deref(), Some("spent"), "0% ranks first");
        seed_daily_spend(&s, "acct-spent", 1.0, 2.0, NOW);
        assert_eq!(pick(&s).as_deref(), Some("room"));
    }

    /// Step 4.4 server-side: a login past the line is refused with the
    /// account named and the login with headroom offered; under the line,
    /// without a reading, or confirmed by the caller, a start goes ahead.
    #[test]
    fn a_start_past_pause_at_is_refused_and_names_the_login_with_headroom() {
        let s = Store::open_in_memory().unwrap();
        seed_usage(&s, "mac", None, "acct-full", 95.0, NOW);
        seed_usage(&s, "mac", Some("work"), "acct-free", 20.0, NOW);
        let err = refuse_over_limit(&s, "mac", None, NOW).unwrap_err();
        assert_eq!(err.code, codes::E_ACCOUNT_LIMIT);
        assert!(err.message.contains("acct-full"), "{}", err.message);
        assert!(err.message.contains("profile \"work\""), "{}", err.message);
        assert!(err.message.contains("over_limit_ok"), "{}", err.message);
        let details = err.details.clone().unwrap();
        assert_eq!(details["suggested_profile"], "work");
        assert_eq!(details["suggested_account_uuid"], "acct-free");
        // Review w16-2: the account the desktop names (its uuid here, with no
        // email known; the desktop shows only an address).
        assert_eq!(details["suggested_email"], "acct-free");
        // The login with headroom starts, and an unknown login is not refused.
        assert!(refuse_over_limit(&s, "mac", Some("work"), NOW).is_ok());
        assert!(refuse_over_limit(&s, "mac", Some("fresh"), NOW).is_ok());
        assert!(refuse_over_limit(&s, "nowhere", None, NOW).is_ok());
        // Nothing with headroom: still refused, and it says so.
        seed_usage(&s, "mac", Some("work"), "acct-busy", 97.0, NOW);
        let err = refuse_over_limit(&s, "mac", None, NOW).unwrap_err();
        assert!(err.message.contains("no other login"), "{}", err.message);
    }

    /// Review w09-9: two profiles on one account are a login conflict; a
    /// login fleet picks is never one of them while another has room, and
    /// one of them is still taken when nothing else is left.
    #[test]
    fn a_conflicted_login_is_picked_last_but_still_picked() {
        let s = Store::open_in_memory().unwrap();
        seed_usage(&s, "mac", None, "acct-full", 95.0, NOW);
        seed_usage(&s, "mac", Some("free"), "acct-free", 60.0, NOW);
        seed_usage(&s, "mac", Some("dup1"), "acct-dup", 10.0, NOW);
        let mut list = s
            .get_host_row("mac")
            .unwrap()
            .unwrap()
            .claude_profiles
            .unwrap();
        list.push(HostProfileRow {
            name: "dup2".into(),
            account_uuid: Some("acct-dup".into()),
            email: None,
            credential: None,
        });
        s.set_host_profiles("mac", &list).unwrap();
        assert_eq!(
            login_with_headroom_for(&s, None, "mac", None, NOW).unwrap(),
            Some("free".into())
        );
        let err = refuse_over_limit(&s, "mac", None, NOW).unwrap_err();
        assert_eq!(err.details.unwrap()["suggested_profile"], "free");
        // The headroom check marks them and suggests the other.
        let usage = s.bus_account_usage();
        let host = s.get_host_row("mac").unwrap().unwrap();
        let flagged = Flagged::of(&s.list_hosts().unwrap());
        let h = headroom_on(&host, None, &usage, 90.0, NOW, None, &flagged);
        assert!(h.logins.iter().any(|l| l.conflicted));
        // Nothing else left: the flagged login is used, not refused.
        seed_usage(&s, "mac", Some("free"), "acct-busy", 97.0, NOW);
        assert_eq!(
            login_with_headroom_for(&s, None, "mac", None, NOW).unwrap(),
            Some("dup1".into())
        );
    }

    /// Review w10-5: a model's own weekly window counts for a start on that
    /// model, and for no other.
    #[test]
    fn a_models_weekly_window_counts_only_for_a_start_on_that_model() {
        use crate::store::UsageSnapshotRow;
        let s = Store::open_in_memory().unwrap();
        seed_usage(&s, "mac", None, "acct-a", 40.0, NOW - 100);
        seed_usage(&s, "mac", Some("work"), "acct-b", 50.0, NOW - 100);
        let opus_full = AccountUsage {
            five_hour: Some(Window {
                utilization: 40.0,
                resets_at: Some(NOW + 3_600),
            }),
            seven_day: Some(Window {
                utilization: 60.0,
                resets_at: Some(NOW + 86_400),
            }),
            seven_day_opus: Some(Window {
                utilization: 100.0,
                resets_at: Some(NOW + 86_400),
            }),
            seven_day_sonnet: None,
        };
        assert_eq!(used_pct_on(&opus_full, Some(NOW), NOW, None), Some(60.0));
        assert_eq!(
            used_pct_on(&opus_full, Some(NOW), NOW, Some("sonnet")),
            Some(60.0)
        );
        assert_eq!(
            used_pct_on(&opus_full, Some(NOW), NOW, Some("opus[1m]")),
            Some(100.0)
        );
        s.insert_usage_snapshot(&UsageSnapshotRow {
            account_uuid: "acct-a".into(),
            fetched_at: NOW - 10,
            usage: opus_full,
            subscription: None,
            source_host: None,
        })
        .unwrap();
        assert!(over_limit(&s, "mac", None, NOW).unwrap().is_none());
        assert!(over_limit_on(&s, "mac", None, Some("sonnet"), NOW)
            .unwrap()
            .is_none());
        let over = over_limit_on(&s, "mac", None, Some("opus"), NOW)
            .unwrap()
            .unwrap();
        assert_eq!(over.resets_at, Some(NOW + 86_400));
        assert!(refuse_over_limit_for(&s, None, "mac", None, NOW).is_ok());
        let err = refuse_over_limit_on(&s, None, "mac", None, Some("opus"), NOW).unwrap_err();
        assert_eq!(err.details.unwrap()["suggested_profile"], "work");
        assert_eq!(
            login_with_headroom_on(&s, None, "mac", None, Some("claude-opus-4-5"), NOW).unwrap(),
            Some("work".into())
        );
        assert_eq!(
            login_with_headroom_for(&s, None, "mac", None, NOW).unwrap(),
            None
        );
    }

    /// Control review F5: with no login on the host under the line, the
    /// refusal names the best login on another host (`placement`).
    #[test]
    fn a_refusal_with_no_login_left_on_the_host_names_another_host() {
        let s = Store::open_in_memory().unwrap();
        seed_usage(&s, "mac", None, "acct-full", 95.0, NOW);
        seed_usage(&s, "htz", Some("spare"), "acct-spare", 15.0, NOW);
        ready_host(&s, "htz");
        let err = refuse_over_limit(&s, "mac", None, NOW).unwrap_err();
        assert!(
            err.message
                .contains("acct-spare on htz does (15% used): start there with host_alias \"htz\" and profile \"spare\""),
            "{}",
            err.message
        );
        let d = err.details.unwrap();
        assert_eq!(
            (
                d["suggested_host"].as_str(),
                d["suggested_profile"].as_str()
            ),
            (Some("htz"), Some("spare"))
        );
    }

    fn snap(uuid: &str, five: f64, week: f64) -> AccountUsageSnapshot {
        AccountUsageSnapshot {
            account_uuid: uuid.into(),
            usage: Some(AccountUsage {
                five_hour: Some(Window {
                    utilization: five,
                    resets_at: Some(NOW + 3_600),
                }),
                seven_day: Some(Window {
                    utilization: week,
                    resets_at: Some(NOW + 86_400),
                }),
                seven_day_opus: None,
                seven_day_sonnet: None,
            }),
            subscription: None,
            fetched_at: Some(NOW - 60),
            source_host: None,
            status: UsageOutcomeKind::Ok,
            detail: None,
            next_try_at: 0,
        }
    }

    fn profile(name: &str, uuid: Option<&str>) -> HostProfileRow {
        HostProfileRow {
            name: name.into(),
            account_uuid: uuid.map(Into::into),
            email: None,
            credential: None,
        }
    }

    fn mac() -> HostRow {
        let mut h: HostRow = serde_json::from_value(serde_json::json!({
            "alias": "mac", "ssh_alias": null, "reachable": true, "claude_version": null,
            "tmux_version": null, "hidden": false, "last_pinged_at": 1,
            "account_uuid": "own", "provisioned": true, "transport": "ssh",
        }))
        .unwrap();
        h.claude_profiles = Some(vec![
            profile("work", Some("work")),
            profile("spare", Some("spare")),
            profile("fresh", None),
            profile("twin", Some("own")),
        ]);
        h
    }

    /// The plan's check for 4.4: a start on an account past the line is
    /// refused (asked about) and offered the login with the most headroom.
    #[test]
    fn a_start_over_the_line_is_offered_the_login_with_the_most_headroom() {
        let usage = [
            snap("own", 20.0, 95.0),
            snap("work", 70.0, 40.0),
            snap("spare", 10.0, 30.0),
        ];
        let h = headroom(&mac(), None, &usage, 90.0, NOW);
        assert!(h.over);
        assert_eq!(
            h.chosen.as_ref().unwrap().used_pct,
            Some(95.0),
            "the tighter window"
        );
        let s = h.suggestion.unwrap();
        assert_eq!(s.profile.as_deref(), Some("spare"));
        assert_eq!(s.used_pct, Some(30.0));
        assert_eq!(
            h.logins
                .iter()
                .map(|l| l.profile.as_deref())
                .collect::<Vec<_>>(),
            [None, Some("work"), Some("spare"), Some("twin")],
            "the host's own first; a profile with no login is not a choice"
        );
    }

    /// Review w07-6: a login carries when its reading was taken, and a
    /// days-old reading is suggested only when no fresh one is left.
    #[test]
    fn host_logins_carry_the_readings_age() {
        let usage = [snap("own", 20.0, 30.0)];
        let logins = host_logins(&mac(), &usage, NOW);
        assert_eq!(logins[0].read_at, Some(NOW - 60));
        assert_eq!(logins[1].read_at, None, "no reading, no age");
        let wire = serde_json::to_value(&logins).unwrap();
        assert_eq!(wire[0]["read_at"], NOW - 60);
        assert!(wire[1].get("read_at").is_none(), "{wire}");
    }

    #[test]
    fn a_days_old_reading_ranks_after_a_fresh_one() {
        let mut old = snap("work", 5.0, 5.0);
        old.fetched_at = Some(NOW - 4 * 86_400);
        // Its windows have not reset, so the old number still counts.
        let usage = [
            snap("own", 20.0, 95.0),
            old.clone(),
            snap("spare", 10.0, 30.0),
        ];
        let h = headroom(&mac(), None, &usage, 90.0, NOW);
        assert_eq!(
            h.suggestion.unwrap().profile.as_deref(),
            Some("spare"),
            "30% read a minute ago beats 5% read four days ago"
        );
        // With nothing fresh left, the old reading is still better than none.
        let usage = [snap("own", 20.0, 95.0), old];
        let h = headroom(&mac(), None, &usage, 90.0, NOW);
        assert_eq!(h.suggestion.unwrap().profile.as_deref(), Some("work"));
    }

    /// A project's forbidden account is never the suggestion: the next
    /// allowed login with room is, or none.
    #[test]
    fn a_forbidden_account_is_never_offered() {
        let usage = [
            snap("own", 20.0, 95.0),
            snap("work", 70.0, 40.0),
            snap("spare", 10.0, 30.0),
        ];
        let h = headroom(&mac(), None, &usage, 90.0, NOW);
        let h = without_forbidden(h, &mac(), &["spare".to_string()], NOW);
        assert_eq!(h.suggestion.unwrap().profile.as_deref(), Some("work"));
        let h = headroom(&mac(), None, &usage, 90.0, NOW);
        let h = without_forbidden(h, &mac(), &["spare".to_string(), "work".to_string()], NOW);
        assert_eq!(h.suggestion, None);
        // Nothing forbidden: the answer as it was.
        let h = headroom(&mac(), None, &usage, 90.0, NOW);
        assert_eq!(without_forbidden(h.clone(), &mac(), &[], NOW), h);
    }

    #[test]
    fn under_the_line_there_is_nothing_to_ask() {
        let usage = [snap("own", 20.0, 89.0), snap("spare", 1.0, 1.0)];
        let h = headroom(&mac(), Some(""), &usage, 90.0, NOW);
        assert!(!h.over);
        assert_eq!(h.suggestion, None);
        let h = headroom(&mac(), Some("work"), &usage, 90.0, NOW);
        assert!(!h.over, "no reading is not over");
    }

    #[test]
    fn a_suggestion_is_on_another_account_with_a_reading_under_the_line() {
        // `twin` is another login on the over account: it shares the limit.
        let usage = [snap("own", 100.0, 50.0), snap("work", 95.0, 10.0)];
        let h = headroom(&mac(), Some("twin"), &usage, 90.0, NOW);
        assert!(h.over);
        // Review w08-4: `spare` has no reading (an API-key account is never
        // polled), so it is the suggestion rather than none, as placement
        // would rank it; a login measured under the line still comes first.
        assert_eq!(
            h.suggestion.unwrap().profile.as_deref(),
            Some("spare"),
            "work is over too; spare has no reading"
        );
        let usage = [snap("own", 100.0, 50.0), snap("work", 50.0, 10.0)];
        let h = headroom(&mac(), Some("twin"), &usage, 90.0, NOW);
        assert_eq!(h.suggestion.unwrap().profile.as_deref(), Some("work"));
    }

    /// Review r05 F7: a window with no reset time is live only while the
    /// reading is younger than the window: an 8-day-old weekly reading (and
    /// a 6-hour-old 5-hour one) says nothing about now.
    #[test]
    fn a_window_with_no_reset_time_lapses_with_its_length() {
        let mut s = snap("own", 95.0, 97.0);
        let u = s.usage.as_mut().unwrap();
        u.five_hour.as_mut().unwrap().resets_at = None;
        u.seven_day.as_mut().unwrap().resets_at = None;
        assert_eq!(used_pct(Some(&s), NOW), Some(97.0), "a fresh reading");
        s.fetched_at = Some(NOW - 6 * 3_600);
        assert_eq!(used_pct(Some(&s), NOW), Some(97.0), "the week still runs");
        s.usage
            .as_mut()
            .unwrap()
            .seven_day
            .as_mut()
            .unwrap()
            .utilization = 10.0;
        assert_eq!(used_pct(Some(&s), NOW), Some(10.0), "the 5 hours lapsed");
        s.fetched_at = Some(NOW - 8 * 86_400);
        assert_eq!(used_pct(Some(&s), NOW), None, "8 days old");
        s.fetched_at = None;
        assert_eq!(used_pct(Some(&s), NOW), None, "no time, no claim");
    }

    #[test]
    fn a_window_that_already_reset_does_not_count() {
        let mut s = snap("own", 100.0, 10.0);
        s.usage
            .as_mut()
            .unwrap()
            .five_hour
            .as_mut()
            .unwrap()
            .resets_at = Some(NOW);
        assert_eq!(used_pct(Some(&s), NOW), Some(10.0));
        assert_eq!(used_pct(None, NOW), None);
    }

    #[test]
    fn the_command_reads_the_setting_and_the_cache() {
        let store = Store::open_in_memory().unwrap();
        settings::set(&store, settings::ACCOUNTS_PAUSE_AT, "50").unwrap();
        let store = Mutex::new(store);
        let cache = Mutex::new(UsageCache::new());
        let err = check_account_headroom(
            &CheckAccountHeadroomArgs {
                host_alias: "nowhere".into(),
                profile: None,
                project_id: None,
                model: None,
            },
            &store,
            &cache,
            NOW,
        )
        .unwrap_err();
        assert_eq!(err.code, codes::E_NOTFOUND);
        assert_eq!(pause_at_pct(&store.lock().unwrap()), 50.0);
    }

    /// Redesign 8.7: automation reads the stored readings, per login.
    #[test]
    fn over_limit_reads_the_stored_reading_of_the_login_asked_about() {
        let s = Store::open_in_memory().unwrap();
        seed_usage(&s, "mac", None, "own", 95.0, NOW);
        seed_usage(&s, "mac", Some("work"), "work", 40.0, NOW);
        let over = over_limit(&s, "mac", None, NOW).unwrap().unwrap();
        assert_eq!(over.login.used_pct, Some(95.0));
        assert!(over.reason().contains("95%"), "{}", over.reason());
        assert!(over.reason().contains("90%"), "{}", over.reason());
        // Review w03-7: plain words and the reset, not the setting key.
        assert!(
            !over.reason().contains("accounts.pause_at"),
            "{}",
            over.reason()
        );
        assert_eq!(over.resets_at, Some(NOW + 3_600));
        assert!(
            over.reason().contains("pause line · resets ")
                && over.reason().ends_with("UTC; the next run goes then"),
            "{}",
            over.reason()
        );
        assert_eq!(over_limit(&s, "mac", Some("work"), NOW).unwrap(), None);
        // A window that reset says nothing; an unknown host or login neither.
        assert_eq!(over_limit(&s, "mac", None, NOW + 7_200).unwrap(), None);
        assert_eq!(over_limit(&s, "nowhere", None, NOW).unwrap(), None);
        assert_eq!(over_limit(&s, "mac", Some("fresh"), NOW).unwrap(), None);
        // The line is the setting.
        settings::set(&s, settings::ACCOUNTS_PAUSE_AT, "99").unwrap();
        assert_eq!(over_limit(&s, "mac", None, NOW).unwrap(), None);
    }

    /// Contract 14: the hub answers from what its bus followed, so a phone
    /// asking about a host whose own login is over the line is offered the
    /// profile with headroom; an account the bus has no answer for is
    /// unknown use, never over.
    #[test]
    fn the_hub_answers_headroom_from_the_usage_its_bus_followed() {
        use crate::events::EventBus;
        let bus = std::sync::Arc::new(crate::events::BroadcastEventBus::new(4));
        let s = Store::open_with_bus_in_memory(bus.clone()).unwrap();
        s.insert_host("mac", None).unwrap();
        for uuid in ["acct-own", "acct-work"] {
            s.upsert_account(&crate::store::AccountRow {
                uuid: uuid.into(),
                ..Default::default()
            })
            .unwrap();
        }
        s.set_host_account("mac", Some("acct-own")).unwrap();
        s.set_host_profiles(
            "mac",
            &[HostProfileRow {
                name: "work".into(),
                account_uuid: Some("acct-work".into()),
                email: None,
                credential: None,
            }],
        )
        .unwrap();
        let store = Mutex::new(s);
        let args = CheckAccountHeadroomArgs {
            host_alias: "mac".into(),
            profile: None,
            project_id: None,
            model: None,
        };
        let now = crate::store::now_unix();
        let unknown = served_check_account_headroom(&args, &store, now).unwrap();
        assert!(!unknown.over, "no answer is not over the line");
        assert_eq!(unknown.refusal, None);

        let mut over = snap("acct-own", 97.0, 40.0);
        let mut under = snap("acct-work", 10.0, 20.0);
        for w in [&mut over, &mut under] {
            let u = w.usage.as_mut().unwrap();
            u.five_hour.as_mut().unwrap().resets_at = Some(now + 3_600);
            u.seven_day.as_mut().unwrap().resets_at = Some(now + 86_400);
        }
        bus.emit(&crate::events::RowChange::AccountUsageUpdated(over));
        bus.emit(&crate::events::RowChange::AccountUsageUpdated(under));
        let h = served_check_account_headroom(&args, &store, now).unwrap();
        assert!(h.over);
        assert_eq!(h.suggestion.unwrap().profile.as_deref(), Some("work"));
        assert_eq!(h.logins.len(), 2);

        // Review w10-4: an org the host is filed under (a host-qualified
        // rule) that forbids `acct-work` takes it out of the suggestion,
        // as Switch account would refuse it.
        {
            let s = store.lock().unwrap();
            let p = s.upsert_project("acme", "api", "/srv/acme/api").unwrap();
            let org = s.add_org("Client", None, false).unwrap().id;
            s.add_org_rule(crate::store::OrgRuleRow {
                id: 0,
                org_id: org,
                owner: None,
                repo: None,
                path_prefix: None,
                host_alias: Some("mac".into()),
            })
            .unwrap();
            s.set_account_blocks("acct-work", None, Some(&[org]))
                .unwrap();
            drop(s);
            let in_project = CheckAccountHeadroomArgs {
                project_id: Some(p),
                ..args.clone()
            };
            let h = served_check_account_headroom(&in_project, &store, now).unwrap();
            assert!(h.suggestion.is_none(), "{:?}", h.suggestion);
            assert_eq!(h.refusal, None, "the host's own login is allowed");
            // Review w19-4: asked about the forbidden login itself, the hub
            // says a run under it is refused, and why, so a paired desktop
            // can hold its own `claude -p` to the account rules.
            let work = CheckAccountHeadroomArgs {
                profile: Some("work".into()),
                ..in_project.clone()
            };
            let r = served_check_account_headroom(&work, &store, now)
                .unwrap()
                .refusal
                .expect("forbidden");
            assert_eq!(r.code, codes::E_ACCOUNT_FORBIDDEN);
            assert!(!r.message.is_empty());
            // A spent daily limit refuses too, with no project.
            {
                let s = store.lock().unwrap();
                s.set_account_blocks("acct-work", None, Some(&[])).unwrap();
                crate::service::add_account::set_daily_limit(&s, "acct-work", Some(0.000001))
                    .unwrap();
                s.conn_for_test()
                    .execute(
                        "INSERT INTO usage_daily_account (day, account_uuid, model, backfill, cost_micros) \
                         VALUES (?1, 'acct-work', '', 0, 5000000)",
                        [now.div_euclid(86_400)],
                    )
                    .unwrap();
            }
            let spent = CheckAccountHeadroomArgs {
                project_id: None,
                ..work.clone()
            };
            let r = served_check_account_headroom(&spent, &store, now)
                .unwrap()
                .refusal
                .expect("spent");
            assert_eq!(r.code, codes::E_ACCOUNT_LIMIT);
        }

        let missing = CheckAccountHeadroomArgs {
            host_alias: "gone".into(),
            profile: None,
            project_id: None,
            model: None,
        };
        let e = served_check_account_headroom(&missing, &store, now).unwrap_err();
        assert_eq!(e.code, codes::E_NOTFOUND);
    }

    /// Review r05 F4: `LoginAccount` is FLAT on the wire (its `HostLogin`
    /// is flattened in), which `RoutineAccount` in `src/lib/routines.ts`
    /// reads; a nested `login` object left the routine header saying
    /// "its account".
    #[test]
    fn a_login_account_is_flat_on_the_wire() {
        let a = LoginAccount {
            host_alias: "mac".into(),
            login: HostLogin {
                profile: Some("work".into()),
                account_uuid: "u1".into(),
                used_pct: Some(12.0),
                read_at: None,
                signed_out: false,
                conflicted: false,
            },
            email: Some("me@x.com".into()),
            over: false,
            daily: None,
        };
        let v = serde_json::to_value(&a).unwrap();
        assert_eq!(
            v,
            serde_json::json!({
                "host_alias": "mac",
                "profile": "work",
                "account_uuid": "u1",
                "used_pct": 12.0,
                "email": "me@x.com",
                "over": false,
            })
        );
        assert_eq!(serde_json::from_value::<LoginAccount>(v).unwrap(), a);
        let ts = crate::repo_files::read("src/lib/routines.ts");
        let start = ts.find("export interface RoutineAccount {").unwrap();
        let body = &ts[start..start + ts[start..].find("\n}").unwrap()];
        for field in ["host_alias", "profile?", "account_uuid", "email?", "over"] {
            assert!(body.contains(&format!("  {field}:")), "{field} in {body}");
        }
        assert!(!body.contains("  login"), "{body}");
    }

    /// Review w31-2: a reading whose windows have reset since is 0% used,
    /// not "no reading"; one that only aged out stays unknown.
    #[test]
    fn a_reading_whose_windows_reset_is_zero_not_unknown() {
        let now = 100_000;
        let reset = AccountUsage {
            five_hour: Some(Window {
                utilization: 0.0,
                resets_at: None,
            }),
            seven_day: Some(Window {
                utilization: 30.0,
                resets_at: Some(now - 3 * 3_600),
            }),
            ..Default::default()
        };
        let read = Some(now - 10 * 3_600);
        assert_eq!(used_pct_of(&reset, read, now), None);
        assert_eq!(login_used_on(&reset, read, now, None), Some(0.0));
        let aged = AccountUsage {
            seven_day: Some(Window {
                utilization: 30.0,
                resets_at: None,
            }),
            ..Default::default()
        };
        assert_eq!(
            login_used_on(&aged, Some(now - 8 * 86_400), now, None),
            None
        );
        let live = AccountUsage {
            seven_day: Some(Window {
                utilization: 30.0,
                resets_at: Some(now + 60),
            }),
            ..Default::default()
        };
        assert_eq!(login_used_on(&live, read, now, None), Some(30.0));
    }
}

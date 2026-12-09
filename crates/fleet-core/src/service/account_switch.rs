//! Automatic account switching (docs/accounts.md, *Switch automatically*):
//! a session whose account ran out, or whose login is signed out, is
//! resumed under the login on its host with the most headroom, without a
//! person pressing Switch account.
//!
//! **Who it applies to.** Two answers, both needed:
//! * the fleet's, `accounts.auto_switch` (off by default), which the owner
//!   turns on in Settings › Limits;
//! * the session owner's own, `people.auto_switch_account` (migration 187,
//!   on by default), which every person, the owner included, can turn off
//!   for their own sessions on the Accounts page. A session nobody owns
//!   (`unclaimed`) follows the personal owner's answer.
//!
//! **Which sessions.** Exactly the rows the attention model shows as
//! "Paused · limit" (`attention::Reason::AccountLimit`): a live Claude
//! session with a pane, not working, not waiting on a dialog or a form and
//! not stuck (a session Claude Code parked at its quota with a
//! `quota_auto_resume_*` notification reads as blocked but is no dialog, so
//! it is switched too), whose account has a 5-hour or weekly window fully used that
//! has not reset, or, for a session launched on a model with a weekly
//! window of its own (`launch_model` Opus or Sonnet), that window (review
//! w10-5). With `accounts.auto_switch_early` on (off by default), the
//! same session moves once its account passes `accounts.pause_at`, so its
//! next turn does not stall at the limit. The same rows also move when
//! their own login (the host's, or the row's profile) is signed out
//! (`hosts.signed_out_logins`, `login_health`), the "Needs you · no
//! credentials" rows: [`Reason::SignedOut`]. Never touched: shells, pane-less
//! (`bg` / `external`) sessions, other agents, ghosts and lost rows, the
//! registered controller, Control itself (`operator_account` fails it over
//! and tells it), sessions on a hidden or unreachable host, and a
//! session switched (or tried) in the last [`RETRY_AFTER_SECS`], longer
//! while its switch keeps failing ([`Recent::retry_after`]).
//!
//! **Which login.** [`pick`] over [`candidates`]: another login on the same
//! host, on another account (a second login on the same account shares its
//! limit; for a signed-out login, any other login, its own account's
//! included, a setup token beside a `/login` say) that the session's
//! project does not forbid
//! (`project_accounts`), not signed out, with a reading under `accounts.pause_at` no older
//! than [`STALE_TARGET_SECS`], not at a limit and not past its daily spend
//! limit, the least used first (use read for the session's own model), a
//! login a login conflict names only when no other is left (review w09-9).
//! An account takes one session per wave
//! ([`plan`]), so a dozen sessions on a spent account do not all land on
//! the same spare login off one reading. No candidate, no
//! switch: the row stays "Paused · limit" for a person. With two or more,
//! Jev's pick is recorded beside it when `decide.jev.limit_switch` is on
//! (`decide::limit_switch`); the rule's pick is the one used.
//!
//! **What it does.** `restart_session { profile }`, the same call the
//! Switch account button makes: the conversation is resumed under the new
//! login, and the row keeps it. Every attempt leaves one timeline event,
//! [`EVENT_SWITCHED`] or [`EVENT_SWITCH_FAILED`], whose detail names the
//! logins and accounts by profile and uuid only.
//!
//! **Carry on.** A person can also ask for the session to continue
//! (`people.auto_switch_continue`, migration 188, off by default). Then,
//! when the session's last turn was cut off by the limit (its newest turn
//! end is a `stop_failure` of class `rate_limit`, not a `turn_done`), or,
//! for a signed-out login, by an `auth` one, a
//! switch that went through queues [`CONTINUE_PROMPT`] as a deferred
//! prompt, not before [`CONTINUE_AFTER_SECS`] so the resumed pane is up;
//! the deferred-prompt delivery types it once the session is idle. A
//! session that had finished its turn is only resumed.
//!
//! **Bounds.** At most [`MAX_SWITCHES_PER_RUN`] per run, a run at most
//! every [`RUN_EVERY_SECS`], one at a time, detached from the reconcile
//! tick; it stands still while `automation.paused` is on, and only the
//! process that owns the fleet runs it (never a desktop paired to a hub).

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;

use crate::ipc_error::{lock, IpcError};
use crate::service::account_limits::{self, HostLogin};
use crate::service::account_usage::{model_family, ModelFamily};
use crate::service::settings;
use crate::ssh::SshClient;
use crate::store::{HostRow, SessionRow, Store, UsageSnapshotRow};

/// At most this many switches per run, across all hosts.
pub const MAX_SWITCHES_PER_RUN: usize = 5;
/// A run at most this often.
pub const RUN_EVERY_SECS: u64 = 60;
/// A session switched or tried this recently is left alone: a switch drops
/// the row's account until the next pass reads the new one, and a login
/// that refused once is not hammered.
pub const RETRY_AFTER_SECS: i64 = 30 * 60;
/// The longest a session whose switch keeps failing is left alone: the wait
/// doubles with each failure in a row ([`Recent::retry_after`]) up to this.
/// A failure only a person can clear (`E_REPAIR_REQUIRED`: the worktree's
/// branch is gone) was otherwise tried every half hour for as long as the
/// session stayed paused, each try a restart attempt on the host and a
/// timeline event (2026-11-15: four sessions, 21 tries each in ten hours).
pub const MAX_RETRY_AFTER_SECS: i64 = 24 * 3600;
/// How long a failed try is remembered (in memory and when the backoff is
/// read back from the timeline): longer than the longest wait, so a session
/// at the daily cap with no target in the very run its wait ends keeps its
/// count instead of starting over at 30 minutes (review w07-3).
pub const FAILED_KEPT_SECS: i64 = 2 * MAX_RETRY_AFTER_SECS;
/// A login whose newest reading is older than this is no target: its poll
/// has been failing (signed out, rate-limited, host gone) and the number
/// it still shows may be hours behind.
pub const STALE_TARGET_SECS: i64 = 60 * 60;
/// A login whose account no session in the fleet runs on may be a target on
/// a reading up to this old. Its poll does not fail for a reason that says
/// anything about the account: nothing under it refreshes the OAuth access
/// token (only a running `claude` does), so after a few idle hours every
/// source answers "access token expired" and the reading stops moving, as
/// the account's use does. Without this the spare login a switch is for was
/// no target the morning after (hardening 2026-11-03). The first session
/// sent there refreshes the token, and the next reading counts it.
pub const IDLE_TARGET_SECS: i64 = 24 * 3600;
/// What a person who asked to carry on gets typed after a switch.
pub const CONTINUE_PROMPT: &str = "Continue where you left off.";
/// How long after the switch the prompt may go in at the earliest.
pub const CONTINUE_AFTER_SECS: i64 = 30;
/// The timeline event of a switch that went through.
pub const EVENT_SWITCHED: &str = "account_switched";
/// The timeline event of a switch that failed (detail carries the code).
pub const EVENT_SWITCH_FAILED: &str = "account_switch_failed";

/// One switch the pass will make.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Planned {
    /// Why the session moves.
    pub reason: Reason,
    pub session_id: i64,
    pub host_alias: String,
    pub tmux_name: String,
    /// The account that ran out, or whose login is signed out (`""` when
    /// the row has none).
    pub from_account: String,
    /// The login the session resumes under.
    pub target: HostLogin,
    /// Every login that qualified, `target` among them (what Jev is asked
    /// over).
    pub candidates: Vec<HostLogin>,
    /// Queue [`CONTINUE_PROMPT`] once switched: its owner asked for it and
    /// the limit cut its last turn off.
    pub continue_after: bool,
}

/// Why a session is switched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    /// Its account is at a limit (or past `accounts.pause_at`, early).
    Limit,
    /// Its own login is signed out (`login_health`).
    SignedOut,
}

/// Whether the fleet has it on (`accounts.auto_switch`).
pub fn fleet_enabled(s: &Store) -> bool {
    settings::get_bool(s, settings::ACCOUNTS_AUTO_SWITCH)
}

/// The `Notification` types with which Claude Code parks a session at its
/// usage limit (`hooks::notification_effect` reads them as blocked).
pub const QUOTA_NOTIFICATIONS: [&str; 2] =
    ["quota_auto_resume_disabled", "quota_auto_resume_stale"];

/// PURE: whether a session's newest `notification` (its type) says it is
/// parked at its quota rather than waiting on a dialog (control review F8).
pub fn quota_parked(newest_notification: Option<&str>) -> bool {
    newest_notification.is_some_and(|k| QUOTA_NOTIFICATIONS.contains(&k))
}

/// PURE: why `row` is due a switch, if this pass may switch it at all: its
/// account is `due` (at a limit), else its login is signed out
/// (`login_out`). `quota_parked` ([`quota_parked`]):
/// its blocked status (and the Enter a stale auto-resume waits for) is
/// Claude Code parking it at the limit, which a switch is for; a dialog's or
/// a form's still keeps it where it is.
pub fn switchable(
    row: &SessionRow,
    due: impl Fn(&str) -> bool,
    login_out: bool,
    quota_parked: bool,
) -> Option<Reason> {
    let blocked = row.claude_status.as_deref() == Some("blocked");
    let stuck_ok = match row.stuck_kind.as_deref() {
        None => true,
        Some(k) => quota_parked && k == crate::service::pane_intel::StuckKind::PressEnter.as_str(),
    };
    let may = row.kind != "shell"
        && !crate::store::has_no_pane(&row.kind)
        && row.agent == crate::store::AGENT_CLAUDE
        && row.status != "ghost"
        && row.lost_at.is_none()
        && row.claude_status.as_deref() != Some("working")
        // Waiting on a dialog or a form, or stuck: the attention model puts
        // these before "Paused · limit", and a restart would lose the dialog.
        // A quota note is no dialog (review F8).
        && (!blocked || (quota_parked && row.pending_input.is_none()))
        && row.pending_form.is_none()
        && stuck_ok;
    if !may {
        None
    } else if row.account_uuid.as_deref().is_some_and(due) {
        Some(Reason::Limit)
    } else if login_out {
        Some(Reason::SignedOut)
    } else {
        None
    }
}

/// PURE: whether the owner of `row` lets it be switched: its owner, or the
/// personal owner for a row nobody owns, has not turned it off.
pub fn owner_allows(
    row: &SessionRow,
    personal_owner: Option<i64>,
    opted_out: &BTreeSet<i64>,
) -> bool {
    match answering_person(row, personal_owner) {
        Some(p) => !opted_out.contains(&p),
        // No owner to ask on a store with no personal owner: nobody said
        // yes, so nothing moves.
        None => false,
    }
}

/// The person whose answers apply to `row`: its owner, or the personal
/// owner for a row nobody owns.
fn answering_person(row: &SessionRow, personal_owner: Option<i64>) -> Option<i64> {
    row.owner_person_id.or(personal_owner)
}

/// PURE: whether a turn-end event says the limit cut the turn off: a
/// `stop_failure` whose class is `rate_limit` (`hooks::stop_failure_class`).
pub fn cut_off_by_limit(kind: &str, detail: Option<&str>) -> bool {
    kind == "stop_failure" && detail.is_some_and(|d| d.starts_with("rate_limit"))
}

/// PURE: whether a turn-end event says a lost login cut the turn off: a
/// `stop_failure` whose class is `auth`.
pub fn cut_off_by_sign_out(kind: &str, detail: Option<&str>) -> bool {
    kind == "stop_failure" && detail.is_some_and(|d| d.starts_with("auth"))
}

/// Whether the session's newest turn end is one `reason` cut off.
fn last_turn_cut_off(s: &Store, session_id: i64, reason: Reason) -> Result<bool, IpcError> {
    let cut = match reason {
        Reason::Limit => cut_off_by_limit,
        Reason::SignedOut => cut_off_by_sign_out,
    };
    Ok(
        s.newest_session_event_of(session_id, &["turn_done", "stop_failure"])?
            .is_some_and(|e| cut(&e.kind, e.detail.as_deref())),
    )
}

/// PURE: the logins on `host` a session may move to, the host's own first:
/// on another account than `leave` (`None`: any account, for a session
/// leaving a signed-out login, whose own login the caller has left out),
/// with a reading under `pause_at`, not at a limit (`is_limited`) and not
/// past its daily limit (`daily_hit`).
pub fn candidates(
    logins: Vec<HostLogin>,
    leave: Option<&str>,
    pause_at: f64,
    is_limited: impl Fn(&str) -> bool,
    daily_hit: impl Fn(&str) -> bool,
) -> Vec<HostLogin> {
    logins
        .into_iter()
        .filter(|l| leave.is_none_or(|a| l.account_uuid != a))
        .filter(|l| l.used_pct.is_some_and(|u| u < pause_at))
        .filter(|l| !is_limited(&l.account_uuid) && !daily_hit(&l.account_uuid))
        .collect()
}

/// PURE: the rule's pick: the least used candidate, the first on a tie (so
/// the host's own login wins one). A login a conflict names
/// ([`HostLogin::conflicted`]) only when no other is a candidate (review
/// w09-9): moving a session onto a copied login feeds the sign-out loop.
pub fn pick(candidates: &[HostLogin]) -> Option<&HostLogin> {
    candidates
        .iter()
        .filter_map(|l| l.used_pct.map(|u| ((l.conflicted, u), l)))
        .reduce(|best, next| if next.0 < best.0 { next } else { best })
        .map(|(_, l)| l)
}

/// The switches due at `now`, from the store alone (the usage poll writes
/// its readings wherever it runs). Empty while the fleet has it off.
/// `recent` says what earlier runs tried ([`Recent`]).
///
/// Many sessions run out together when one account does, and every one of
/// them would pick the same least-used login from the same reading. So an
/// account takes one session per wave: one per run, and the next only once
/// a reading fetched after the last move onto it is in (`recent.targets`).
pub fn plan(
    s: &Store,
    local_host_enabled: bool,
    recent: &Recent,
    now: i64,
) -> Result<Vec<Planned>, IpcError> {
    if !fleet_enabled(s) || !crate::service::decide::owns_the_fleet(s) {
        return Ok(Vec::new());
    }
    let snaps: Vec<UsageSnapshotRow> = s.latest_usage_snapshots()?;
    // Use for a session on the model `family` (review w10-5): that model's
    // own weekly window counts too.
    let used_on = |uuid: &str, family: Option<ModelFamily>| {
        snaps.iter().find(|r| r.account_uuid == uuid).and_then(|r| {
            account_limits::used_pct_family(&r.usage, Some(r.fetched_at), now, family)
        })
    };
    // The most any session could find used: either model's window.
    let used_any = |uuid: &str| {
        [None, Some(ModelFamily::Opus), Some(ModelFamily::Sonnet)]
            .into_iter()
            .filter_map(|f| used_on(uuid, f))
            .reduce(f64::max)
    };
    let sessions = s.list_all_sessions()?;
    let all_hosts: Vec<HostRow> = s.list_hosts()?;
    let flagged = crate::service::login_conflicts::Flagged::of(&all_hosts);
    let signed_out_at = |host: &str, profile: Option<&str>| {
        all_hosts
            .iter()
            .find(|h| h.alias == host)
            .is_some_and(|h| crate::service::login_health::is_signed_out(h, profile))
    };
    // Accounts some live session in the fleet runs on: their use moves, so
    // an old reading of theirs may be hours behind. A session on a
    // signed-out login spends nothing (review w10-2).
    // Claude panes only, as placement counts them (review w15-3): a shell
    // pane carries the host's account and spends nothing on it.
    let in_use: BTreeSet<&str> = sessions
        .iter()
        .filter(|r| r.status != "ghost" && r.lost_at.is_none())
        .filter(|r| r.kind != "shell" && r.agent == crate::store::AGENT_CLAUDE)
        .filter(|r| !signed_out_at(&r.host_alias, r.claude_profile.as_deref()))
        .filter_map(|r| r.account_uuid.as_deref())
        .collect();
    // An account no usage read can reach: every login on it is a setup
    // token (never a usage source) or signed out. Its newest reading is
    // from before the sign-out and no newer one comes, so neither the age
    // limit nor the one-per-new-reading wave can hold for it (w10-2 /
    // w11-4).
    let unreadable = |uuid: &str| {
        use crate::service::login_health::{is_setup_token, is_signed_out};
        !all_hosts.iter().filter(|h| !h.hidden).any(|h| {
            let own = h.account_uuid.as_deref() == Some(uuid) && !is_signed_out(h, None);
            own || h.claude_profiles.iter().flatten().any(|p| {
                p.account_uuid.as_deref() == Some(uuid)
                    && !is_setup_token(h, Some(&p.name))
                    && !is_signed_out(h, Some(&p.name))
            })
        })
    };
    // A target's reading must be recent ([`STALE_TARGET_SECS`], or
    // [`IDLE_TARGET_SECS`] for an account nothing runs on), and newer than
    // the last session sent there. (An old "at the limit" reading is still
    // a reason to leave, so `due` reads every snapshot.)
    let fresh_target = |uuid: &str| {
        let max_age = if in_use.contains(uuid) {
            STALE_TARGET_SECS
        } else {
            IDLE_TARGET_SECS
        };
        snaps
            .iter()
            .find(|r| r.account_uuid == uuid)
            .is_some_and(|r| {
                now - r.fetched_at <= max_age
                    && recent.targets.get(uuid).is_none_or(|at| r.fetched_at > *at)
            })
    };
    // A fresh target's use now: its reading's, or nothing used once every
    // window it read has reset since (an idle account's often has).
    let target_used = |uuid: &str, family| used_on(uuid, family).or(Some(0.0));
    let pause_at = account_limits::pause_at_pct(s);
    let line = switch_line(s, pause_at);
    let hosts: Vec<HostRow> =
        crate::service::hosts::active_hosts(all_hosts.clone(), local_host_enabled)
            .into_iter()
            .filter(|h| h.reachable || h.alias == "local")
            .collect();
    if !snaps
        .iter()
        .any(|r| used_any(&r.account_uuid).is_some_and(|u| u >= line))
        && hosts.iter().all(|h| h.signed_out_logins.is_empty())
    {
        return Ok(Vec::new());
    }
    let opted_out = s.people_without_auto_switch()?;
    let personal_owner = s.personal_owner_id()?;
    let controller = s.get_controller()?;
    let any_block = s.any_account_project_block()?;
    let mut taken: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::new();
    for row in &sessions {
        let parked = row.claude_status.as_deref() == Some("blocked")
            && quota_parked(
                s.newest_session_event_of(row.id, &["notification"])?
                    .and_then(|e| e.detail)
                    .as_deref(),
            );
        let Some(host) = hosts.iter().find(|h| h.alias == row.host_alias) else {
            continue;
        };
        let login_out =
            crate::service::login_health::is_signed_out(host, row.claude_profile.as_deref());
        // The row's model (`launch_model`): its own weekly window holds the
        // row, and must have room where it goes (review w10-5).
        let family = model_family(row.launch_model.as_deref());
        let due = |uuid: &str| used_on(uuid, family).is_some_and(|u| u >= line);
        let is_limited = |uuid: &str| used_on(uuid, family).is_some_and(|u| u >= 100.0);
        let Some(reason) = switchable(row, due, login_out, parked) else {
            continue;
        };
        if !owner_allows(row, personal_owner, &opted_out)
            || controller
                .as_ref()
                .is_some_and(|(h, t)| *h == row.host_alias && *t == row.tmux_name)
            // Control's own failover is `operator_account`'s, which tells
            // it what happened; two restarts of one pane must not race.
            || crate::service::operator::is_operator_session(s, &row.host_alias, &row.tmux_name)
            || recent
                .sessions
                .get(&row.id)
                .is_some_and(|at| now - at < recent.retry_after(row.id))
        {
            continue;
        }
        let from = row.account_uuid.clone().unwrap_or_default();
        // Never onto an account the session's project forbids.
        let forbidden = if any_block {
            crate::service::project_accounts::forbidden_accounts_on(
                s,
                row.project_id,
                &row.host_alias,
            )?
        } else {
            Vec::new()
        };
        let logins = account_limits::host_logins(host, &[], now)
            .into_iter()
            .filter(|l| !forbidden.contains(&l.account_uuid))
            // A signed-out login keeps its last good reading, but a session
            // resumed there lands on `/login`.
            .filter(|l| !crate::service::login_health::is_signed_out(host, l.profile.as_deref()))
            .filter(|l| {
                // Off a signed-out login, another login of its own account
                // (a setup token beside the expired `/login`) needs no new
                // reading when no read can reach that account: its last one
                // still says how much is left (docs/accounts.md).
                let own_way_out =
                    reason == Reason::SignedOut && l.account_uuid == from && unreadable(&from);
                (own_way_out || fresh_target(&l.account_uuid)) && !taken.contains(&l.account_uuid)
            })
            .map(|mut l| {
                l.used_pct = target_used(&l.account_uuid, family);
                l.conflicted = flagged.has(&host.alias, l.profile.as_deref());
                l
            })
            .collect();
        // Off a signed-out login, another login of the same account is as
        // good as any: the signed-out one is already left out above.
        let leave = (reason == Reason::Limit).then_some(from.as_str());
        let cands = candidates(logins, leave, pause_at, is_limited, |uuid| {
            // An unreadable spend is not known to be under its limit.
            account_limits::daily_limit_hit(s, uuid, now).map_or(true, |h| h.is_some())
        });
        let Some(target) = pick(&cands).cloned() else {
            continue;
        };
        taken.insert(target.account_uuid.clone());
        let continue_after = match answering_person(row, personal_owner) {
            // A turn Claude Code parked at its quota has not ended, so the
            // newest turn end is an earlier one; the restart discards the
            // parked turn, so it is told to continue too (review w83-2).
            Some(p) => {
                s.person_auto_switch_continue(p)?
                    && (parked || last_turn_cut_off(s, row.id, reason)?)
            }
            None => false,
        };
        out.push(Planned {
            reason,
            continue_after,
            session_id: row.id,
            host_alias: row.host_alias.clone(),
            tmux_name: row.tmux_name.clone(),
            from_account: from,
            target,
            candidates: cands,
        });
        if out.len() >= MAX_SWITCHES_PER_RUN {
            break;
        }
    }
    Ok(out)
}

/// The use at which a session's account is due a switch. Early
/// (`accounts.auto_switch_early`): an idle session moves once its account
/// passes `accounts.pause_at`, before its next turn stalls; else at the
/// limit.
fn switch_line(s: &Store, pause_at: f64) -> f64 {
    if settings::get_bool(s, settings::ACCOUNTS_AUTO_SWITCH_EARLY) {
        pause_at
    } else {
        100.0
    }
}

/// Whether planned switch `p` still holds right before its restart (review
/// w10-3): a run plans up to [`MAX_SWITCHES_PER_RUN`] sessions under one
/// lock and then works through them, each behind Jev's answer and an SSH
/// restart, so by the last one the plan can be tens of seconds old. The row
/// is read again and must still be [`switchable`] for the same reason, on
/// the same account, with fresh readings, sign-outs and notifications, and
/// its owner must still allow it; a session that started a turn or opened a
/// dialog meanwhile is never restarted ("a working session is never
/// moved").
pub fn still_due(
    s: &Store,
    p: &Planned,
    local_host_enabled: bool,
    now: i64,
) -> Result<bool, IpcError> {
    if !fleet_enabled(s) {
        return Ok(false);
    }
    let Some(row) = s.get_session_by_id(p.session_id)? else {
        return Ok(false);
    };
    if row.host_alias != p.host_alias
        || row.tmux_name != p.tmux_name
        || row.account_uuid.clone().unwrap_or_default() != p.from_account
    {
        return Ok(false);
    }
    let Some(host) = crate::service::hosts::active_hosts(s.list_hosts()?, local_host_enabled)
        .into_iter()
        .find(|h| h.alias == row.host_alias && (h.reachable || h.alias == "local"))
    else {
        return Ok(false);
    };
    let snaps = s.latest_usage_snapshots()?;
    let line = switch_line(s, account_limits::pause_at_pct(s));
    let family = model_family(row.launch_model.as_deref());
    let due = |uuid: &str| {
        snaps
            .iter()
            .find(|r| r.account_uuid == uuid)
            .and_then(|r| {
                account_limits::used_pct_family(&r.usage, Some(r.fetched_at), now, family)
            })
            .is_some_and(|u| u >= line)
    };
    let parked = row.claude_status.as_deref() == Some("blocked")
        && quota_parked(
            s.newest_session_event_of(row.id, &["notification"])?
                .and_then(|e| e.detail)
                .as_deref(),
        );
    let login_out =
        crate::service::login_health::is_signed_out(&host, row.claude_profile.as_deref());
    if switchable(&row, due, login_out, parked) != Some(p.reason) {
        return Ok(false);
    }
    Ok(owner_allows(
        &row,
        s.personal_owner_id()?,
        &s.people_without_auto_switch()?,
    ))
}

/// The timeline detail of one attempt: logins by profile, accounts by uuid.
pub fn detail(p: &Planned, error_code: Option<&str>, jev: Option<&str>) -> String {
    detail_value(p, error_code, jev).to_string()
}

/// [`detail`] as JSON, for a failed try to add its backoff to.
fn detail_value(p: &Planned, error_code: Option<&str>, jev: Option<&str>) -> serde_json::Value {
    serde_json::json!({
        "reason": p.reason,
        "continue": p.continue_after && error_code.is_none(),
        "from_account": p.from_account,
        "to_account": p.target.account_uuid,
        "profile": p.target.profile,
        "used_pct": p.target.used_pct.map(|u| u.round()),
        "jev": jev,
        "error": error_code,
    })
}

/// The side effect, injected for tests: resume the session under `profile`
/// (`""` = the host's own login).
#[async_trait::async_trait]
pub trait Switcher: Send + Sync {
    async fn switch(
        &self,
        host_alias: &str,
        tmux_name: &str,
        profile: &str,
    ) -> Result<(), IpcError>;
}

/// The real switch: `restart_session { profile }`.
pub struct RestartSwitcher {
    pub store: Arc<Mutex<Store>>,
    pub ssh: Arc<SshClient>,
}

#[async_trait::async_trait]
impl Switcher for RestartSwitcher {
    async fn switch(
        &self,
        host_alias: &str,
        tmux_name: &str,
        profile: &str,
    ) -> Result<(), IpcError> {
        crate::service::sessions::restart_session(
            crate::service::sessions::RestartSessionArgs {
                host_alias: host_alias.to_string(),
                name: tmux_name.to_string(),
                force: false,
                profile: Some(profile.to_string()),
                model: None,
                effort: None,
            },
            &self.store,
            &self.ssh,
        )
        .await
        .map(|_| ())
    }
}

/// What one run did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct RunReport {
    pub switched: usize,
    pub failed: usize,
}

/// What earlier runs did, which the next plan must know.
#[derive(Debug, Default, Clone)]
pub struct Recent {
    /// When each session was last tried, for [`Recent::retry_after`].
    pub sessions: HashMap<i64, i64>,
    /// How many tries in a row failed for each session; a switch that goes
    /// through forgets it.
    pub failures: HashMap<i64, u32>,
    /// When a session was last moved onto each account: until a reading
    /// fetched after that moment arrives, the account's number does not
    /// count the sessions just sent there, so it takes no more.
    pub targets: HashMap<String, i64>,
    /// `sessions` and `failures` were read back from the timeline
    /// ([`Recent::seed`]), which happens once per process.
    pub seeded: bool,
}

impl Recent {
    /// How long session `id` is left alone after its last try:
    /// [`RETRY_AFTER_SECS`], doubled for each failed try in a row after the
    /// first, at most [`MAX_RETRY_AFTER_SECS`].
    pub fn retry_after(&self, id: i64) -> i64 {
        let doublings = self
            .failures
            .get(&id)
            .map_or(0, |n| n.saturating_sub(1))
            .min(16);
        (RETRY_AFTER_SECS << doublings).min(MAX_RETRY_AFTER_SECS)
    }

    /// Read the backoff back from the timeline, once per process (review
    /// w06-4): the map lives in memory, so a hub restart (an update, a
    /// crash) would otherwise retry every backed-off session at once. Per
    /// session: its newest switch event is its last try, and the failed
    /// ones in a row since its last switch that went through are its
    /// count. What this process already knows is kept.
    pub fn seed(&mut self, s: &Store, now: i64) -> Result<(), IpcError> {
        if self.seeded {
            return Ok(());
        }
        self.seeded = true;
        let events = s.session_events_of_kinds_since(
            &[EVENT_SWITCHED, EVENT_SWITCH_FAILED],
            now - FAILED_KEPT_SECS,
        )?;
        let mut i = 0;
        while i < events.len() {
            let id = events[i].session_id;
            let mine: Vec<_> = events[i..]
                .iter()
                .take_while(|e| e.session_id == id)
                .collect();
            i += mine.len();
            if self.sessions.contains_key(&id) {
                continue;
            }
            self.sessions.insert(id, mine[0].at);
            let in_window = mine
                .iter()
                .take_while(|e| e.kind == EVENT_SWITCH_FAILED)
                .count() as u32;
            // The newest failure says which try in a row it was (written
            // since w06-5): at the daily cap the window holds only one or
            // two of them, and counting rows would start the backoff over
            // (review w07-3).
            let said = (mine[0].kind == EVENT_SWITCH_FAILED)
                .then(|| mine[0].detail.as_deref())
                .flatten()
                .and_then(|d| serde_json::from_str::<serde_json::Value>(d).ok())
                .and_then(|d| d.get("failures").and_then(serde_json::Value::as_u64))
                .map_or(0, |n| n.min(u64::from(u32::MAX)) as u32);
            let failed = in_window.max(said);
            if failed > 0 {
                self.failures.insert(id, failed);
            }
        }
        Ok(())
    }

    /// Forget the backoff of each session a person fixed since its last try
    /// (review w06-3): a repaired workspace, a recreated session, an
    /// automatic restore. Its next run plans it at once and its count of
    /// failures starts over.
    fn forget_fixed(&mut self, s: &Store) -> Result<(), IpcError> {
        let tried: Vec<(i64, i64)> = self
            .failures
            .keys()
            .filter_map(|id| self.sessions.get(id).map(|at| (*id, *at)))
            .collect();
        for (id, at) in tried {
            let fixed = s
                .newest_session_event_of(id, FIXED_KINDS)?
                .is_some_and(|e| e.at > at);
            if fixed {
                self.failures.remove(&id);
                self.sessions.remove(&id);
            }
        }
        Ok(())
    }
}

/// Timeline events that say a person (or the auto-restore) dealt with what
/// kept a session's switch failing ([`Recent::forget_fixed`]).
pub(crate) const FIXED_KINDS: &[&str] = &[
    crate::service::repair::EVENT_REPAIRED,
    "recreated",
    crate::service::auto_restore::EVENT_RESTORED,
];

static RECENT: std::sync::LazyLock<Mutex<Recent>> =
    std::sync::LazyLock::new(|| Mutex::new(Recent::default()));

/// One run: plan, then switch each, recording every attempt. `jev` is asked
/// for its pick (recorded only) when there are two or more candidates.
pub async fn run_with(
    store: &Arc<Mutex<Store>>,
    switcher: &dyn Switcher,
    jev: Option<&crate::service::decide::DecideCtx>,
    recent: &Mutex<Recent>,
    local_host_enabled: bool,
    now: i64,
) -> Result<RunReport, IpcError> {
    let planned = {
        let s = lock(store)?;
        let seen = {
            let mut r = recent.lock().unwrap_or_else(|e| e.into_inner());
            r.seed(&s, now)?;
            r.forget_fixed(&s)?;
            r.clone()
        };
        plan(&s, local_host_enabled, &seen, now)?
    };
    let mut report = RunReport::default();
    for p in planned {
        let jev_pick = match jev {
            Some(ctx) => {
                let org = lock(store)?.session_org(p.session_id).ok().flatten();
                crate::service::decide::limit_switch::shadow(
                    ctx,
                    p.session_id,
                    org,
                    &p.candidates,
                    &p.target,
                )
                .await
            }
            None => None,
        };
        // Right before the restart: the plan may be stale by now (review
        // w10-3). A session that no longer qualifies is skipped and
        // nothing is recorded; the next run plans it afresh.
        let due_now = {
            let s = lock(store)?;
            still_due(&s, &p, local_host_enabled, now)?
        };
        if !due_now {
            tracing::debug!(
                "[account-switch] {} on {} no longer due; left alone",
                p.tmux_name,
                p.host_alias
            );
            continue;
        }
        let (prev_session, prev_target) = {
            let mut r = recent.lock().unwrap_or_else(|e| e.into_inner());
            (
                r.sessions.insert(p.session_id, now),
                // A failed try counts too: whether the restart got as far
                // as the new login is not known.
                r.targets.insert(p.target.account_uuid.clone(), now),
            )
        };
        let profile = p.target.profile.clone().unwrap_or_default();
        let result = switcher.switch(&p.host_alias, &p.tmux_name, &profile).await;
        // Review w83-3: someone else (a person's Switch now, a Restart) is
        // relaunching this pane. Not our failure: no event, no backoff, and
        // the target is not taken; the next run plans it afresh.
        if let Err(e) = &result {
            if e.code == crate::ipc_error::codes::E_CONFLICT {
                tracing::debug!(
                    "[account-switch] {} on {} is being relaunched by someone else; left alone",
                    p.tmux_name,
                    p.host_alias
                );
                let mut r = recent.lock().unwrap_or_else(|e| e.into_inner());
                match prev_session {
                    Some(at) => r.sessions.insert(p.session_id, at),
                    None => r.sessions.remove(&p.session_id),
                };
                match prev_target {
                    Some(at) => r.targets.insert(p.target.account_uuid.clone(), at),
                    None => r.targets.remove(&p.target.account_uuid),
                };
                continue;
            }
        }
        let (kind, code) = match &result {
            Ok(()) => {
                report.switched += 1;
                if p.continue_after {
                    queue_continue(store, p.session_id, now);
                }
                (EVENT_SWITCHED, None)
            }
            Err(e) => {
                report.failed += 1;
                tracing::warn!(
                    "[account-switch] {} on {} failed: {e}",
                    p.tmux_name,
                    p.host_alias
                );
                (EVENT_SWITCH_FAILED, Some(e.code.as_str()))
            }
        };
        let mut d = detail_value(&p, code, jev_pick.as_deref());
        {
            let mut r = recent.lock().unwrap_or_else(|e| e.into_inner());
            match &result {
                Ok(()) => {
                    r.failures.remove(&p.session_id);
                }
                Err(_) => {
                    *r.failures.entry(p.session_id).or_default() += 1;
                    // Which try this was and when the next one comes, so the
                    // timeline can say a session is being backed off (w06-5).
                    d["failures"] = r.failures[&p.session_id].into();
                    d["next_try_at"] = (now + r.retry_after(p.session_id)).into();
                }
            }
        }
        let d = d.to_string();
        if let Ok(s) = store.lock() {
            if let Err(e) = s.insert_session_event(p.session_id, kind, Some(&d)) {
                tracing::warn!(
                    "[account-switch] event insert failed for {}: {e}",
                    p.session_id
                );
            }
        }
    }
    // Forget tries the retry window no longer covers. A session whose last
    // try failed is remembered for the longest window, so its count of
    // failures in a row outlives the wait it sets.
    {
        let mut r = recent.lock().unwrap_or_else(|e| e.into_inner());
        let Recent {
            sessions,
            failures,
            targets,
            seeded: _,
        } = &mut *r;
        sessions.retain(|id, at| {
            let keep = if failures.contains_key(id) {
                FAILED_KEPT_SECS
            } else {
                RETRY_AFTER_SECS
            };
            now - *at < keep
        });
        failures.retain(|id, _| sessions.contains_key(id));
        targets.retain(|_, at| now - *at < STALE_TARGET_SECS);
    }
    Ok(report)
}

/// `auto_switch_account`: read or set the caller's own answer.
#[derive(Debug, Clone, Default, serde::Deserialize, Serialize, rmcp::schemars::JsonSchema)]
#[schemars(crate = "rmcp::schemars", rename = "AutoSwitchAccountParams")]
pub struct AutoSwitchArgs {
    /// `true` / `false` turns automatic switching on or off for your own
    /// sessions; leave it out to read it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// `true` / `false`: after a switch, type "Continue where you left off."
    /// into a session whose turn the limit cut off. Leave it out to keep it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub continue_after: Option<bool>,
}

/// What `auto_switch_account` answers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize, Serialize)]
pub struct AutoSwitchView {
    /// The caller's own answer (`people.auto_switch_account`).
    pub enabled: bool,
    /// Whether a switched session whose turn the limit cut off is told to
    /// carry on (`people.auto_switch_continue`; off unless turned on).
    pub continue_after: bool,
    /// The fleet's (`accounts.auto_switch`): without it nothing switches,
    /// whatever `enabled` says.
    pub fleet_enabled: bool,
}

/// Read, and with `args.enabled` set, the answer of `person` (the caller,
/// as the MCP layer resolves them; `None` = no person behind the
/// connection, `E_FORBIDDEN`).
pub fn my_auto_switch(
    s: &Store,
    person: Option<i64>,
    args: &AutoSwitchArgs,
) -> Result<AutoSwitchView, IpcError> {
    let Some(person) = person else {
        return Err(IpcError::new(
            crate::ipc_error::codes::E_FORBIDDEN,
            "automatic account switching is a person's own setting; this connection speaks for no person",
        ));
    };
    if let Some(on) = args.enabled {
        s.set_person_auto_switch(person, on)?;
    }
    if let Some(on) = args.continue_after {
        s.set_person_auto_switch_continue(person, on)?;
    }
    Ok(AutoSwitchView {
        enabled: s.person_auto_switch(person)?,
        continue_after: s.person_auto_switch_continue(person)?,
        fleet_enabled: fleet_enabled(s),
    })
}

/// Queue [`CONTINUE_PROMPT`] for a session just switched. Best effort: a
/// failure is logged; the switch stands either way.
fn queue_continue(store: &Mutex<Store>, session_id: i64, now: i64) {
    let timing = crate::store::DeferredTiming {
        not_before: Some(now + CONTINUE_AFTER_SECS),
        // Held, not typed, should the new login be at its limit too.
        until_limit_reset: true,
        skip_if_archived: true,
    };
    let queued = lock(store).and_then(|s| {
        // One already waiting (a second switch with no turn between: the
        // first was held because the new login filled up too) is the one
        // that gets typed; a second would start another turn after it
        // (review w07-4).
        let waiting = s.list_deferred_prompts(Some(session_id))?.iter().any(|p| {
            p.body == CONTINUE_PROMPT
                && p.delivered_at.is_none()
                && p.failed_at.is_none()
                && p.cancelled_at.is_none()
                && p.skipped_at.is_none()
        });
        if waiting {
            return Ok(0);
        }
        s.insert_deferred_prompt_timed(session_id, CONTINUE_PROMPT, timing, now)
            .map_err(IpcError::from)
    });
    if let Err(e) = queued {
        tracing::warn!("[account-switch] queueing continue for {session_id} failed: {e}");
    }
}

static RUNNING: AtomicBool = AtomicBool::new(false);

struct InFlight(&'static AtomicBool);
impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Tick entry point: when the fleet has it on, due, not paused and no run is
/// going, start one in the background and return `true`. One settings read
/// when off.
pub fn maybe_run(store: &Arc<Mutex<Store>>, ssh: &Arc<SshClient>) -> bool {
    static LAST: std::sync::LazyLock<Mutex<Option<std::time::Instant>>> =
        std::sync::LazyLock::new(|| Mutex::new(None));
    let period = std::time::Duration::from_secs(RUN_EVERY_SECS);
    {
        let Ok(s) = store.lock() else {
            return false;
        };
        if !fleet_enabled(&s) {
            return false;
        }
        if !crate::service::loops::gate_in("account_switch", &s, Some(period)) {
            return false;
        }
    }
    {
        let Ok(mut last) = LAST.lock() else {
            return false;
        };
        if !crate::service::repair_tick::due(*last, RUN_EVERY_SECS) {
            return false;
        }
        if RUNNING
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return false;
        }
        *last = Some(std::time::Instant::now());
    }
    let guard = InFlight(&RUNNING);
    let store = Arc::clone(store);
    let ssh = Arc::clone(ssh);
    crate::service::loops::kick("account_switch", Some(period), async move {
        let _guard = guard;
        let switcher = RestartSwitcher {
            store: Arc::clone(&store),
            ssh,
        };
        let ctx = crate::service::decide::DecideCtx::jev(Arc::clone(&store));
        let result = run_with(
            &store,
            &switcher,
            Some(&ctx),
            &RECENT,
            crate::service::hub::local_host_enabled(),
            crate::store::now_unix(),
        )
        .await;
        if let Ok(r) = &result {
            if r.switched + r.failed > 0 {
                tracing::info!(
                    "[account-switch] switched={} failed={}",
                    r.switched,
                    r.failed
                );
            }
        }
        crate::service::loops::report("account_switch", result.map(|_| ()), Some(period));
    });
    true
}

#[cfg(test)]
#[path = "account_switch_tests.rs"]
mod tests;

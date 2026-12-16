//! Write-back to trackers (work graph M13.4e, decisions D3 / D29): the PR
//! remote link, a fleet comment posted to its ticket, and a person's status
//! move.
//!
//! **Status moves** (owner decision 2026-10-12, CF-6): a person who moves a
//! ticket's card in fleet moves the ticket at its tracker, only where the
//! tracker's admin turned `write_back.status` on (off by default; every
//! provider). This one does NOT use the outbox: it is sent while the person
//! waits (`service::work::status::move_status`), because a move replayed by
//! a backoff would undo what was done at the tracker since. [`writes_status`]
//! is its gate.
//!
//! **Comments** (owner decision 2026-10-11, migration 172): a person who
//! comments on a tracker ticket in fleet may ask for the comment to be
//! posted there too (`work_link { comment, post_to_tracker }`). The comment
//! and its outbox row (op `comment`) are written in one transaction
//! (`Store::add_comment_posting`), only where the tracker's admin turned
//! `write_back.comments` on (off by default; every provider). The drain
//! re-checks the setting and the org, sends the text once — a tracker
//! comment is not idempotent — and keeps the tracker's id for it
//! (`remote_id`), which hides that comment from the tracker's own list
//! while the fleet comment is live. [`nudge`] wakes the sync tick to drain
//! at once instead of at its next pass.
//!
//! **Promoting a task** (owner decision 2026-10-11): a person turns a task
//! made in fleet into a tracker's ticket (`work_link { promote }`,
//! `service::work::promote`). The outbox row (op `create_item`, url
//! `fleet-item:<id>`) goes out only where the tracker's admin turned
//! `write_back.create_tickets` on (off by default; every provider in
//! `CREATE_PROVIDERS`). The drain re-checks the setting and the org, creates the
//! ticket once — a create is not idempotent — and converts the task in
//! place into that ticket ([`Store::promote_local_item`]), then reads the
//! ticket back so its status shows at once.
//!
//! When a session has a pull request, [`on_pr`] queues one write per item the
//! session is linked to — only where all of these hold:
//!
//! * the link is **confirmed** and a person made it (`manual` / `started`,
//!   [`PERSON_SOURCES`]), never a detection guess, an agent's inference, or
//!   an agent's link or start (`agent` / `agent_started`, D34);
//! * the item belongs to a Jira tracker (Cloud or Data Center) whose admin
//!   turned on `write_back.pr_remote_link` (off by default);
//! * the session's org is the tracker's org (both known and different
//!   refuses; there is no `force_cross_org` for a write);
//! * the PR URL has the `https://<host>/<owner>/<repo>/pull/<n>` shape.
//!
//! The outbox (migration 061) makes a repeat a no-op, and the sync pass
//! drains it ([`drain`]) with the credential it already holds, re-checking
//! the setting and the org first. The remote link's global id is the PR's
//! URL, so Jira upserts it: even a write that is sent twice adds one link.
//! Nothing a transcript or a tracker wrote is ever sent: only the URL and
//! fleet's own title.
//!
//! No caller asks for a write directly (the toggle is `work_admin`, master
//! only, and a per-host token can do neither). A write is queued at three
//! moments (and a fourth, a task promoted to a ticket, for its sessions'
//! PRs): the PR probe sees the PR's signals change; a person links or
//! confirms work on a session that already has a PR ([`on_session_pr`],
//! from `work_link`, and after the sync binds a bare key to its item); and
//! the admin turns `write_back.pr_remote_link` on ([`on_enabled`], for every
//! PR already linked to the tracker). Each goes through [`on_pr`]'s checks,
//! so an agent's link still never writes.

use super::{CreateParent, TrackerError, TrackerProvider, WriteOp};
use crate::ipc_error::{lock, IpcError};
use crate::store::{
    NewTrackerWrite, Store, TrackerRow, PERSON_SOURCES, WRITE_OP_COMMENT, WRITE_OP_CREATE_ITEM,
    WRITE_OP_PR_REMOTE_LINK,
};
use std::sync::{Mutex, OnceLock};

/// Wakes the sync tick to drain the outbox now (a comment just queued).
fn nudger() -> &'static tokio::sync::Notify {
    static N: OnceLock<tokio::sync::Notify> = OnceLock::new();
    N.get_or_init(tokio::sync::Notify::new)
}

/// A write was just queued: the sync tick drains the outbox at once rather
/// than at its next pass. A no-op where no tick runs (a paired desktop:
/// the hub queued and drains it); several nudges before the tick wakes are
/// one drain.
pub fn nudge() {
    nudger().notify_one();
}

/// What the sync tick waits on beside its interval.
pub(super) async fn nudged() {
    nudger().notified().await
}

/// Writes one pass sends per tracker, at most.
pub const DRAIN_BATCH: usize = 20;

/// The longest a failed write waits before its next try.
const MAX_BACKOFF_SECS: i64 = 6 * 3_600;

/// PURE: fleet's title for a PR URL, `PR: owner/repo#n`, or `None` when the
/// URL is not a pull request's (`https://<host>/<owner>/<repo>/pull/<n>`,
/// nothing after the number but an optional `/`).
pub fn pr_title(url: &str) -> Option<String> {
    if url.len() > 2_048 || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return None;
    }
    let rest = url.strip_prefix("https://")?;
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    let parts: Vec<&str> = rest.split('/').collect();
    let [host, owner, repo, "pull", n] = parts.as_slice() else {
        return None;
    };
    let name = |p: &str| {
        !p.is_empty()
            && p.len() <= 100
            && p.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
            && p != "."
            && p != ".."
    };
    let host_ok = !host.is_empty()
        && host.len() <= 253
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'));
    let n_ok = !n.is_empty() && n.len() <= 12 && n.chars().all(|c| c.is_ascii_digit());
    (host_ok && name(owner) && name(repo) && n_ok).then(|| format!("PR: {owner}/{repo}#{n}"))
}

/// A session gained (or re-signalled) the pull request `pr_url`: queue its
/// remote link on each item it may be written to. Returns how many writes
/// were newly queued. Best-effort: the caller logs an error and goes on.
pub fn on_pr(s: &Store, session_id: i64, pr_url: &str) -> Result<usize, IpcError> {
    let Some(title) = pr_title(pr_url) else {
        return Ok(0);
    };
    let Some(participant) = s.participant_for_session(session_id)? else {
        return Ok(0);
    };
    let session_org = s.session_org(session_id)?;
    let claude_session_id = s
        .get_session_by_id(session_id)?
        .and_then(|r| r.claude_session_id);
    let mut queued = 0;
    for (link, _) in s.detection_links(participant.id)? {
        if link.state != "confirmed" || !PERSON_SOURCES.contains(&link.source.as_str()) {
            continue;
        }
        let Some(item_id) = link.item_id else {
            continue;
        };
        let Some(item) = s.get_work_item(item_id)? else {
            continue;
        };
        let (Some(tracker_id), Some(key)) = (item.tracker_id, item.key.as_deref()) else {
            continue;
        };
        let Some(t) = s.get_tracker(tracker_id)? else {
            continue;
        };
        if !writes_pr_links(&t) || crosses(session_org, t.org_id) {
            continue;
        }
        if s.enqueue_tracker_write(&NewTrackerWrite {
            tracker_id,
            item_key: key,
            op: WRITE_OP_PR_REMOTE_LINK,
            url: pr_url,
            title: &title,
            link_id: Some(link.id),
            claude_session_id: claude_session_id.as_deref(),
            session_org_id: session_org,
            body: None,
            external_id: None,
        })? {
            queued += 1;
        }
    }
    Ok(queued)
}

/// [`on_pr`] for the PRs of `item_id`'s ended links (their session is
/// gone; the snapshot keeps its PR and org), onto the ticket of `t` the
/// item just became (review w44-3). The same checks: a person's confirmed
/// link, the setting, the org. Returns how many writes were newly queued.
pub fn on_ended_prs(s: &Store, t: &TrackerRow, item_id: i64) -> Result<usize, IpcError> {
    if !writes_pr_links(t) {
        return Ok(0);
    }
    let Some(key) = s
        .get_work_item(item_id)?
        .filter(|i| i.tracker_id == Some(t.id))
        .and_then(|i| i.key)
    else {
        return Ok(0);
    };
    let mut queued = 0;
    for (link_id, url, org, source) in s.ended_pr_links_of_item(item_id)? {
        if !PERSON_SOURCES.contains(&source.as_str()) || crosses(org, t.org_id) {
            continue;
        }
        let Some(title) = pr_title(&url) else {
            continue;
        };
        if s.enqueue_tracker_write(&NewTrackerWrite {
            tracker_id: t.id,
            item_key: &key,
            op: WRITE_OP_PR_REMOTE_LINK,
            url: &url,
            title: &title,
            link_id: Some(link_id),
            claude_session_id: None,
            session_org_id: org,
            body: None,
            external_id: None,
        })? {
            queued += 1;
        }
    }
    Ok(queued)
}

/// [`on_pr`] for the PR `session_id` already has, if any: a person just
/// linked or confirmed its work, or the sync bound its bare key.
pub fn on_session_pr(s: &Store, session_id: i64) -> Result<usize, IpcError> {
    match s.get_session_by_id(session_id)?.and_then(|r| r.pr_url) {
        Some(url) => on_pr(s, session_id, &url),
        None => Ok(0),
    }
}

/// `write_back.pr_remote_link` was just turned on for `tracker_id`: queue
/// the PRs already open on sessions linked to its items. Returns how many
/// writes were newly queued; one session's failure is logged and skipped.
pub fn on_enabled(s: &Store, tracker_id: i64) -> Result<usize, IpcError> {
    let mut queued = 0;
    for (session_id, url) in s.pr_sessions_linked_to_tracker(tracker_id)? {
        match on_pr(s, session_id, &url) {
            Ok(n) => queued += n,
            Err(e) => tracing::debug!(
                tracker = tracker_id,
                session = session_id,
                error = %e.message,
                "[write-back] not queued on enable"
            ),
        }
    }
    Ok(queued)
}

/// Refuse a write that would never be sent (w07-3): only the tracker sync
/// drains the outbox, and it skips a tracker whose credential was refused or
/// that wants a browser login. Queued anyway, a promotion would read
/// "Creating…" and a comment "Sending…" with no end and no reason.
///
/// Whether the sync runs is what this process started with: the interval
/// is read once, at start (review 23b w02-8). A sync turned on since is not
/// running until a restart; one turned off since still drains.
pub fn refuse_unsendable(s: &Store, t: &TrackerRow) -> Result<(), IpcError> {
    unsendable_for(s, t, super::sync::sync_state())
}

/// [`refuse_unsendable`] with the process's sync state given.
pub(crate) fn unsendable_for(s: &Store, t: &TrackerRow, sync: u8) -> Result<(), IpcError> {
    let configured = super::sync::interval_in(s).is_some();
    let off = match sync {
        super::sync::SYNC_RUNNING => None,
        super::sync::SYNC_OFF if configured => Some(
            "the tracker sync was off when this hub started, and turning it on \
             (work.sync_interval_secs) takes a restart"
                .to_string(),
        ),
        _ if !configured => {
            Some("the tracker sync is off on this hub (work.sync_interval_secs = 0)".to_string())
        }
        _ => None,
    };
    if let Some(why) = off {
        return Err(IpcError::new(
            crate::ipc_error::codes::E_INVALID_STATE,
            format!("{why}, so nothing would be sent to {}", t.name),
        ));
    }
    let fix = match t.state.as_str() {
        "auth_failed" => "its credential was refused: set a new one in Settings → Trackers",
        "captcha" => "Atlassian wants a browser login first: log in to it in a browser",
        _ => return Ok(()),
    };
    Err(IpcError::new(
        crate::ipc_error::codes::E_INVALID_STATE,
        format!("{} takes no writes now; {fix}, then try again", t.name),
    ))
}

/// The tracker is a Jira whose admin turned the PR remote link on.
fn writes_pr_links(t: &TrackerRow) -> bool {
    matches!(t.provider.as_str(), "jira" | "jira_dc") && t.settings.write_back.pr_remote_link
}

/// The tracker's provider posts comments and its admin turned that on.
pub fn writes_comments(t: &TrackerRow) -> bool {
    super::provider_caps(t).comments && t.settings.write_back.comments
}

/// The tracker's provider creates tickets and its admin turned that on.
pub fn writes_creates(t: &TrackerRow) -> bool {
    super::creates_items(&t.provider) && t.settings.write_back.create_tickets
}

/// The tracker's provider takes writes and its admin lets a person's status
/// move reach it (`write_back.status`, CF-6). Sent at once by
/// `service::work::status::move_status`, never through the outbox.
pub fn writes_status(t: &TrackerRow) -> bool {
    super::provider_caps(t).write && t.settings.write_back.status
}

/// Both orgs known and different: never write there.
fn crosses(session_org: Option<i64>, tracker_org: Option<i64>) -> bool {
    matches!((session_org, tracker_org), (Some(a), Some(b)) if a != b)
}

/// PURE: how long a write waits after its `attempts`-th failure: a minute,
/// doubling, at most [`MAX_BACKOFF_SECS`].
pub fn backoff_secs(attempts: i64) -> i64 {
    let shift = attempts.clamp(0, 16) as u32;
    (60_i64 << shift).min(MAX_BACKOFF_SECS)
}

/// What one drain did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DrainReport {
    pub sent: usize,
    pub retrying: usize,
    pub given_up: usize,
}

/// Send `t`'s due writes through `provider` (the sync pass's own). Every
/// write re-checks the setting and the org; a rate limit stops the drain
/// and spends no attempt. Errors are per row: nothing here fails the read
/// pass. Settled rows are dropped by the GC retention sweep (M12.3), which
/// runs whether or not this tracker's pass succeeds.
pub async fn drain(
    t: &TrackerRow,
    provider: &dyn TrackerProvider,
    store: &Mutex<Store>,
    now: i64,
) -> DrainReport {
    let mut report = DrainReport::default();
    // Only the ops that are on (w07-2): a batch of rows whose setting is
    // off would be skipped whole, every pass, and nothing else sent.
    let ops: Vec<&str> = [
        (WRITE_OP_PR_REMOTE_LINK, writes_pr_links(t)),
        (WRITE_OP_COMMENT, writes_comments(t)),
        (WRITE_OP_CREATE_ITEM, writes_creates(t)),
    ]
    .into_iter()
    .filter_map(|(op, on)| on.then_some(op))
    .collect();
    let due = match lock(store).and_then(|s| s.due_tracker_writes_of(t.id, now, &ops, DRAIN_BATCH))
    {
        Ok(d) => d,
        Err(e) => {
            // Nothing goes out for this tracker this pass (w72-6).
            tracing::warn!(tracker = t.id, error = %e.message, "[write-back] outbox unreadable");
            return report;
        }
    };
    for w in due {
        let settle = |r: Result<(), IpcError>| {
            if let Err(e) = r {
                // Not a detail: a sent write whose outcome is not stored
                // reads as unsent.
                tracing::warn!(write = w.id, error = %e.message, "[write-back] not settled");
            }
        };
        let comment = w.op == WRITE_OP_COMMENT;
        // A comment or a new ticket is sent once (the remote link is
        // idempotent). A row a previous pass marked as going out and never
        // settled may be at the tracker already: said, not sent again.
        let once = comment || w.op == WRITE_OP_CREATE_ITEM;
        if once && w.last_error.as_deref() == Some(crate::store::WRITE_SENDING) {
            let msg = format!(
                "it may have been {} at the tracker; check there before you {} again",
                if comment { "posted" } else { "created" },
                if comment { "post it" } else { "promote it" }
            );
            settle(lock(store).and_then(|s| {
                s.retry_tracker_write(w.id, &msg, None, false)?;
                s.emit_comment_write(&w.url)
            }));
            report.given_up += 1;
            continue;
        }
        // Re-checked at send time: the admin may have turned it off, or
        // moved the tracker to another org, since the write was queued.
        let op = match w.op.as_str() {
            WRITE_OP_PR_REMOTE_LINK if writes_pr_links(t) => WriteOp::PrRemoteLink {
                key: w.item_key.clone(),
                url: w.url.clone(),
                title: w.title.clone(),
            },
            WRITE_OP_COMMENT if writes_comments(t) => WriteOp::Comment {
                key: w.item_key.clone(),
                external_id: w.external_id.clone(),
                body: w.body.clone().unwrap_or_default(),
            },
            WRITE_OP_CREATE_ITEM if writes_creates(t) => match w.external_id.clone() {
                Some(id) => WriteOp::CreateItem {
                    container: None,
                    parent: Some(CreateParent {
                        key: w.item_key.clone(),
                        external_id: Some(id),
                    }),
                    title: w.title.clone(),
                    description: w.body.clone().unwrap_or_default(),
                },
                None => WriteOp::CreateItem {
                    container: Some(w.item_key.clone()).filter(|c| !c.is_empty()),
                    parent: None,
                    title: w.title.clone(),
                    description: w.body.clone().unwrap_or_default(),
                },
            },
            // Off now (it stays queued until it is on again), or an op
            // this build does not know.
            _ => continue,
        };
        if crosses(w.session_org_id, t.org_id) {
            settle(lock(store).and_then(|s| {
                s.retry_tracker_write(w.id, "the session's org is not this tracker's", None, true)?;
                s.emit_comment_write(&w.url)
            }));
            report.given_up += 1;
            continue;
        }
        if comment && w.body.as_deref().is_none_or(|b| b.trim().is_empty()) {
            settle(lock(store).and_then(|s| {
                s.retry_tracker_write(w.id, "nothing to post", None, true)?;
                s.emit_comment_write(&w.url)
            }));
            report.given_up += 1;
            continue;
        }
        if w.op == WRITE_OP_CREATE_ITEM && w.title.trim().is_empty() {
            settle(lock(store).and_then(|s| {
                s.retry_tracker_write(w.id, "the task has no title", None, true)?;
                s.emit_comment_write(&w.url)
            }));
            report.given_up += 1;
            continue;
        }
        if once {
            // Recorded before the request leaves; a row that cannot be
            // marked is not sent this pass.
            match lock(store).and_then(|s| s.mark_tracker_write_sending(w.id)) {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    tracing::warn!(write = w.id, error = %e.message, "[write-back] could not mark the write as going out; not sent");
                    continue;
                }
            }
        }
        match provider.write(&op).await {
            Ok(outcome) if w.op == WRITE_OP_CREATE_ITEM => {
                created(t, provider, store, &w, outcome).await;
                report.sent += 1;
            }
            Ok(outcome) => {
                settle(lock(store).and_then(|s| {
                    s.finish_tracker_write_as(
                        w.id,
                        outcome.remote_id.as_deref(),
                        outcome.url.as_deref(),
                    )?;
                    s.emit_comment_write(&w.url)?;
                    if let Some(cid) = w.claude_session_id.as_deref() {
                        let body = format!("Added {} to {} as a remote link", w.url, w.item_key);
                        let meta =
                            serde_json::json!({ "tracker_id": t.id, "op": w.op }).to_string();
                        s.append_journal(
                            Some(cid),
                            None,
                            "write_back",
                            "fleet",
                            Some(&body),
                            Some(&meta),
                        )?;
                    }
                    Ok(())
                }));
                report.sent += 1;
            }
            Err(TrackerError::RateLimited { retry_after_secs }) => {
                let wait = retry_after_secs.map_or(60, |s| s as i64).max(1);
                settle(lock(store).and_then(|s| {
                    s.retry_tracker_write(w.id, "rate limited", Some(now + wait), false)
                }));
                report.retrying += 1;
                // The rest would meet the same limit.
                break;
            }
            Err(e) => {
                let msg = crate::service::trackers::sync::metric_error(&e.explain());
                // `msg` is redacted and bounded; the write's text and the
                // credential never reach the log.
                tracing::warn!(
                    write = w.id,
                    tracker = t.id,
                    op = %w.op,
                    error = %msg,
                    "[write-back] send failed"
                );
                // w07-1: a new ticket or a comment whose answer was lost
                // may be at the tracker already; sent again it would be
                // there twice. Said, not retried: the person checks there.
                let once = w.op == WRITE_OP_CREATE_ITEM || w.op == WRITE_OP_COMMENT;
                // w32-1: a 5xx is a tracker outage, not a refusal. A 502 or
                // 503 came from a proxy in front that never handed the
                // request on, so it is sent again; after a 500 or 504 a
                // create or a comment may have landed and is said, not sent.
                let server = e.server_status();
                let server_maybe_landed = once && matches!(server, Some(s) if s != 502 && s != 503);
                let msg = if once && (e.maybe_delivered() || server_maybe_landed) {
                    format!(
                        "{msg}: it may have been {} at the tracker; check there before you {} again",
                        if comment { "posted" } else { "created" },
                        if comment { "post it" } else { "promote it" }
                    )
                } else {
                    msg
                };
                // A refusal no retry can fix gives up now; anything that
                // may heal (a credential, the network) backs off.
                let next = match e {
                    _ if server_maybe_landed => None,
                    _ if server.is_some() => Some(now + backoff_secs(w.attempts)),
                    TrackerError::Forbidden(_)
                    | TrackerError::NotFound
                    | TrackerError::Invalid(_) => None,
                    _ if once && e.maybe_delivered() => None,
                    _ => Some(now + backoff_secs(w.attempts)),
                };
                if next.is_none() || w.attempts + 1 >= crate::store::WRITE_MAX_ATTEMPTS {
                    report.given_up += 1;
                } else {
                    report.retrying += 1;
                }
                settle(lock(store).and_then(|s| {
                    s.retry_tracker_write(w.id, &msg, next, true)?;
                    s.emit_comment_write(&w.url)
                }));
            }
        }
    }
    report
}

/// A create write landed as `outcome`: settle it and make the task that
/// ticket. Sent is sent — the ticket exists at the tracker — so a task that
/// cannot be converted (it was deleted, or the sync already cached the new
/// ticket as a row of its own) only logs; the write still says where the
/// ticket is. The ticket is then read back so its status, assignee and
/// parent show before the next pass.
async fn created(
    t: &TrackerRow,
    provider: &dyn TrackerProvider,
    store: &Mutex<Store>,
    w: &crate::store::TrackerWriteRow,
    outcome: super::WriteOutcome,
) {
    let item_id = w
        .url
        .strip_prefix("fleet-item:")
        .and_then(|n| n.parse::<i64>().ok());
    let promoted = lock(store).and_then(|s| {
        s.finish_tracker_write_as(w.id, outcome.remote_id.as_deref(), outcome.url.as_deref())?;
        let done = match (
            item_id,
            outcome.remote_id.as_deref(),
            outcome.key.as_deref(),
        ) {
            (Some(item), Some(ext), Some(key)) => {
                s.promote_local_item(item, t.id, ext, key, outcome.url.as_deref())?
            }
            _ => false,
        };
        // The task's sessions' PRs go onto the new ticket (review w29-7):
        // none of the three moments that queue a PR link is a promotion,
        // and a merged PR's signals never change again. Best-effort; the
        // usual checks (the setting, the org, the link's source) apply.
        if done {
            for (session_id, url) in item_id
                .map(|i| s.pr_sessions_linked_to_item(i))
                .transpose()?
                .unwrap_or_default()
            {
                if let Err(e) = on_pr(&s, session_id, &url) {
                    tracing::debug!(session = session_id, error = %e.message, "[write-back] PR link not queued on promotion");
                }
            }
            // And the PRs of its sessions that have ended, from the ended
            // links' snapshots (review w44-3): the usual case after a merge.
            if let Some(item) = item_id {
                if let Err(e) = on_ended_prs(&s, t, item) {
                    tracing::debug!(item, error = %e.message, "[write-back] ended PR links not queued on promotion");
                }
            }
        }
        s.emit_comment_write(&w.url)?;
        Ok(done)
    });
    match promoted {
        Ok(true) => {}
        Ok(false) => tracing::warn!(
            write = w.id,
            tracker = t.id,
            "[write-back] ticket created; the task stayed fleet's own"
        ),
        Err(e) => {
            tracing::warn!(write = w.id, error = %e.message, "[write-back] ticket created, not settled");
            return;
        }
    }
    let Some(ext) = outcome.remote_id else {
        return;
    };
    match provider.fetch(&[super::ItemRef::Id(ext)]).await {
        Ok(got) => {
            for f in got {
                if let super::Fetched::Found(item) = f {
                    if let Err(e) = lock(store).and_then(|s| {
                        s.upsert_tracker_item(t.id, &super::sync::to_write(*item))
                            .map(|_| ())
                    }) {
                        tracing::debug!(write = w.id, error = %e.message, "[write-back] new ticket not cached");
                    }
                }
            }
        }
        // The next pass reads it.
        Err(e) => {
            tracing::debug!(write = w.id, error = %e.explain(), "[write-back] new ticket not read back")
        }
    }
}

#[cfg(test)]
mod tests;

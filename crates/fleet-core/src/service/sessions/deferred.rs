//! Deferred prompts (redesign step 5.10, the Send prompt dialog): "busy
//! sessions get it when they are idle". A prompt for a session that is not
//! between turns is kept in `deferred_prompts` (migration 133) and typed in
//! as a new turn once the session is idle again: from the Stop hook, which
//! is the moment a turn ends, and from the reconcile tick as the backstop for
//! a hook that never came.
//!
//! "Idle" is exactly what an inbox wake pastes into
//! (`messages::wake_action`): a reported `idle`, or a `failed` turn with its
//! REPL back at the input, and never a session waiting on a dialog. Typing
//! into a working REPL would only queue it in Claude Code's own buffer, and
//! Enter into a blocked one would answer the dialog, so neither is done.
//!
//! One prompt goes out per idle moment: the session is working again once it
//! has one, and its next Stop carries the next.
//!
//! Send later's time choices (M15 step G1.8, migration 155) narrow "idle" per
//! prompt: `not_before` holds it until a time ("In 1 hour", "Tomorrow
//! 09:00", "At…"), `until_limit_reset` while the session's account is at
//! its usage limit (a window at 100%, what pauses the row; not
//! `accounts.pause_at`, review w07-4), and `skip_if_archived` drops it instead once the
//! session is archived. A prompt that is not due yet does not hold back one
//! queued after it that is. The reconcile tick is the clock: a timed prompt
//! goes in on the first tick at which its time has come and the session is
//! idle.

use super::*;
use crate::ipc_error::{codes, lock};
use crate::service::messages::{wake_action, WakeAction};
use crate::store::{DeferredPromptRow, DeferredTiming};

/// How long after a Stop hook the prompt is typed: the hook fires as the
/// turn ends, a moment before the REPL is back at its input.
const AFTER_STOP: std::time::Duration = std::time::Duration::from_millis(1500);

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueuePromptArgs {
    pub session_id: i64,
    pub prompt: String,
    /// Send later: not typed before this unix second. Absent: the next idle
    /// moment, as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before: Option<i64>,
    /// Send later "When the limit resets": held while the session's account
    /// is at its usage limit (a window at 100%, review w07-4).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub until_limit_reset: bool,
    /// "Skip it if the session is archived first".
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub skip_if_archived: bool,
    /// Mirrors `QueuePromptParams.client_msg_id` for the hub wire (the
    /// hub-client route serialises this struct as the tool's arguments): a
    /// retry with the same id answers the first call's result instead of
    /// queueing the prompt again (reviews r4 w01-4, w09-3). Ignored here: the
    /// dedupe lives in the tool layer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_msg_id: Option<String>,
}

impl QueuePromptArgs {
    fn timing(&self) -> DeferredTiming {
        DeferredTiming {
            not_before: self.not_before,
            until_limit_reset: self.until_limit_reset,
            skip_if_archived: self.skip_if_archived,
        }
    }
}

/// What [`queue_prompt`] did with one prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuePromptResult {
    pub session_id: i64,
    /// Typed into the pane now: the session was idle.
    pub delivered: bool,
    /// Kept for later: the `deferred_prompts` row, `None` when delivered.
    #[serde(default)]
    pub queued_id: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuedPromptsArgs {
    pub session_id: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CancelQueuedPromptArgs {
    pub session_id: i64,
    pub id: i64,
}

/// Whose words a queued body is, for the typing step: one fleet composed
/// itself (`prompt_origin::FLEET_PROMPT_MARKS`, e.g. the auto-restore note
/// or Control's event digest) goes in as [`prompt::Origin::Fleet`], which
/// neither names the session nor counts as a person touching it; anything
/// else is a person's. Read off the body because the queue keeps no origin
/// column, and the mark is what every later reader keys on anyway.
fn origin_of(body: &str) -> prompt::Origin {
    if crate::service::prompt_origin::is_fleet_prompt(body) {
        prompt::Origin::Fleet
    } else {
        prompt::Origin::Person
    }
}

/// May a prompt be typed into this row now? PURE.
pub fn idle_for_prompt(row: &SessionRow) -> bool {
    row.status == "running"
        && wake_action(
            false,
            row.claude_status.as_deref(),
            row.stuck_kind.is_some(),
            !crate::store::has_no_pane(&row.kind),
        ) == WakeAction::Paste
}

/// When the session's current idle moment began, for the one-prompt-per-
/// moment claim: the later of `idle_since` and the last Stop. A Stop always
/// starts a new moment, even when the UserPromptSubmit before it was missed
/// and `idle_since` still holds an older one.
fn idle_moment(row: &SessionRow) -> Option<i64> {
    row.idle_since.max(row.last_stop_at)
}

/// A typing error after which the paste may still have landed: the SSH
/// call outlived its wall clock, or an agent host's connection dropped after
/// the exec frame went out (`codes::may_have_run`), not a tmux refusal.
fn maybe_typed(e: &IpcError) -> bool {
    codes::may_have_run(&e.code)
}

/// Per-session typing lanes, keyed by the store as well so two stores (one
/// per test) never share one.
type Lanes = Mutex<std::collections::HashMap<(usize, i64), Arc<tokio::sync::Mutex<()>>>>;
static LANES: std::sync::LazyLock<Lanes> = std::sync::LazyLock::new(Default::default);

/// One typing at a time into a session, for every path that claims its idle
/// moment and types (the Stop delivery, the reconcile backstop, a send-now
/// `queue_prompt`, an agent's direct send, a message wake). Taken BEFORE the
/// claim and held across the typing: the claim decides who gets the moment,
/// the lane makes a send that lost it, and types anyway, wait until the
/// winner's paste and Enter are in, so the two bodies never land in one
/// input line (the paste, 150 ms, then Enter of `build_send_script`).
pub async fn typing_lane(
    store: &Mutex<Store>,
    session_id: i64,
) -> tokio::sync::OwnedMutexGuard<()> {
    let lane = {
        let mut m = LANES.lock().unwrap_or_else(|e| e.into_inner());
        if m.len() > 256 {
            m.retain(|_, l| Arc::strong_count(l) > 1);
        }
        Arc::clone(
            m.entry((store as *const Mutex<Store> as usize, session_id))
                .or_default(),
        )
    };
    lane.lock_owned().await
}

/// Whether the row's work link is archived (collapsed into Done).
fn archived(row: &SessionRow) -> bool {
    row.work.as_ref().is_some_and(|w| w.archived_at.is_some())
}

/// Whether the session's account is known to be at its limit now: a window
/// at 100%, what pauses the row (review w07-4), not the pause line.
fn account_over(s: &Store, row: &SessionRow, now: i64) -> Result<bool, IpcError> {
    match row.account_uuid.as_deref() {
        // The row's own model counts too: a session launched on Opus is
        // paused by the weekly Opus window alone (review w07-3).
        Some(uuid) => crate::service::account_limits::account_at_limit_on(
            s,
            uuid,
            now,
            row.launch_model.as_deref(),
        ),
        None => Ok(false),
    }
}

/// The prompt among `due` (oldest first, their time come) to type now: the
/// first that does not wait for a limit still hit.
fn first_ready(
    s: &Store,
    row: &SessionRow,
    due: Vec<DeferredPromptRow>,
    now: i64,
) -> Result<Option<DeferredPromptRow>, IpcError> {
    let mut over: Option<bool> = None;
    for p in due {
        if p.until_limit_reset {
            let hit = match over {
                Some(h) => h,
                None => *over.insert(account_over(s, row, now)?),
            };
            if hit {
                continue;
            }
        }
        return Ok(Some(p));
    }
    Ok(None)
}

fn session_row(store: &Mutex<Store>, session_id: i64) -> Result<SessionRow, IpcError> {
    lock(store)?
        .get_session_by_id(session_id)?
        .ok_or_else(|| IpcError::new(codes::E_NOTFOUND, format!("session {session_id} not found")))
}

/// Send a prompt now when the session is idle and nothing is queued ahead of
/// it; otherwise keep it for the session's next idle moment. The body is
/// typed exactly as given (a marker the caller added included).
pub async fn queue_prompt(
    args: QueuePromptArgs,
    store: &Mutex<Store>,
    ssh: &Arc<SshClient>,
) -> Result<QueuePromptResult, IpcError> {
    let body = checked_body(&args)?;
    let _lane = typing_lane(store, args.session_id).await;
    // An agent host without its agent, read as `deliver_due` does (never
    // through `ssh.routes_through_agent`, which locks the store again).
    let agent_down = |s: &Store, host: &str| {
        ssh.agent_registry().is_some_and(|r| !r.connected(host))
            && s.agent_host_alias(host).ok().flatten().is_some()
    };
    // The clock is read once the lane is held: a claim stamped with a time
    // from before the wait can be older than the idle moment it takes, and
    // the next claimant of that moment would not see it (review r3).
    queue_prompt_in_lane(args, body, store, now_unix(), agent_down, |row, body| {
        let ssh = Arc::clone(ssh);
        async move {
            prompt::send_prompt_inner(
                store,
                &ssh,
                &row.host_alias,
                &row.tmux_name,
                &body,
                true,
                origin_of(&body),
            )
            .await
        }
    })
    .await
}

/// The prompt body as it will be typed, refused when empty.
fn checked_body(args: &QueuePromptArgs) -> Result<String, IpcError> {
    let body = normalize_prompt_body(&args.prompt)?;
    if body.trim().is_empty() {
        return Err(IpcError::new(codes::E_VALIDATE, "the prompt is empty"));
    }
    Ok(body)
}

/// [`queue_prompt`] with the typing step and the time handed in, so the
/// decision is testable without a pane.
pub async fn queue_prompt_with<F, Fut>(
    args: QueuePromptArgs,
    store: &Mutex<Store>,
    now: i64,
    type_it: F,
) -> Result<QueuePromptResult, IpcError>
where
    F: FnOnce(SessionRow, String) -> Fut,
    Fut: std::future::Future<Output = Result<(), IpcError>>,
{
    let body = checked_body(&args)?;
    let _lane = typing_lane(store, args.session_id).await;
    queue_prompt_in_lane(args, body, store, now, |_, _| false, type_it).await
}

/// The decision of [`queue_prompt`], with the session's typing lane held:
/// the lane before the row is read, so what the row says is what the
/// decision sees, after any typing in flight is in.
async fn queue_prompt_in_lane<F, Fut>(
    args: QueuePromptArgs,
    body: String,
    store: &Mutex<Store>,
    now: i64,
    agent_down: impl FnOnce(&Store, &str) -> bool,
    type_it: F,
) -> Result<QueuePromptResult, IpcError>
where
    F: FnOnce(SessionRow, String) -> Fut,
    Fut: std::future::Future<Output = Result<(), IpcError>>,
{
    let row = session_row(store, args.session_id)?;
    if crate::store::has_no_pane(&row.kind) || row.kind == "shell" {
        return Err(IpcError::new(
            codes::E_VALIDATE,
            format!("session {} has no agent to prompt", row.id),
        ));
    }
    // A row is `running` or `ghost` (lost or killed): a prompt queued for a
    // ghost would wait forever, neither typed nor failed.
    if row.status != "running" {
        return Err(IpcError::new(
            codes::E_INVALID_STATE,
            format!("session {} is not running", row.id),
        ));
    }
    let timing = args.timing();
    // `stopped`: the agent's process is gone and the pane is its login
    // shell. Nothing wakes such a row, so a prompt meant for now would wait
    // with no error (review w09-1). A timed one is queued as before (review
    // r5-03-5): it is typed once the session is restarted, which is what
    // "schedule a follow-up, then press Restart" and the Scheduled list's
    // Undo rely on.
    let timed = timing.not_before.is_some() || timing.until_limit_reset;
    if row.claude_status.as_deref() == Some("stopped") && !timed {
        return Err(IpcError::new(
            codes::E_INVALID_STATE,
            format!(
                "the agent in session {} has exited; use Restart, or type into the shell in \
                 the terminal",
                row.id
            ),
        ));
    }
    if let Some(t) = timing.not_before {
        crate::validate::unix_seconds_ahead("not_before", t, now)?;
    }
    if timing.skip_if_archived && archived(&row) {
        return Err(IpcError::new(
            codes::E_INVALID_STATE,
            format!("session {} is already archived", row.id),
        ));
    }
    // Decided and recorded under one lock: a prompt sent now goes through
    // the ledger too and claims this idle moment, so two sends (or a send
    // racing the Stop delivery) type one prompt and queue the other.
    let (id, send_now) = {
        let s = lock(store)?;
        // Only a prompt that could go out now holds this one back.
        let due = s.due_deferred_prompts(row.id, now)?;
        let ahead = first_ready(&s, &row, due, now)?.is_some();
        let held = timing.not_before.is_some_and(|t| t > now)
            || (timing.until_limit_reset && account_over(&s, &row, now)?);
        let id = s.insert_deferred_prompt_timed(row.id, &body, timing, now)?;
        // A host the hub knows is down (review w92-2) or a move running
        // off this session (review w91-2) keeps the prompt queued: the
        // delivery waits for both, where a send now would fail and cancel.
        let send_now = idle_for_prompt(&row)
            && !ahead
            && !held
            && !host_down(&s, &row.host_alias)?
            && !agent_down(&s, &row.host_alias)
            && !crate::service::move_session::move_in_flight(store, row.id)
            && s.claim_deferred_prompt_in(id, now, idle_moment(&row))?;
        if send_now {
            // Claimed is not typed (review w35-1): said under the claim's
            // lock, cleared once the paste returned.
            s.mark_deferred_typing(id)?;
        }
        (id, send_now)
    };
    if send_now {
        let typed = type_it(row.clone(), body).await;
        if typed.is_ok() {
            if let Ok(s) = lock(store) {
                let _ = s.mark_deferred_typed(id);
            }
        }
        if let Err(e) = typed {
            // The caller sees the error and decides; the row is taken back,
            // not left to be typed again behind its back. One that may have
            // been typed fails instead and keeps the moment it claimed, so
            // nothing else goes in on top of the turn it may have started.
            if let Ok(s) = lock(store) {
                if maybe_typed(&e) {
                    let _ = s.fail_deferred_prompt(
                        id,
                        &format!("may have been typed, not sent again: {}", e.message),
                        now,
                    );
                } else {
                    let _ = s.release_deferred_prompt(id, &e.message, now);
                    let _ = s.cancel_deferred_prompt(id, now);
                }
            }
            return Err(e);
        }
        return Ok(QueuePromptResult {
            session_id: row.id,
            delivered: true,
            queued_id: None,
        });
    }
    Ok(QueuePromptResult {
        session_id: row.id,
        delivered: false,
        queued_id: Some(id),
    })
}

/// A prompt typed straight in (an agent's `send_prompt`, a dispatch) takes
/// the session's current idle moment in the ledger, so a queued prompt the
/// Stop hook or the reconcile backstop is about to deliver waits for the
/// next one instead of going in on top. Answers whether this send got the
/// moment, as the ledger row's id: `None` when the session is not idle, or a
/// queued prompt already took it (the REPL then queues this one behind that
/// turn). The ledger row is history only: it is recorded as delivered and
/// never typed by fleet. A send whose typing then fails hands the moment
/// back with [`settle_direct_send`]; [`send_direct`] does both, in the
/// session's [`typing_lane`].
pub fn claim_moment_for_direct_send(
    store: &Mutex<Store>,
    row: &SessionRow,
    body: &str,
    now: i64,
) -> Result<Option<i64>, IpcError> {
    if !idle_for_prompt(row) {
        return Ok(None);
    }
    let s = lock(store)?;
    let id = s.insert_deferred_prompt(row.id, body, now)?;
    if s.claim_deferred_prompt_in(id, now, idle_moment(row))? {
        return Ok(Some(id));
    }
    s.cancel_deferred_prompt(id, now)?;
    Ok(None)
}

/// A direct send's typing failed: give back the moment it claimed, unless
/// the paste may have landed ([`maybe_typed`]) and started a turn, which
/// keeps it. Without this a failed send held the moment with nothing typed,
/// no turn and no Stop to start another, and the session's queue stalled.
pub fn settle_direct_send(store: &Mutex<Store>, claim: Option<i64>, e: &IpcError, now: i64) {
    let Some(id) = claim else {
        return;
    };
    if maybe_typed(e) {
        date_claim_from_typing(store, Some(id));
        return;
    }
    if let Ok(s) = lock(store) {
        let _ = s.release_deferred_prompt(id, &e.message, now);
        let _ = s.cancel_deferred_prompt(id, now);
    }
}

/// A direct send's typing is over (or may have landed): date its claim from
/// now, so [`TURN_START_GRACE_SECS`] counts from when the paste could have
/// landed, not from before a typing that took seconds (an SSH send that ran
/// to its wall clock). Left alone when a new idle moment began after the
/// claim: its turn already ended, and the claim must not come to hold a
/// moment it never took.
///
/// Dated to the second BEFORE now, never now: a turn that ends at once (an
/// API or auth error, a one-word reply) can Stop in the second the typing
/// returned, after this restamp, and a claim dated that second would hold
/// the moment its Stop opened (`delivered_at >= idle_since`), stalling the
/// queue for the store's `DEFERRED_MOMENT_HOLD_SECS`.
/// Any Stop that can follow the restamp lands strictly after `now - 1`.
pub fn date_claim_from_typing(store: &Mutex<Store>, claim: Option<i64>) {
    let Some(id) = claim else {
        return;
    };
    let Ok(s) = lock(store) else {
        return;
    };
    let Ok(Some(p)) = s.get_deferred_prompt(id) else {
        return;
    };
    let Some(at) = p.delivered_at else {
        return;
    };
    let Ok(Some(row)) = s.get_session_by_id(p.session_id) else {
        return;
    };
    let to = now_unix() - 1;
    if to > at && idle_moment(&row).is_none_or(|m| m <= at) {
        let _ = s.restamp_deferred_claim(id, to);
    }
}

/// How long after a claimed prompt is typed its turn's UserPromptSubmit hook
/// is expected to have moved the row off idle. A claim older than this that
/// left the row idle started no turn that will come back for anything.
pub const TURN_START_GRACE_SECS: i64 = 10;

/// Did a direct send that lost the moment ([`claim_moment_for_direct_send`]
/// answered `None`) lose it to a prompt that started no turn still to come?
/// The row is idle and its newest claim is past [`TURN_START_GRACE_SECS`]
/// with the row still idle (a local `/clear`, a paste the REPL swallowed, a
/// typing that may have landed but did not, a turn that failed at once).
/// `false` for a row that is not idle: the turn it is in hooks on its own.
///
/// A Stop in the claim's own second is no proof its turn ended: both are
/// whole seconds, and the Stop that OPENED the moment shares the second of
/// a claim typed right after it (the claim holds a moment when
/// `delivered_at >= idle_since`). Only the grace tells the two apart; a Stop
/// strictly after the claim starts a moment the claim does not hold, so it
/// never gets here.
pub fn moment_held_without_turn(
    store: &Mutex<Store>,
    row: &SessionRow,
    now: i64,
) -> Result<bool, IpcError> {
    if !idle_for_prompt(row) {
        return Ok(false);
    }
    let Some(at) = lock(store)?.latest_deferred_claim_at(row.id)? else {
        return Ok(false);
    };
    Ok(at <= now - TURN_START_GRACE_SECS)
}

/// A send that lost the moment to a prompt that started no turn
/// ([`moment_held_without_turn`]) takes the moment over: it records a claim
/// of its own, dated now, past the dead one's hold, so the next sender in
/// the lane judges from this send (typed, its turn starting) and counts
/// itself behind it, rather than from the dead claim. `None` when the
/// moment is held by a prompt that may still be starting a turn, or the row
/// is not idle. Given back like any claim, with [`settle_direct_send`].
pub fn take_over_turnless_moment(
    store: &Mutex<Store>,
    row: &SessionRow,
    body: &str,
    now: i64,
) -> Result<Option<i64>, IpcError> {
    if !moment_held_without_turn(store, row, now)? {
        return Ok(None);
    }
    let s = lock(store)?;
    let id = s.insert_deferred_prompt(row.id, body, now)?;
    if s.claim_deferred_prompt(id, now)? {
        return Ok(Some(id));
    }
    s.cancel_deferred_prompt(id, now)?;
    Ok(None)
}

/// What a direct send found once it held the session's typing lane: the
/// row as it read then, not as the caller resolved it before the wait.
#[derive(Debug, Clone)]
pub struct DirectSend {
    /// This send took the session's idle moment, or took over one held by
    /// a prompt that started no turn.
    pub got: bool,
    /// The session row read in the lane.
    pub row: SessionRow,
    /// A turn runs, or is about to, ahead of this prompt, so the REPL
    /// queues this one behind it and the reply is the turn after that one:
    /// the row says `working`, or another prompt took this idle moment and
    /// has not been answered yet. A moment held by a prompt that started no
    /// turn still to come ([`moment_held_without_turn`]) has nothing in
    /// front of it: the send takes it over ([`take_over_turnless_moment`]),
    /// so a sender after it counts itself behind this one.
    pub behind_a_turn: bool,
}

/// A direct send (an agent's `send_prompt`, `run_prompt`, a dispatch, a
/// safe-kill request): in the session's [`typing_lane`], claim its idle
/// moment from the row as it reads now, then type. `type_it` is told what
/// the send found ([`DirectSend`]); it types either way unless it refuses
/// (a send that lost the moment goes in behind the turn the winner started,
/// once the winner's paste is in). Answers whether the send got the moment,
/// with what `type_it` answered. A request dropped mid-typing keeps the
/// claim: the paste may have run. The clock is read once the lane is held,
/// so the claim is never dated before the moment it takes.
pub async fn send_direct<T, F, Fut>(
    store: &Mutex<Store>,
    row: &SessionRow,
    body: &str,
    type_it: F,
) -> Result<(bool, T), IpcError>
where
    F: FnOnce(DirectSend) -> Fut,
    Fut: std::future::Future<Output = Result<T, IpcError>>,
{
    let _lane = typing_lane(store, row.id).await;
    let now = now_unix();
    let fresh = session_row(store, row.id).unwrap_or_else(|_| row.clone());
    let mut claim = claim_moment_for_direct_send(store, &fresh, body, now)?;
    let mut behind_a_turn = false;
    if claim.is_none() {
        if fresh.claude_status.as_deref() == Some("working") {
            behind_a_turn = true;
        } else if idle_for_prompt(&fresh) {
            claim = take_over_turnless_moment(store, &fresh, body, now)?;
            behind_a_turn = claim.is_none();
        }
    }
    let got = claim.is_some();
    let found = DirectSend {
        got,
        row: fresh,
        behind_a_turn,
    };
    match type_it(found).await {
        Ok(t) => {
            date_claim_from_typing(store, claim);
            Ok((got, t))
        }
        Err(e) => {
            settle_direct_send(store, claim, &e, now);
            Err(e)
        }
    }
}

/// Type the session's oldest waiting prompt when it is idle. Answers the row
/// that went out, `None` when nothing did (not idle, nothing waiting, or a
/// racing call took it).
pub async fn deliver_due(
    store: &Mutex<Store>,
    ssh: &Arc<SshClient>,
    session_id: i64,
) -> Result<Option<DeferredPromptRow>, IpcError> {
    let _lane = typing_lane(store, session_id).await;
    // An agent host whose agent is not connected: the reconcile's redial
    // grace (`DownLog::Hold`) leaves its row reachable, so the row alone
    // does not say so.
    //
    // It reads the store it is handed, which the caller holds locked, and
    // never `ssh.routes_through_agent`: that asks the hub's `HostRouter`,
    // which locks this same `Mutex<Store>` again, and a std mutex taken
    // twice on one thread never wakes. On the hub that froze every worker
    // the first time a due prompt met an idle session (2026-11-12).
    let agent_down = |s: &Store, host: &str| {
        ssh.agent_registry().is_some_and(|r| !r.connected(host))
            && s.agent_host_alias(host).ok().flatten().is_some()
    };
    // The clock after the lane wait, as in `queue_prompt`.
    deliver_due_in_lane(store, session_id, now_unix(), agent_down, |row, body| {
        let ssh = Arc::clone(ssh);
        async move {
            prompt::send_prompt_inner(
                store,
                &ssh,
                &row.host_alias,
                &row.tmux_name,
                &body,
                true,
                origin_of(&body),
            )
            .await
        }
    })
    .await
}

/// [`deliver_due`] with the typing step handed in.
pub async fn deliver_due_with<F, Fut>(
    store: &Mutex<Store>,
    session_id: i64,
    now: i64,
    type_it: F,
) -> Result<Option<DeferredPromptRow>, IpcError>
where
    F: FnOnce(SessionRow, String) -> Fut,
    Fut: std::future::Future<Output = Result<(), IpcError>>,
{
    // The lane first, so a direct send that loses this moment waits for the
    // paste below.
    let _lane = typing_lane(store, session_id).await;
    deliver_due_in_lane(store, session_id, now, |_, _| false, type_it).await
}

/// [`deliver_due`] with the session's typing lane held: read, decide and
/// claim under one lock; type with it released.
async fn deliver_due_in_lane<F, Fut>(
    store: &Mutex<Store>,
    session_id: i64,
    now: i64,
    // Called with the store guard held: it must not lock the store again.
    agent_down: impl FnOnce(&Store, &str) -> bool,
    type_it: F,
) -> Result<Option<DeferredPromptRow>, IpcError>
where
    F: FnOnce(SessionRow, String) -> Fut,
    Fut: std::future::Future<Output = Result<(), IpcError>>,
{
    let (row, next) = {
        let s = lock(store)?;
        let Some(row) = s.get_session_by_id(session_id)? else {
            return Ok(None);
        };
        // Archived first: what was to be skipped then never goes out, idle
        // or not.
        if archived(&row) {
            s.skip_archived_deferred_prompts(session_id, now)?;
        }
        if !idle_for_prompt(&row) {
            return Ok(None);
        }
        // A safe remove is in flight (review w06-5): the tree is about to
        // go, so a prompt typed now is marked typed and lost. It waits, and
        // goes with the row or out once the request fails.
        if row.safe_kill_state.as_deref() == Some("requested") {
            return Ok(None);
        }
        // A host that does not answer keeps its last-known rows, so a
        // session last seen idle still reads idle: the prompt waits, with no
        // attempt counted, and goes out on the first pass after it is back.
        if host_down(&s, &row.host_alias)? || agent_down(&s, &row.host_alias) {
            return Ok(None);
        }
        // Its move is carrying it (review w91-2): a turn typed now forks
        // the source; the prompt is re-pointed at the target at finalise.
        if crate::service::move_session::move_in_flight(store, session_id) {
            return Ok(None);
        }
        let due = s.due_deferred_prompts(session_id, now)?;
        let Some(next) = first_ready(&s, &row, due, now)? else {
            return Ok(None);
        };
        // One prompt per idle moment, whichever path (Stop hook or the
        // reconcile backstop) gets there first.
        if !s.claim_deferred_prompt_in(next.id, now, idle_moment(&row))? {
            return Ok(None);
        }
        // Claimed is not typed (review w35-1).
        s.mark_deferred_typing(next.id)?;
        (row, next)
    };
    match type_it(row, next.body.clone()).await {
        Ok(()) => {
            lock(store)?.mark_deferred_typed(next.id)?;
            Ok(Some(next))
        }
        Err(e) if maybe_typed(&e) => {
            lock(store)?.fail_deferred_prompt(
                next.id,
                &format!("may have been typed, not sent again: {}", e.message),
                now,
            )?;
            tracing::warn!(
                session_id,
                prompt = next.id,
                error = %e.message,
                "[deferred] typing timed out; not retried"
            );
            Err(e)
        }
        // The guard read a bare shell: the agent is gone (a crash, an OOM
        // kill, a failed self-update: no SessionEnd hook said so) and
        // nothing was typed. The prompt is not at fault, so it keeps its
        // attempts and waits, and the row says `stopped` as after `/exit`:
        // `idle_for_prompt` then stops the retries, the list shows the
        // truth, and the prompt goes out after Restart (review w01-2; it
        // was failed for good within a minute). Once per prompt: should
        // the row read idle again with the agent still gone (a shell
        // prompt that looks like the REPL's), the next refusals count.
        Err(e) if prompt::agent_exited(&e) && next.error.as_deref() != Some(e.message.as_str()) => {
            let s = lock(store)?;
            s.requeue_deferred_prompt(next.id, &e.message)?;
            s.record_session_end_hook_for_row(session_id)?;
            tracing::warn!(
                session_id,
                prompt = next.id,
                "[deferred] the agent has exited; the queued prompt waits for Restart"
            );
            Err(e)
        }
        Err(e) => {
            let gave_up = lock(store)?.release_deferred_prompt(next.id, &e.message, now)?;
            tracing::warn!(
                session_id,
                prompt = next.id,
                gave_up,
                error = %e.message,
                "[deferred] the queued prompt was not typed"
            );
            Err(e)
        }
    }
}

/// Whether `host`'s row says its last probe did not reach it. An unknown
/// host is not down: nothing says so.
fn host_down(s: &Store, host: &str) -> Result<bool, IpcError> {
    Ok(s.get_host_row(host)?.is_some_and(|h| !h.reachable))
}

/// The Stop hook's follow-up: give the REPL a moment, then type the next
/// waiting prompt if the session is still idle. Off the hook handler, like
/// every other Stop follow-up.
pub fn spawn_deliver_after_stop(store: &Arc<Mutex<Store>>, ssh: &Arc<SshClient>, session_id: i64) {
    let waiting = lock(store)
        .ok()
        .and_then(|s| s.next_deferred_prompt(session_id).ok().flatten())
        .is_some();
    if !waiting {
        return;
    }
    let store = Arc::clone(store);
    let ssh = Arc::clone(ssh);
    crate::rt::spawn(async move {
        tokio::time::sleep(AFTER_STOP).await;
        if let Err(e) = deliver_due(&store, &ssh, session_id).await {
            tracing::debug!(session_id, error = %e.message, "[deferred] delivery after Stop failed");
        }
    });
}

/// The reconcile tick's backstop: every session with a waiting prompt that
/// is idle now gets its next one. Single-flight and off the tick body, since
/// each delivery is an SSH round trip.
pub fn spawn_deliver_all_due(store: &Arc<Mutex<Store>>, ssh: &Arc<SshClient>) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static RUNNING: AtomicBool = AtomicBool::new(false);
    let ids = match lock(store).and_then(|s| Ok(s.sessions_with_deferred_prompts()?)) {
        Ok(ids) if !ids.is_empty() => ids,
        Ok(_) => {
            crate::service::loops::report("queued_prompts", Ok::<_, String>(()), None);
            return;
        }
        Err(e) => {
            tracing::debug!(error = %e.message, "[deferred] waiting sessions not read");
            crate::service::loops::report("queued_prompts", Err::<(), _>(e.message), None);
            return;
        }
    };
    if RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    let store = Arc::clone(store);
    let ssh = Arc::clone(ssh);
    crate::service::loops::kick("queued_prompts", None, async move {
        let _flight = crate::rt::ClearOnDrop::of_static(&RUNNING);
        let mut failed = None;
        for id in ids {
            if let Err(e) = deliver_due(&store, &ssh, id).await {
                tracing::debug!(session_id = id, error = %e.message, "[deferred] delivery failed");
                failed = Some(e.message);
            }
        }
        crate::service::loops::report("queued_prompts", failed.map_or(Ok(()), Err), None);
    });
}

/// What is waiting (and what failed) for one session.
pub fn queued_prompts(
    args: QueuedPromptsArgs,
    store: &Mutex<Store>,
) -> Result<Vec<DeferredPromptRow>, IpcError> {
    Ok(lock(store)?.list_deferred_prompts(Some(args.session_id))?)
}

/// Take back a prompt of `session_id`'s that has not gone out.
pub fn cancel_queued_prompt(
    args: CancelQueuedPromptArgs,
    store: &Mutex<Store>,
) -> Result<(), IpcError> {
    let s = lock(store)?;
    let row = s
        .get_deferred_prompt(args.id)?
        .filter(|r| r.session_id == args.session_id);
    if row.is_some() && s.cancel_deferred_prompt(args.id, now_unix())? {
        // A prompt taken back was never sent: its author row must not be
        // handed to a later prompt with the same opening words.
        if let Some(r) = row {
            let _ = s.forget_prompt_author(r.session_id, &r.body, r.created_at);
        }
        Ok(())
    } else {
        Err(IpcError::new(
            codes::E_NOTFOUND,
            format!(
                "no prompt {} is waiting; it went out, failed or was cancelled",
                args.id
            ),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn store_with(status: &str) -> (Mutex<Store>, i64) {
        let s = Store::open_in_memory().unwrap();
        s.upsert_host("local").unwrap();
        let id = s
            .upsert_session("s", "local", None, None, 0, 0, "running", None)
            .unwrap();
        let store = Mutex::new(s);
        set_status(&store, id, status);
        (store, id)
    }

    fn set_status(store: &Mutex<Store>, id: i64, status: &str) {
        store
            .lock()
            .unwrap()
            .conn_ref()
            .execute(
                "UPDATE sessions SET claude_status = ?2 WHERE id = ?1",
                rusqlite::params![id, status],
            )
            .unwrap();
    }

    fn args(id: i64, p: &str) -> QueuePromptArgs {
        QueuePromptArgs {
            session_id: id,
            prompt: p.into(),
            ..Default::default()
        }
    }

    /// A body fleet composed is typed as fleet's, so it neither names the
    /// session nor touches it; every other body is a person's.
    #[test]
    fn a_fleet_marked_body_is_typed_as_fleets() {
        assert_eq!(origin_of("[fleet events] 1 update"), prompt::Origin::Fleet);
        assert_eq!(origin_of("[fleet] restarted"), prompt::Origin::Fleet);
        assert_eq!(origin_of("status?"), prompt::Origin::Person);
    }

    #[tokio::test]
    async fn an_idle_session_gets_the_prompt_at_once() {
        let (store, id) = store_with("idle");
        let typed = Mutex::new(Vec::<String>::new());
        let r = queue_prompt_with(args(id, "status?"), &store, now_unix(), |_, b| {
            typed.lock().unwrap().push(b);
            async { Ok(()) }
        })
        .await
        .unwrap();
        assert!(r.delivered && r.queued_id.is_none());
        assert_eq!(*typed.lock().unwrap(), vec!["status?".to_string()]);
    }

    #[tokio::test]
    async fn a_queued_prompt_is_delivered_when_the_session_goes_idle() {
        let (store, id) = store_with("working");
        let r = queue_prompt_with(
            args(id, "rebase on main"),
            &store,
            now_unix(),
            |_, _| async { panic!("a working session is never typed into") },
        )
        .await
        .unwrap();
        assert!(!r.delivered);
        let qid = r.queued_id.unwrap();

        // Still working: nothing goes out.
        let out = deliver_due_with(&store, id, now_unix(), |_, _| async {
            panic!("not idle yet")
        })
        .await
        .unwrap();
        assert!(out.is_none());

        // The turn ends: the prompt is typed, once.
        set_status(&store, id, "idle");
        let typed = Mutex::new(Vec::<(String, String)>::new());
        let out = deliver_due_with(&store, id, now_unix(), |row, b| {
            typed.lock().unwrap().push((row.tmux_name, b));
            async { Ok(()) }
        })
        .await
        .unwrap();
        assert_eq!(out.map(|r| r.id), Some(qid));
        assert_eq!(
            *typed.lock().unwrap(),
            vec![("s".to_string(), "rebase on main".to_string())]
        );
        let again = deliver_due_with(&store, id, now_unix(), |_, _| async {
            panic!("typed twice")
        })
        .await
        .unwrap();
        assert!(again.is_none());
        assert!(store
            .lock()
            .unwrap()
            .list_deferred_prompts(Some(id))
            .unwrap()
            .is_empty());
    }

    /// Review w06-5: an idle session whose safe remove is in flight keeps
    /// its queued prompt; typed now, it would be marked typed and lost.
    #[tokio::test]
    async fn a_session_being_removed_keeps_its_queued_prompt() {
        let (store, id) = store_with("working");
        let r = queue_prompt_with(args(id, "later"), &store, now_unix(), |_, _| async {
            panic!("working")
        })
        .await
        .unwrap();
        assert!(r.queued_id.is_some());
        set_status(&store, id, "idle");
        store
            .lock()
            .unwrap()
            .conn_ref()
            .execute(
                "UPDATE sessions SET safe_kill_state = 'requested' WHERE id = ?1",
                [id],
            )
            .unwrap();
        let out = deliver_due_with(&store, id, now_unix(), |_, _| async {
            panic!("typed into a tree being removed")
        })
        .await
        .unwrap();
        assert!(out.is_none());
        assert_eq!(
            store
                .lock()
                .unwrap()
                .list_deferred_prompts(Some(id))
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn a_blocked_session_keeps_the_prompt_until_it_is_idle() {
        let (store, id) = store_with("blocked");
        let r = queue_prompt_with(args(id, "continue"), &store, now_unix(), |_, _| async {
            panic!("Enter would answer the dialog")
        })
        .await
        .unwrap();
        assert!(r.queued_id.is_some());
        let out = deliver_due_with(&store, id, now_unix(), |_, _| async {
            panic!("still blocked")
        })
        .await
        .unwrap();
        assert!(out.is_none());
    }

    #[tokio::test]
    async fn prompts_go_out_in_order_one_per_idle_moment() {
        let (store, id) = store_with("working");
        for p in ["one", "two"] {
            queue_prompt_with(args(id, p), &store, now_unix(), |_, _| async {
                panic!("working")
            })
            .await
            .unwrap();
        }
        // Idle now, but "one" is still waiting: a new prompt queues behind it.
        set_status(&store, id, "idle");
        let r = queue_prompt_with(args(id, "three"), &store, now_unix(), |_, _| async {
            panic!("would jump the queue")
        })
        .await
        .unwrap();
        assert!(!r.delivered);
        let mut sent = Vec::new();
        for _ in 0..3 {
            set_status(&store, id, "idle");
            let row = deliver_due_with(&store, id, now_unix(), |_, _| async { Ok(()) })
                .await
                .unwrap()
                .unwrap();
            sent.push(row.body);
            set_status(&store, id, "working");
            let none = deliver_due_with(&store, id, now_unix(), |_, _| async { panic!("working") })
                .await
                .unwrap();
            assert!(none.is_none());
        }
        assert_eq!(sent, ["one", "two", "three"]);
    }

    /// Review r06: the Stop hook's delivery and the reconcile backstop both
    /// see the same idle moment; only the first types a prompt in it.
    #[tokio::test]
    async fn one_idle_moment_takes_one_prompt_whichever_path_comes_first() {
        let (store, id) = store_with("working");
        for p in ["one", "two"] {
            queue_prompt_with(args(id, p), &store, now_unix(), |_, _| async {
                panic!("working")
            })
            .await
            .unwrap();
        }
        let idle_at = |at: i64| {
            set_status(&store, id, "idle");
            store
                .lock()
                .unwrap()
                .conn_ref()
                .execute(
                    "UPDATE sessions SET idle_since = ?2 WHERE id = ?1",
                    rusqlite::params![id, at],
                )
                .unwrap();
        };
        idle_at(now_unix() - 5);
        let first = deliver_due_with(&store, id, now_unix(), |_, _| async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(first.map(|r| r.body).as_deref(), Some("one"));
        // The other path, same moment (the status still reads idle).
        let second = deliver_due_with(&store, id, now_unix(), |_, _| async {
            panic!("typed twice")
        })
        .await
        .unwrap();
        assert!(second.is_none());
        // The next idle moment carries the next prompt.
        idle_at(now_unix() + 5);
        let next = deliver_due_with(&store, id, now_unix(), |_, _| async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(next.map(|r| r.body).as_deref(), Some("two"));
    }

    /// Review w01-2: the typing guard found the agent gone (no SessionEnd
    /// hook said so). The waiting prompt keeps its attempts and the row
    /// reads `stopped`, so it waits for Restart instead of being used up by
    /// the backstop within a minute.
    #[tokio::test]
    async fn a_prompt_waits_for_restart_when_the_agent_exited_unseen() {
        let (store, id) = store_with("working");
        let qid = queue_prompt_with(args(id, "p"), &store, now_unix(), |_, _| async { panic!() })
            .await
            .unwrap()
            .queued_id
            .unwrap();
        set_status(&store, id, "idle");
        fn exited() -> IpcError {
            IpcError::new(
                codes::E_INVALID_STATE,
                "the agent in this session has exited",
            )
            .with_details(serde_json::json!({ "agent_exited": true }))
        }
        let err = deliver_due_with(&store, id, now_unix(), |_, _| async { Err(exited()) })
            .await
            .unwrap_err();
        assert_eq!(err.code, codes::E_INVALID_STATE);
        {
            let s = store.lock().unwrap();
            let p = s.get_deferred_prompt(qid).unwrap().unwrap();
            assert_eq!((p.attempts, p.failed_at, p.delivered_at), (0, None, None));
            let row = s.get_session_by_id(id).unwrap().unwrap();
            assert_eq!(row.claude_status.as_deref(), Some("stopped"));
        }
        // Stopped: the backstop leaves it alone, however often it runs.
        for _ in 0..5 {
            let out = deliver_due_with(&store, id, now_unix(), |_, _| async {
                panic!("a stopped row is not typed into")
            })
            .await
            .unwrap();
            assert!(out.is_none());
        }
        // After Restart the row is idle again and the prompt goes out.
        set_status(&store, id, "idle");
        let out = deliver_due_with(&store, id, now_unix() + 120, |_, _| async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(out.map(|p| p.id), Some(qid));
    }

    /// ... and should the row read idle again with the agent still gone,
    /// the refusals after the first count, so it cannot loop for ever.
    #[tokio::test]
    async fn an_exited_agent_read_as_idle_again_uses_the_attempts() {
        let (store, id) = store_with("working");
        let qid = queue_prompt_with(args(id, "p"), &store, now_unix(), |_, _| async { panic!() })
            .await
            .unwrap()
            .queued_id
            .unwrap();
        fn exited() -> IpcError {
            IpcError::new(
                codes::E_INVALID_STATE,
                "the agent in this session has exited",
            )
            .with_details(serde_json::json!({ "agent_exited": true }))
        }
        for round in 0..=crate::store::DEFERRED_MAX_ATTEMPTS {
            set_status(&store, id, "idle");
            let _ = deliver_due_with(&store, id, now_unix() + round * 120, |_, _| async {
                Err(exited())
            })
            .await;
        }
        let p = store
            .lock()
            .unwrap()
            .get_deferred_prompt(qid)
            .unwrap()
            .unwrap();
        assert_eq!(p.attempts, crate::store::DEFERRED_MAX_ATTEMPTS);
        assert!(p.failed_at.is_some());
    }

    #[tokio::test]
    async fn a_failed_typing_hands_the_prompt_back() {
        let (store, id) = store_with("working");
        let qid = queue_prompt_with(args(id, "p"), &store, now_unix(), |_, _| async { panic!() })
            .await
            .unwrap()
            .queued_id
            .unwrap();
        set_status(&store, id, "idle");
        let calls = AtomicUsize::new(0);
        let err = deliver_due_with(&store, id, now_unix(), |_, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            async { Err(IpcError::new(codes::E_TMUX, "no pane")) }
        })
        .await
        .unwrap_err();
        assert_eq!(err.code, codes::E_TMUX);
        let row = store
            .lock()
            .unwrap()
            .get_deferred_prompt(qid)
            .unwrap()
            .unwrap();
        assert_eq!((row.delivered_at, row.attempts), (None, 1));
        assert_eq!(
            store
                .lock()
                .unwrap()
                .next_deferred_prompt(id)
                .unwrap()
                .map(|r| r.id),
            Some(qid)
        );
    }

    fn set_idle_since(store: &Mutex<Store>, id: i64, at: i64) {
        store
            .lock()
            .unwrap()
            .conn_ref()
            .execute(
                "UPDATE sessions SET claude_status = 'idle', idle_since = ?2 WHERE id = ?1",
                rusqlite::params![id, at],
            )
            .unwrap();
    }

    /// Two sends to one idle session: the first claims the idle moment and
    /// types, the second, sent while the first is still typing, waits for
    /// the lane and queues.
    #[tokio::test]
    async fn two_sends_to_an_idle_session_type_one_and_queue_the_other() {
        let (store, id) = store_with("idle");
        let now = now_unix();
        set_idle_since(&store, id, now - 10);
        let typing = tokio::sync::Notify::new();
        let release = tokio::sync::Notify::new();
        let first = queue_prompt_with(args(id, "a"), &store, now, |_, _| async {
            typing.notify_one();
            release.notified().await;
            Ok(())
        });
        let second = async {
            typing.notified().await;
            let sent = queue_prompt_with(args(id, "b"), &store, now, |_, _| async {
                panic!("typed into the same idle moment")
            });
            release.notify_one();
            sent.await.unwrap()
        };
        let (a, b) = tokio::join!(first, second);
        assert!(a.unwrap().delivered);
        assert!(!b.delivered && b.queued_id.is_some());
    }

    /// A send that failed to type is the caller's error and is not typed
    /// again later behind its back.
    #[tokio::test]
    async fn a_send_that_failed_is_not_left_queued() {
        let (store, id) = store_with("idle");
        set_idle_since(&store, id, now_unix() - 10);
        let err = queue_prompt_with(args(id, "a"), &store, now_unix(), |_, _| async {
            Err(IpcError::new(codes::E_TMUX, "no pane"))
        })
        .await
        .unwrap_err();
        assert_eq!(err.code, codes::E_TMUX);
        assert!(store
            .lock()
            .unwrap()
            .next_deferred_prompt(id)
            .unwrap()
            .is_none());
    }

    /// Review w92-2: "when it is next idle" for an idle row on a host the
    /// hub knows is down is queued, not typed (and failed and cancelled).
    #[tokio::test]
    async fn a_prompt_for_an_idle_session_on_a_down_host_is_queued() {
        let (store, id) = store_with("idle");
        let now = now_unix();
        set_idle_since(&store, id, now - 10);
        store
            .lock()
            .unwrap()
            .update_host_probe("local", false, None, None, now)
            .unwrap();
        let r = queue_prompt_with(args(id, "later"), &store, now, |_, _| async {
            panic!("nothing is typed to a host that does not answer")
        })
        .await
        .unwrap();
        assert!(!r.delivered && r.queued_id.is_some(), "{r:?}");
    }

    /// Review w91-2 (tested by w08-8): while a move carries the session, a
    /// prompt for it is queued and none goes out, even though the source
    /// row reads idle: a turn typed now would fork the source the move is
    /// copying. Once the move's claim drops, the prompt goes out.
    #[tokio::test]
    async fn a_prompt_holds_while_a_move_carries_the_session() {
        let (store, id) = store_with("idle");
        let now = now_unix();
        set_idle_since(&store, id, now - 10);
        let claim = crate::service::move_session::MoveClaim::acquire(&store, id).unwrap();
        let r = queue_prompt_with(args(id, "carry on"), &store, now, |_, _| async {
            panic!("nothing is typed into a session its move is carrying")
        })
        .await
        .unwrap();
        assert!(!r.delivered && r.queued_id.is_some(), "{r:?}");
        let out = deliver_due_with(&store, id, now, |_, _| async {
            panic!("nothing is delivered while the move runs")
        })
        .await
        .unwrap();
        assert!(out.is_none());

        drop(claim);
        let typed = Mutex::new(Vec::<String>::new());
        let out = deliver_due_with(&store, id, now, |_, b| {
            typed.lock().unwrap().push(b);
            async { Ok(()) }
        })
        .await
        .unwrap();
        assert_eq!(out.map(|r| r.id), r.queued_id);
        assert_eq!(*typed.lock().unwrap(), vec!["carry on".to_string()]);
    }

    /// A host that does not answer keeps its last-known rows, so its idle
    /// session still reads idle: the due prompt waits, no attempt is
    /// counted, and it goes out once the host answers again.
    #[tokio::test]
    async fn a_due_prompt_waits_while_its_host_is_unreachable() {
        let (store, id) = store_with("working");
        let now = now_unix();
        queue_prompt_with(args(id, "later"), &store, now - 20, |_, _| async {
            panic!()
        })
        .await
        .unwrap();
        set_idle_since(&store, id, now - 10);
        store
            .lock()
            .unwrap()
            .update_host_probe("local", false, None, None, now)
            .unwrap();
        for _ in 0..5 {
            let out = deliver_due_with(&store, id, now - 5, |_, _| async {
                panic!("nothing is typed to a host that does not answer")
            })
            .await
            .unwrap();
            assert!(out.is_none());
        }
        let waiting = store
            .lock()
            .unwrap()
            .next_deferred_prompt(id)
            .unwrap()
            .unwrap();
        assert_eq!((waiting.attempts, waiting.failed_at), (0, None));
        // The agent's side of the same gate: an agent host with no live
        // connection is down too, whatever its row says.
        store
            .lock()
            .unwrap()
            .update_host_probe("local", true, None, None, now)
            .unwrap();
        let out = deliver_due_in_lane(
            &store,
            id,
            now - 5,
            |_, _| true,
            |_, _| async { panic!("an agent host whose agent is gone is not typed to") },
        )
        .await
        .unwrap();
        assert!(out.is_none());
        let out = deliver_due_with(&store, id, now - 5, |_, _| async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(out.map(|r| r.body), Some("later".to_string()));
    }

    /// The hub's own client (`SshClient::with_agents`, whose router reads
    /// the same `Mutex<Store>`): a due prompt for an idle session on an agent
    /// host with no live agent waits, and the check does not lock the store
    /// a second time under the guard `deliver_due_in_lane` holds. It did, on
    /// 2026-11-12, and every worker of the hub froze. Run on its own thread
    /// so a regression fails here instead of hanging the test binary.
    #[test]
    fn a_hub_client_checks_the_agent_without_locking_the_store_twice() {
        let (store, id) = store_with("working");
        let store = Arc::new(store);
        let now = now_unix();
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(queue_prompt_with(
            args(id, "later"),
            &store,
            now - 20,
            |_, _| async { panic!() },
        ))
        .unwrap();
        set_idle_since(&store, id, now - 10);
        {
            let s = store.lock().unwrap();
            s.update_host_probe("local", true, None, None, now).unwrap();
            s.set_host_transport("local", "agent").unwrap();
        }
        let ssh = Arc::new(crate::ssh::SshClient::with_agents(
            crate::agent::AgentRegistry::new(),
            Arc::clone(&store),
        ));
        let (tx, rx) = std::sync::mpsc::channel();
        let st = Arc::clone(&store);
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let out = rt.block_on(deliver_due(&st, &ssh, id));
            let _ = tx.send(out.map(|r| r.is_none()));
        });
        let waited = rx
            .recv_timeout(std::time::Duration::from_secs(20))
            .expect("deliver_due deadlocked on the store mutex");
        assert!(waited.unwrap(), "the prompt waits for the agent");
        let waiting = store
            .lock()
            .unwrap()
            .next_deferred_prompt(id)
            .unwrap()
            .unwrap();
        assert_eq!((waiting.attempts, waiting.failed_at), (0, None));
    }

    /// The UserPromptSubmit of the turn a delivery started was missed, so
    /// `idle_since` still holds the old moment: the next Stop starts a new
    /// one all the same, and the queue drains.
    #[tokio::test]
    async fn a_missed_prompt_submit_does_not_pin_the_queue() {
        let (store, id) = store_with("working");
        let now = now_unix();
        for p in ["one", "two"] {
            queue_prompt_with(args(id, p), &store, now - 20, |_, _| async { panic!() })
                .await
                .unwrap();
        }
        set_idle_since(&store, id, now - 10);
        let out = deliver_due_with(&store, id, now - 5, |_, _| async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(out.map(|r| r.body), Some("one".to_string()));
        // The turn ends without a prompt-submit having been seen.
        store.lock().unwrap().record_stop_hook_for_row(id).unwrap();
        let out = deliver_due_with(&store, id, now, |_, _| async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(out.map(|r| r.body), Some("two".to_string()));
    }

    /// A typing call that timed out may have pasted already: the prompt
    /// fails rather than going back in the queue to be typed twice.
    #[tokio::test]
    async fn a_timed_out_typing_is_not_retried() {
        let (store, id) = store_with("working");
        let qid = queue_prompt_with(args(id, "p"), &store, now_unix(), |_, _| async { panic!() })
            .await
            .unwrap()
            .queued_id
            .unwrap();
        set_status(&store, id, "idle");
        let err = deliver_due_with(&store, id, now_unix(), |_, _| async {
            Err(IpcError::new(codes::E_SSH_TIMEOUT, "wall clock"))
        })
        .await
        .unwrap_err();
        assert_eq!(err.code, codes::E_SSH_TIMEOUT);
        let s = store.lock().unwrap();
        assert!(s.next_deferred_prompt(id).unwrap().is_none());
        assert!(s
            .get_deferred_prompt(qid)
            .unwrap()
            .unwrap()
            .failed_at
            .is_some());
    }

    /// A Stop the hook blocked keeps the turn going: the row reads working
    /// again, so nothing is typed into it.
    #[test]
    fn a_blocked_stop_puts_the_row_back_to_working() {
        let (store, id) = store_with("working");
        let s = store.lock().unwrap();
        s.record_stop_hook_for_row(id).unwrap();
        assert!(idle_for_prompt(&s.get_session_by_id(id).unwrap().unwrap()));
        s.resume_turn_after_blocked_stop(id).unwrap();
        let row = s.get_session_by_id(id).unwrap().unwrap();
        assert!(!idle_for_prompt(&row));
        assert_eq!(row.idle_since, None);
    }

    /// An agent's direct send into an idle session takes the moment: the
    /// queued prompt waits for the next Stop instead of going in on top.
    #[tokio::test]
    async fn a_direct_send_takes_the_idle_moment_from_the_queue() {
        let (store, id) = store_with("working");
        let now = now_unix();
        queue_prompt_with(args(id, "later"), &store, now - 20, |_, _| async {
            panic!()
        })
        .await
        .unwrap();
        set_idle_since(&store, id, now - 10);
        let row = store
            .lock()
            .unwrap()
            .get_session_by_id(id)
            .unwrap()
            .unwrap();
        assert!(claim_moment_for_direct_send(&store, &row, "now", now - 5)
            .unwrap()
            .is_some());
        let out = deliver_due_with(&store, id, now, |_, _| async {
            panic!("typed into the moment the direct send took")
        })
        .await
        .unwrap();
        assert!(out.is_none());
        // Nothing direct is left waiting to be typed by fleet.
        assert_eq!(
            store
                .lock()
                .unwrap()
                .next_deferred_prompt(id)
                .unwrap()
                .map(|r| r.body),
            Some("later".to_string())
        );
        // A second direct send in the same moment does not get it.
        assert!(claim_moment_for_direct_send(&store, &row, "again", now - 4)
            .unwrap()
            .is_none());
    }

    /// An idle session with a prompt queued; returns the row.
    async fn idle_with_queued(store: &Mutex<Store>, id: i64, now: i64) -> SessionRow {
        set_status(store, id, "working");
        queue_prompt_with(args(id, "later"), store, now - 20, |_, _| async {
            panic!()
        })
        .await
        .unwrap();
        set_idle_since(store, id, now - 10);
        store
            .lock()
            .unwrap()
            .get_session_by_id(id)
            .unwrap()
            .unwrap()
    }

    /// A direct send whose typing failed and typed nothing hands the moment
    /// back: no turn starts, no Stop comes, and the queue would stall.
    #[tokio::test]
    async fn a_direct_send_that_failed_gives_the_moment_back() {
        let (store, id) = store_with("idle");
        let now = now_unix();
        let row = idle_with_queued(&store, id, now).await;
        let err = send_direct(&store, &row, "now", |d| async move {
            assert!(d.got, "the send had the moment");
            Err::<(), _>(IpcError::new(codes::E_TMUX, "no pane"))
        })
        .await
        .unwrap_err();
        assert_eq!(err.code, codes::E_TMUX);
        let out = deliver_due_with(&store, id, now, |_, _| async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(out.map(|r| r.body).as_deref(), Some("later"));
    }

    /// One that may have been typed (a timeout, an agent connection lost
    /// mid-request) keeps the moment: the turn it may have started is not
    /// typed on top of.
    #[tokio::test]
    async fn a_direct_send_that_may_have_typed_keeps_the_moment() {
        for code in [codes::E_SSH_TIMEOUT, codes::E_AGENT_PROTOCOL] {
            let (store, id) = store_with("idle");
            let now = now_unix();
            let row = idle_with_queued(&store, id, now).await;
            send_direct(&store, &row, "now", |_| async move {
                Err::<(), _>(IpcError::new(code, "lost"))
            })
            .await
            .unwrap_err();
            let out = deliver_due_with(&store, id, now, |_, _| async {
                panic!("{code}: typed on top of a send that may have landed")
            })
            .await
            .unwrap();
            assert!(out.is_none(), "{code}");
        }
    }

    /// A direct send that lost the moment to the queue's delivery still
    /// types (behind that turn), but only once the delivery's paste is in.
    #[tokio::test]
    async fn a_direct_send_that_lost_the_moment_waits_for_the_winners_paste() {
        let (store, id) = store_with("idle");
        let now = now_unix();
        let row = idle_with_queued(&store, id, now).await;
        let typing = tokio::sync::Notify::new();
        let release = tokio::sync::Notify::new();
        let done_flag = std::sync::atomic::AtomicBool::new(false);
        let done = &done_flag;
        let delivery = async {
            let out = deliver_due_with(&store, id, now, |_, _| async {
                typing.notify_one();
                release.notified().await;
                done.store(true, Ordering::SeqCst);
                Ok(())
            })
            .await
            .unwrap();
            assert_eq!(out.map(|r| r.body).as_deref(), Some("later"));
        };
        let direct = async {
            typing.notified().await;
            let sent = send_direct(&store, &row, "now", |d| async move {
                assert!(
                    done.load(Ordering::SeqCst),
                    "typed while the delivery's paste was in flight"
                );
                Ok(d.behind_a_turn)
            });
            release.notify_one();
            sent.await.unwrap()
        };
        let ((), (got, behind)) = tokio::join!(delivery, direct);
        assert!(!got, "the delivery had the moment");
        assert!(behind, "the delivery's turn runs ahead of this send");
    }

    /// Review r3: the claim is dated by the clock after the lane wait, not
    /// before it. A moment that began while the send waited is then held by
    /// its claim, and the queue's delivery does not type into it too.
    #[tokio::test]
    async fn a_claim_after_a_lane_wait_is_dated_no_earlier_than_its_moment() {
        let (store, id) = store_with("idle");
        let now = now_unix();
        let row = idle_with_queued(&store, id, now).await;
        let lane = typing_lane(&store, id).await;
        let waited = async {
            send_direct(&store, &row, "direct", |d| async move { Ok(d.got) })
                .await
                .unwrap()
        };
        let moved = async {
            // A turn ends while the send waits on the lane: a new moment.
            tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
            set_idle_since(&store, id, now_unix());
            drop(lane);
        };
        let ((got, _), ()) = tokio::join!(waited, moved);
        assert!(got, "the waiting send took the new moment");
        let out = deliver_due_with(&store, id, now_unix(), |_, _| async {
            panic!("typed into the moment the direct send took")
        })
        .await
        .unwrap();
        assert!(out.is_none());
    }

    /// Review r5: a Stop in the claim's own second may be the Stop that
    /// opened the moment, with the claim's turn still starting, so a send
    /// into it counts itself behind that turn (the grace decides later).
    #[tokio::test]
    async fn a_claim_in_the_stops_own_second_still_counts_as_a_turn_ahead() {
        let (store, id) = store_with("idle");
        let now = now_unix();
        set_idle_since(&store, id, now - 10);
        store
            .lock()
            .unwrap()
            .conn_ref()
            .execute(
                "UPDATE sessions SET last_stop_at = ?2 WHERE id = ?1",
                rusqlite::params![id, now],
            )
            .unwrap();
        let row = session_row(&store, id).unwrap();
        assert!(claim_moment_for_direct_send(&store, &row, "fast", now)
            .unwrap()
            .is_some());
        let (got, behind) =
            send_direct(&store, &row, "next", |d| async move { Ok(d.behind_a_turn) })
                .await
                .unwrap();
        assert!(!got, "the moment is still held");
        assert!(
            behind,
            "the claim's turn may be starting ahead of this send"
        );
    }

    /// A moment held by a prompt that started no turn has nothing in front
    /// of a send into it, and that send takes the moment over: the next
    /// sender in the lane, before the first one's hook lands, counts itself
    /// behind the first one's turn instead of collecting its reply.
    #[tokio::test]
    async fn a_send_past_a_turnless_claim_takes_the_moment_over() {
        let (store, id) = store_with("idle");
        let now = now_unix();
        set_idle_since(&store, id, now - 60);
        let row = session_row(&store, id).unwrap();
        assert!(claim_moment_for_direct_send(
            &store,
            &row,
            "/clear",
            now - TURN_START_GRACE_SECS - 5
        )
        .unwrap()
        .is_some());
        let (got, behind) = send_direct(&store, &row, "a", |d| async move { Ok(d.behind_a_turn) })
            .await
            .unwrap();
        assert!(got, "the send took the dead claim's moment over");
        assert!(!behind, "no turn is coming ahead of it");
        let (got, behind) = send_direct(&store, &row, "b", |d| async move { Ok(d.behind_a_turn) })
            .await
            .unwrap();
        assert!(!got);
        assert!(behind, "the first send's turn runs ahead of this one");
        // The queue's delivery does not type into it either.
        let out = deliver_due_with(&store, id, now_unix(), |_, _| async {
            panic!("typed on top of the send that took the moment over")
        })
        .await
        .unwrap();
        assert!(out.is_none());
    }

    /// The grace counts from the end of the typing, not from the claim
    /// stamped before it, unless a new moment began since the claim.
    #[test]
    fn a_claim_is_dated_from_its_typing_unless_a_new_moment_began() {
        let (store, id) = store_with("idle");
        let now = now_unix();
        set_idle_since(&store, id, now - 60);
        let row = session_row(&store, id).unwrap();
        let claim = claim_moment_for_direct_send(&store, &row, "slow", now - 30).unwrap();
        date_claim_from_typing(&store, claim);
        let at = store.lock().unwrap().latest_deferred_claim_at(id).unwrap();
        assert!(at.is_some_and(|at| at >= now - 1), "{at:?}");

        let (store, id) = store_with("idle");
        set_idle_since(&store, id, now - 60);
        let row = session_row(&store, id).unwrap();
        let claim = claim_moment_for_direct_send(&store, &row, "done", now - 30).unwrap();
        set_idle_since(&store, id, now - 20);
        date_claim_from_typing(&store, claim);
        let at = store.lock().unwrap().latest_deferred_claim_at(id).unwrap();
        assert_eq!(
            at,
            Some(now - 30),
            "its turn ended: no hold on the new moment"
        );
    }

    /// A turn that ends in the very second its typing returned (an API
    /// error right after the paste) opens a moment the re-dated claim does
    /// not hold: the queued prompt its Stop is due to deliver goes in.
    #[tokio::test]
    async fn a_stop_in_the_typing_seconds_frees_the_moment_for_the_queue() {
        let (store, id) = store_with("idle");
        let now = now_unix();
        set_idle_since(&store, id, now - 60);
        let row = session_row(&store, id).unwrap();
        let claim = claim_moment_for_direct_send(&store, &row, "fast", now - 30).unwrap();
        date_claim_from_typing(&store, claim);
        let stop = now_unix();
        store
            .lock()
            .unwrap()
            .conn_ref()
            .execute(
                "UPDATE sessions SET idle_since = ?2, last_stop_at = ?2 WHERE id = ?1",
                rusqlite::params![id, stop],
            )
            .unwrap();
        let qid = store
            .lock()
            .unwrap()
            .insert_deferred_prompt(id, "next", now - 1)
            .unwrap();
        let out = deliver_due_with(&store, id, now_unix(), |_, _| async { Ok(()) })
            .await
            .unwrap();
        assert_eq!(
            out.map(|r| r.id),
            Some(qid),
            "the dead claim held the new moment"
        );
    }

    /// A send-now `queue_prompt` that may have been typed fails (listed,
    /// with its error) and keeps the moment, instead of being taken back.
    #[tokio::test]
    async fn a_send_now_that_may_have_typed_keeps_the_moment() {
        let (store, id) = store_with("idle");
        let now = now_unix();
        set_idle_since(&store, id, now - 10);
        let err = queue_prompt_with(args(id, "a"), &store, now, |_, _| async {
            Err(IpcError::new(codes::E_SSH_TIMEOUT, "wall clock"))
        })
        .await
        .unwrap_err();
        assert_eq!(err.code, codes::E_SSH_TIMEOUT);
        let listed = store
            .lock()
            .unwrap()
            .list_deferred_prompts(Some(id))
            .unwrap();
        assert_eq!(listed.len(), 1);
        assert!(listed[0].failed_at.is_some() && listed[0].cancelled_at.is_none());
        let r = queue_prompt_with(args(id, "b"), &store, now, |_, _| async {
            panic!("typed on top of a send that may have landed")
        })
        .await
        .unwrap();
        assert!(!r.delivered && r.queued_id.is_some());
    }

    /// A move carries the source's waiting prompts to its new row.
    #[test]
    fn queued_prompts_follow_a_repoint() {
        let (store, id) = store_with("working");
        let s = store.lock().unwrap();
        let to = s
            .upsert_session("t", "local", None, None, 0, 0, "running", None)
            .unwrap();
        let waiting = s.insert_deferred_prompt(id, "later", 1).unwrap();
        let done = s.insert_deferred_prompt(id, "sent", 1).unwrap();
        assert!(s.claim_deferred_prompt(done, 2).unwrap());
        assert_eq!(s.repoint_deferred_prompts(id, to).unwrap(), 1);
        assert_eq!(
            s.get_deferred_prompt(waiting).unwrap().unwrap().session_id,
            to
        );
        assert_eq!(s.get_deferred_prompt(done).unwrap().unwrap().session_id, id);
    }

    #[tokio::test]
    async fn a_cancelled_prompt_never_goes_out() {
        let (store, id) = store_with("working");
        let qid = queue_prompt_with(args(id, "p"), &store, now_unix(), |_, _| async { panic!() })
            .await
            .unwrap()
            .queued_id
            .unwrap();
        cancel_queued_prompt(
            CancelQueuedPromptArgs {
                session_id: id,
                id: qid,
            },
            &store,
        )
        .unwrap();
        assert_eq!(
            cancel_queued_prompt(
                CancelQueuedPromptArgs {
                    session_id: id,
                    id: qid
                },
                &store
            )
            .unwrap_err()
            .code,
            codes::E_NOTFOUND
        );
        set_status(&store, id, "idle");
        let out = deliver_due_with(&store, id, now_unix(), |_, _| async { panic!("cancelled") })
            .await
            .unwrap();
        assert!(out.is_none());
    }

    /// Review w09-1: nothing wakes a `stopped` row, so its prompt is refused.
    #[tokio::test]
    async fn a_prompt_for_a_session_whose_agent_exited_is_refused_not_queued() {
        let (store, id) = store_with("stopped");
        let e = queue_prompt_with(args(id, "later"), &store, now_unix(), |_, _| async {
            panic!("typed into a shell")
        })
        .await
        .unwrap_err();
        assert_eq!(e.code, codes::E_INVALID_STATE);
        assert!(e.message.contains("has exited"), "{}", e.message);
        assert!(store
            .lock()
            .unwrap()
            .next_deferred_prompt(id)
            .unwrap()
            .is_none());
        // Review r5-03-5: a timed one is queued, for after the restart.
        let mut later = args(id, "after the restart");
        later.not_before = Some(now_unix() + 3_600);
        let r = queue_prompt_with(later, &store, now_unix(), |_, _| async {
            panic!("typed into a shell")
        })
        .await
        .unwrap();
        assert!(!r.delivered && r.queued_id.is_some());
    }

    /// Reviews w15-5 / w16-4: a `not_before` in milliseconds never comes due.
    #[tokio::test]
    async fn a_not_before_in_milliseconds_is_refused_not_queued() {
        let (store, id) = store_with("working");
        let now = now_unix();
        let mut a = args(id, "later");
        a.not_before = Some(now * 1000);
        let e = queue_prompt_with(a, &store, now, |_, _| async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(e.code, codes::E_VALIDATE);
        assert!(store
            .lock()
            .unwrap()
            .next_deferred_prompt(id)
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn a_prompt_for_a_lost_or_killed_session_is_refused_not_queued() {
        let (store, id) = store_with("working");
        store
            .lock()
            .unwrap()
            .conn_ref()
            .execute("UPDATE sessions SET status = 'ghost' WHERE id = ?1", [id])
            .unwrap();
        let e = queue_prompt_with(args(id, "later"), &store, now_unix(), |_, _| async {
            Ok(())
        })
        .await
        .unwrap_err();
        assert_eq!(e.code, codes::E_INVALID_STATE);
        assert!(store
            .lock()
            .unwrap()
            .next_deferred_prompt(id)
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn an_empty_prompt_or_a_shell_is_refused() {
        let (store, id) = store_with("idle");
        let e = queue_prompt_with(args(id, "  \n"), &store, now_unix(), |_, _| async {
            Ok(())
        })
        .await
        .unwrap_err();
        assert_eq!(e.code, codes::E_VALIDATE);
        store
            .lock()
            .unwrap()
            .set_session_kind(id, "shell", None)
            .unwrap();
        let e = queue_prompt_with(args(id, "ls"), &store, now_unix(), |_, _| async { Ok(()) })
            .await
            .unwrap_err();
        assert_eq!(e.code, codes::E_VALIDATE);
    }

    // --- Send later's time choices (M15 step G1.8), on a clock the test
    // holds: `T` is "now" when the prompt is sent.
    const T: i64 = 1_800_000_000;

    fn timed(id: i64, p: &str, f: impl FnOnce(&mut QueuePromptArgs)) -> QueuePromptArgs {
        let mut a = args(id, p);
        f(&mut a);
        a
    }

    async fn deliver_at(store: &Mutex<Store>, id: i64, now: i64) -> Option<String> {
        deliver_due_with(store, id, now, |_, _| async { Ok(()) })
            .await
            .unwrap()
            .map(|r| r.body)
    }

    #[tokio::test]
    async fn a_prompt_for_later_waits_for_its_time_even_when_idle() {
        let (store, id) = store_with("idle");
        let r = queue_prompt_with(
            timed(id, "in an hour", |a| a.not_before = Some(T + 3_600)),
            &store,
            T,
            |_, _| async { panic!("not before its time") },
        )
        .await
        .unwrap();
        assert!(!r.delivered);
        let row = store
            .lock()
            .unwrap()
            .get_deferred_prompt(r.queued_id.unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(row.not_before, Some(T + 3_600));
        assert_eq!(deliver_at(&store, id, T + 3_599).await, None);
        // Its time has come but the session is busy: still waits.
        set_status(&store, id, "working");
        assert_eq!(deliver_at(&store, id, T + 3_600).await, None);
        set_status(&store, id, "idle");
        assert_eq!(
            deliver_at(&store, id, T + 3_700).await.as_deref(),
            Some("in an hour")
        );
    }

    #[tokio::test]
    async fn a_prompt_not_due_yet_holds_back_nothing_behind_it() {
        let (store, id) = store_with("idle");
        queue_prompt_with(
            timed(id, "tomorrow", |a| a.not_before = Some(T + 86_400)),
            &store,
            T,
            |_, _| async { panic!("not yet") },
        )
        .await
        .unwrap();
        let typed = Mutex::new(Vec::<String>::new());
        let r = queue_prompt_with(args(id, "now"), &store, T, |_, b| {
            typed.lock().unwrap().push(b);
            async { Ok(()) }
        })
        .await
        .unwrap();
        assert!(r.delivered, "the timed one is not ahead of it");
        assert_eq!(*typed.lock().unwrap(), vec!["now".to_string()]);
        // A time in the past is the next idle moment.
        let r = queue_prompt_with(
            timed(id, "late", |a| a.not_before = Some(T - 60)),
            &store,
            T,
            |_, _| async { Ok(()) },
        )
        .await
        .unwrap();
        assert!(r.delivered);
    }

    fn set_account_use(store: &Mutex<Store>, id: i64, pct: f64, resets_at: i64) {
        use crate::service::account_usage::{AccountUsage, Window};
        let s = store.lock().unwrap();
        s.upsert_account(&crate::store::AccountRow {
            uuid: "acct".into(),
            ..Default::default()
        })
        .unwrap();
        s.conn_ref()
            .execute(
                "UPDATE sessions SET account_uuid = 'acct' WHERE id = ?1",
                [id],
            )
            .unwrap();
        s.insert_usage_snapshot(&crate::store::UsageSnapshotRow {
            account_uuid: "acct".into(),
            fetched_at: T,
            usage: AccountUsage {
                five_hour: Some(Window {
                    utilization: pct,
                    resets_at: Some(resets_at),
                }),
                ..Default::default()
            },
            subscription: None,
            source_host: None,
        })
        .unwrap();
    }

    /// Review w07-3: a session launched on Opus is paused by the weekly
    /// Opus window alone, so its "when the limit resets" prompt waits too.
    #[tokio::test]
    async fn a_prompt_for_after_the_limit_waits_for_the_rows_own_model_window() {
        use crate::service::account_usage::{AccountUsage, Window};
        let (store, id) = store_with("idle");
        set_account_use(&store, id, 60.0, T + 1_000);
        {
            let s = store.lock().unwrap();
            s.conn_ref()
                .execute(
                    "UPDATE sessions SET launch_model = 'opus' WHERE id = ?1",
                    [id],
                )
                .unwrap();
            s.insert_usage_snapshot(&crate::store::UsageSnapshotRow {
                account_uuid: "acct".into(),
                fetched_at: T + 1,
                usage: AccountUsage {
                    seven_day: Some(Window {
                        utilization: 60.0,
                        resets_at: Some(T + 5_000),
                    }),
                    seven_day_opus: Some(Window {
                        utilization: 100.0,
                        resets_at: Some(T + 5_000),
                    }),
                    ..Default::default()
                },
                subscription: None,
                source_host: None,
            })
            .unwrap();
        }
        let r = queue_prompt_with(
            timed(id, "after the reset", |a| a.until_limit_reset = true),
            &store,
            T + 2,
            |_, _| async { panic!("the Opus window is full") },
        )
        .await
        .unwrap();
        assert!(!r.delivered);
    }

    #[tokio::test]
    async fn a_prompt_for_after_the_limit_waits_until_the_window_resets() {
        let (store, id) = store_with("idle");
        set_account_use(&store, id, 100.0, T + 1_000);
        let r = queue_prompt_with(
            timed(id, "after the reset", |a| a.until_limit_reset = true),
            &store,
            T,
            |_, _| async { panic!("the account is at its limit") },
        )
        .await
        .unwrap();
        assert!(!r.delivered);
        // A plain prompt is not held by the limit wait of the one before it.
        let r = queue_prompt_with(args(id, "plain"), &store, T, |_, _| async { Ok(()) })
            .await
            .unwrap();
        assert!(r.delivered);
        assert_eq!(deliver_at(&store, id, T + 999).await, None);
        assert_eq!(
            deliver_at(&store, id, T + 1_000).await.as_deref(),
            Some("after the reset"),
            "the window reset: the reading no longer counts"
        );
    }

    #[tokio::test]
    async fn the_limit_wait_sends_at_once_when_the_account_has_headroom() {
        let (store, id) = store_with("idle");
        set_account_use(&store, id, 20.0, T + 1_000);
        let r = queue_prompt_with(
            timed(id, "go", |a| a.until_limit_reset = true),
            &store,
            T,
            |_, _| async { Ok(()) },
        )
        .await
        .unwrap();
        assert!(r.delivered);
    }

    /// Review w07-4: the wait holds only at the limit (a window at 100%,
    /// what pauses the row), not at `accounts.pause_at`.
    #[tokio::test]
    async fn the_limit_wait_does_not_hold_at_the_pause_line() {
        let (store, id) = store_with("idle");
        set_account_use(&store, id, 95.0, T + 1_000);
        let r = queue_prompt_with(
            timed(id, "go", |a| a.until_limit_reset = true),
            &store,
            T,
            |_, _| async { Ok(()) },
        )
        .await
        .unwrap();
        assert!(r.delivered, "95% is past the 90% pause line, not the limit");
    }

    fn archive(store: &Mutex<Store>, id: i64) {
        let s = store.lock().unwrap();
        s.link_session_work(id, crate::store::WorkTarget::Key("PD-1"), "manual")
            .unwrap();
        s.archive_session_work(id).unwrap();
    }

    #[tokio::test]
    async fn a_prompt_marked_skip_is_dropped_when_the_session_is_archived_first() {
        let (store, id) = store_with("working");
        let skip = queue_prompt_with(
            timed(id, "skip me", |a| a.skip_if_archived = true),
            &store,
            T,
            |_, _| async { panic!("working") },
        )
        .await
        .unwrap()
        .queued_id
        .unwrap();
        queue_prompt_with(args(id, "keep me"), &store, T, |_, _| async {
            panic!("working")
        })
        .await
        .unwrap();
        archive(&store, id);
        // Still working: the archived skip goes anyway, the other waits.
        assert_eq!(deliver_at(&store, id, T + 1).await, None);
        let row = store
            .lock()
            .unwrap()
            .get_deferred_prompt(skip)
            .unwrap()
            .unwrap();
        assert_eq!(row.skipped_at, Some(T + 1));
        set_status(&store, id, "idle");
        assert_eq!(
            deliver_at(&store, id, T + 2).await.as_deref(),
            Some("keep me")
        );
        // Sent to an already archived session with skip on: refused.
        let e = queue_prompt_with(
            timed(id, "too late", |a| a.skip_if_archived = true),
            &store,
            T,
            |_, _| async { Ok(()) },
        )
        .await
        .unwrap_err();
        assert_eq!(e.code, codes::E_INVALID_STATE);
    }

    /// The desktop routes `queue_prompt` to a hub as the args it was given:
    /// the new fields are left out when unset, so an older hub reads the same
    /// call it always did.
    #[test]
    fn unset_time_choices_stay_off_the_wire() {
        let v = serde_json::to_value(args(3, "p")).unwrap();
        assert_eq!(v, serde_json::json!({ "session_id": 3, "prompt": "p" }));
        let v = serde_json::to_value(timed(3, "p", |a| {
            a.not_before = Some(9);
            a.until_limit_reset = true;
            a.skip_if_archived = true;
        }))
        .unwrap();
        assert_eq!(v["not_before"], 9);
        assert_eq!(v["until_limit_reset"], true);
        assert_eq!(v["skip_if_archived"], true);
    }

    /// The Stop hook is the moment a turn ends; it must hand the session's
    /// waiting prompt on, or a queued prompt waits for the next tick.
    #[test]
    fn the_stop_hook_delivers_waiting_prompts() {
        let src = crate::repo_files::read("crates/fleet-core/src/service/hooks.rs");
        let body = &src[src.find("fn apply_stop_hook(").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        assert!(body.contains("deferred::spawn_deliver_after_stop("));
    }
}

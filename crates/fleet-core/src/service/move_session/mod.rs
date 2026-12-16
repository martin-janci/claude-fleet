//! Move a work session to another host (PROD-8, Wave 5 G2).
//!
//! Replaces the Handoff of the original spec (§8.3), which was never built;
//! see `docs/adr/0001-descope-freeze-ship-move.md`. A move carries the
//! conversation, not the process:
//!
//! 1. **Preflight** — no other move of the session is in flight; the source
//!    is a `work` row with a `claude_session_id`, a worktree branch and an
//!    idle Claude (freshly reconciled; a turn in progress or an unknown
//!    status is refused); both hosts are reachable, the target is
//!    provisioned; the source worktree is on the session's branch with a
//!    readable HEAD and no operation in progress (`E_MOVE_MIDOP`).
//!    Uncommitted and unpushed work is carried, not refused (see step 3);
//!    with `strict: true` it is refused as before (`E_MOVE_DIRTY`,
//!    `E_MOVE_UNPUSHED`). Nothing is ever pushed, committed or stashed on
//!    the user's behalf, and the source worktree is never modified.
//! 2. **Transcript** — the source JSONL is located (stored hook path, else
//!    the newest `<id>.jsonl` under `~/.claude/projects/*/` and every login
//!    profile's `~/.claude-profiles/*/projects/*/`), size-checked against
//!    `move.max_transcript_mb` (`E_MOVE_TOO_LARGE`), read over ssh and
//!    written to the target's `<projects>/<encoded target cwd>/<id>.jsonl`
//!    through `SshExec::upload_file` stdin, where `<projects>` is
//!    `~/.claude/projects`, or the target login profile's own `projects`
//!    when it has one (`target_prep_script`).
//! 3. **Target** — the target's main clone is seeded (present, cloned, or
//!    `git init` when origin is unreachable), the source worktree is
//!    snapshotted into private `refs/fleet/transfer/<id>/*` and bundled
//!    against what the target already has (`move.max_bundle_mb`), the bundle
//!    is relayed through this process in chunks and fetched there. The
//!    worktree is then created (or repaired, create-only) with
//!    `repair::ensure_for_new_session` from the same branch, fast-forwarded to
//!    the source HEAD when it lags; the snapshot is replayed into it and
//!    verified (its porcelain must equal the source's — `E_MOVE_CARRY`; a
//!    target worktree that already has uncommitted changes — its own, or an
//!    unfinished earlier attempt's — is `E_MOVE_TARGET_DIRTY`), and
//!    the small git-ignored files are carried over (never a failure, only a
//!    warning). The Claude-side state follows them, on the same terms: the
//!    session's own directory (subagent transcripts, tool results, the
//!    title) is merged beside the target's transcript, and the project's
//!    Claude memory gains the files the target lacks plus their `MEMORY.md`
//!    lines — both halves only ever ADD on the target, each can only warn,
//!    and a failure in one does not stop the other. Then tmux starts
//!    `cl --resume <id>` there (the recreate pane command). The move waits,
//!    bounded, for the row to be `running` and the transcript to be in
//!    place. The carry itself lives in [`carry`] and [`claude_state`]; see
//!    `docs/adr/0002-move-carries-work-as-is.md`.
//! 4. **Source** — only once the target is confirmed (the new row's
//!    `parent_session_id` is the source): unless `keep_source`, and only if
//!    the source transcript still has the size and mtime the copy was taken
//!    at, the normal kill path, followed by one more look (a write that
//!    slipped in before the kill becomes a report warning). Then — and only
//!    then — a `session_moved` event on both rows. A partial move records
//!    `session_move_partial` (with the failing step) instead.
//!
//! Failure handling: every step before the target tmux session starts —
//! every carry step included — leaves the source untouched and returns the
//! step's own error (`E_MOVE_MIDOP`, `E_MOVE_CARRY` with `details.step`,
//! `E_MOVE_TARGET_DIRTY`, `E_MOVE_TOO_LARGE` with `details.payload`). Any
//! failure after the target session exists returns `E_MOVE_PARTIAL` (with
//! the new session id in `details`) and leaves BOTH sessions alive. Once the
//! carry has begun, the private refs and transfer directories on both hosts
//! are cleaned up on every exit path; a failed cleanup is only logged.
//!
//! The lifecycle steps that need the real `SshClient` (workspace repair,
//! tmux start, reconcile, kill) sit behind [`MoveHooks`]; every data-plane
//! step (git inspection, transcript copy, target verification) goes through
//! `&dyn SshExec`, so the whole flow runs end-to-end over `FakeSsh` in tests.

pub mod carry;
pub mod claude_state;
mod finalise;
pub mod preview;
pub mod probe;
mod progress;
pub mod resolve;
pub mod wait;

use crate::events::MoveStep;
use crate::ipc_error::lock;
use crate::ipc_error::{codes, IpcError};
use crate::service::safe_kill::{parse_porcelain, DirtyFile};
use crate::shell::quote;
use crate::ssh::{SshClient, SshExec};
use crate::store::{SessionRow, Store};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// `settings` key: largest transcript (MiB) a move copies. Absent /
/// unparseable / 0 → [`DEFAULT_MAX_TRANSCRIPT_MB`].
pub const SETTING_MAX_TRANSCRIPT_MB: &str = "move.max_transcript_mb";
pub const DEFAULT_MAX_TRANSCRIPT_MB: u64 = 200;

/// Timeline event recorded on both rows of a completed move.
pub const EVENT_MOVED: &str = "session_moved";
/// Timeline event recorded on both rows when `resolve_move` discards a
/// partial move (Task 6): the target is killed, the source is left as-is.
pub const EVENT_MOVE_UNDONE: &str = "session_move_undone";

/// Leading sentence of [`require_source_idle`]'s refusal — how [`wait`]'s
/// `run_wait` tells "the source went busy again" (resume the wait) from
/// every other refusal (`Err(e) if e.message.contains(SOURCE_NOT_IDLE)`).
pub const SOURCE_NOT_IDLE: &str = "the source Claude is not idle";

const LOCAL: &str = "local";

/// ssh connect timeout for the git / probe scripts (`run` bounds the whole
/// command by 3× this). `git ls-remote` / `fetch` reach origin.
const GIT_TIMEOUT: Duration = Duration::from_secs(40);
/// Connect timeout for the transcript read (wall clock 3× — 6 min — enough
/// for the 200 MiB default cap over a slow link).
const COPY_TIMEOUT: Duration = Duration::from_secs(120);
/// Wall clock for the seed (a clone) and the snapshot + bundle scripts.
const CARRY_TIMEOUT: Duration = Duration::from_secs(300);

/// Longest encoded project directory Claude Code uses verbatim; longer names
/// are truncated with a hash suffix we cannot reproduce, so `--resume` would
/// not find a copy written under the full name.
const MAX_ENCODED_DIR: usize = 200;

const NO_TRANSCRIPT: &str = "__CF_NO_TRANSCRIPT__";
const NO_WORKTREE: &str = "__CF_NO_WORKTREE__";
const NO_CWD: &str = "__CF_NO_CWD__";
const DIVERGED: &str = "__CF_DIVERGED__";

/// When a move happens (Transfer slice 3c). `now` (default) is today's move:
/// a busy source is refused outright. `idle` waits, in-process, for the
/// source to go idle and then runs the move (the public [`move_session`]
/// spawns the wait; [`move_session_with`] treats `idle` exactly like `now`
/// once it has decided not to defer — see that function's doc). `cancel`
/// ends a pending wait instead of moving anything.
///
/// `JsonSchema` (Task 4): `MoveSessionParams` uses this type directly for
/// the MCP `when` parameter, so the client needs a schema for it too. This
/// module (unlike `mcp::tools`, which imports `rmcp::schemars` as
/// `schemars`) has no such alias, so the derive and its crate path are
/// spelled out in full, matching `service::hosts`/`service::repo` et al.
/// `#[schemars(description = ..)]` overrides this whole doc comment for the
/// served schema — schemars otherwise serialises it verbatim into
/// `$defs.When.description`, which would put this internal reasoning (and
/// its own byte cost) in front of every MCP client instead of the tool
/// parameter's own slim one-clause-per-value doc on
/// `MoveSessionParams::when`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, rmcp::schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
#[schemars(crate = "rmcp::schemars", description = "now, idle, or cancel a wait")]
pub enum When {
    #[default]
    Now,
    Idle,
    Cancel,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveSessionArgs {
    pub session_id: i64,
    pub target_host_alias: String,
    /// Leave the source session running after the target is confirmed.
    #[serde(default)]
    pub keep_source: bool,
    /// Refuse a dirty worktree (`E_MOVE_DIRTY`) or an unpushed branch
    /// (`E_MOVE_UNPUSHED`) instead of carrying them. Default false.
    #[serde(default)]
    pub strict: bool,
    /// Replace what an unfinished earlier transfer left in the target
    /// worktree. Refused when the target also holds work of its own, so it
    /// can never overwrite anything this move did not put there. Default
    /// false.
    #[serde(default)]
    pub clean_target: bool,
    /// Report what this move would do and change nothing (see `preview`).
    /// Default false.
    #[serde(default)]
    pub dry_run: bool,
    /// When to move: `now` (default — a busy source is refused), `idle`
    /// (wait for the source and return `Waiting`), `cancel` (end a pending
    /// wait).
    #[serde(default)]
    pub when: When,
    /// Carry a live confirmed work link across the org boundary the target
    /// host puts the session on, with a warning, instead of refusing the
    /// move (`E_FORBIDDEN`, details `cross_org: true` — work graph M5's
    /// rule, `orgs::check_cross_org`). Default false; off the wire when
    /// false, so an unforced call reaches an older hub exactly as before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force_cross_org: bool,
}

/// What a completed move did.
/// Every field is required on the wire, so a hub-read report fails loudly on
/// a rename rather than defaulting — see `service::repo_read` for the rule.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveReport {
    pub source_session_id: i64,
    pub target_session_id: i64,
    pub from_host: String,
    pub to_host: String,
    /// tmux name on the target (the source name unless taken there).
    pub tmux_name: String,
    pub claude_session_id: String,
    pub branch: String,
    pub target_cwd: String,
    /// Transcript bytes copied.
    pub transcript_bytes: u64,
    pub source_killed: bool,
    pub warnings: Vec<String>,
    /// What travelled besides the transcript.
    pub carried: carry::CarryReport,
    pub target: SessionRow,
}

/// What `move_session` did. Internally tagged, so a `Moved` outcome is the
/// `MoveReport` object with one extra key, `"kind": "moved"` — every field a
/// caller already reads stays where it was. Both variants are boxed only to
/// keep the enum from ballooning to the larger one's size
/// (`clippy::large_enum_variant`); serde serialises through a box
/// transparently, so the wire shape is unaffected.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MoveOutcome {
    Moved(Box<MoveReport>),
    Preview(Box<preview::MovePreview>),
    Waiting(Box<wait::MoveWaiting>),
    WaitCancelled(Box<MoveWaitCancelled>),
}

/// What `when: cancel` answers with — never a move. `was_waiting` is `false`
/// when there was nothing pending to cancel (already resolved, or never
/// started).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoveWaitCancelled {
    pub session_id: i64,
    pub was_waiting: bool,
}

/// Bounds for the "target is running" confirmation.
#[derive(Debug, Clone, Copy)]
pub struct MoveOptions {
    pub confirm_timeout: Duration,
    pub poll: Duration,
}

impl Default for MoveOptions {
    fn default() -> Self {
        Self {
            confirm_timeout: Duration::from_secs(60),
            poll: Duration::from_secs(2),
        }
    }
}

/// What the target workspace step needs (mirrors
/// `repair::NewSessionWorkspace`).
pub struct TargetWorkspace<'a> {
    pub host_alias: &'a str,
    pub project_id: i64,
    pub worktree_id: i64,
    pub tmux_name: &'a str,
    pub pane_cmd: &'a str,
    /// Layout-derived cwd (remote) or the worktree row's path (local).
    pub cwd_hint: &'a str,
}

/// Lifecycle steps that run through the existing services.
#[async_trait::async_trait]
pub trait MoveHooks: Send + Sync {
    /// Directory the source worktree is expected at (a fallback for the
    /// pane's own cwd). `None` when it cannot be derived.
    async fn source_cwd_hint(&self, store: &Mutex<Store>, row: &SessionRow) -> Option<String>;
    /// Create or repair (create-only) the worktree on the target; returns
    /// the verified cwd.
    async fn ensure_target_workspace(
        &self,
        store: &Mutex<Store>,
        w: TargetWorkspace<'_>,
    ) -> Result<String, IpcError>;
    /// `tmux new-session` on the target.
    async fn start_target(
        &self,
        host: &str,
        tmux_name: &str,
        cwd: &str,
        pane_cmd: &str,
    ) -> Result<(), IpcError>;
    /// Reconcile one host so its rows reflect tmux.
    async fn refresh_host(&self, store: &Mutex<Store>, host: &str) -> Result<(), IpcError>;
    /// Kill a tmux session outright: the normal kill path for the source, and
    /// (Task 6) how Undo retires the target of a partial move it discards.
    /// Named for what it does, not for the one caller it originally had.
    async fn kill_tmux_session(
        &self,
        store: &Mutex<Store>,
        host: &str,
        tmux_name: &str,
    ) -> Result<(), IpcError>;
    /// The source pane's live `claude_status` (a `session_activity`
    /// capture), or `None` when it cannot tell. Asked only for a
    /// stale-demoted source, whose stored `idle` is a guess
    /// (`store::trusted_status`). The default cannot tell.
    async fn pane_status(&self, _store: &Mutex<Store>, _session_id: i64) -> Option<String> {
        None
    }
}

/// [`MoveHooks::pane_status`] as a [`crate::service::tasks::PaneProbe`], for
/// the `when: idle` waiter's `wait_for_session_probed`.
pub(crate) struct HooksPaneProbe<'a> {
    pub hooks: &'a dyn MoveHooks,
    pub store: &'a Mutex<Store>,
}

#[async_trait::async_trait]
impl crate::service::tasks::PaneProbe for HooksPaneProbe<'_> {
    async fn pane_status(&self, session_id: i64) -> Option<String> {
        self.hooks.pane_status(self.store, session_id).await
    }
}

/// Production hooks over the real ssh client.
pub struct RealHooks<'a> {
    pub ssh: &'a Arc<SshClient>,
}

#[async_trait::async_trait]
impl MoveHooks for RealHooks<'_> {
    async fn source_cwd_hint(&self, store: &Mutex<Store>, row: &SessionRow) -> Option<String> {
        if row.host_alias == LOCAL {
            let s = store.lock().ok()?;
            return s.worktree_path(row.worktree_id?).ok().flatten();
        }
        crate::service::repair::spec_for_session(store, self.ssh, row.id)
            .await
            .ok()
            .and_then(|(spec, _)| spec.worktree.map(|w| w.path))
    }

    async fn ensure_target_workspace(
        &self,
        store: &Mutex<Store>,
        w: TargetWorkspace<'_>,
    ) -> Result<String, IpcError> {
        let rep = crate::service::repair::ensure_for_new_session(
            store,
            self.ssh,
            crate::service::repair::NewSessionWorkspace {
                host_alias: w.host_alias,
                project_id: w.project_id,
                worktree_id: Some(w.worktree_id),
                tmux_name: w.tmux_name,
                pane_cmd: w.pane_cmd,
                cwd: w.cwd_hint,
                base_branch: None,
            },
        )
        .await?;
        Ok(rep.cwd)
    }

    async fn start_target(
        &self,
        host: &str,
        tmux_name: &str,
        cwd: &str,
        pane_cmd: &str,
    ) -> Result<(), IpcError> {
        crate::service::sessions::exec_for(host, self.ssh)
            .new_session(tmux_name, std::path::Path::new(cwd), pane_cmd)
            .await
    }

    async fn refresh_host(&self, store: &Mutex<Store>, host: &str) -> Result<(), IpcError> {
        crate::service::sessions::reconcile_one_host(store, self.ssh, host).await
    }

    async fn kill_tmux_session(
        &self,
        store: &Mutex<Store>,
        host: &str,
        tmux_name: &str,
    ) -> Result<(), IpcError> {
        crate::service::sessions::kill_session(
            crate::service::sessions::KillSessionArgs {
                host_alias: host.to_string(),
                name: tmux_name.to_string(),
                force: false,
            },
            store,
            self.ssh,
        )
        .await
        .map(|_| ())
    }

    async fn pane_status(&self, store: &Mutex<Store>, session_id: i64) -> Option<String> {
        crate::service::sessions::session_activity(store, self.ssh, session_id)
            .await
            .ok()
            .and_then(|p| p.claude_status)
    }
}

/// Poll interval for [`wait::run_wait`]'s retry loop — the same cadence
/// [`crate::service::tasks::wait_for_session`] long-polls at.
const WAIT_POLL: Duration = crate::service::tasks::POLL_INTERVAL;

/// Whether the source is idle right now, read fresh from the store (no
/// reconcile: this only decides whether `move_session` needs to spawn a
/// waiter, not whether a move may proceed — the move's own `gather()` step
/// reconciles and re-checks before it ever touches anything).
fn source_is_idle(store: &Mutex<Store>, session_id: i64) -> Result<bool, IpcError> {
    let row = lock(store)?.get_session_by_id(session_id)?.ok_or_else(|| {
        IpcError::new(codes::E_NOTFOUND, format!("session {session_id} not found"))
    })?;
    Ok(crate::service::tasks::session_satisfies(
        &row,
        crate::service::tasks::WaitCond::Idle,
    ))
}

/// Move a session (see the module docs). Takes the store as an `Arc` because
/// `when: idle` on a busy source spawns a waiter that must outlive this
/// call — [`move_session_with`], the test-facing entry every fixture drives
/// synchronously, never spawns anything and so never needs one.
pub async fn move_session(
    args: MoveSessionArgs,
    store: &Arc<Mutex<Store>>,
    ssh: &Arc<SshClient>,
) -> Result<MoveOutcome, IpcError> {
    let hooks = RealHooks { ssh };
    let (task_store, task_ssh) = (Arc::clone(store), Arc::clone(ssh));
    move_or_wait(
        args,
        Arc::clone(store),
        &**ssh,
        &hooks,
        MoveOptions::default(),
        move |guard, now, deadline| {
            // The spawn lives here, not in `move_or_wait`: this is the one
            // entry point that owns `'static` `Arc`s it can hand to a
            // detached task, and the only caller allowed to outlive its own
            // call. Tests drive `move_or_wait` with a recording closure
            // instead, against `FakeSsh` / `FakeHooks` borrowed for the
            // duration of the `.await`, which a spawned task cannot do.
            tokio::spawn(async move {
                let hooks = RealHooks { ssh: &task_ssh };
                // The guard lives as long as the task: dropping it
                // deregisters the wait so `cancel_wait` and the startup
                // sweep see it as resolved.
                let token = guard.token().clone();
                wait::run_wait(
                    now,
                    &task_store,
                    &*task_ssh,
                    &hooks,
                    MoveOptions::default(),
                    &token,
                    deadline,
                    WAIT_POLL,
                )
                .await;
                drop(guard);
            });
        },
    )
    .await
}

/// The public entry's branching, with the waiter's spawn injected as
/// `start_wait(guard, args_to_run, deadline_unix)` so tests can drive it.
///
/// `when: idle` (not a dry run) on a busy source registers a wait and
/// answers `Waiting` — also when the store said idle but the move's own
/// fresh check refused the source as busy (`SOURCE_NOT_IDLE`); every other
/// request is [`move_session_with`].
/// `start_wait` gets the move to run once idle: the original arguments with
/// `when: now` and `dry_run: false`, which [`wait::run_wait`] requires.
async fn move_or_wait<S, F>(
    args: MoveSessionArgs,
    store: S,
    ssh: &dyn SshExec,
    hooks: &dyn MoveHooks,
    opts: MoveOptions,
    start_wait: F,
) -> Result<MoveOutcome, IpcError>
where
    S: std::ops::Deref<Target = Mutex<Store>>,
    F: FnOnce(wait::WaitGuard<S>, MoveSessionArgs, i64),
{
    if args.when == When::Idle && !args.dry_run {
        if source_is_idle(&store, args.session_id)? {
            // The stored status can be stale: the move's own `gather()`
            // reconciles and re-checks before touching anything, and may
            // find the source busy after all. `idle` means "wait for
            // exactly that", so that refusal becomes a wait (I5a); anything
            // else — a move, or any other refusal — is the answer.
            match move_session_with(args.clone(), &store, ssh, hooks, opts).await {
                Err(e) if e.message.contains(SOURCE_NOT_IDLE) => {}
                other => return other,
            }
        }
        // Review w91-5: what the move would refuse whatever the source is
        // doing is refused now, not hours later when the wait ends.
        precheck_wait(&args, &store)?;
        let (guard, deadline, waiting) = wait::begin_wait(&args, store)?;
        let mut now = args;
        now.when = When::Now;
        now.dry_run = false;
        start_wait(guard, now, deadline);
        return Ok(MoveOutcome::Waiting(Box::new(waiting)));
    }
    move_session_with(args, &store, ssh, hooks, opts).await
}

/// The refusals of [`gather`]'s first step that do not depend on the
/// source being idle: the store snapshot (same host, a work session with a
/// worktree, a provisioned target, a twin there, the controller), Control's
/// own session, a hub without a local host, and the target's environment.
fn precheck_wait(args: &MoveSessionArgs, store: &Mutex<Store>) -> Result<(), IpcError> {
    let src = {
        let s = lock(store)?;
        let snap = match snapshot(&s, args) {
            // A login at its limit, or a host off the network, may come
            // back while it waits.
            Err(e) if e.code == codes::E_ACCOUNT_LIMIT || e.code == codes::E_HOST_OFFLINE => {
                return Ok(())
            }
            other => other?,
        };
        crate::service::operator::refuse_if_operator(
            &s,
            &snap.row.host_alias,
            &snap.row.tmux_name,
            "move_session",
        )?;
        (
            snap.row.host_alias.clone(),
            snap.row.project_id,
            snap.row.id,
        )
    };
    crate::service::hub::ensure_local_allowed(&src.0)?;
    crate::service::env::check(store, &args.target_host_alias, src.1, Some(src.2))
}

// ── pure helpers ────────────────────────────────────────────────────────────

/// Claude Code's per-project directory name: every char outside
/// `[A-Za-z0-9]` becomes `-`. The target prep script applies the same rule
/// on the host with `sed` (the physical cwd is only known there); this is
/// the tested reference for that rule.
#[cfg(test)]
pub fn encode_project_dir(cwd: &str) -> String {
    cwd.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// The size cap in bytes from the raw setting value.
pub fn max_transcript_bytes(raw: Option<&str>) -> u64 {
    let mb = raw
        .and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|&v| v > 0)
        .unwrap_or(DEFAULT_MAX_TRANSCRIPT_MB);
    mb.saturating_mul(1024 * 1024)
}

/// Keep whole JSONL lines only: a transcript read while Claude is writing
/// may end mid-line. Returns the input unchanged when it has no newline.
pub fn trim_to_last_newline(bytes: &mut Vec<u8>) {
    if let Some(pos) = bytes.iter().rposition(|&b| b == b'\n') {
        bytes.truncate(pos + 1);
    }
}

/// tmux name for the target: the source name, else `<name>-moved`,
/// `<name>-moved-2` … `-9`.
pub fn pick_target_name(source: &str, taken: &[String]) -> Result<String, IpcError> {
    let free = |n: &str| !taken.iter().any(|t| t == n);
    if free(source) {
        return Ok(source.to_string());
    }
    let base = format!("{source}-moved");
    if free(&base) {
        return Ok(base);
    }
    for i in 2..=9 {
        let n = format!("{base}-{i}");
        if free(&n) {
            return Ok(n);
        }
    }
    Err(IpcError::new(
        codes::E_INVALID_STATE,
        format!("no free tmux name for {source} on the target host"),
    ))
}

/// Git state of the source worktree.
#[derive(Debug, Clone)]
pub struct SourceState {
    pub worktree: String,
    pub dirty: Vec<DirtyFile>,
    pub head: String,
    pub current_branch: String,
    /// `refs/heads/<branch>` on origin (from `git ls-remote`).
    pub remote_sha: Option<String>,
    /// Commits in HEAD not on the origin branch; -1 when unknown.
    pub ahead: i64,
    /// `ahead` is unknown because origin's tip is not in the source's object
    /// store and the inspection did not fetch it — only ever true of a dry
    /// run's inspection ([`inspect_script_with`] with `fetch: false`).
    pub origin_tip_not_local: bool,
    /// An operation in progress (`merge`, `rebase`, `cherry-pick`, `revert`,
    /// `bisect`); its state is not carried, so the move is refused.
    pub midop: Option<String>,
}

/// Parse the inspect script's `\x1e`-separated output.
pub fn parse_inspection(stdout: &str) -> Result<SourceState, IpcError> {
    let parts: Vec<&str> = marked(stdout).split('\x1e').collect();
    if parts.len() != 7 {
        return Err(IpcError::new(
            codes::E_PARSE,
            format!(
                "unexpected source inspection output ({} fields)",
                parts.len()
            ),
        ));
    }
    let remote = parts[4].trim();
    Ok(SourceState {
        worktree: parts[0].trim().to_string(),
        dirty: parse_porcelain(parts[1]),
        head: parts[2].trim().to_string(),
        current_branch: parts[3].trim().to_string(),
        remote_sha: (!remote.is_empty()).then(|| remote.to_string()),
        ahead: parts[5].trim().parse().unwrap_or(-1),
        origin_tip_not_local: parts[5].trim() == ORIGIN_TIP_NOT_LOCAL,
        midop: Some(parts[6].trim())
            .filter(|m| !m.is_empty())
            .map(str::to_string),
    })
}

/// Porcelain codes of an unmerged (conflicted) entry.
const UNMERGED: [&str; 7] = ["DD", "AU", "UD", "UA", "DU", "AA", "UU"];

/// The refusals that hold in every mode: an operation in progress, an
/// unreadable HEAD, a worktree on another branch. Dirty and unpushed work is
/// not refused here — the carry engine takes it along.
pub fn carry_verdict(state: &SourceState, branch: &str) -> Result<(), IpcError> {
    if let Some(op) = state.midop.as_deref() {
        return Err(IpcError::new(
            codes::E_MOVE_MIDOP,
            format!(
                "the source worktree {} is in the middle of a {op}; finish or abort it first — move_session does not carry an operation in progress",
                state.worktree
            ),
        )
        .with_details(serde_json::json!({ "operation": op })));
    }
    // Review w91-3: a stash pop, `checkout -m` or `apply --3way` leaves
    // unmerged entries with no operation file; the snapshot's `write-tree`
    // fails on them after the target was already written.
    let paths = |pred: &dyn Fn(&str) -> bool| -> Vec<String> {
        state
            .dirty
            .iter()
            .filter(|d| pred(&d.status))
            .take(10)
            .map(|d| d.path.clone())
            .collect()
    };
    let conflicts = paths(&|st| UNMERGED.contains(&st));
    if !conflicts.is_empty() {
        return Err(IpcError::new(
            codes::E_MOVE_MIDOP,
            format!(
                "the source worktree {} has unresolved conflicts in {}; resolve or discard them first",
                state.worktree,
                conflicts.join(", ")
            ),
        )
        .with_details(serde_json::json!({ "operation": "conflict" })));
    }
    // Review w91-4: `write-tree` leaves intent-to-add entries out of the
    // index tree, so the target reads them untracked and verify fails.
    let intent = paths(&|st| st == " A");
    if !intent.is_empty() {
        return Err(IpcError::new(
            codes::E_INVALID_STATE,
            format!(
                "{} {} marked intent-to-add (git add -N); `git add` {} or `git reset --` {} first",
                intent.join(", "),
                if intent.len() == 1 { "is" } else { "are" },
                if intent.len() == 1 { "it" } else { "them" },
                if intent.len() == 1 { "it" } else { "them" },
            ),
        ));
    }
    if state.head.is_empty() {
        return Err(IpcError::new(
            codes::E_GIT,
            format!("could not read HEAD in {}", state.worktree),
        ));
    }
    if state.current_branch != branch {
        return Err(IpcError::new(
            codes::E_INVALID_STATE,
            format!(
                "the source worktree is on {:?} but the session's branch is {branch:?}; check out {branch} first",
                state.current_branch
            ),
        ));
    }
    Ok(())
}

/// One GiB of headroom on top of the worktree the carry recreates.
const TARGET_DISK_HEADROOM_KB: i64 = 1_048_576;

/// Seconds the source's `du` may run before it gives up, inside the
/// script, so it ends well before [`GIT_TIMEOUT`] and frees the host.
const WORKTREE_SIZE_DU_SECS: u64 = 25;

/// The size in kB of what the carry recreates from the source worktree:
/// every file but the git-IGNORED entries [`carry::DENYLIST`] names, which
/// are the only ones the carry leaves behind (`carry::select_ignored`). A
/// pnpm `node_modules` on a loaded disk took a whole-tree `du` past 200 s
/// (mefistos, 2026-11-11), failing every move of that session before it
/// started; `find` prunes those entries without descending into them.
///
/// Review w07-2: the exclusion was by NAME (`du --exclude` / `-I`), so a
/// tracked or untracked `build/`, `out/` or `dist/` — which the carry does
/// recreate — went uncounted and a move the check should refuse filled the
/// target's disk. Now only the exact paths `git ls-files -o -i
/// --exclude-standard --directory` lists are pruned.
///
/// Review w07-4: the run is cut off after [`WORKTREE_SIZE_DU_SECS`] by a
/// watchdog in the script itself, not by `timeout` (absent on macOS without
/// coreutils, where the remote `du` outlived the move's own deadline and
/// competed with the carry for the disk). `set -m` puts the measurement in
/// its own process group, so the whole pipeline is killed. Empty output (an
/// unmatched fake, a cut-off run) is "unknown" and skips the check.
fn worktree_size_script(worktree: &str) -> String {
    worktree_size_script_within(worktree, WORKTREE_SIZE_DU_SECS)
}

fn worktree_size_script_within(worktree: &str, secs: u64) -> String {
    let deny = carry::DENYLIST.join("|");
    format!(
        "# cf-move:wtsize\n\
         cd {wt} 2>/dev/null || exit 0\n\
         set --\n\
         while IFS= read -r -d '' p; do\n\
           p=${{p%/}}\n\
           case \"${{p##*/}}\" in {deny}) ;; *) continue ;; esac\n\
           if [ $# -eq 0 ]; then set -- -path \"./$p\"; else set -- \"$@\" -o -path \"./$p\"; fi\n\
         done < <(git -c core.excludesFile=/dev/null ls-files -o -i --exclude-standard --directory -z 2>/dev/null)\n\
         measure() {{\n\
           if [ $# -eq 0 ]; then find . -type f -exec du -k {{}} +\n\
           else find . \\( \"$@\" \\) -prune -o -type f -exec du -k {{}} +; fi 2>/dev/null \\\n\
             | awk '{{s+=$1}} END {{print s+0}}'\n\
         }}\n\
         set -m\n\
         measure \"$@\" & m=$!\n\
         ( sleep {secs}; kill -TERM -- -$m ) >/dev/null 2>&1 </dev/null & w=$!\n\
         wait $m 2>/dev/null\n\
         kill -TERM -- -$w 2>/dev/null\n\
         exit 0\n",
        wt = quote(worktree),
    )
}

/// Pure: refuse a target whose `$HOME` filesystem cannot take the worktree
/// plus [`TARGET_DISK_HEADROOM_KB`] (hosts F4). `None` on either side =
/// unknown = proceed, as everywhere else in the move.
pub fn target_disk_verdict(
    target: &str,
    target_free_kb: Option<i64>,
    source_kb: Option<i64>,
) -> Result<(), IpcError> {
    let (Some(free), Some(size)) = (target_free_kb, source_kb) else {
        return Ok(());
    };
    let needed = size + TARGET_DISK_HEADROOM_KB;
    if free < needed {
        return Err(IpcError::new(
            codes::E_INVALID,
            format!(
                "{target} has {free} kB free in $HOME, the worktree needs {size} kB plus 1 GiB \
                 headroom ({needed} kB); free disk on {target} first"
            ),
        )
        .with_details(serde_json::json!({
            "reason": "target_disk_low",
            "target": target,
            "free_kb": free,
            "needed_kb": needed,
        })));
    }
    Ok(())
}

/// The strict-mode verdict: [`carry_verdict`] plus today's refusals of
/// uncommitted and unpushed work.
pub fn preflight_verdict(state: &SourceState, branch: &str) -> Result<(), IpcError> {
    carry_verdict(state, branch)?;
    if !state.dirty.is_empty() {
        let shown: Vec<String> = state
            .dirty
            .iter()
            .take(10)
            .map(|d| format!("{} {}", d.status.trim(), d.path))
            .collect();
        return Err(IpcError::new(
            codes::E_MOVE_DIRTY,
            format!(
                "the source worktree {} has {} uncommitted entr{} ({}); commit or discard them first — move_session never carries uncommitted work",
                state.worktree,
                state.dirty.len(),
                if state.dirty.len() == 1 { "y" } else { "ies" },
                shown.join(", ")
            ),
        )
        .with_details(serde_json::json!({ "dirty_files": state.dirty })));
    }
    if state.remote_sha.is_none() {
        return Err(IpcError::new(
            codes::E_MOVE_UNPUSHED,
            format!(
                "branch {branch} is not on origin; push it first (git push -u origin {branch}) — move_session never pushes"
            ),
        ));
    }
    if state.ahead != 0 {
        let what = if state.ahead < 0 {
            "could not be compared with origin".to_string()
        } else {
            format!("has {} commit(s) not on origin/{branch}", state.ahead)
        };
        return Err(IpcError::new(
            codes::E_MOVE_UNPUSHED,
            format!("branch {branch} {what}; push it first (git push origin {branch}) — move_session never pushes"),
        ));
    }
    Ok(())
}

/// Where the transcript will live on the target and what is there already.
#[derive(Debug, Clone, PartialEq)]
pub struct TargetPrep {
    pub head: String,
    pub encoded_dir: String,
    pub path: String,
    /// Size of an existing file at `path`; -1 when absent.
    pub existing: i64,
}

/// Parse and sanity-check the target prep script's output.
pub fn parse_target_prep(stdout: &str, claude_id: &str) -> Result<TargetPrep, IpcError> {
    let line = marked(stdout).lines().last().unwrap_or("").trim_end();
    let parts: Vec<&str> = line.split('\t').collect();
    if parts.len() != 4 {
        return Err(IpcError::new(
            codes::E_PARSE,
            format!("unexpected target prep output: {line:?}"),
        ));
    }
    let prep = TargetPrep {
        head: parts[0].to_string(),
        encoded_dir: parts[1].to_string(),
        path: parts[2].to_string(),
        existing: parts[3].trim().parse().unwrap_or(-1),
    };
    // Under `~/.claude/projects` or a login profile's own projects dir
    // (`target_prep_script`), and nowhere else.
    let suffix = format!("/.claude/projects/{}/{claude_id}.jsonl", prep.encoded_dir);
    let segs: Vec<&str> = prep.path.split('/').collect();
    let file = format!("{claude_id}.jsonl");
    let under_profile = !segs.contains(&"..")
        && matches!(
            segs.as_slice(),
            [.., ".claude-profiles", name, "projects", enc, f]
                if crate::validate::claude_profile(name).is_ok()
                    && *enc == prep.encoded_dir
                    && *f == file
        );
    if !prep.path.starts_with('/')
        || !(prep.path.ends_with(&suffix) || under_profile)
        || prep.encoded_dir.is_empty()
        || !prep
            .encoded_dir
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-')
    {
        return Err(IpcError::new(
            codes::E_INVALID_STATE,
            format!("refusing unexpected target transcript path {:?}", prep.path),
        ));
    }
    if prep.encoded_dir.len() > MAX_ENCODED_DIR {
        return Err(IpcError::new(
            codes::E_INVALID_STATE,
            format!(
                "the target cwd encodes to a {}-char project directory; Claude Code shortens names over {MAX_ENCODED_DIR} chars with a hash, so --resume would not find the copied transcript",
                prep.encoded_dir.len()
            ),
        ));
    }
    Ok(prep)
}

// ── scripts (every interpolated value goes through `shell::quote`) ─────────

/// Source git state, `\x1e`-separated: worktree, porcelain, HEAD, current
/// branch, origin sha of `branch`, ahead count, mid-op name (or empty). Tries
/// the pane's cwd first, then `hint`. The porcelain goes through
/// [`carry::STATUS_PORCELAIN`]: it is compared with the target's after the
/// replay, so a difference between the two hosts' git configs must not be
/// able to fail a good move.
pub fn inspect_script(tmux_name: &str, hint: Option<&str>, branch: &str) -> String {
    inspect_script_with(tmux_name, hint, branch, true)
}

/// What [`inspect_script_with`] prints in the ahead field when `fetch` is
/// off and origin's tip is not in the source's object store: the unpushed
/// count needs that tip, and a dry run does not fetch it. Parses as
/// `ahead == -1` (unknown) with [`SourceState::origin_tip_not_local`] set.
pub const ORIGIN_TIP_NOT_LOCAL: &str = "origin-tip-not-local";

/// [`inspect_script`], with the fetch of origin's tip optional.
///
/// `fetch: true` is the real move's inspection, byte for byte what it has
/// always been: when origin's tip for `branch` is not in the source's object
/// store it fetches it (objects, `FETCH_HEAD`, the tracking ref) so the
/// unpushed count is exact.
///
/// `fetch: false` is a dry run's, and writes nothing: in that corner it
/// prints [`ORIGIN_TIP_NOT_LOCAL`] instead of a count, and every git call
/// runs under `GIT_OPTIONAL_LOCKS=0` so `git status` leaves the index's stat
/// cache alone (its output is the same either way).
///
/// The real move's calls deliberately do NOT carry `GIT_OPTIONAL_LOCKS=0`.
/// Its `git status` rewrite of the index is load-bearing: writing the index
/// smudges racily-clean entries, and the snapshot that follows reads a COPY
/// of that index (`carry::snapshot_script`), whose newer file mtime would
/// otherwise make a same-size edit made in the index's own second look
/// clean, so `git add -A` would skip it and the move would drop it.
/// `hosts_that_disagree_about_quote_path_still_produce_a_matching_porcelain`
/// fails intermittently when the prefix is applied here.
pub fn inspect_script_with(
    tmux_name: &str,
    hint: Option<&str>,
    branch: &str,
    fetch: bool,
) -> String {
    let (g, missing_tip) = if fetch {
        (
            "",
            r#"git -C "$wt" cat-file -e "$rsha^{commit}" 2>/dev/null || git -C "$wt" fetch -q origin "refs/heads/$br" >/dev/null 2>&1
  ahead=$(git -C "$wt" rev-list --count "$rsha..HEAD" 2>/dev/null)
  if [ -z "$ahead" ]; then ahead=-1; fi"#
                .to_string(),
        )
    } else {
        (
            "GIT_OPTIONAL_LOCKS=0 ",
            format!(
                r#"if GIT_OPTIONAL_LOCKS=0 git -C "$wt" cat-file -e "$rsha^{{commit}}" 2>/dev/null; then
    ahead=$(GIT_OPTIONAL_LOCKS=0 git -C "$wt" rev-list --count "$rsha..HEAD" 2>/dev/null)
    if [ -z "$ahead" ]; then ahead=-1; fi
  else
    ahead={ORIGIN_TIP_NOT_LOCAL}
  fi"#
            ),
        )
    };
    format!(
        r#"# cf-move:inspect
set +e
name={name}
hint={hint}
br={br}
wt=''
if [ -n "$name" ]; then
  c=$(tmux -u display-message -p -t "=$name:" '#{{pane_current_path}}' 2>/dev/null)
  if [ -n "$c" ] && {g}git -C "$c" rev-parse --git-dir >/dev/null 2>&1; then wt="$c"; fi
fi
if [ -z "$wt" ] && [ -n "$hint" ] && {g}git -C "$hint" rev-parse --git-dir >/dev/null 2>&1; then wt="$hint"; fi
if [ -z "$wt" ]; then printf '{NO_WORKTREE}\n' >&2; exit 3; fi
top=$({g}git -C "$wt" rev-parse --show-toplevel 2>/dev/null)
if [ -n "$top" ]; then wt="$top"; fi
porcelain=$({g}git -C "$wt" {status} 2>/dev/null)
head=$({g}git -C "$wt" rev-parse HEAD 2>/dev/null)
cur=$({g}git -C "$wt" rev-parse --abbrev-ref HEAD 2>/dev/null)
rsha=$({g}git -C "$wt" ls-remote --heads origin "refs/heads/$br" 2>/dev/null | cut -f1 | head -n1)
ahead=-1
if [ -n "$rsha" ]; then
  {missing_tip}
fi
gd=$({g}git -C "$wt" rev-parse --absolute-git-dir 2>/dev/null)
midop=''
if [ -n "$gd" ]; then
  if [ -d "$gd/rebase-merge" ] || [ -d "$gd/rebase-apply" ]; then midop=rebase
  elif [ -f "$gd/MERGE_HEAD" ]; then midop=merge
  elif [ -f "$gd/CHERRY_PICK_HEAD" ]; then midop=cherry-pick
  elif [ -f "$gd/REVERT_HEAD" ]; then midop=revert
  elif [ -f "$gd/BISECT_LOG" ]; then midop=bisect
  fi
fi
printf '\n{OUT_MARKER}\n'
printf '%s\036%s\036%s\036%s\036%s\036%s\036%s' "$wt" "$porcelain" "$head" "$cur" "$rsha" "$ahead" "$midop"
"#,
        name = quote(tmux_name),
        hint = quote(hint.unwrap_or("")),
        br = quote(branch),
        status = carry::STATUS_PORCELAIN,
        OUT_MARKER = carry::OUT_MARKER,
    )
}

/// Locate the source transcript: prints `<bytes>\t<mtime secs>\t<path>`
/// (mtime via GNU `stat -c %Y`, else BSD `stat -f %m`; empty if neither).
/// Without a stored path it searches `~/.claude/projects` and every login
/// profile's own `~/.claude-profiles/<name>/projects` (a session run under a
/// profile whose `projects` is a real directory writes there), and takes
/// the newest when the id is filed under more than one (review w04-6).
pub fn locate_script(stored_path: Option<&str>, claude_id: &str) -> String {
    format!(
        r#"# cf-move:locate
set +e
id={id}
sp={sp}
f=''
if [ -n "$sp" ] && [ -f "$sp" ]; then f="$sp"; fi
if [ -z "$f" ]; then
  for c in "$HOME"/.claude/projects/*/"$id".jsonl "$HOME"/.claude-profiles/*/projects/*/"$id".jsonl; do
    if [ -f "$c" ] && {{ [ -z "$f" ] || [ "$c" -nt "$f" ]; }}; then f="$c"; fi
  done
fi
if [ -z "$f" ]; then printf '{NO_TRANSCRIPT} %s\n' "$id" >&2; exit 4; fi
n=$(wc -c < "$f" | tr -d ' ')
m=$(stat -c %Y -- "$f" 2>/dev/null || stat -f %m -- "$f" 2>/dev/null)
printf '\n{OUT_MARKER}\n'
printf '%s\t%s\t%s\n' "$n" "$m" "$f"
"#,
        id = quote(claude_id),
        sp = quote(stored_path.unwrap_or("")),
        OUT_MARKER = carry::OUT_MARKER,
    )
}

/// Where the source transcript is and the state the copy was taken at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    pub size: u64,
    /// Unix mtime; -1 when the host's `stat` gave nothing.
    pub mtime: i64,
    pub path: String,
}

/// What a move script printed after its [`carry::OUT_MARKER`] line: every
/// script runs under `bash -lc`, so a login profile's banner can precede the
/// body (review r18 M3). Output with no marker line is taken whole (a fake,
/// or a script that never reached it, which its exit status reports).
fn marked(stdout: &str) -> &str {
    carry::payload_str(stdout).unwrap_or(stdout)
}

/// [`marked`] for raw bytes (the transcript read).
fn marked_bytes(stdout: Vec<u8>) -> Vec<u8> {
    match carry::payload(&stdout) {
        Some(p) => p.to_vec(),
        None => stdout,
    }
}

/// Parse [`locate_script`] output.
pub fn parse_locate(stdout: &str) -> Result<Located, IpcError> {
    let line = marked(stdout).trim();
    let mut parts = line.splitn(3, '\t');
    let size = parts.next().and_then(|n| n.trim().parse::<u64>().ok());
    let mtime = parts.next().map(|m| m.trim().parse::<i64>().unwrap_or(-1));
    let path = parts.next().filter(|p| p.starts_with('/'));
    match (size, mtime, path) {
        (Some(size), Some(mtime), Some(path)) => Ok(Located {
            size,
            mtime,
            path: path.to_string(),
        }),
        _ => Err(IpcError::new(
            codes::E_PARSE,
            format!("unexpected transcript locate output: {line:?}"),
        )),
    }
}

/// Refuse a source whose Claude may be mid-turn: the copy would miss the
/// rest of the turn and the two sessions would fork. Only a known idle
/// status (the `wait_for_session` idle set, plus `failed`) is accepted.
/// `status` is the row's `store::trusted_status`: for a stale-demoted source
/// that is the pane's live reading, `None` (unknown) when it had none.
pub fn require_source_idle(status: Option<&str>) -> Result<(), IpcError> {
    match status {
        s if crate::store::turn_over(s) => Ok(()),
        other => Err(IpcError::new(
            codes::E_INVALID_STATE,
            format!(
                "{SOURCE_NOT_IDLE} (claude_status {}); moving now would lose the turn in progress — wait until it finishes, then retry",
                other
                    .map(|s| format!("{s:?}"))
                    .unwrap_or_else(|| "unknown".into())
            ),
        )),
    }
}

// ── in-flight guard ─────────────────────────────────────────────────────────

type InFlight = Mutex<std::collections::HashSet<(usize, i64)>>;

/// Sessions with a move in progress, keyed by (store address, session id):
/// one store per app, and the address keeps parallel tests on separate
/// in-memory stores from colliding.
fn moves_in_flight() -> &'static InFlight {
    static IN_FLIGHT: std::sync::OnceLock<InFlight> = std::sync::OnceLock::new();
    IN_FLIGHT.get_or_init(Default::default)
}

/// Whether a move of `session_id` is running on this store (review
/// w91-2): a prompt typed into the source during the carry forks it, so
/// the deferred queue holds its prompts until the move ends (they are
/// re-pointed at finalise).
pub fn move_in_flight(store: &Mutex<Store>, session_id: i64) -> bool {
    let key = (store as *const Mutex<Store> as usize, session_id);
    moves_in_flight()
        .lock()
        .map(|set| set.contains(&key))
        .unwrap_or(false)
}

/// RAII claim on one session's move; released on drop (every exit path).
pub struct MoveClaim((usize, i64));

impl MoveClaim {
    /// `E_INVALID_STATE` when a move of `session_id` is already running
    /// (the UI and an MCP caller racing would otherwise both start one).
    pub fn acquire(store: &Mutex<Store>, session_id: i64) -> Result<Self, IpcError> {
        let key = (store as *const Mutex<Store> as usize, session_id);
        let mut set = moves_in_flight().lock().map_err(|_| IpcError::lock())?;
        if !set.insert(key) {
            return Err(IpcError::new(
                codes::E_INVALID_STATE,
                format!("a move of session {session_id} is already in progress"),
            ));
        }
        Ok(MoveClaim(key))
    }
}

impl Drop for MoveClaim {
    fn drop(&mut self) {
        if let Ok(mut set) = moves_in_flight().lock() {
            set.remove(&self.0);
        }
    }
}

/// Read at most `limit` bytes of the transcript.
pub fn read_script(path: &str, limit: u64) -> String {
    format!(
        "# cf-move:read\nprintf '\\n{}\\n'\nhead -c {limit} -- {}\n",
        carry::OUT_MARKER,
        quote(path)
    )
}

/// Best-effort: refresh `origin/<branch>` in the target's main checkout so a
/// branch pushed after the host's last fetch is found by the create-only
/// workspace step.
pub fn prefetch_script(project_root: &str, branch: &str) -> String {
    format!(
        r#"# cf-move:prefetch
r={r}
br={br}
if [ -d "$r" ]; then git -C "$r" fetch -q origin "+refs/heads/$br:refs/remotes/origin/$br" >/dev/null 2>&1; fi
exit 0
"#,
        r = quote(project_root),
        br = quote(branch),
    )
}

/// In the target worktree: fast-forward to the source HEAD when behind
/// (refuse a divergence), then resolve the physical cwd, create the Claude
/// project dir and print `<head>\t<encoded dir>\t<transcript path>\t<existing
/// size or -1>`. A target that is merely BEHIND but has uncommitted changes
/// is not diverged — most often it is the copy this session left behind when
/// it moved away from that host — so it gets the apply's own
/// [`carry::TARGET_DIRTY`] sentinel and its truthful message, not
/// "reconcile the branch".
///
/// The project dir is under `~/.claude/projects`, unless the session resumes
/// under a login `profile` that has a `~/.claude-profiles/<name>/projects`:
/// Claude run with that `CLAUDE_CONFIG_DIR` reads its transcripts there, so
/// a copy left in `~/.claude/projects` would not be found by `--resume`
/// when that is a directory of its own or a link to somewhere else (review
/// w04-5). Through the usual link back to `~/.claude/projects` it is the
/// same file under another name. A profile name that fails
/// [`crate::validate::claude_profile`] is ignored.
pub fn target_prep_script(
    cwd: &str,
    want_head: &str,
    branch: &str,
    claude_id: &str,
    profile: Option<&str>,
) -> String {
    let profile = profile.filter(|p| crate::validate::claude_profile(p).is_ok());
    format!(
        r#"# cf-move:prep
set +e
cwd={cwd}
want={want}
br={br}
id={id}
prof={prof}
cd -- "$cwd" 2>/dev/null || {{ printf '{NO_CWD}\n' >&2; exit 3; }}
git fetch -q origin "+refs/heads/$br:refs/remotes/origin/$br" >/dev/null 2>&1
h=$(git rev-parse HEAD 2>/dev/null)
if [ "$h" != "$want" ]; then
  if git merge-base --is-ancestor "$want" HEAD 2>/dev/null; then :
  elif git merge-base --is-ancestor HEAD "$want" 2>/dev/null; then
    if [ -n "$(git {status} 2>/dev/null)" ]; then printf '{TARGET_DIRTY}\n' >&2; exit 9; fi
    git merge -q --ff-only "$want" >/dev/null 2>&1 || {{ printf '{DIVERGED} %s\n' "$h" >&2; exit 6; }}
  else
    printf '{DIVERGED} %s\n' "$h" >&2; exit 6
  fi
fi
h=$(git rev-parse HEAD 2>/dev/null)
p=$(pwd -P)
enc=$(printf '%s' "$p" | sed 's/[^A-Za-z0-9]/-/g')
root="$HOME/.claude/projects"
pr="$HOME/.claude-profiles/$prof/projects"
if [ -n "$prof" ] && [ -d "$pr" ]; then root="$pr"; fi
d="$root/$enc"
mkdir -p -- "$d" || exit 7
f="$d/$id.jsonl"
if [ -f "$f" ]; then n=$(wc -c < "$f" | tr -d ' '); else n=-1; fi
printf '\n{OUT_MARKER}\n'
printf '%s\t%s\t%s\t%s\n' "$h" "$enc" "$f" "$n"
"#,
        cwd = quote(cwd),
        want = quote(want_head),
        br = quote(branch),
        id = quote(claude_id),
        prof = quote(profile.unwrap_or("")),
        status = carry::STATUS_PORCELAIN,
        TARGET_DIRTY = carry::TARGET_DIRTY,
        OUT_MARKER = carry::OUT_MARKER,
    )
}

/// Size of the target transcript, or -1.
pub fn size_script(path: &str) -> String {
    format!(
        "# cf-move:size\nf={}\nprintf '\\n{}\\n'\nif [ -f \"$f\" ]; then wc -c < \"$f\" | tr -d ' '; else echo -1; fi\n",
        quote(path),
        carry::OUT_MARKER,
    )
}

// ── transport ───────────────────────────────────────────────────────────────

/// Run `script` via `bash -lc` on `host` (a local spawn for `local`).
async fn sh(
    ssh: &dyn SshExec,
    host: &str,
    script: &str,
    timeout: Duration,
) -> Result<std::process::Output, IpcError> {
    crate::ssh::run_shell(ssh, host, script, timeout).await
}

/// Run a carry script with the long wall clock.
async fn sh_long(
    ssh: &dyn SshExec,
    host: &str,
    script: &str,
) -> Result<std::process::Output, IpcError> {
    crate::ssh::run_shell_bounded(ssh, host, script, GIT_TIMEOUT, CARRY_TIMEOUT).await
}

fn stderr_of(out: &std::process::Output) -> String {
    String::from_utf8_lossy(&out.stderr).trim().to_string()
}

/// A private temp file removed on drop (the transcript is conversation
/// content: mode 0600, never left behind). Its name is unique per process
/// and per call: the pid, a process-wide counter and the clock. The counter
/// alone keeps concurrent calls apart. The clock is only microsecond-granular
/// on macOS, so two calls in the same tick used to collide on `create_new`
/// with `File exists (os error 17)`. On Windows the mode is not set: the
/// file lives in the per-user `%LOCALAPPDATA%\Temp`, whose ACL already keeps
/// other users out.
struct TempFile(std::path::PathBuf);

impl TempFile {
    /// An empty private file plus its open handle, for a payload written in
    /// pieces (see [`download`]).
    fn create(ext: &str) -> Result<(Self, std::fs::File), IpcError> {
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt;
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "claude-fleet-move-{}-{seq}-{nanos}.{ext}",
            std::process::id()
        ));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(0o600);
        let f = opts.open(&path)?;
        Ok((TempFile(path), f))
    }

    fn write(bytes: &[u8]) -> Result<Self, IpcError> {
        use std::io::Write;
        let (guard, mut f) = Self::create("jsonl")?;
        f.write_all(bytes)?;
        f.sync_all()?;
        Ok(guard)
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
mod temp_file_tests {
    use super::TempFile;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    /// Writes started at once never collide on the name (the macOS clock is
    /// only microsecond-granular): each gets its own path, holds its own
    /// bytes, is private (0600 on Unix), and is removed on drop.
    #[test]
    fn concurrent_writes_get_unique_private_files_removed_on_drop() {
        const N: usize = 32;
        let files: Vec<TempFile> = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..N)
                .map(|i| {
                    scope.spawn(move || {
                        TempFile::write(format!("transcript {i}").as_bytes())
                            .expect("a concurrent write must not collide")
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let paths: std::collections::HashSet<_> = files.iter().map(|f| f.0.clone()).collect();
        assert_eq!(paths.len(), N, "every write got its own path");
        // Joined in spawn order, so `files[i]` is the file thread `i` wrote:
        // asserting the exact body catches content crossing between them.
        for (i, f) in files.iter().enumerate() {
            #[cfg(unix)]
            {
                let mode = std::fs::metadata(&f.0).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600, "{}", f.0.display());
            }
            let body = std::fs::read_to_string(&f.0).unwrap();
            assert_eq!(body, format!("transcript {i}"), "{}", f.0.display());
        }
        drop(files);
        assert!(
            paths.iter().all(|p| !p.exists()),
            "every temp file is removed on drop"
        );
    }
}

/// Write the transcript to `path` on `host`.
async fn put(ssh: &dyn SshExec, host: &str, path: &str, bytes: &[u8]) -> Result<(), IpcError> {
    if host == LOCAL {
        crate::service::hub::ensure_local_allowed(host)?;
        return tokio::fs::write(path, bytes)
            .await
            .map_err(|e| IpcError::new(codes::E_UPLOAD, format!("write {path}: {e}")));
    }
    let tmp = TempFile::write(bytes)?;
    ssh.upload_file(host, &tmp.0, path, COPY_TIMEOUT).await
}

/// Pull `bytes` of `remote_path` on `host` into a private temp file, one
/// [`carry::CHUNK_BYTES`] at a time, so a payload is never held in memory.
/// Each chunk is read through [`carry::payload`]: a login-shell banner on
/// stdout is not part of the file.
async fn download(
    ssh: &dyn SshExec,
    host: &str,
    remote_path: &str,
    bytes: u64,
    ext: &str,
) -> Result<TempFile, IpcError> {
    download_chunked(ssh, host, remote_path, bytes, ext, carry::CHUNK_BYTES).await
}

/// [`download`] with the chunk size as a parameter, so the loop itself can be
/// tested against a payload that does not have to be megabytes long.
async fn download_chunked(
    ssh: &dyn SshExec,
    host: &str,
    remote_path: &str,
    bytes: u64,
    ext: &str,
    chunk_bytes: u64,
) -> Result<TempFile, IpcError> {
    use std::io::Write;
    let (guard, mut f) = TempFile::create(ext)?;
    let mut got = 0u64;
    while got < bytes {
        let want = chunk_bytes.min(bytes - got);
        let out = sh(
            ssh,
            host,
            &carry::chunk_script(remote_path, got, want),
            COPY_TIMEOUT,
        )
        .await?;
        let chunk = carry::payload(&out.stdout).unwrap_or_default();
        if !out.status.success() || chunk.is_empty() {
            return Err(carry_err(
                "download",
                &format!("reading {remote_path} on {host} stopped at {got} of {bytes} bytes"),
                &stderr_of(&out),
            ));
        }
        f.write_all(chunk)?;
        got += chunk.len() as u64;
    }
    f.sync_all()?;
    if got != bytes {
        return Err(carry_err(
            "download",
            &format!("{remote_path} on {host} gave {got} bytes, expected {bytes}"),
            "",
        ));
    }
    Ok(guard)
}

/// Put a local file at `path` on `host` (a plain copy when `host` is local).
async fn put_file(
    ssh: &dyn SshExec,
    host: &str,
    local: &std::path::Path,
    path: &str,
) -> Result<(), IpcError> {
    if host == LOCAL {
        crate::service::hub::ensure_local_allowed(host)?;
        return tokio::fs::copy(local, path)
            .await
            .map(|_| ())
            .map_err(|e| IpcError::new(codes::E_UPLOAD, format!("write {path}: {e}")));
    }
    ssh.upload_file(host, local, path, COPY_TIMEOUT).await
}

/// What the end-of-move cleanup must undo; filled in as the carry progresses.
#[derive(Default)]
struct CarryCleanup {
    id: String,
    /// (host, source worktree)
    source: Option<(String, String)>,
    /// (host, target project root)
    target: Option<(String, String)>,
}

impl CarryCleanup {
    /// Best effort on both hosts: a failure here never changes the move's
    /// result.
    async fn run(&self, ssh: &dyn SshExec) {
        for (host, dir) in self.source.iter().chain(self.target.iter()) {
            if let Err(e) = sh(
                ssh,
                host,
                &carry::cleanup_script(dir, &self.id),
                GIT_TIMEOUT,
            )
            .await
            {
                tracing::warn!(host = %host, error = %e.message, "[move_session] carry cleanup failed");
            }
        }
    }
}

type Ignored = (Vec<carry::IgnoredEntry>, Vec<carry::LeftBehind>);

/// List, select, pack, relay and extract the small git-ignored files. `Err`
/// carries what was left behind plus the reason, for a report warning.
#[allow(clippy::too_many_arguments)]
async fn carry_ignored(
    ssh: &dyn SshExec,
    src: &str,
    target: &str,
    worktree: &str,
    cwd: &str,
    target_dir: &str,
    id: &str,
    snap: &Snapshot,
) -> Result<Ignored, (Vec<carry::LeftBehind>, String)> {
    let fail = |left: &[carry::LeftBehind], why: String| (left.to_vec(), why);
    let out = sh(
        ssh,
        src,
        &carry::ignored_list_script(worktree),
        COPY_TIMEOUT,
    )
    .await
    .map_err(|e| fail(&[], e.message))?;
    if !out.status.success() {
        return Err(fail(
            &[],
            format!("listing on {src} failed: {}", stderr_of(&out)),
        ));
    }
    let sel = carry::select_ignored(
        carry::parse_ignored_list(&out.stdout),
        snap.ignored_entry_kb,
        snap.ignored_total_kb,
    );
    if sel.carry.is_empty() {
        return Ok((Vec::new(), sel.left));
    }
    let paths: Vec<String> = sel.carry.iter().map(|e| e.path.clone()).collect();
    let out = sh(
        ssh,
        src,
        &carry::ignored_pack_script(worktree, id, &paths),
        COPY_TIMEOUT,
    )
    .await
    .map_err(|e| fail(&sel.left, e.message))?;
    if !out.status.success() {
        return Err(fail(
            &sel.left,
            format!("packing on {src} failed: {}", stderr_of(&out)),
        ));
    }
    let (bytes, archive) = carry::parse_pack(&String::from_utf8_lossy(&out.stdout))
        .map_err(|e| fail(&sel.left, e.message))?;
    let local = download(ssh, src, &archive, bytes, "tgz")
        .await
        .map_err(|e| fail(&sel.left, e.message))?;
    let target_archive = format!("{target_dir}/ignored.tgz");
    put_file(ssh, target, &local.0, &target_archive)
        .await
        .map_err(|e| fail(&sel.left, e.message))?;
    let out = sh(
        ssh,
        target,
        &carry::ignored_extract_script(cwd, &target_archive),
        COPY_TIMEOUT,
    )
    .await
    .map_err(|e| fail(&sel.left, e.message))?;
    if !out.status.success() {
        return Err(fail(
            &sel.left,
            format!("extracting on {target} failed: {}", stderr_of(&out)),
        ));
    }
    Ok((sel.carry, sel.left))
}

/// Pull `archive` (`bytes` long) off `src` and put it at `to` on `target`.
async fn relay(
    ssh: &dyn SshExec,
    src: &str,
    archive: &str,
    bytes: u64,
    target: &str,
    to: &str,
) -> Result<(), String> {
    let local = download(ssh, src, archive, bytes, "tgz")
        .await
        .map_err(|e| e.message)?;
    put_file(ssh, target, &local.0, to)
        .await
        .map_err(|e| e.message)
}

/// Run a script whose failure is only ever a warning: `Err(why)`.
async fn sh_soft(
    ssh: &dyn SshExec,
    host: &str,
    script: &str,
    what: &str,
) -> Result<std::process::Output, String> {
    let out = sh(ssh, host, script, COPY_TIMEOUT)
        .await
        .map_err(|e| format!("{what} on {host}: {}", e.message))?;
    if out.status.success() {
        Ok(out)
    } else {
        Err(format!("{what} on {host} failed: {}", stderr_of(&out)))
    }
}

/// List, select, pack, relay and merge the session's own Claude directory
/// (`<project dir>/<id>/`: subagent transcripts, tool results, the title).
/// Every `Err` carries the best report built so far — `left_behind` above
/// all — plus the reason, for a report warning: this half never fails a move.
#[allow(clippy::too_many_arguments)]
async fn carry_session_state(
    ssh: &dyn SshExec,
    src: &str,
    target: &str,
    src_project_dir: &str,
    tgt_project_dir: &str,
    target_dir: &str,
    id: &str,
    cap: u64,
) -> Result<carry::SessionStateReport, (carry::SessionStateReport, String)> {
    let so_far = |left: &[carry::LeftBehind]| carry::SessionStateReport {
        left_behind: left.to_vec(),
        ..Default::default()
    };
    // The listing streams, so its own `find` can fail once records are
    // already flowing (see `session_list_script`): a non-zero exit means the
    // listing is not to be trusted, whatever reached stdout before it.
    let out = sh_soft(
        ssh,
        src,
        &claude_state::session_list_script(src_project_dir, id),
        "listing the session directory",
    )
    .await
    .map_err(|why| (so_far(&[]), why))?;
    // An exit-0 reply without the marker is NOT "no session directory": the
    // script prints the marker on every successful path, including the one
    // where `<id>/` does not exist, so a missing marker means something
    // swallowed the output and the listing cannot be trusted. Warn instead
    // of silently carrying nothing.
    if carry::payload(&out.stdout).is_none() {
        return Err((so_far(&[]), format!("the listing on {src} said nothing")));
    }
    let listed = claude_state::parse_file_list(&out.stdout);
    if listed.is_empty() {
        // No such directory, or an empty one: nothing to do, nothing to say.
        return Ok(carry::SessionStateReport::default());
    }
    let sel = claude_state::select_session_files(listed, cap);
    if let Some(why) = sel.skip {
        return Err((so_far(&sel.left), why));
    }
    if sel.carry.is_empty() {
        return Ok(so_far(&sel.left));
    }
    let out = sh_soft(
        ssh,
        src,
        &claude_state::session_pack_script(src_project_dir, id, &sel.exclude),
        "packing the session directory",
    )
    .await
    .map_err(|why| (so_far(&sel.left), why))?;
    let (bytes, archive) = carry::parse_pack(&String::from_utf8_lossy(&out.stdout))
        .map_err(|e| (so_far(&sel.left), e.message))?;
    // The orchestrator does not take the source's word for the size of what
    // it is about to relay — the same rule the bundle follows. The cap
    // bounds the CONTENT, so the archive may exceed it only by tar's own
    // overhead; anything more and nothing is downloaded.
    let allowed = cap.saturating_add(claude_state::PACK_OVERHEAD_ALLOWANCE_BYTES);
    if bytes > allowed {
        return Err((
            so_far(&sel.left),
            format!(
                "{src} announced a {bytes}-byte archive, over the {allowed}-byte bound; nothing was relayed"
            ),
        ));
    }
    let staged = format!("{target_dir}/state.tgz");
    relay(ssh, src, &archive, bytes, target, &staged)
        .await
        .map_err(|why| (so_far(&sel.left), why))?;
    let out = sh_soft(
        ssh,
        target,
        &claude_state::session_merge_script(tgt_project_dir, id, &staged),
        "merging the session directory",
    )
    .await
    .map_err(|why| (so_far(&sel.left), why))?;
    let merged =
        claude_state::parse_merge(&String::from_utf8_lossy(&out.stdout)).ok_or_else(|| {
            (
                so_far(&sel.left),
                format!("the merge on {target} said nothing"),
            )
        })?;
    // What the policy SELECTED, what the pack actually archived and what the
    // merge reports are three different sets: the pack takes the whole
    // `./<id>` minus the excludes, the merge refuses names outside the safe
    // charset, a file can vanish between the two, an `[!/]` exclude built
    // for one odd name can collaterally match a safe sibling, and an archive
    // without `./<id>` makes the merge's `cd` fail and report nothing at
    // all. Reconcile at the point of effect: every selected path must come
    // back accounted for, or the half warns — with whatever DID land still
    // in the report.
    let missing: Vec<String> = {
        let accounted: std::collections::HashSet<&str> = merged
            .carried
            .iter()
            .map(|e| e.path.as_str())
            .chain(merged.kept.iter().map(String::as_str))
            .chain(merged.failed.iter().map(String::as_str))
            .collect();
        sel.carry
            .iter()
            .map(|e| e.path.as_str())
            .filter(|p| !accounted.contains(p))
            .map(str::to_string)
            .collect()
    };
    let failed = merged.failed;
    let report = carry::SessionStateReport {
        carried: merged.carried,
        kept_target: merged.kept,
        left_behind: sel.left,
    };
    if !missing.is_empty() {
        let first: Vec<&str> = missing.iter().take(3).map(String::as_str).collect();
        let why = format!(
            "{} selected file(s) were not accounted for by the merge on {target}: {}",
            missing.len(),
            first.join(", ")
        );
        return Err((report, why));
    }
    if !failed.is_empty() {
        let first: Vec<&str> = failed.iter().take(3).map(String::as_str).collect();
        let why = format!(
            "{} file(s) could not be placed on {target}: {}",
            failed.len(),
            first.join(", ")
        );
        return Err((report, why));
    }
    Ok(report)
}

/// List both sides' memory, decide what the target lacks, carry it and merge
/// the index lines that describe it. Like [`carry_session_state`], every
/// `Err` carries the report built so far: this half never fails a move
/// either, and files already extracted on the target stay reported as
/// carried even when the index step goes on to fail.
#[allow(clippy::too_many_arguments)]
async fn carry_memory(
    ssh: &dyn SshExec,
    src: &str,
    target: &str,
    src_worktree: &str,
    tgt_project_root: &str,
    target_dir: &str,
    id: &str,
    // The `projects` directory each side's login reads, when it is a login
    // profile's own and not `~/.claude/projects` (reviews w04-4, w11-5).
    roots: (Option<&str>, Option<&str>),
) -> Result<carry::MemoryReport, (carry::MemoryReport, String)> {
    let nothing = carry::MemoryReport::default;
    // The source is keyed by the worktree's repo root, with the worktree
    // itself as the fallback; the target by its project root.
    let out = sh_soft(
        ssh,
        src,
        &claude_state::memory_list_script(src_worktree, Some(src_worktree), roots.0),
        "listing the memory",
    )
    .await
    .map_err(|why| (nothing(), why))?;
    let source = claude_state::parse_memory_list(&out.stdout).ok_or_else(|| {
        (
            nothing(),
            format!("the memory listing on {src} was unreadable"),
        )
    })?;
    if !source.exists || source.files.is_empty() {
        return Ok(nothing());
    }
    let out = sh_soft(
        ssh,
        target,
        &claude_state::memory_list_script(tgt_project_root, None, roots.1),
        "listing the memory",
    )
    .await
    .map_err(|why| (nothing(), why))?;
    let tgt = claude_state::parse_memory_list(&out.stdout).ok_or_else(|| {
        (
            nothing(),
            format!("the memory listing on {target} was unreadable"),
        )
    })?;
    let decided = claude_state::decide_memory(&source.files, &tgt.files);
    let mut report = carry::MemoryReport {
        kept_target: decided.kept_target,
        identical: decided.identical,
        left_behind: decided.left,
        ..Default::default()
    };
    if decided.carry.is_empty() {
        return Ok(report);
    }
    let names: Vec<String> = decided.carry.iter().map(|e| e.path.clone()).collect();
    let out = sh_soft(
        ssh,
        src,
        &carry::pack_script(&source.dir, id, claude_state::MEMORY_ARCHIVE, &names),
        "packing the memory",
    )
    .await
    .map_err(|why| (report.clone(), why))?;
    let (bytes, archive) = carry::parse_pack(&String::from_utf8_lossy(&out.stdout))
        .map_err(|e| (report.clone(), e.message))?;
    // As in the session half: the announced size is re-checked here, before
    // a byte is downloaded. The content is bounded by
    // `MEMORY_TOTAL_MAX_BYTES`, so only tar's overhead may exceed it.
    let allowed = claude_state::MEMORY_TOTAL_MAX_BYTES
        .saturating_add(claude_state::PACK_OVERHEAD_ALLOWANCE_BYTES);
    if bytes > allowed {
        return Err((
            report.clone(),
            format!(
                "{src} announced a {bytes}-byte archive, over the {allowed}-byte bound; nothing was relayed"
            ),
        ));
    }
    let staged = format!("{target_dir}/{}", claude_state::MEMORY_ARCHIVE);
    relay(ssh, src, &archive, bytes, target, &staged)
        .await
        .map_err(|why| (report.clone(), why))?;
    sh_soft(
        ssh,
        target,
        &claude_state::memory_extract_script(&tgt.dir, &staged),
        "extracting the memory",
    )
    .await
    .map_err(|why| (report.clone(), why))?;
    // The files are on the target from here on: whatever the index does, they
    // travelled.
    report.carried = decided.carry;

    let index = |out: &std::process::Output, host: &str| -> Result<Option<String>, String> {
        match claude_state::parse_index(&String::from_utf8_lossy(&out.stdout)) {
            None => Err(format!(
                "the files travelled, but the index on {host} was unreadable and was left alone"
            )),
            Some(Some(text)) if text.len() as u64 > claude_state::INDEX_READ_MAX_BYTES => {
                Err(format!(
                    "the files travelled, but the index on {host} is over {} KiB and was left alone",
                    claude_state::INDEX_READ_MAX_BYTES / 1024
                ))
            }
            Some(text) => Ok(text),
        }
    };
    let out = sh_soft(
        ssh,
        src,
        &claude_state::memory_read_index_script(&source.dir),
        "reading the index",
    )
    .await
    .map_err(|why| (report.clone(), why))?;
    let Some(source_index) = index(&out, src).map_err(|why| (report.clone(), why))? else {
        // No index on the source: the files travel without one.
        return Ok(report);
    };
    let out = sh_soft(
        ssh,
        target,
        &claude_state::memory_read_index_script(&tgt.dir),
        "reading the index",
    )
    .await
    .map_err(|why| (report.clone(), why))?;
    let target_index = index(&out, target).map_err(|why| (report.clone(), why))?;
    let merged = claude_state::merge_index(&source_index, target_index.as_deref(), &names);
    if merged.lines == 0 {
        return Ok(report);
    }
    sh_soft(
        ssh,
        target,
        &claude_state::memory_append_index_script(&tgt.dir, &merged.append),
        "appending to the index",
    )
    .await
    .map_err(|why| (report.clone(), why))?;
    report.index_lines_added = merged.lines;
    Ok(report)
}

// ── the move ────────────────────────────────────────────────────────────────

/// Everything the move reads from the store, taken under one lock.
pub(super) struct Snapshot {
    pub(super) row: SessionRow,
    pub(super) claude_id: String,
    /// The source's `claude --model` / `--effort`, relaunched on the target
    /// and stored on its row.
    pub(super) launch: crate::tmux::ClaudeLaunch,
    pub(super) branch: String,
    pub(super) project_id: i64,
    pub(super) worktree_id: i64,
    pub(super) worktree_name: String,
    pub(super) worktree_path: Option<String>,
    pub(super) owner: String,
    pub(super) repo: String,
    pub(super) project_base: Option<String>,
    pub(super) stored_transcript: Option<String>,
    pub(super) cap: u64,
    pub(super) bundle_cap: u64,
    pub(super) ignored_entry_kb: u64,
    pub(super) ignored_total_kb: u64,
    pub(super) session_state_cap: u64,
    pub(super) target_projects_root: String,
    pub(super) layout: crate::projects::Layout,
    pub(super) target_taken: Vec<String>,
    /// `(project root, worktree dir)` by the local projects root and layout:
    /// the fallback when a `local` target has no project / worktree row path.
    pub(super) local_layout_paths: (String, String),
}

/// The account the login `profile` on `host` is signed in to, if known.
pub(crate) fn login_account_on<'a>(
    host: &'a crate::store::HostRow,
    profile: Option<&str>,
) -> Option<&'a str> {
    match profile {
        None => host.account_uuid.as_deref(),
        Some(p) => host
            .claude_profiles
            .iter()
            .flatten()
            .find(|x| x.name == p)
            .and_then(|x| x.account_uuid.as_deref()),
    }
}

/// PURE: the login on `target` a moved session runs under (review w02-5):
/// the same name when it is signed in to the same `account` there; else
/// the target's signed-in login on that account (its own first); else the
/// name it had, when the target has a signed-in login of that name. A login
/// `may` refuses (the project forbids its account, its daily limit is
/// spent: `service::run_login`) is passed over at every step. `None` when
/// no login fits: the caller picks the best signed-in, allowed login on the
/// target ([`target_login_in`]), or refuses, rather than an empty profile
/// that asks for `/login` or a login on a forbidden account.
pub(crate) fn target_login(
    target: &crate::store::HostRow,
    profile: Option<&str>,
    account: &str,
    may: impl Fn(Option<&str>) -> bool,
) -> Option<Option<String>> {
    let usable =
        |p: Option<&str>| !crate::service::login_health::is_signed_out(target, p) && may(p);
    if login_account_on(target, profile) == Some(account) && usable(profile) {
        return Some(profile.map(str::to_string));
    }
    let own = std::iter::once(None);
    let profiles = target
        .claude_profiles
        .iter()
        .flatten()
        .map(|x| Some(x.name.as_str()));
    if let Some(p) = own
        .chain(profiles)
        .find(|p| login_account_on(target, *p) == Some(account) && usable(*p))
    {
        return Some(p.map(str::to_string));
    }
    if login_account_on(target, profile).is_some() && usable(profile) {
        return Some(profile.map(str::to_string));
    }
    None
}

/// PURE: [`target_login`] with the logins `conflicted` names (a login
/// conflict, `service::login_conflicts::Flagged`) passed over first, and
/// taken only when no other login fits (review w09-9).
pub(crate) fn target_login_ranked(
    target: &crate::store::HostRow,
    profile: Option<&str>,
    account: &str,
    may: impl Fn(Option<&str>) -> bool,
    conflicted: impl Fn(Option<&str>) -> bool,
) -> Option<Option<String>> {
    target_login(target, profile, account, |p| may(p) && !conflicted(p))
        .or_else(|| target_login(target, profile, account, &may))
}

/// The login a session in `project_id` that runs under `profile` on
/// `account` (when known) resumes under on `target`, held to the account
/// rules (`service::run_login`): [`target_login`]'s chain with every login
/// the project forbids, whose daily limit is spent or that is signed out
/// passed over; else the target's own login, or the signed-in, allowed
/// login there with the most headroom
/// (`account_limits::login_with_headroom_for`). `Err` (`E_ACCOUNT_FORBIDDEN`
/// with `suggested_profile`, `E_ACCOUNT_LIMIT`, or the signed-out reason)
/// when none may take it, before anything is carried.
///
/// A session whose own account its project forbids, and which a login on
/// the target would carry there, is refused rather than re-billed on
/// another account (accounts review finding 3).
pub(crate) fn target_login_in(
    s: &Store,
    project_id: i64,
    target: &str,
    profile: Option<&str>,
    account: Option<&str>,
    now: i64,
) -> Result<Option<String>, IpcError> {
    use crate::service::run_login;
    let Some(dst) = s.get_host_row(target)? else {
        return Ok(profile.map(str::to_string));
    };
    let Some(account) = account else {
        // The session's account is unknown: it keeps its login name, held to
        // the rules like any start, when the target has that login. A name
        // the target does not have would be created empty and open at
        // `/login` (review w06-6): the move takes the target's own choice.
        if let Some(p) = profile.map(str::trim).filter(|p| !p.is_empty()) {
            if !crate::service::account_limits::login_listed_on(s, target, p, now)? {
                return run_login::choose(s, Some(project_id), target, None, now);
            }
        }
        run_login::refuse(s, Some(project_id), target, profile, now)?;
        return Ok(profile.map(str::to_string));
    };
    // The account travels and is forbidden: refused, not re-billed.
    let forbidden =
        crate::service::project_accounts::forbidden_accounts_on(s, Some(project_id), target)?;
    if forbidden.iter().any(|a| a == account) {
        let carries = |p: Option<&str>| login_account_on(&dst, p) == Some(account);
        if let Some(carried) = target_login(&dst, profile, account, carries) {
            crate::service::project_accounts::refuse_forbidden(
                s,
                Some(project_id),
                target,
                carried.as_deref(),
                now,
            )?;
        }
    }
    // Every login on the target, and whether it may take the work.
    let mut allowed: Vec<(Option<String>, bool)> = Vec::new();
    let names = std::iter::once(None).chain(
        dst.claude_profiles
            .iter()
            .flatten()
            .map(|x| Some(x.name.clone())),
    );
    for login in names.chain(std::iter::once(profile.map(str::to_string))) {
        if allowed.iter().any(|(l, _)| *l == login) {
            continue;
        }
        let ok = run_login::stop(s, Some(project_id), target, login.as_deref(), now)?.is_none();
        allowed.push((login, ok));
    }
    let may = |p: Option<&str>| allowed.iter().any(|(l, ok)| *ok && l.as_deref() == p);
    let flagged = crate::service::login_conflicts::Flagged::in_store(s);
    match target_login_ranked(&dst, profile, account, may, |p| flagged.has(target, p)) {
        Some(login) => Ok(login),
        None => run_login::choose(s, Some(project_id), target, None, now),
    }
}

fn snapshot(s: &Store, args: &MoveSessionArgs) -> Result<Snapshot, IpcError> {
    let row = s
        .get_session_by_id(args.session_id)?
        .ok_or_else(|| IpcError::new(codes::E_NOTFOUND, "session not found"))?;
    let target = args.target_host_alias.as_str();
    if row.host_alias == target {
        return Err(IpcError::new(
            codes::E_INVALID,
            format!("session {} already runs on {target}", row.id),
        ));
    }
    if row.kind != "work" {
        return Err(IpcError::new(
            codes::E_INVALID_STATE,
            format!(
                "only work sessions can move (this one is {:?}); a shell or background session has no conversation to carry",
                row.kind
            ),
        ));
    }
    // A move carries Claude Code's conversation state (`claude_state`);
    // another agent's would be left behind on the source host.
    if row.agent != crate::store::AGENT_CLAUDE {
        return Err(IpcError::new(
            codes::E_UNSUPPORTED,
            format!(
                "only Claude Code sessions can move; this one runs {}",
                row.agent
            ),
        ));
    }
    let claude_id = row
        .claude_session_id
        .clone()
        .filter(|id| crate::validate::claude_session_id(id).is_ok())
        .ok_or_else(|| {
            IpcError::new(
                codes::E_INVALID_STATE,
                "the session has no Claude session id to resume on the target",
            )
        })?;
    let project_id = row.project_id.ok_or_else(|| {
        IpcError::new(
            codes::E_NOREPO,
            "the session has no project; nothing to move",
        )
    })?;
    let worktree_id = row.worktree_id.ok_or_else(|| {
        IpcError::new(
            codes::E_NO_WORKTREE,
            "the session has no worktree; only worktree sessions can move",
        )
    })?;
    let wt = s
        .get_worktree_row(worktree_id)?
        .ok_or_else(|| IpcError::new(codes::E_NO_WORKTREE, "the session's worktree row is gone"))?;
    if wt.name == "main" {
        return Err(IpcError::new(
            codes::E_NO_WORKTREE,
            "the session runs in the main checkout; only worktree sessions can move",
        ));
    }
    let branch = wt.branch.clone().unwrap_or_else(|| wt.name.clone());
    crate::validate::git_ref(&branch)?;
    crate::validate::path_component("worktree name", &wt.name)?;

    for (alias, role) in [(row.host_alias.as_str(), "source"), (target, "target")] {
        let host = s.get_host_row(alias)?.ok_or_else(|| {
            IpcError::new(codes::E_NOTFOUND, format!("{role} host {alias} not found"))
        })?;
        if !host.reachable {
            return Err(IpcError::new(
                codes::E_HOST_OFFLINE,
                format!("{role} host {alias} is not reachable"),
            ));
        }
        if role == "target" && !host.provisioned && alias != LOCAL {
            return Err(IpcError::new(
                codes::E_INVALID_STATE,
                format!("target host {alias} is not provisioned; run provision_hosts first"),
            ));
        }
    }
    // The target must not already be running THIS conversation. After a
    // `keep_source` move both rows carry the same `claude_session_id` and the
    // same branch and worktree, so a move "back" to the host the session came
    // from would aim at that live session's own worktree: the tmux name clash
    // is stepped around by `pick_target_name`, the dirty target is adopted
    // when the content matches (or reset by `clean_target`), and the
    // transcript copy replaces the one it is writing. Two live sessions, one
    // conversation, one worktree. Refused here rather than in the UI so the
    // Tauri command, the MCP tool and the hub are all covered.
    let target_rows = s.list_sessions_for_host(target)?;
    if let Some(twin) = target_rows
        .iter()
        .find(|r| r.status == "running" && r.claude_session_id.as_deref() == Some(&*claude_id))
    {
        return Err(IpcError::new(
            codes::E_INVALID_STATE,
            format!(
                "{target} already runs this conversation ({claude_id}) as session {} ({}); moving there would point the transfer at that session's own worktree — kill or resolve it there first",
                twin.tmux_name, twin.id
            ),
        ));
    }
    if !args.keep_source {
        crate::service::sessions::guard_not_controller(
            s.get_controller()?.as_ref(),
            &row.host_alias,
            &row.tmux_name,
            false,
        )?;
    }
    let (owner, repo) = crate::service::sessions::fetch_owner_repo(s, project_id)?;
    crate::validate::path_component("owner", &owner)?;
    crate::validate::path_component("repo", &repo)?;
    let local_layout_paths = crate::service::sessions::remote_project_path(
        &crate::service::projects::local_projects_root(s).to_string_lossy(),
        crate::service::projects::layout(s),
        &owner,
        &repo,
        Some(&wt.name),
    );
    let stored_transcript = s
        .session_transcript_path(row.id)?
        .filter(|p| p.ends_with(&format!("/{claude_id}.jsonl")));
    let cap = max_transcript_bytes(Some(&crate::service::settings::get_string(
        s,
        SETTING_MAX_TRANSCRIPT_MB,
    )));
    let setting = |key: &str, default: u64| {
        crate::service::settings::get_string(s, key)
            .parse::<u64>()
            .ok()
            .filter(|n| *n > 0)
            .unwrap_or(default)
    };
    let bundle_cap = setting(carry::SETTING_MAX_BUNDLE_MB, carry::DEFAULT_MAX_BUNDLE_MB)
        .saturating_mul(1024 * 1024);
    let ignored_entry_kb = setting(
        carry::SETTING_IGNORED_ENTRY_KB,
        carry::DEFAULT_IGNORED_ENTRY_KB,
    );
    let ignored_total_kb = setting(
        carry::SETTING_IGNORED_TOTAL_MB,
        carry::DEFAULT_IGNORED_TOTAL_MB,
    )
    .saturating_mul(1024);
    let session_state_cap = setting(
        claude_state::SETTING_MAX_SESSION_STATE_MB,
        claude_state::DEFAULT_MAX_SESSION_STATE_MB,
    )
    .saturating_mul(1024 * 1024);
    let target_taken = target_rows.into_iter().map(|r| r.tmux_name).collect();
    let mut launch = crate::service::sessions::stored_launch(s, row.id)?;
    // The login travels by ACCOUNT, not by name (review w02-5): a profile
    // name the target has on another account, or not at all, would bill
    // another account or open `/login` there.
    // Nor does it land on a login the account rules keep off the project
    // (`service::run_login`): refused here, in the snapshot, so the dry run
    // refuses too and a refused move has touched neither host, and again
    // when a deferred move runs.
    let account = row.account_uuid.clone().or_else(|| {
        s.get_host_row(&row.host_alias)
            .ok()
            .flatten()
            .and_then(|src| login_account_on(&src, launch.profile.as_deref()).map(str::to_string))
    });
    launch.profile = target_login_in(
        s,
        project_id,
        target,
        launch.profile.as_deref(),
        account.as_deref(),
        crate::store::now_unix(),
    )?;
    Ok(Snapshot {
        launch,
        claude_id,
        branch,
        project_id,
        worktree_id,
        worktree_name: wt.name,
        // Only a `local` row's path is a local path: a remote row holds the
        // path its host's EnterWorktree hook reported (migration 024), which
        // a move to `local` must not reuse as its cwd (r18-M2).
        worktree_path: (wt.host_alias == LOCAL).then(|| wt.path.clone()),
        owner,
        repo,
        project_base: s.project_base_path(project_id)?,
        stored_transcript,
        cap,
        bundle_cap,
        ignored_entry_kb,
        ignored_total_kb,
        session_state_cap,
        target_projects_root: crate::service::projects::project_base_for(s, target),
        layout: crate::service::projects::layout(s),
        target_taken,
        local_layout_paths,
        row,
    })
}

fn too_large(bytes: u64, cap: u64) -> IpcError {
    IpcError::new(
        codes::E_MOVE_TOO_LARGE,
        format!(
            "the transcript is {bytes} bytes, over the {} MiB cap ({SETTING_MAX_TRANSCRIPT_MB}); raise the setting or /compact the session first",
            cap / (1024 * 1024)
        ),
    )
    .with_details(
        serde_json::json!({ "bytes": bytes, "cap_bytes": cap, "payload": "transcript" }),
    )
}

fn bundle_too_large(bytes: u64, cap: u64) -> IpcError {
    IpcError::new(
        codes::E_MOVE_TOO_LARGE,
        format!(
            "the git bundle is {bytes} bytes, over the {} MiB cap ({}); push the branch first or raise the setting",
            cap / (1024 * 1024),
            carry::SETTING_MAX_BUNDLE_MB
        ),
    )
    .with_details(serde_json::json!({ "bytes": bytes, "cap_bytes": cap, "payload": "bundle" }))
}

/// What a dirty target worktree turned out to be.
#[derive(Debug)]
enum Adopted {
    /// Already exactly the snapshot: the porcelain the verify script printed.
    Yes(String),
    /// Differs, but only in paths the snapshot itself writes: a cleanup could
    /// replace them (`clean_target`).
    Ours(carry::Leftovers),
    /// Holds at least one path this move would never write: nothing may touch
    /// it, flag or not.
    Theirs(carry::Leftovers),
    /// The check could not answer. Never widen what the move will overwrite
    /// on the strength of a broken check.
    Unknown,
}

/// Ask the target whether its dirty worktree is already the snapshot
/// (`carry::verify_replayed_script`). Called only after a `TARGET_DIRTY`
/// refusal, so its own failure simply means "still dirty, reason unknown".
async fn classify_target(
    ssh: &dyn SshExec,
    target: &str,
    cwd: &str,
    claude_id: &str,
    want_head: &str,
) -> Adopted {
    let Ok(out) = sh(
        ssh,
        target,
        &carry::verify_replayed_script(cwd, claude_id, want_head),
        GIT_TIMEOUT,
    )
    .await
    else {
        return Adopted::Unknown;
    };
    if out.status.success() {
        let stdout = String::from_utf8_lossy(&out.stdout);
        return match carry::parse_apply(&stdout) {
            Ok(p) => Adopted::Yes(p.to_string()),
            Err(_) => Adopted::Unknown,
        };
    }
    let err = String::from_utf8_lossy(&out.stderr);
    if !err.contains(carry::LEFTOVERS_DIFFER) {
        return Adopted::Unknown;
    }
    let l = carry::parse_leftovers(&err);
    if l.theirs.is_empty() && l.more_theirs == 0 {
        Adopted::Ours(l)
    } else {
        Adopted::Theirs(l)
    }
}

/// `a, b and 7 more` — the path lists in a refusal's message.
fn name_paths(paths: &[String], more: u64) -> String {
    let mut s = paths.join(", ");
    if more > 0 {
        if !s.is_empty() {
            s.push_str(" and ");
        }
        s.push_str(&format!("{more} more"));
    }
    s
}

/// The target worktree is dirty. Three refusals, because they ask three
/// different things of the user: replace the stale leftovers of an attempt
/// that did not finish (`Ours` — `clean_target` can do it), deal with the
/// target's own work (`Theirs` — only they can), or look for themselves
/// (`Unknown`, which is also what this said before slice 3d).
fn target_dirty(cwd: &str, target: &str, verdict: &Adopted) -> IpcError {
    let (kind, message) = match verdict {
        Adopted::Ours(l) => (
            "ours",
            format!(
                "move_session: {cwd} on {target} still holds work an earlier transfer attempt left behind, and it differs from what is being carried now ({}); transfer again with clean_target to replace it, or inspect it there first (the source session was not touched)",
                name_paths(&l.ours, l.more_ours)
            ),
        ),
        Adopted::Theirs(l) => (
            "theirs",
            format!(
                "move_session: the target worktree {cwd} on {target} has uncommitted work of its own ({}); the move never overwrites it and no cleanup can be safe here, so commit or discard it there before transferring (the source session was not touched)",
                name_paths(&l.theirs, l.more_theirs)
            ),
        ),
        // Unchanged from before 3d, including for `Yes` — which never reaches
        // here, but must not silently become a permissive message if it ever
        // does.
        _ => (
            "unknown",
            format!(
                "move_session: the target worktree {cwd} on {target} has uncommitted changes — its own, work carried by an earlier move attempt that did not finish, or the copy left behind when this session was moved away from this host; the move never overwrites them, so inspect them there and commit or discard them before retrying (the source session was not touched)"
            ),
        ),
    };
    let (ours, theirs, more_ours, more_theirs) = match verdict {
        Adopted::Ours(l) | Adopted::Theirs(l) => {
            (l.ours.clone(), l.theirs.clone(), l.more_ours, l.more_theirs)
        }
        _ => (Vec::new(), Vec::new(), 0, 0),
    };
    // `ours`/`theirs` are capped at `carry::LEFTOVER_CAP`; `more_ours`/
    // `more_theirs` say how many were left out, so a caller offering to
    // replace "these paths" (a destructive cleanup) can say so honestly
    // instead of silently acting on more than it showed.
    IpcError::new(codes::E_MOVE_TARGET_DIRTY, message).with_details(serde_json::json!({
        "leftovers": kind,
        "ours": ours,
        "theirs": theirs,
        "more_ours": more_ours,
        "more_theirs": more_theirs,
    }))
}

/// A carry step failed before the target started.
fn carry_err(step: &str, what: &str, stderr: &str) -> IpcError {
    carry_err_cause(step, what, stderr, None)
}

/// [`carry_err`] keeping the code of an underlying failure in
/// `details.cause_code`.
fn carry_err_cause(step: &str, what: &str, stderr: &str, cause: Option<&str>) -> IpcError {
    IpcError::new(
        codes::E_MOVE_CARRY,
        format!(
            "move_session: carrying the work failed at {step}: {what} (the source session was not touched)"
        ),
    )
    .with_details(
        serde_json::json!({ "step": step, "stderr": stderr, "cause_code": cause }),
    )
}

/// The transport itself failed on a carry step (`E_SSH`, `E_SSH_TIMEOUT`).
/// That is still a carry failure — the caller needs `details.step` and the
/// promise that the source is untouched — so the original code travels in
/// the message and in `details.cause_code`, where a timeout stays tellable
/// from a parse failure.
fn carry_transport(step: &str, e: IpcError) -> IpcError {
    carry_err_cause(
        step,
        &format!("{}: {}", e.code, e.message),
        "",
        Some(&e.code),
    )
}

/// What a partial move must leave behind so that `resolve_move` can finish or
/// undo it later — after the window is closed and the run store is gone.
/// Built once, as soon as the target session exists and the tmux name is
/// known, and passed to every `partial(…)` call site from there on.
/// `to_turn_seq` / `to_last_turn_at` start `None` and are filled in as the
/// target row itself becomes known — never guessed for a call site that
/// fails before that.
pub(super) struct PartialCtx {
    pub from_host: String,
    /// The SOURCE session's tmux name, so a later `resolve_move` can check
    /// that the row it resolves by id really is the source (multi-user M1,
    /// T9d). `sessions.id` is recycled, and the source's identity used to be
    /// `(host, reused id)` and nothing else, while the target's was held to
    /// id AND host AND tmux name — so a source ghosted and reaped between
    /// the partial and the resolution handed `Finish` a brand-new session on
    /// the same host to kill. Names are per-host unique and fleet-generated,
    /// which is what makes the reuse detectable here.
    pub from_tmux_name: String,
    pub to_host: String,
    pub to_tmux_name: String,
    pub claude_session_id: String,
    pub branch: String,
    /// What this move was asked to do with the source (`keep_source`). A
    /// recovery rebuilt from the event cannot re-derive it, and guessing
    /// `false` there means killing a source the transfer was told to keep.
    pub kept_source: bool,
    /// The source transcript as the copy was taken. `None` before the copy.
    pub source_transcript: Option<Located>,
    /// The target row's counters as the move last saw them.
    pub to_turn_seq: Option<i64>,
    pub to_last_turn_at: Option<i64>,
}

fn partial(step: &str, ctx: &PartialCtx, target_id: Option<i64>, e: &IpcError) -> IpcError {
    let target = &ctx.to_host;
    let name = &ctx.to_tmux_name;
    IpcError::new(
        codes::E_MOVE_PARTIAL,
        format!(
            "move_session stopped after the target session {name} was started on {target}: {step} failed ({}: {}). Both sessions were left as they are; the source is untouched — check the target, then kill whichever one you do not want",
            e.code, e.message
        ),
    )
    .with_details(serde_json::json!({
        "step": step,
        "target_host": ctx.to_host,
        "target_tmux_name": ctx.to_tmux_name,
        "target_session_id": target_id,
        "cause_code": e.code,
        // Everything a later `resolve_move` needs and cannot re-derive once
        // the run store is gone — see `record_partial`, which copies these
        // straight into the durable `session_move_partial` timeline event.
        "from_host": ctx.from_host,
        "from_tmux_name": ctx.from_tmux_name,
        "to_tmux_name": ctx.to_tmux_name,
        "claude_session_id": ctx.claude_session_id,
        "branch": ctx.branch,
        "kept_source": ctx.kept_source,
        "source_transcript_size": ctx.source_transcript.as_ref().map(|l| l.size),
        "source_transcript_mtime": ctx.source_transcript.as_ref().map(|l| l.mtime),
        "source_transcript_path": ctx.source_transcript.as_ref().map(|l| l.path.clone()),
        "to_turn_seq": ctx.to_turn_seq,
        "to_last_turn_at": ctx.to_last_turn_at,
    }))
}

/// Prefix a pre-target error with where it happened; the code is kept.
fn before_target(step: &str, e: IpcError) -> IpcError {
    let details = e.details.clone();
    let mut out = IpcError::new(
        &e.code,
        format!(
            "move_session: {step}: {} (the source session was not touched)",
            e.message
        ),
    );
    out.details = details;
    out
}

/// Timeline event recorded instead of [`EVENT_MOVED`] when a move stops after
/// the target started (`E_MOVE_PARTIAL`): on the source, and on the target
/// row when it was registered. Carries the failing step.
pub const EVENT_MOVE_PARTIAL: &str = "session_move_partial";

/// Run [`locate_script`] on `host` and parse it (the post-copy checks).
async fn locate_on(
    ssh: &dyn SshExec,
    host: &str,
    stored_path: Option<&str>,
    claude_id: &str,
) -> Result<Located, IpcError> {
    let out = sh(
        ssh,
        host,
        &locate_script(stored_path, claude_id),
        GIT_TIMEOUT,
    )
    .await?;
    if !out.status.success() {
        return Err(IpcError::new(
            codes::E_SHELL,
            format!(
                "re-locating the source transcript failed: {}",
                stderr_of(&out)
            ),
        ));
    }
    parse_locate(&String::from_utf8_lossy(&out.stdout))
}

/// Record [`EVENT_MOVE_PARTIAL`] for a partial move. Best effort.
///
/// This is the only durable handle a later `resolve_move` will have — the
/// run store is long gone by then — so every fact `partial(…)` put in
/// `e.details` travels through here into the event, unchanged, `null` where
/// the move never reached it.
fn record_partial(store: &Mutex<Store>, source_id: i64, to_host: &str, e: &IpcError) {
    let d = e.details.clone().unwrap_or_default();
    let target_id = d["target_session_id"].as_i64();
    let detail = serde_json::json!({
        "step": d["step"],
        "to_host": to_host,
        "from_session_id": source_id,
        "to_session_id": target_id,
        "cause_code": d["cause_code"],
        "from_host": d["from_host"],
        "from_tmux_name": d["from_tmux_name"],
        "to_tmux_name": d["to_tmux_name"],
        "claude_session_id": d["claude_session_id"],
        "branch": d["branch"],
        "kept_source": d["kept_source"],
        "source_transcript_size": d["source_transcript_size"],
        "source_transcript_mtime": d["source_transcript_mtime"],
        "source_transcript_path": d["source_transcript_path"],
        "to_turn_seq": d["to_turn_seq"],
        "to_last_turn_at": d["to_last_turn_at"],
    })
    .to_string();
    let Ok(s) = store.lock() else { return };
    for sid in std::iter::once(source_id).chain(target_id) {
        if let Err(err) = s.insert_session_event(sid, EVENT_MOVE_PARTIAL, Some(&detail)) {
            tracing::warn!(
                kind = EVENT_MOVE_PARTIAL,
                session_id = sid,
                error = %err,
                "[event] insert failed"
            );
        }
    }
}

/// [`move_session`] over any transport and hooks. A partial move
/// (`E_MOVE_PARTIAL`) is recorded on the timeline as [`EVENT_MOVE_PARTIAL`].
/// `dry_run` short-circuits to a read-only [`preview::preview`] before any of
/// that — no claim taken, no carry cleanup to run.
///
/// `when: cancel` short-circuits before even that: it never moves anything
/// and never touches a host, so it is checked first. `when: now`, and
/// `when: idle` once it reaches this far (a dry run previewing it, or the
/// public [`move_session`] having already decided the source is not busy),
/// are today's move — the waiting half of `idle` lives entirely in the
/// public entry point, which is the only one that spawns.
pub async fn move_session_with(
    args: MoveSessionArgs,
    store: &Mutex<Store>,
    ssh: &dyn SshExec,
    hooks: &dyn MoveHooks,
    opts: MoveOptions,
) -> Result<MoveOutcome, IpcError> {
    if args.when == When::Cancel {
        if args.dry_run {
            return Err(IpcError::new(
                codes::E_INVALID,
                "there is nothing to preview about cancelling a wait",
            ));
        }
        let was_waiting = wait::cancel_wait(store, args.session_id);
        return Ok(MoveOutcome::WaitCancelled(Box::new(MoveWaitCancelled {
            session_id: args.session_id,
            was_waiting,
        })));
    }
    if args.dry_run {
        return preview::preview(&args, store, ssh, hooks)
            .await
            .map(|p| MoveOutcome::Preview(Box::new(p)));
    }
    let source_id = args.session_id;
    let to_host = args.target_host_alias.clone();
    move_session_steps(args, store, ssh, hooks, opts)
        .await
        .inspect_err(|e| {
            if e.code == codes::E_MOVE_PARTIAL {
                record_partial(store, source_id, &to_host, e);
            }
        })
        .map(|rep| MoveOutcome::Moved(Box::new(rep)))
}

/// The move's steps, with the carry cleanup always run afterwards — on
/// success and on every failure path once the carry began.
async fn move_session_steps(
    args: MoveSessionArgs,
    store: &Mutex<Store>,
    ssh: &dyn SshExec,
    hooks: &dyn MoveHooks,
    opts: MoveOptions,
) -> Result<MoveReport, IpcError> {
    let mut cleanup = CarryCleanup::default();
    let mut progress = progress::Progress::new(store, args.session_id, &args.target_host_alias);
    let result =
        move_session_inner(args, store, ssh, hooks, opts, &mut cleanup, &mut progress).await;
    // The step that was running is the one that failed; a refusal before the
    // first step (validation, the claim) closes nothing.
    match &result {
        Ok(_) => progress.done(None),
        Err(_) => progress.fail(),
    }
    cleanup.run(ssh).await;
    result
}

/// What the move's opening sequence established. Everything a dry run reports
/// about the source comes from here, so it cannot disagree with the move.
pub(super) struct Gathered {
    pub snap: Snapshot,
    pub src: String,
    pub target: String,
    /// The Claude conversation id (`snap.claude_id`).
    pub id: String,
    pub state: SourceState,
    pub located: Located,
    /// `true` only when this call skipped `require_source_idle` (a dry run
    /// with `when: idle`) AND the source is in fact not idle — the preview's
    /// second sanctioned divergence from the move (spec §4: `idle` defers
    /// exactly this check). A real move never sets this: it never skips the
    /// check in the first place.
    pub busy: bool,
}

/// The move's opening checks, in the move's order, short-circuiting on the
/// first problem exactly as the move does. `progress` is `Some` for a real
/// move — it emits the `check` and `transcript` step boundaries at the points
/// the move always has — and `None` for a dry run, which emits nothing.
/// Does NOT take the move claim: the caller does, when it is a real move.
///
/// Not `pub(super)`: its `progress` parameter names `progress::Progress`,
/// which is itself only visible inside this module (`mod progress;` is
/// private) — a wider visibility here than that would trip the
/// private-interfaces lint under `-D warnings` for no actual gain, since
/// nothing outside `move_session` can name that type anyway. Any submodule
/// of `move_session` (e.g. a future `preview.rs`, alongside `finalise.rs`)
/// already sees this without a `pub` qualifier.
async fn gather(
    args: &MoveSessionArgs,
    store: &Mutex<Store>,
    ssh: &dyn SshExec,
    hooks: &dyn MoveHooks,
    mut progress: Option<&mut progress::Progress<'_>>,
) -> Result<Gathered, IpcError> {
    let snap = {
        let s = lock(store)?;
        let snap = snapshot(&s, args)?;
        crate::service::operator::refuse_if_operator(
            &s,
            &snap.row.host_alias,
            &snap.row.tmux_name,
            "move_session",
        )?;
        snap
    };
    let src = snap.row.host_alias.clone();
    // The source row is looked up by id, not validated as an alias: a `local`
    // row on a hub without a local host is refused here, before any step.
    crate::service::hub::ensure_local_allowed(&src)?;
    let target = args.target_host_alias.clone();
    let id = snap.claude_id.clone();
    // The target's environment must resolve (a reference the controlling
    // process cannot read refuses the launch), so it is refused here, before
    // any work is carried — and a dry run predicts it. The replay step
    // resolves again when it writes the file.
    crate::service::env::check(store, &target, snap.row.project_id, Some(snap.row.id))?;

    if let Some(p) = progress.as_mut() {
        p.start(MoveStep::Check);
    }
    // 0. The source Claude must be idle NOW: reconcile its host so the status
    //    is fresh, then refuse a turn in progress or an unknown status. A dry
    //    run previewing `when: idle` defers exactly this refusal — that is
    //    what `idle` means — so it only checks the status to report whether
    //    the source is busy, never to refuse on it. A real move (`dry_run:
    //    false`) always enforces it, whatever `when` says: only the public
    //    `move_session` entry point ever turns `idle` into an actual wait.
    //    A source the tick demoted for staleness reads `idle` only because
    //    nothing moved — one long tool call looks the same — so its pane is
    //    asked, and the move goes ahead only when the pane shows it quiet.
    hooks.refresh_host(store, &src).await?;
    let fresh = lock(store)?
        .get_session_by_id(snap.row.id)?
        .ok_or_else(|| IpcError::new(codes::E_NOTFOUND, "session not found"))?;
    let live = if crate::store::needs_pane_confirmation(&fresh) {
        hooks.pane_status(store, fresh.id).await
    } else {
        None
    };
    let status = crate::store::trusted_status(&fresh, live.as_deref()).map(str::to_string);
    let idle_deferred = args.dry_run && args.when == When::Idle;
    let busy = if idle_deferred {
        require_source_idle(status.as_deref()).is_err()
    } else {
        require_source_idle(status.as_deref())?;
        false
    };

    // 1. Source git state: on its branch, nothing in progress — and what the
    //    carry has to take along (strict: today's clean + pushed refusals).
    //    A dry run's inspection never fetches (it writes nothing to either
    //    host); the move's does, when origin's tip is not local.
    let hint = hooks.source_cwd_hint(store, &snap.row).await;
    let out = sh(
        ssh,
        &src,
        &inspect_script_with(
            &snap.row.tmux_name,
            hint.as_deref(),
            &snap.branch,
            !args.dry_run,
        ),
        GIT_TIMEOUT,
    )
    .await?;
    if !out.status.success() {
        let err = stderr_of(&out);
        let msg = if err.contains(NO_WORKTREE) {
            format!(
                "could not locate the source worktree on {src} (no live pane cwd, hint {hint:?})"
            )
        } else {
            format!("source inspection failed on {src}: {err}")
        };
        return Err(IpcError::new(codes::E_GIT, msg));
    }
    let state = parse_inspection(&String::from_utf8_lossy(&out.stdout))?;
    // hosts F4: the target's last health sample vs. the source worktree's
    // size. Unknown on either side proceeds; a known shortfall is a check
    // failure, before the transcript is read or anything is written.
    let target_free_kb = {
        let s = lock(store)?;
        s.get_host_row(&target)?.and_then(|h| h.disk_home_free_kb)
    };
    let source_kb = if target_free_kb.is_some() {
        // A size that cannot be read in time is unknown, never a refusal:
        // the check is a courtesy, and failing here stopped every move of
        // a session whose worktree `du` could not finish.
        match sh(
            ssh,
            &src,
            &worktree_size_script(&state.worktree),
            GIT_TIMEOUT,
        )
        .await
        {
            // The first word of the last line: a login banner prints ahead
            // of the bare number, and a fake may answer `<kb>\t<path>`.
            Ok(out) => crate::ssh::last_line(&out.stdout)
                .split_whitespace()
                .next()
                .and_then(|v| v.parse::<i64>().ok()),
            Err(e) => {
                tracing::warn!(
                    "move: the worktree size on {src} could not be read ({}: {}); \
                     the target disk check is skipped",
                    e.code,
                    e.message
                );
                None
            }
        }
    } else {
        None
    };
    target_disk_verdict(&target, target_free_kb, source_kb)?;
    if args.strict && args.dry_run && state.origin_tip_not_local {
        // The move would fetch origin's tip here and then refuse only if the
        // source has commits it lacks. Without the fetch that half cannot be
        // decided, so decide every other strict refusal exactly as the move
        // does and leave that one to `preview()`'s `unknowns` — neither a
        // refusal the move might not raise, nor a pass it might not give.
        let decidable = SourceState {
            ahead: 0,
            ..state.clone()
        };
        preflight_verdict(&decidable, &snap.branch)?;
    } else if args.strict {
        preflight_verdict(&state, &snap.branch)?;
    } else {
        carry_verdict(&state, &snap.branch)?;
    }

    if let Some(p) = progress.as_mut() {
        p.start(MoveStep::Transcript);
    }
    // 2. Transcript: locate, cap, read (whole lines only).
    let out = sh(
        ssh,
        &src,
        &locate_script(snap.stored_transcript.as_deref(), &id),
        GIT_TIMEOUT,
    )
    .await?;
    if !out.status.success() {
        let err = stderr_of(&out);
        let code = if err.contains(NO_TRANSCRIPT) {
            codes::E_NO_TRANSCRIPT
        } else {
            codes::E_SHELL
        };
        return Err(IpcError::new(
            code,
            format!("no transcript to move for claude session {id} on {src}: {err}"),
        ));
    }
    let located = parse_locate(&String::from_utf8_lossy(&out.stdout))?;
    if located.size > snap.cap {
        return Err(too_large(located.size, snap.cap));
    }
    Ok(Gathered {
        snap,
        src,
        target,
        id,
        state,
        located,
        busy,
    })
}

/// Where the move would put the target's clone and worktree: `(project_root,
/// cwd_hint)`. Read-only — a `remote_home` lookup and path arithmetic,
/// nothing that creates either. The move's own step 3 derives this
/// immediately before `carry::seed_script`, the first write; a dry run stops
/// here. The caller maps a `remote_home` failure with its own
/// `before_target("resolving the target $HOME", e)` — that error mapping
/// stays at the call site, not here, since a preview reports it differently
/// than a move does.
pub(super) async fn target_paths(
    snap: &Snapshot,
    target: &str,
    ssh: &dyn SshExec,
) -> Result<(String, String), IpcError> {
    if target == LOCAL {
        // The rows' own paths when present, else the layout-derived ones.
        let (layout_root, layout_cwd) = snap.local_layout_paths.clone();
        Ok((
            snap.project_base.clone().unwrap_or(layout_root),
            snap.worktree_path.clone().unwrap_or(layout_cwd),
        ))
    } else {
        let home = ssh.remote_home(target).await?;
        let root = crate::service::projects::expand_home(&snap.target_projects_root, &home);
        Ok(crate::service::sessions::remote_project_path(
            &root,
            snap.layout,
            &snap.owner,
            &snap.repo,
            Some(&snap.worktree_name),
        ))
    }
}

/// The source's live confirmed work links whose org is not the org the
/// session will have on `target` (`Store::org_for_new_session`). A link or
/// a confirm refuses such a crossing unless forced (`orgs::check_cross_org`,
/// work graph M5), and so does a move: `E_FORBIDDEN` with the same
/// `cross_org` details, before anything is copied. With `force`
/// (`force_cross_org: true`) every link is carried as it is and each
/// crossing is a warning the operator reads — nothing is dropped over it.
fn cross_org_check(
    store: &Mutex<Store>,
    row: &SessionRow,
    target: &str,
    force: bool,
) -> Result<Vec<String>, IpcError> {
    let Some(pid) = row.project_id else {
        return Ok(Vec::new());
    };
    let s = crate::ipc_error::lock(store)?;
    let target_org = s.org_for_new_session(target, pid)?;
    let mut links: Vec<crate::store::WorkLinkRow> = s
        .session_work_links(row.id)?
        .into_iter()
        .filter(|l| l.state == "confirmed")
        .collect();
    s.fill_link_orgs(&mut links)?;
    let mut out = Vec::new();
    for l in &links {
        let name = l
            .ref_key
            .clone()
            .or_else(|| l.item_id.map(|i| format!("work item {i}")))
            .unwrap_or_else(|| format!("work link {}", l.id));
        match crate::service::orgs::check_cross_org(l.org_id, target_org, &name, false) {
            Ok(()) => {}
            Err(e) if force => out.push(format!(
                "the work link to {name} crosses the org boundary on {target} and was carried as is: {}",
                e.message
            )),
            // The same code and `details` (`cross_org`, `work_org_id`,
            // `session_org_id`) as a refused link, so a client reads both
            // the same way; only the sentence says it is the move.
            Err(e) => {
                return Err(IpcError {
                    message: format!(
                        "moving to {target} would carry the work link to {name} across the \
                         org boundary: {}",
                        e.message
                    ),
                    ..e
                });
            }
        }
    }
    Ok(out)
}

/// The move's steps (see the module docs).
async fn move_session_inner(
    args: MoveSessionArgs,
    store: &Mutex<Store>,
    ssh: &dyn SshExec,
    hooks: &dyn MoveHooks,
    opts: MoveOptions,
    cleanup: &mut CarryCleanup,
    progress: &mut progress::Progress<'_>,
) -> Result<MoveReport, IpcError> {
    crate::validate::host_alias(&args.target_host_alias)?;
    let _claim = MoveClaim::acquire(store, args.session_id)?;
    let Gathered {
        snap,
        src,
        target,
        id,
        state,
        located,
        busy: _,
    } = gather(&args, store, ssh, hooks, Some(progress)).await?;
    let mut warnings: Vec<String> = Vec::new();
    warnings.extend(cross_org_check(
        store,
        &snap.row,
        &target,
        args.force_cross_org,
    )?);
    let mut carried = carry::CarryReport {
        dirty_entries: state.dirty.clone(),
        ..Default::default()
    };
    // Exactly the located bytes: the end-of-move check compares against
    // this size / mtime, so the copy and the check describe the same file.
    let out = sh(
        ssh,
        &src,
        &read_script(&located.path, located.size),
        COPY_TIMEOUT,
    )
    .await?;
    if !out.status.success() {
        return Err(IpcError::new(
            codes::E_SHELL,
            format!(
                "reading the transcript on {src} failed: {}",
                stderr_of(&out)
            ),
        ));
    }
    let mut bytes = marked_bytes(out.stdout);
    if bytes.len() as u64 > snap.cap {
        return Err(too_large(bytes.len() as u64, snap.cap));
    }
    trim_to_last_newline(&mut bytes);
    if bytes.is_empty() {
        return Err(IpcError::new(
            codes::E_NO_TRANSCRIPT,
            format!("the transcript for claude session {id} on {src} is empty"),
        ));
    }
    let copied = bytes.len() as u64;

    progress.start(MoveStep::Workspace);
    // 3. Target workspace: refresh origin/<branch>, create/repair the
    //    worktree, fast-forward to the source HEAD, resolve the transcript path.
    let (project_root, cwd_hint) = target_paths(&snap, &target, ssh)
        .await
        .map_err(|e| before_target("resolving the target $HOME", e))?;
    // 3a. Seed: the target needs a main clone before anything can be fetched
    //     into it. Never prompts; falls back to `git init` without origin.
    let clone_url = crate::repo_url::clone_url_for(&snap.owner, &snap.repo);
    let out = sh_long(ssh, &target, &carry::seed_script(&project_root, &clone_url))
        .await
        .map_err(|e| carry_transport("seed", e))?;
    if !out.status.success() {
        return Err(carry_err(
            "seed",
            &format!("preparing the clone at {project_root} on {target}"),
            &stderr_of(&out),
        ));
    }
    carried.target_seeded =
        carry::parse_seed(&String::from_utf8_lossy(&out.stdout)).map_err(|e| {
            carry_err(
                "seed",
                &format!("reading the seed output from {target}: {}", e.message),
                "",
            )
        })?;

    // Best effort: a failed fetch surfaces as the workspace step's error.
    let _ = sh(
        ssh,
        &target,
        &prefetch_script(&project_root, &snap.branch),
        GIT_TIMEOUT,
    )
    .await;

    progress.start(MoveStep::Git);
    // 3b. Carry the git state: snapshot + thin bundle on the source, relayed
    //     through this process, fetched into the target's main clone.
    //     `haves_script` creates the target's transfer dir, so the cleanup
    //     must already know about it when the call goes out: a transport
    //     failure after the remote `mkdir` would otherwise strand it.
    cleanup.id = id.clone();
    cleanup.target = Some((target.clone(), project_root.clone()));
    let out = sh(
        ssh,
        &target,
        &carry::haves_script(&project_root, &id, &snap.branch),
        GIT_TIMEOUT,
    )
    .await
    .map_err(|e| carry_transport("haves", e))?;
    if !out.status.success() {
        return Err(carry_err(
            "haves",
            &format!("listing refs in {project_root} on {target}"),
            &stderr_of(&out),
        ));
    }
    let (target_dir, haves) =
        carry::parse_haves(&String::from_utf8_lossy(&out.stdout)).map_err(|e| {
            carry_err(
                "haves",
                &format!("reading the ref listing from {target}: {}", e.message),
                "",
            )
        })?;
    // The snapshot is the first write on the source.
    cleanup.source = Some((src.clone(), state.worktree.clone()));

    let out = sh_long(
        ssh,
        &src,
        &carry::snapshot_script(&state.worktree, &id, &haves, snap.bundle_cap),
    )
    .await
    .map_err(|e| carry_transport("snapshot", e))?;
    if !out.status.success() {
        let err = stderr_of(&out);
        if let Some(rest) = err.split(carry::BUNDLE_TOO_LARGE).nth(1) {
            let bytes = rest
                .split_whitespace()
                .next()
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            return Err(bundle_too_large(bytes, snap.bundle_cap));
        }
        return Err(carry_err(
            "snapshot",
            &format!("snapshotting {} on {src}", state.worktree),
            &err,
        ));
    }
    let bundle = carry::parse_snapshot(&String::from_utf8_lossy(&out.stdout)).map_err(|e| {
        carry_err(
            "snapshot",
            &format!("reading the snapshot output from {src}: {}", e.message),
            "",
        )
    })?;
    // The source script enforces the cap too; this is the orchestrator not
    // taking a host's word for the size of what it is about to relay.
    if bundle.bytes > snap.bundle_cap {
        return Err(bundle_too_large(bundle.bytes, snap.bundle_cap));
    }
    carried.commits = bundle.commits;
    carried.bundle_bytes = bundle.bytes;
    if bundle.submodules {
        warnings.push("the repository has submodules; their contents were not carried".into());
    }
    if bundle.lfs {
        warnings.push("the repository uses Git LFS; LFS objects were not carried".into());
    }
    let target_bundle = format!("{target_dir}/carry.bundle");
    {
        let local = download(ssh, &src, &bundle.path, bundle.bytes, "bundle").await?;
        put_file(ssh, &target, &local.0, &target_bundle)
            .await
            .map_err(|e| {
                carry_err(
                    "upload",
                    &format!("writing {target_bundle} on {target}: {}", e.message),
                    "",
                )
            })?;
    }
    let out = sh_long(
        ssh,
        &target,
        &carry::fetch_script(&project_root, &target_bundle, &id, &snap.branch),
    )
    .await
    .map_err(|e| carry_transport("fetch", e))?;
    if !out.status.success() {
        return Err(carry_err(
            "fetch",
            &format!("fetching the bundle into {project_root} on {target}"),
            &stderr_of(&out),
        ));
    }
    // The carry is done: the commits are in the target's clone. Everything
    // below — creating the worktree, fast-forwarding it, and the refusals
    // that come out of that (a dirty or diverged target, a larger transcript
    // already there) — is the replay step setting its stage, and saying
    // "carrying the git work failed" for any of it names the wrong thing.
    progress.done(Some(progress::git_detail(
        carried.commits,
        state.dirty.len(),
    )));
    progress.start(MoveStep::Replay);

    let tmux_name = pick_target_name(&snap.row.tmux_name, &snap.target_taken)?;
    // The session's own name is held to the rule for a name that exists
    // (it may be older than the length limit, and the commits are already
    // carried: review r5-02-4); only a name picked here is a new one.
    if tmux_name == snap.row.tmux_name {
        crate::validate::tmux_name_lookup(&tmux_name)?;
    } else {
        crate::validate::tmux_name(&tmux_name)?;
    }
    let pane_cmd = crate::service::sessions::recreate_pane_command(
        "work",
        crate::store::AGENT_CLAUDE,
        Some(&id),
        &tmux_name,
        &snap.launch,
    );
    // The target sources the session's environment: the target host's
    // scope, the project's, the source row's owner's person scope (the
    // target row keeps that owner) and its session scope (copied to the
    // target row below). Before the workspace step; no store guard here.
    let pane_cmd = crate::service::env::prepare(
        store,
        ssh,
        &target,
        snap.row.project_id,
        None,
        Some(snap.row.id),
        &Default::default(),
        &pane_cmd,
    )
    .await
    .map_err(|e| before_target("preparing the session's environment", e))?;
    let cwd = hooks
        .ensure_target_workspace(
            store,
            TargetWorkspace {
                host_alias: &target,
                project_id: snap.project_id,
                worktree_id: snap.worktree_id,
                tmux_name: &tmux_name,
                pane_cmd: &pane_cmd,
                cwd_hint: &cwd_hint,
            },
        )
        .await
        .map_err(|e| before_target("preparing the target worktree", e))?;

    let out = sh(
        ssh,
        &target,
        &target_prep_script(
            &cwd,
            &state.head,
            &snap.branch,
            &id,
            snap.launch.profile.as_deref(),
        ),
        GIT_TIMEOUT,
    )
    .await
    .map_err(|e| before_target("verifying the target worktree", e))?;
    if !out.status.success() {
        let err = stderr_of(&out);
        // Behind the source HEAD and dirty: the target's own uncommitted
        // work, not a divergence. This refusal fires only when the target
        // HEAD is a strict ancestor of `want` (see `target_prep_script`), so
        // the target cannot hold the snapshot this move is about to replay
        // — `verify_replayed_script` requires `HEAD == want_head` and would
        // answer `HEAD_MISMATCH` here (or, in a fast-forward race, land on
        // an empty prep payload and a confusing parse error). Classifying is
        // deliberately skipped: it could never come back `Adopted::Yes` from
        // this site, only add a failure mode.
        if err.contains(carry::TARGET_DIRTY) {
            return Err(target_dirty(&cwd, &target, &Adopted::Unknown));
        } else {
            let msg = if err.contains(DIVERGED) {
                format!(
                    "the target worktree {cwd} on {target} has diverged from the source HEAD {}; reconcile the branch there first",
                    state.head
                )
            } else if err.contains(NO_CWD) {
                format!("the target worktree {cwd} does not exist on {target}")
            } else {
                format!("target preparation failed on {target}: {err}")
            };
            return Err(before_target(
                "verifying the target worktree",
                IpcError::new(codes::E_GIT, msg),
            ));
        }
    }
    let prep = parse_target_prep(&String::from_utf8_lossy(&out.stdout), &id)
        .map_err(|e| before_target("verifying the target worktree", e))?;
    if prep.head != state.head {
        warnings.push(format!(
            "the target worktree is at {} (newer on origin) while the source was at {}",
            prep.head, state.head
        ));
    }
    if prep.existing > copied as i64 {
        return Err(before_target(
            "copying the transcript",
            IpcError::new(
                codes::E_INVALID_STATE,
                format!(
                    "{target} already has a larger transcript for this conversation at {} ({} > {copied} bytes); it may hold turns taken there — move it aside first",
                    prep.path, prep.existing
                ),
            ),
        ));
    }
    if prep.existing >= 0 {
        warnings.push(format!(
            "replaced an existing {}-byte transcript at {}",
            prep.existing, prep.path
        ));
    }
    // 3c. Replay the uncommitted work and check the claim: the target's
    //     porcelain must equal the source's.
    if prep.head != state.head {
        // Today's "newer on origin" case. A clean source has nothing to
        // replay; a dirty one cannot be replayed onto another base.
        if !state.dirty.is_empty() {
            return Err(carry_err(
                "apply",
                &format!(
                    "the target worktree is at {} while the source is at {}; uncommitted work cannot be replayed onto a different commit",
                    prep.head, state.head
                ),
                "",
            ));
        }
    } else {
        // `adopted_detail` is set only when the target turned out to already
        // hold the snapshot; either way the step is not closed until AFTER
        // the `want != got` check below passes, so a mismatch leaves it open
        // for the caller's `progress.fail()` to mark `replay:failed` — same
        // as every other failure on this path.
        let mut adopted_detail: Option<String> = None;
        // Set only when `clean_target` replaced an unfinished earlier
        // attempt's leftovers before the retried apply below; drives the
        // `replaced ...` warning and the `Warned` (not `Done`) close of the
        // `Replay` step. The inner `Option` is the count: `None` there means
        // the cleanup ran but its reply could not be read, and the warning
        // then names no number rather than one it does not have.
        let mut cleaned: Option<Option<u64>> = None;
        let porcelain_owned = {
            let out = sh(
                ssh,
                &target,
                &carry::apply_script(&cwd, &id, &state.head),
                GIT_TIMEOUT,
            )
            .await
            .map_err(|e| carry_transport("apply", e))?;
            if !out.status.success() {
                let err = stderr_of(&out);
                if !err.contains(carry::TARGET_DIRTY) {
                    return Err(carry_err(
                        "apply",
                        &format!("replaying the work in {cwd} on {target}"),
                        &err,
                    ));
                }
                match classify_target(ssh, &target, &cwd, &id, &state.head).await {
                    Adopted::Yes(porcelain) => {
                        adopted_detail = Some("already in place".to_string());
                        warnings.push(format!(
                            "{cwd} on {target} already held exactly this work; nothing was replayed"
                        ));
                        porcelain
                    }
                    // A non-empty `ours` is required: an unparseable
                    // `LEFTOVERS_DIFFER` reply also comes back as `Ours` with
                    // an empty path list, and running the rollback on the
                    // strength of a reply nobody could read would delete
                    // files blind. That case falls through to the plain
                    // refusal below like any other `Ours` without the flag.
                    Adopted::Ours(l) if args.clean_target && !l.ours.is_empty() => {
                        // Safe only because `classify_target` already
                        // established every dirty tracked path is one the
                        // snapshot itself writes (`Adopted::Ours`) — see
                        // `carry::recover_script`'s doc for why the reset to
                        // `HEAD` this runs would otherwise be able to discard
                        // the target's own uncommitted work.
                        let rec_out =
                            sh(ssh, &target, &carry::recover_script(&cwd, &id), GIT_TIMEOUT)
                                .await
                                .map_err(|e| carry_transport("recover", e))?;
                        if !rec_out.status.success() {
                            return Err(carry_err(
                                "recover",
                                &format!(
                                    "replacing an unfinished attempt's work in {cwd} on {target}"
                                ),
                                &stderr_of(&rec_out),
                            ));
                        }
                        // Never `l.ours.len()` as a fallback: that list is
                        // capped at `carry::LEFTOVER_CAP`, so 200 leftovers
                        // with an unreadable count would report 50.
                        cleaned = Some(
                            carry::parse_recover(&String::from_utf8_lossy(&rec_out.stdout)).ok(),
                        );
                        // The leftovers are gone, so the retried apply lands
                        // on a clean worktree; classify_target is not called
                        // again on its failure — a second failure here is
                        // just a plain carry error.
                        let retry = sh(
                            ssh,
                            &target,
                            &carry::apply_script(&cwd, &id, &state.head),
                            GIT_TIMEOUT,
                        )
                        .await
                        .map_err(|e| carry_transport("apply", e))?;
                        if !retry.status.success() {
                            return Err(carry_err(
                                "apply",
                                &format!(
                                    "replaying the work in {cwd} on {target} after clearing an earlier attempt's leftovers"
                                ),
                                &stderr_of(&retry),
                            ));
                        }
                        let stdout = String::from_utf8_lossy(&retry.stdout);
                        carry::parse_apply(&stdout)
                            .map_err(|e| {
                                carry_err(
                                    "apply",
                                    &format!(
                                        "reading the replayed state of {cwd} on {target}: {}",
                                        e.message
                                    ),
                                    "",
                                )
                            })?
                            .to_string()
                    }
                    other => return Err(target_dirty(&cwd, &target, &other)),
                }
            } else {
                let stdout = String::from_utf8_lossy(&out.stdout);
                carry::parse_apply(&stdout)
                    .map_err(|e| {
                        carry_err(
                            "apply",
                            &format!(
                                "reading the replayed state of {cwd} on {target}: {}",
                                e.message
                            ),
                            "",
                        )
                    })?
                    .to_string()
            }
        };
        // `" M"` (unstaged) and `"M "` (staged) differ only in the two status
        // columns, so they are compared verbatim.
        let line_set = |files: &[DirtyFile]| -> std::collections::BTreeSet<String> {
            files
                .iter()
                .map(|d| format!("{}\t{}", d.status, d.path))
                .collect()
        };
        let (want, got) = (
            line_set(&state.dirty),
            line_set(&parse_porcelain(&porcelain_owned)),
        );
        if want != got {
            return Err(IpcError::new(
                codes::E_MOVE_CARRY,
                format!(
                    "move_session: after replaying the work, {cwd} on {target} does not match the source (the source session was not touched)"
                ),
            )
            .with_details(serde_json::json!({ "step": "verify", "source": want, "target": got })));
        }
        if let Some(removed) = cleaned {
            // Wording matters here: `recover_script`'s count is paths the
            // snapshot's tree adds relative to `HEAD` (an `rm -f` that hits a
            // path `read-tree -u --reset HEAD` already removed still exits
            // 0), not a count of files this step actually deleted — so this
            // must never read as "N files deleted".
            let count = match removed {
                Some(n) => format!(" ({n} path(s))"),
                None => String::new(),
            };
            warnings.push(format!(
                "replaced the work an unfinished earlier transfer had left in {cwd} on {target}{count}"
            ));
        }
        progress.end_soft(cleaned.is_some(), adopted_detail);
    }
    if !state.dirty.is_empty() {
        warnings.push(format!(
            "the source worktree {} on {src} still holds a copy of the uncommitted work",
            state.worktree
        ));
    }
    if carried.target_seeded == carry::TargetSeed::Initialized {
        warnings.push(format!(
            "origin was unreachable from {target}; the clone was initialised from the bundle and cannot fetch or push until origin is reachable"
        ));
    }

    progress.start(MoveStep::Ignored);
    let warned_before = warnings.len();
    // 3d. Small git-ignored files. Never fails the move.
    match carry_ignored(
        ssh,
        &src,
        &target,
        &state.worktree,
        &cwd,
        &target_dir,
        &id,
        &snap,
    )
    .await
    {
        Ok((kept, left)) => {
            carried.ignored_carried = kept;
            carried.ignored_left_behind = left;
        }
        Err((left, why)) => {
            carried.ignored_left_behind = left;
            warnings.push(format!("ignored files were not carried: {why}"));
        }
    }

    progress.end_soft(
        warnings.len() > warned_before,
        Some(progress::count(carried.ignored_carried.len(), "file")),
    );
    progress.start(MoveStep::ClaudeState);
    let warned_before = warnings.len();
    // 3e. The Claude-side state: the per-session directory and the project's
    //     memory. Both only ever add on the target, and neither can fail the
    //     move — the transcript alone is all `--resume` needs.
    let parent = |p: &str| {
        std::path::Path::new(p)
            .parent()
            .map(|d| d.to_string_lossy().into_owned())
    };
    match (parent(&located.path), parent(&prep.path)) {
        (Some(src_dir), Some(tgt_dir)) => {
            match carry_session_state(
                ssh,
                &src,
                &target,
                &src_dir,
                &tgt_dir,
                &target_dir,
                &id,
                snap.session_state_cap,
            )
            .await
            {
                Ok(r) => carried.session_state = r,
                Err((r, why)) => {
                    carried.session_state = r;
                    warnings.push(format!("session state was not carried: {why}"));
                }
            }
        }
        _ => warnings
            .push("session state was not carried: the transcript has no parent directory".into()),
    }
    match carry_memory(
        ssh,
        &src,
        &target,
        &state.worktree,
        &project_root,
        &target_dir,
        &id,
        (
            claude_state::profile_projects_root(&located.path).as_deref(),
            claude_state::profile_projects_root(&prep.path).as_deref(),
        ),
    )
    .await
    {
        Ok(r) => carried.memory = r,
        Err((r, why)) => {
            carried.memory = r;
            warnings.push(format!("project memory was not carried: {why}"));
        }
    }

    progress.end_soft(
        warnings.len() > warned_before,
        Some(progress::state_detail(
            carried.session_state.carried.len(),
            carried.memory.carried.len(),
        )),
    );
    progress.start(MoveStep::Start);
    put(ssh, &target, &prep.path, &bytes)
        .await
        .map_err(|e| before_target("copying the transcript", e))?;
    drop(bytes);

    // 4. Start the target. A failure here leaves nothing running on it.
    //    The login it lands on there may never have run in this folder: the
    //    trust the TARGET host's own config has for it goes along
    //    (`service::folder_trust`; never the source host's answer).
    crate::service::folder_trust::carry_for_launch(
        ssh,
        &target,
        &cwd,
        None,
        snap.launch.profile.as_deref(),
    )
    .await;
    hooks
        .start_target(&target, &tmux_name, &cwd, &pane_cmd)
        .await
        .map_err(|e| {
            before_target(
                &format!(
                    "starting {tmux_name} on {target} (fleet only checked its own rows for that name, so a live tmux session called {tmux_name} may already exist on {target} outside fleet; the worktree and transcript copy on the target were left in place)"
                ),
                e,
            )
        })?;

    // From here on the target session exists: every failure is PARTIAL.
    // `pick_target_name` only avoids names live on the target, so the one it
    // chose may be a name fleet killed there moments ago; the refresh below
    // has to be free to insert its row.
    // The target row inherits the SOURCE row's owner through
    // `claim_if_unclaimed` below, which is the move's one carry — against the
    // row id, never the name.
    crate::service::sessions::record_tmux_created(store, &target, &tmux_name);
    // Built once the target session exists: every `partial(...)` call site
    // from here on shares it. The transcript facts are already known (the
    // copy precedes the start); the target row's counters are filled in as
    // that row itself becomes known, below.
    let mut partial_ctx = PartialCtx {
        from_host: src.clone(),
        from_tmux_name: snap.row.tmux_name.clone(),
        to_host: target.clone(),
        to_tmux_name: tmux_name.clone(),
        claude_session_id: id.clone(),
        branch: snap.branch.clone(),
        kept_source: args.keep_source,
        source_transcript: Some(located.clone()),
        to_turn_seq: None,
        to_last_turn_at: None,
    };
    // The target's row comes from a reconcile of its host. One pass that
    // fails or misses it is tried again, as the confirm loop below already
    // does (review w09-4): giving up at once left a live copy of the
    // conversation with no owner, no parent and no `target_session_id` for
    // `resolve_move` to work with.
    let registered = {
        let deadline = tokio::time::Instant::now() + opts.confirm_timeout;
        loop {
            let refreshed = hooks.refresh_host(store, &target).await;
            let row = lock(store)
                .and_then(|s| Ok(s.get_session(&tmux_name, &target)?))
                .map_err(|e| partial("registering the target row", &partial_ctx, None, &e))?;
            if let Some(row) = row {
                break Ok(row);
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break Err(match refreshed {
                    Err(e) => partial("reconciling the target host", &partial_ctx, None, &e),
                    Ok(()) => partial(
                        "registering the target row",
                        &partial_ctx,
                        None,
                        &IpcError::new(codes::E_NOTFOUND, "no row after reconcile"),
                    ),
                });
            }
            tokio::time::sleep(opts.poll.min(deadline - now)).await;
        }
    }?;
    let new_row = {
        let row = registered;
        // Every failure from here on is PARTIAL, a failed lock or read
        // included (review w09-5): a plain `E_DB` / `E_LOCK` skipped the
        // partial record and left two live sessions with no handle.
        let s = lock(store)
            .map_err(|e| partial("registering the target row", &partial_ctx, Some(row.id), &e))?;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        // ── Ownership: the one HARD failure in this block ────────────────
        //
        // Multi-user M1 (T5, spec §4.3 *A grant is on a row, so it does not
        // travel*). Everything else here is soft-fail by design — "the session
        // is live either way" — and this one cannot be: a target row left at
        // the schema default is `unclaimed`, on a host the caller named, where
        // an agent that can prove the pane claims it. A move whose carry
        // soft-failed would turn a private session into an unowned one without
        // telling anybody, which makes moving a session a silent privacy
        // event. Abort instead, as a PARTIAL move (the target is live, so the
        // operator has to choose) rather than pretending it worked.
        //
        // An unowned source carries nothing: the target stays `unclaimed`,
        // which is the same answer, not a failure.
        s.claim_if_unclaimed(row.id, snap.row.owner_person_id)
            .map_err(|e| {
                partial(
                    "carrying the owner to the target row",
                    &partial_ctx,
                    Some(row.id),
                    &e,
                )
            })?;
        // The origin travels with the session (migration 124): a moved
        // mission run is still the mission's. Soft, like the rest of this
        // block but the owner: an origin is a label, not an access rule.
        if let Some(carried) = crate::store::SessionOrigin::of_row(&snap.row) {
            if let Err(e) = s.set_session_origin(row.id, &carried) {
                tracing::warn!(session_id = row.id, error = %e, "[move] carrying the origin failed");
            }
        }
        // The GRANTS are dropped once the target is confirmed, below.
        // Soft-fail like new_session: the session is live either way.
        if let Err(e) = s.set_claude_session_id(row.id, &id) {
            tracing::warn!(
                session_id = row.id,
                error = %e,
                "[move_session] storing claude_session_id failed"
            );
        }
        // So a later recreate / restart on the target keeps them too.
        if let Err(e) = crate::service::sessions::store_launch(&s, row.id, &snap.launch) {
            tracing::warn!(
                session_id = row.id,
                error = %e,
                "[move_session] storing the launch options failed"
            );
        }
        // The session-scope environment follows the session; the source's
        // rows go with the source row when it is deleted.
        if let Err(e) = s.copy_session_env(snap.row.id, row.id) {
            tracing::warn!(
                session_id = row.id,
                error = %e,
                "[move_session] copying the session's environment failed"
            );
        }
        // Usage (G1): the target's transcript is a whole-line prefix copy of
        // the source's, so its usage cursor starts where the source's stands
        // and the copied history is not counted twice. A kept source reads
        // its own unread tail, so the target starts after the copy (review
        // w17-1).
        let copied_bytes = i64::try_from(copied).unwrap_or(i64::MAX);
        let inherited = if args.keep_source {
            s.start_usage_cursor_after_copy(row.id, snap.row.id, copied_bytes)
        } else {
            s.inherit_usage_cursor(row.id, snap.row.id, copied_bytes)
        };
        if let Err(e) = inherited {
            tracing::warn!(
                "move_session: inheriting the usage cursor on {} failed: {e}",
                row.id
            );
        }
        if let Err(e) = s.set_started_at(row.id, now) {
            tracing::warn!(
                session_id = row.id,
                error = %e,
                "[move_session] storing started_at failed"
            );
        }
        if let Some(f) = snap.row.friendly_name.as_deref() {
            if let Err(e) = s.set_friendly_name(&target, &tmux_name, Some(f)) {
                tracing::warn!(
                    session_id = row.id,
                    error = %e,
                    "[move_session] copying friendly_name failed"
                );
            }
        }
        // Tags are the operator's (and the in-session agent's) labels for
        // the work, not a property of the host: a move used to drop them.
        if !snap.row.tags.is_empty() {
            if let Err(e) = s.set_session_tags(row.id, &snap.row.tags) {
                tracing::warn!(
                    session_id = row.id,
                    error = %e,
                    "[move_session] copying tags failed"
                );
            }
        }
        // A pinned session stays pinned where it lands; finalise lifts the
        // source's pin before its kill.
        if snap.row.pinned_at.is_some() {
            if let Err(e) = s.set_session_pinned(row.id, snap.row.pinned_at) {
                tracing::warn!(
                    session_id = row.id,
                    error = %e,
                    "[move_session] copying the pin failed"
                );
            }
        }
        s.set_parent_session_id(row.id, Some(snap.row.id))
            .map_err(|e| {
                partial(
                    "linking the target row to its source",
                    &partial_ctx,
                    Some(row.id),
                    &e.into(),
                )
            })?;
        drop(s);
        row
    };
    // The target row exists now: its counters, as this move has seen them.
    partial_ctx.to_turn_seq = Some(new_row.turn_seq);
    partial_ctx.to_last_turn_at = new_row.last_turn_at;

    // 5. Confirm: the row is running and the transcript is in place.
    let deadline = tokio::time::Instant::now() + opts.confirm_timeout;
    let confirmed = loop {
        let size_ok = match sh(ssh, &target, &size_script(&prep.path), GIT_TIMEOUT).await {
            Ok(o) if o.status.success() => marked(&String::from_utf8_lossy(&o.stdout))
                .trim()
                .parse::<i64>()
                .is_ok_and(|n| n >= copied as i64),
            _ => false,
        };
        let row = lock(store)
            .and_then(|s| Ok(s.get_session_by_id(new_row.id)?))
            .map_err(|e| {
                partial(
                    "confirming the target is running",
                    &partial_ctx,
                    Some(new_row.id),
                    &e,
                )
            })?;
        if size_ok && row.as_ref().is_some_and(|r| r.status == "running") {
            break row;
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            break None;
        }
        tokio::time::sleep(opts.poll.min(deadline - now)).await;
        let _ = hooks.refresh_host(store, &target).await;
    };
    let Some(target_row) = confirmed else {
        return Err(partial(
            "confirming the target is running",
            &partial_ctx,
            Some(new_row.id),
            &IpcError::new(
                codes::E_TIMEOUT,
                format!(
                    "not running with its transcript within {}s",
                    opts.confirm_timeout.as_secs()
                ),
            ),
        ));
    };
    // Confirmed: refresh the counters to what this row now shows.
    partial_ctx.to_turn_seq = Some(target_row.turn_seq);
    partial_ctx.to_last_turn_at = target_row.last_turn_at;
    {
        let s = lock(store).map_err(|e| {
            partial(
                "dropping the source's grants",
                &partial_ctx,
                Some(target_row.id),
                &e,
            )
        })?;
        // The GRANTS are DROPPED — the owner's decision of
        // 2026-09-30 (spec §4.3). A grant is a statement about a ROW: it is
        // keyed on `sessions.id`, the target is a new row with a new id, and
        // the session the grantee was shown now lives on a different machine.
        // Re-granting is one click for the owner; narrowing is the safe
        // direction, so the move revokes rather than carries. This runs on the
        // SOURCE row (`snap.row.id`) and holds whether or not the source is
        // kept: a `keep_source` move leaves the old session running, and its
        // shares end with the move the owner asked for, not silently with the
        // row's reaping.
        //
        // Only now, with the target confirmed (review r18): a move that
        // stops before this point is partial with the source still live,
        // and its shares must still stand on it — nothing restores them.
        //
        // Hard too, and for the same reason the carry is: a soft-failed revoke
        // leaves a share live on a session the owner believes they have moved.
        s.revoke_all_grants_on_session(snap.row.id).map_err(|e| {
            partial(
                "revoking the source session's grants",
                &partial_ctx,
                Some(target_row.id),
                &e,
            )
        })?;
    }

    progress.start(MoveStep::Handoff);
    // 6/7. The source: check it wrote nothing since the copy, kill it (unless
    // keep_source), and only then record the move — see `finalise::finalise_source`.
    // It returns plain errors; wrapping them as PARTIAL is this call site's
    // job, not the shared step's, so a later recovery can wrap the same
    // errors differently.
    let finalise::FinaliseOutcome {
        source_killed,
        warnings: finalise_warnings,
    } = finalise::finalise_source(
        finalise::FinaliseArgs {
            source_row_id: snap.row.id,
            source_host: &src,
            source_tmux_name: &snap.row.tmux_name,
            target_row_id: target_row.id,
            target_host: &target,
            target_tmux_name: &tmux_name,
            claude_id: &id,
            branch: &snap.branch,
            stored_transcript: snap.stored_transcript.as_deref(),
            copied: located.clone(),
            transcript_bytes: copied,
            keep_source: args.keep_source,
            extra_detail: serde_json::json!({}),
        },
        store,
        ssh,
        hooks,
        Some(&carried),
    )
    .await
    .map_err(|e| {
        let step = e
            .details
            .as_ref()
            .and_then(|d| d.get("step"))
            .and_then(|v| v.as_str())
            .unwrap_or("finalising the move")
            .to_string();
        partial(&step, &partial_ctx, Some(target_row.id), &e)
    })?;
    warnings.extend(finalise_warnings);

    Ok(MoveReport {
        source_session_id: snap.row.id,
        target_session_id: target_row.id,
        from_host: src,
        to_host: target,
        tmux_name,
        claude_session_id: id,
        branch: snap.branch,
        target_cwd: cwd,
        transcript_bytes: copied,
        source_killed,
        warnings,
        carried,
        target: target_row,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh_fake::{FakeSsh, Match, Reply};
    use crate::tmux::{RemoteTmux, TmuxExec};
    use std::sync::atomic::{AtomicBool, Ordering};

    /// Review w02-5: a moved session's login follows its account, never a
    /// profile name the target has on another account or not at all.
    #[test]
    fn a_moved_login_follows_its_account() {
        use crate::store::{HostProfileRow, SignedOutLogin};
        let s = Store::open_in_memory().unwrap();
        for uuid in ["acct-a", "acct-b", "acct-c"] {
            s.upsert_account(&crate::store::AccountRow {
                uuid: uuid.into(),
                ..Default::default()
            })
            .unwrap();
        }
        s.upsert_host("htz").unwrap();
        s.set_host_account("htz", Some("acct-b")).unwrap();
        let profile = |name: &str, uuid: &str| HostProfileRow {
            name: name.into(),
            account_uuid: Some(uuid.into()),
            email: None,
            credential: None,
        };
        s.set_host_profiles("htz", &[profile("work", "acct-c"), profile("ci", "acct-a")])
            .unwrap();
        let htz = || s.get_host_row("htz").unwrap().unwrap();
        let any = |_: Option<&str>| true;
        // Same name, other account; a login on the account exists: that one.
        assert_eq!(
            target_login(&htz(), Some("work"), "acct-a", any),
            Some(Some("ci".into()))
        );
        // The host's own login is on the account.
        assert_eq!(
            target_login(&htz(), Some("missing"), "acct-b", any),
            Some(None)
        );
        // Same name, same account: kept.
        assert_eq!(
            target_login(&htz(), Some("work"), "acct-c", any),
            Some(Some("work".into()))
        );
        // No login on the account and no such profile: nothing in the
        // chain; the caller picks a signed-in, allowed login.
        assert_eq!(target_login(&htz(), Some("missing"), "acct-z", any), None);
        // A login `may` refuses is passed over.
        assert_eq!(
            target_login(&htz(), Some("work"), "acct-a", |p| p != Some("ci")),
            Some(Some("work".into()))
        );
        // Review w09-9: a login a conflict names comes after every other
        // that fits, and is still taken when it is the only one.
        let ci = |p: Option<&str>| p == Some("ci");
        assert_eq!(
            target_login_ranked(&htz(), Some("work"), "acct-a", any, ci),
            Some(Some("work".into()))
        );
        assert_eq!(
            target_login_ranked(&htz(), Some("missing"), "acct-a", any, ci),
            Some(Some("ci".into()))
        );
        // A signed-out login on the account is passed over.
        s.set_host_signed_out_logins(
            "htz",
            &[SignedOutLogin {
                profile: Some("ci".into()),
                since: 1,
                checked_at: 1,
            }],
        )
        .unwrap();
        assert_eq!(
            target_login(&htz(), Some("work"), "acct-a", any),
            Some(Some("work".into()))
        );
    }

    /// Accounts review (acct-paths-6, tests-ci-docs-2): a move never lands
    /// on a login its project forbids, on a spent daily limit or on a
    /// signed-out login. It takes a signed-in, allowed login on the target,
    /// else it is refused before anything is carried.
    #[test]
    fn a_moved_login_holds_to_the_account_rules() {
        use crate::service::account_limits::seed_usage;
        use crate::store::SignedOutLogin;
        let now = 1_000;
        // htz: its own login on personal@ (`acct-own`), profile `max2` on
        // `acct-max`. The session ran on mac under `work` (`acct-work`),
        // which htz has no login on.
        let s = Store::open_in_memory().unwrap();
        seed_usage(&s, "htz", None, "acct-own", 20.0, now);
        seed_usage(&s, "htz", Some("max2"), "acct-max", 30.0, now);
        seed_usage(&s, "mac", Some("work"), "acct-work", 10.0, now);
        let p = s
            .upsert_project("salestwins", "api", "/srv/st/api")
            .unwrap();
        let pick = |profile: Option<&str>, account: &str| {
            target_login_in(&s, p, "htz", profile, Some(account), now)
        };
        // Nothing forbidden: the host's own login, as before.
        assert_eq!(pick(Some("work"), "acct-work").unwrap(), None);
        // The host's own account is forbidden: the allowed `max2`.
        s.set_account_forbidden_projects("acct-own", &[p]).unwrap();
        assert_eq!(
            pick(Some("work"), "acct-work").unwrap().as_deref(),
            Some("max2")
        );
        // A same-name profile on a forbidden account is passed over too.
        seed_usage(&s, "htz", Some("work"), "acct-own", 5.0, now);
        assert_eq!(
            pick(Some("work"), "acct-work").unwrap().as_deref(),
            Some("max2")
        );
        // Nothing allowed left: refused, naming no login.
        s.set_account_forbidden_projects("acct-max", &[p]).unwrap();
        let e = pick(Some("work"), "acct-work").unwrap_err();
        assert_eq!(e.code, codes::E_ACCOUNT_FORBIDDEN, "{}", e.message);
        // A session already on the forbidden account, which the target
        // has a login on, is refused rather than re-billed elsewhere
        // (accounts review finding 3).
        let e = pick(Some("max2"), "acct-max").unwrap_err();
        assert_eq!(e.code, codes::E_ACCOUNT_FORBIDDEN, "{}", e.message);

        // Signed out: the host's own login gives way to a signed-in one.
        let s = Store::open_in_memory().unwrap();
        seed_usage(&s, "htz", None, "acct-own", 20.0, now);
        seed_usage(&s, "htz", Some("max2"), "acct-max", 30.0, now);
        let p = s
            .upsert_project("salestwins", "api", "/srv/st/api")
            .unwrap();
        s.set_host_signed_out_logins(
            "htz",
            &[SignedOutLogin {
                profile: None,
                since: 1,
                checked_at: 1,
            }],
        )
        .unwrap();
        assert_eq!(
            target_login_in(&s, p, "htz", Some("work"), Some("acct-work"), now)
                .unwrap()
                .as_deref(),
            Some("max2")
        );
        // A spent daily limit on the account the target holds: passed over
        // for a login with room.
        s.set_host_signed_out_logins("htz", &[]).unwrap();
        crate::service::account_limits::seed_daily_spend(&s, "acct-own", 1.0, 2.0, now);
        assert_eq!(
            target_login_in(&s, p, "htz", None, Some("acct-own"), now)
                .unwrap()
                .as_deref(),
            Some("max2")
        );
    }

    /// Review w06-6: a session whose account fleet does not know keeps its
    /// login name only where the target has that login; elsewhere it takes
    /// the target's own choice, never an empty profile at `/login`.
    #[test]
    fn a_move_with_no_known_account_keeps_its_login_name_only_where_it_exists() {
        use crate::service::account_limits::seed_usage;
        let now = 1_000;
        let s = Store::open_in_memory().unwrap();
        seed_usage(&s, "htz", None, "acct-own", 20.0, now);
        seed_usage(&s, "htz", Some("max2"), "acct-max", 30.0, now);
        let p = s.upsert_project("acme", "api", "/srv/acme/api").unwrap();
        let pick = |profile: Option<&str>| target_login_in(&s, p, "htz", profile, None, now);
        assert_eq!(pick(Some("work")).unwrap(), None, "htz has no `work`");
        assert_eq!(pick(Some("max2")).unwrap().as_deref(), Some("max2"));
        assert_eq!(pick(None).unwrap(), None);
        // A target whose logins fleet has not read yet: nothing to judge.
        s.upsert_host("new").unwrap();
        assert_eq!(
            target_login_in(&s, p, "new", Some("work"), None, now)
                .unwrap()
                .as_deref(),
            Some("work")
        );
    }

    const SID: &str = "550e8400-e29b-41d4-a716-446655440000";
    const HEAD: &str = "1111111111111111111111111111111111111111";
    const SRC_PATH: &str = "/home/a/.claude/projects/-home-a-p-o-r--claude-worktrees-feat/550e8400-e29b-41d4-a716-446655440000.jsonl";
    const TGT_CWD: &str = "/home/b/p/o/r/.claude/worktrees/feat";
    /// The source worktree the inspection reports — the directory the source
    /// memory listing is keyed by, as both its repo hint and its fallback.
    const SRC_WORKTREE: &str = "/home/a/p/o/r/.claude/worktrees/feat";
    const TGT_ENC: &str = "-home-b-p-o-r--claude-worktrees-feat";
    const TRANSCRIPT: &str =
        "{\"type\":\"user\",\"message\":{\"content\":\"hi\"}}\n{\"type\":\"assistant\"}\n";
    /// Stand-in for the git bundle's bytes.
    const BUNDLE: &str = "FAKE-BUNDLE-BYTES";
    const SRC_DIR: &str =
        "/home/a/.cache/claude-fleet/transfer/550e8400-e29b-41d4-a716-446655440000";
    const TGT_DIR: &str =
        "/home/b/.cache/claude-fleet/transfer/550e8400-e29b-41d4-a716-446655440000";
    /// The source's Claude project directory: the parent of [`SRC_PATH`], and
    /// so the directory the per-session state is packed from.
    const SRC_PROJECT_DIR: &str = "/home/a/.claude/projects/-home-a-p-o-r--claude-worktrees-feat";
    /// The target project root the memory listing is keyed by (the parent of
    /// [`TGT_CWD`]'s `.claude/worktrees/`).
    const TGT_ROOT: &str = "/home/b/p/o/r";
    const SRC_MEMORY: &str = "/home/a/.claude/projects/-home-a-p-o-r/memory";
    const TGT_MEMORY: &str = "/home/b/.claude/projects/-home-b-p-o-r/memory";
    /// The source's `MEMORY.md`: one line per memory file.
    const SRC_INDEX: &str =
        "- [New thing](new.md) - what it is\n- [Differs](differs.md) - theirs\n";

    fn tgt_path() -> String {
        format!("/home/b/.claude/projects/{TGT_ENC}/{SID}.jsonl")
    }

    /// The target's Claude project directory: the parent of [`tgt_path`], and
    /// so the directory the per-session state is merged into.
    fn tgt_project_dir() -> String {
        format!("/home/b/.claude/projects/{TGT_ENC}")
    }

    /// A listing script's stdout: the marker, then NUL-terminated records.
    fn records_out(records: &[String]) -> Reply {
        let mut stdout = out("").into_bytes();
        for r in records {
            stdout.extend_from_slice(r.as_bytes());
            stdout.push(0);
        }
        Reply::Exit {
            code: 0,
            stdout,
            stderr: Vec::new(),
        }
    }

    /// Both halves of the Claude-side state answering as a real pair of hosts
    /// would: a session directory with two files (one of which the target
    /// already has a bigger copy of), and a memory directory with one file
    /// the target lacks, one it has in another version, and an index.
    fn with_claude_state(f: &Fixture) {
        f.fake
            .on_host(
                "alpha",
                Match::script_contains("# cf-carry:state-list"),
                records_out(&[
                    "550\tsubagents/agent-aa.jsonl".into(),
                    "12\ttool-results/out1.txt".into(),
                ]),
            )
            .on_host(
                "alpha",
                Match::script_contains("# cf-carry:state-pack"),
                Reply::ok(&out(&format!("{}\t{SRC_DIR}/state.tgz\n", BUNDLE.len()))),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:state-merge"),
                Reply::ok(&out(
                    "carried\t550\tsubagents/agent-aa.jsonl\nkept\ttool-results/out1.txt\n",
                )),
            )
            .on_host(
                "alpha",
                Match::script_contains("# cf-carry:memory-list"),
                records_out(&[
                    format!("dir\t{SRC_MEMORY}\t1"),
                    "h-new\t20\tnew.md".into(),
                    "h-source\t30\tdiffers.md".into(),
                    "h-index\t40\tMEMORY.md".into(),
                ]),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:memory-list"),
                records_out(&[
                    format!("dir\t{TGT_MEMORY}\t1"),
                    "h-target\t31\tdiffers.md".into(),
                ]),
            )
            .on_host(
                "alpha",
                Match::script_contains("# cf-carry:pack"),
                Reply::ok(&out(&format!("{}\t{SRC_DIR}/memory.tgz\n", BUNDLE.len()))),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:memory-extract"),
                Reply::ok("ok\n"),
            )
            .on_host(
                "alpha",
                Match::script_contains("# cf-carry:memory-index"),
                Reply::ok(&out(&format!("present\n{SRC_INDEX}"))),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:memory-index"),
                Reply::ok(&out("absent\n")),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:memory-append"),
                Reply::ok("ok\n"),
            );
    }

    /// Every `bash -lc` script `host` was sent that carries `marker`.
    fn scripts_with(f: &Fixture, host: &str, marker: &str) -> Vec<String> {
        f.fake
            .calls_for(host)
            .into_iter()
            .filter_map(|c| c.script())
            .filter(|s| s.contains(marker))
            .collect()
    }

    /// A carry script's stdout as the real scripts print it: marker line,
    /// then the payload.
    fn out(payload: &str) -> String {
        format!("{}\n{payload}", carry::OUT_MARKER)
    }

    fn snapshot_out(bytes: usize, commits: u32) -> String {
        format!("{bytes}\t{commits}\t0\t0\t{SRC_DIR}/carry.bundle\n")
    }

    /// Test hooks: the workspace step returns a fixed cwd, tmux runs through
    /// `RemoteTmux` over the same `FakeSsh` (so a scripted `new-session`
    /// failure really fails), and "reconcile" registers started sessions.
    struct FakeHooks {
        fake: FakeSsh,
        project_id: i64,
        worktree_id: i64,
        /// Status the target row gets on reconcile.
        target_status: &'static str,
        /// `kill_tmux_session` fails.
        kill_fails: bool,
        /// `kill_tmux_session` kills, then fails in the reconcile after it.
        kill_then_reconcile_fails: bool,
        /// `kill_tmux_session` deletes the source row, as the real kill's
        /// reconcile prunes it.
        delete_source_on_kill: bool,
        /// Starting the target makes the source transcript grow (a turn
        /// taken on the source after the copy).
        grow_source_on_start: bool,
        /// Killing the source makes its transcript grow (a write that
        /// slipped in after the final check).
        grow_source_on_kill: bool,
        /// `refresh_host` fails when reconciling the target — the earliest
        /// partial call site, before any target row exists.
        refresh_target_fails: bool,
        /// The *next* `refresh_host` of the target fails, then clears itself.
        refresh_target_fails_once: AtomicBool,
        /// When set, the *next* `refresh_host` for the source host flips its
        /// Claude status to `working` before returning (a turn slipping in
        /// while a wait's retry re-checks idle), then clears itself — so it
        /// fires exactly once.
        busy_once_on_refresh: AtomicBool,
        /// When set, the *next* `refresh_host` for the source host — which a
        /// wait's real move reaches only once it has started — asks
        /// `cancel_wait` and `begin_wait` about these args, then clears
        /// itself. What they answered lands in `mid_move_answers`.
        probe_wait_mid_move: Mutex<Option<MoveSessionArgs>>,
        /// `(cancel_wait's answer, begin_wait's refusal code)` from the probe.
        mid_move_answers: Mutex<Option<(bool, Option<String>)>>,
        /// Whether `session_moved` was already on the source when the kill
        /// ran (`None` = no kill).
        moved_at_kill: Mutex<Option<bool>>,
        started: Mutex<Vec<(String, String)>>,
        /// The pane command of every `start_target` call.
        panes: Mutex<Vec<String>>,
        log: Mutex<Vec<String>>,
        /// What `pane_status` answers (the live pane of a stale-demoted
        /// source); `None` = cannot tell. Each ask is logged `pane <id>`.
        pane: Option<&'static str>,
        /// When set, `refresh_host` stamps this person as the target row's
        /// owner — a row that belongs to somebody else by the time the move
        /// tries to carry the source's owner onto it. The one way to make the
        /// carry fail without reaching into the store mid-move (multi-user M1,
        /// T5).
        target_owner: Option<i64>,
    }

    impl FakeHooks {
        fn new(fake: &FakeSsh, project_id: i64, worktree_id: i64) -> Self {
            Self {
                fake: fake.clone(),
                project_id,
                worktree_id,
                target_status: "running",
                kill_fails: false,
                kill_then_reconcile_fails: false,
                delete_source_on_kill: false,
                grow_source_on_start: false,
                grow_source_on_kill: false,
                refresh_target_fails: false,
                refresh_target_fails_once: AtomicBool::new(false),
                busy_once_on_refresh: AtomicBool::new(false),
                probe_wait_mid_move: Mutex::new(None),
                mid_move_answers: Mutex::new(None),
                moved_at_kill: Mutex::new(None),
                started: Mutex::new(Vec::new()),
                panes: Mutex::new(Vec::new()),
                log: Mutex::new(Vec::new()),
                pane: None,
                target_owner: None,
            }
        }
        fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
        /// `(host, tmux_name)` of every `start_target` call.
        fn started(&self) -> Vec<(String, String)> {
            self.started.lock().unwrap().clone()
        }
        /// Whether `kill_tmux_session` ran at all.
        fn killed_any(&self) -> bool {
            self.log().iter().any(|l| l.starts_with("kill "))
        }
        /// Whether `ensure_target_workspace` ran at all.
        fn ensured_any(&self) -> bool {
            self.log().iter().any(|l| l.starts_with("ensure "))
        }
    }

    #[async_trait::async_trait]
    impl MoveHooks for FakeHooks {
        async fn source_cwd_hint(&self, _: &Mutex<Store>, _: &SessionRow) -> Option<String> {
            Some("/home/a/p/o/r/.claude/worktrees/feat".into())
        }
        async fn ensure_target_workspace(
            &self,
            _: &Mutex<Store>,
            w: TargetWorkspace<'_>,
        ) -> Result<String, IpcError> {
            self.log
                .lock()
                .unwrap()
                .push(format!("ensure {} hint={}", w.host_alias, w.cwd_hint));
            Ok(TGT_CWD.into())
        }
        async fn start_target(
            &self,
            host: &str,
            name: &str,
            cwd: &str,
            pane_cmd: &str,
        ) -> Result<(), IpcError> {
            RemoteTmux {
                client: self.fake.clone(),
                host: host.to_string(),
            }
            .new_session(name, std::path::Path::new(cwd), pane_cmd)
            .await?;
            self.panes.lock().unwrap().push(pane_cmd.to_string());
            if self.grow_source_on_start {
                self.fake.on_host(
                    "alpha",
                    Match::script_contains("# cf-move:locate"),
                    Reply::ok(&locate_out(TRANSCRIPT.len() + 40, MTIME + 3)),
                );
            }
            self.started
                .lock()
                .unwrap()
                .push((host.to_string(), name.to_string()));
            Ok(())
        }
        async fn pane_status(&self, _: &Mutex<Store>, session_id: i64) -> Option<String> {
            self.log.lock().unwrap().push(format!("pane {session_id}"));
            self.pane.map(str::to_string)
        }
        async fn refresh_host(&self, store: &Mutex<Store>, host: &str) -> Result<(), IpcError> {
            if self.refresh_target_fails && host != "alpha" {
                return Err(IpcError::new(codes::E_SSH, "refresh failed"));
            }
            if host != "alpha" && self.refresh_target_fails_once.swap(false, Ordering::SeqCst) {
                return Err(IpcError::new(codes::E_SSH_TIMEOUT, "refresh timed out"));
            }
            if host == "alpha" && self.busy_once_on_refresh.swap(false, Ordering::SeqCst) {
                store
                    .lock()
                    .unwrap()
                    .set_claude_status_by_session_id(SID, "working")
                    .unwrap();
            }
            let probe = if host == "alpha" {
                self.probe_wait_mid_move.lock().unwrap().take()
            } else {
                None
            };
            if let Some(a) = probe {
                let cancelled = wait::cancel_wait(store, a.session_id);
                let second = wait::begin_wait(&a, store).err().map(|e| e.code);
                *self.mid_move_answers.lock().unwrap() = Some((cancelled, second));
            }
            let started = self.started.lock().unwrap().clone();
            let s = store.lock().unwrap();
            for (h, n) in started.iter().filter(|(h, _)| h == host) {
                let id = s.upsert_session(
                    n,
                    h,
                    Some(self.project_id),
                    Some(self.worktree_id),
                    1,
                    1,
                    self.target_status,
                    None,
                )?;
                // A target row that already belongs to somebody else, for the
                // owner-carry failure test. `upsert_session` is the test
                // helper, so it reads no owner reservation — which is why the
                // real create path's claim is the thing under test here.
                if let Some(other) = self.target_owner {
                    s.conn_ref().execute(
                        "UPDATE sessions SET owner_person_id = ?1, visibility = 'private' \
                          WHERE id = ?2",
                        rusqlite::params![other, id],
                    )?;
                }
            }
            Ok(())
        }
        async fn kill_tmux_session(
            &self,
            store: &Mutex<Store>,
            host: &str,
            name: &str,
        ) -> Result<(), IpcError> {
            if self.kill_fails {
                return Err(IpcError::new(codes::E_TMUX, "can't find session"));
            }
            {
                let s = store.lock().unwrap();
                let id = s.get_session(name, host).unwrap().map(|r| r.id);
                let moved = id.is_some_and(|id| {
                    s.list_session_events(id, 50)
                        .unwrap()
                        .iter()
                        .any(|e| e.kind == EVENT_MOVED)
                });
                *self.moved_at_kill.lock().unwrap() = Some(moved);
            }
            if self.grow_source_on_kill {
                self.fake.on_host(
                    "alpha",
                    Match::script_contains("# cf-move:locate"),
                    Reply::ok(&locate_out(TRANSCRIPT.len() + 99, MTIME + 9)),
                );
            }
            self.log.lock().unwrap().push(format!("kill {host} {name}"));
            if self.delete_source_on_kill {
                let s = store.lock().unwrap();
                if let Some(id) = s.get_session(name, host).unwrap().map(|r| r.id) {
                    s.delete_session(id).unwrap();
                }
            }
            if self.kill_then_reconcile_fails {
                return Err(crate::service::sessions::after_the_kill(IpcError::new(
                    codes::E_SSH_TIMEOUT,
                    "reconcile timed out",
                )));
            }
            Ok(())
        }
    }

    struct Fixture {
        store: Mutex<Store>,
        fake: FakeSsh,
        source_id: i64,
        project_id: i64,
        worktree_id: i64,
    }

    const MTIME: usize = 1_789_000_000;

    fn locate_out(size: usize, mtime: usize) -> String {
        format!("{size}\t{mtime}\t{SRC_PATH}\n")
    }

    fn inspection(porcelain: &str, rsha: &str, ahead: &str) -> String {
        inspection_midop(porcelain, rsha, ahead, "")
    }

    fn inspection_midop(porcelain: &str, rsha: &str, ahead: &str, midop: &str) -> String {
        format!(
            "/home/a/p/o/r/.claude/worktrees/feat\x1e{porcelain}\x1e{HEAD}\x1efeat\x1e{rsha}\x1e{ahead}\x1e{midop}"
        )
    }

    /// alpha → beta, source clean + pushed, a small transcript.
    fn fixture() -> Fixture {
        fixture_on(Store::open_in_memory().unwrap())
    }

    /// [`fixture`] with every event recorded, for the progress tests.
    fn recorded_fixture() -> (Fixture, std::sync::Arc<crate::events::RecordingEventBus>) {
        let bus = std::sync::Arc::new(crate::events::RecordingEventBus::new());
        let dyn_bus: std::sync::Arc<dyn crate::events::EventBus> = bus.clone();
        let f = fixture_on(Store::open_with_bus_in_memory(dyn_bus).unwrap());
        bus.take(); // the fixture's own row events
        (f, bus)
    }

    /// The recorded `move:progress` events as `<step>:<state>`.
    fn progress_of(f: &Fixture, bus: &crate::events::RecordingEventBus) -> Vec<String> {
        let prefix = format!("move:progress:{}:", f.source_id);
        bus.take()
            .into_iter()
            .filter_map(|e| e.strip_prefix(&prefix).map(str::to_string))
            .collect()
    }

    fn fixture_on(s: Store) -> Fixture {
        for h in ["alpha", "beta"] {
            s.insert_host(h, None).unwrap();
            s.update_host_probe(h, true, None, None, 1).unwrap();
            s.set_host_provisioned(h, true).unwrap();
        }
        let pid = s.upsert_project("o", "r", "/local/o/r").unwrap();
        let wid = s
            .upsert_worktree(
                pid,
                "feat",
                "/local/o/r/.claude/worktrees/feat",
                Some("feat"),
            )
            .unwrap();
        let id = s
            .upsert_session(
                "dev-o-r--feat",
                "alpha",
                Some(pid),
                Some(wid),
                1,
                1,
                "running",
                None,
            )
            .unwrap();
        s.set_claude_session_id(id, SID).unwrap();
        s.set_claude_status_by_session_id(SID, "idle").unwrap();
        s.set_friendly_name("alpha", "dev-o-r--feat", Some("Feat work"))
            .unwrap();
        s.set_session_tags(id, &["ABC-123".to_string(), "wip".to_string()])
            .unwrap();
        // beta's projects root → the layout hint is exactly TGT_CWD.
        s.set_setting("projects.base_path", r#"{"beta":"~/p"}"#)
            .unwrap();
        let fake = FakeSsh::new();
        fake.with_home("/home/b");
        fake.on_host(
            "alpha",
            Match::script_contains("# cf-move:inspect"),
            Reply::ok(&inspection("", HEAD, "0")),
        )
        .on_host(
            "alpha",
            Match::script_contains("# cf-move:locate"),
            Reply::ok(&locate_out(TRANSCRIPT.len(), MTIME)),
        )
        .on_host(
            "alpha",
            Match::script_contains("# cf-move:read"),
            Reply::ok(TRANSCRIPT),
        )
        .on_host(
            "beta",
            Match::script_contains("# cf-move:prep"),
            Reply::ok(&format!("{HEAD}\t{TGT_ENC}\t{}\t-1\n", tgt_path())),
        )
        .on_host(
            "beta",
            Match::script_contains("# cf-move:size"),
            Reply::ok(&format!("{}\n", TRANSCRIPT.len())),
        )
        // The carry: a target that already has the clone, nothing unpushed,
        // a clean replay and no git-ignored files worth carrying.
        .on_host(
            "beta",
            Match::script_contains("# cf-carry:seed"),
            Reply::ok(&out("existing\n")),
        )
        .on_host(
            "beta",
            Match::script_contains("# cf-carry:haves"),
            Reply::ok(&out(&format!("{TGT_DIR}\n{HEAD}\n"))),
        )
        .on_host(
            "alpha",
            Match::script_contains("# cf-carry:snapshot"),
            Reply::ok(&out(&snapshot_out(BUNDLE.len(), 0))),
        )
        .on_host(
            "alpha",
            Match::script_contains("# cf-carry:chunk"),
            Reply::ok(&out(BUNDLE)),
        )
        .on_host(
            "beta",
            Match::script_contains("# cf-carry:fetch"),
            Reply::ok("ok\n"),
        )
        .on_host(
            "beta",
            Match::script_contains("# cf-carry:apply"),
            Reply::ok(&out("")),
        )
        .on_host(
            "alpha",
            Match::script_contains("# cf-carry:ignored-list"),
            Reply::ok(&out("")),
        )
        // …and no Claude-side state either: no per-session directory, and a
        // project whose memory directory does not exist.
        .on_host(
            "alpha",
            Match::script_contains("# cf-carry:state-list"),
            Reply::ok(&out("")),
        )
        .on_host(
            "alpha",
            Match::script_contains("# cf-carry:memory-list"),
            records_out(&[format!("dir\t{SRC_MEMORY}\t0")]),
        );
        Fixture {
            store: Mutex::new(s),
            fake,
            source_id: id,
            project_id: pid,
            worktree_id: wid,
        }
    }

    fn fast() -> MoveOptions {
        MoveOptions {
            confirm_timeout: Duration::from_millis(150),
            poll: Duration::from_millis(10),
        }
    }

    /// r18-M2: a move to `local` must not reuse a remote worktree row's
    /// path (the source host's own path) as the local cwd.
    #[test]
    fn only_a_local_worktree_rows_path_is_a_local_path() {
        let f = fixture();
        let s = f.store.lock().unwrap();
        let snap = snapshot(&s, &args(&f, false)).unwrap();
        assert_eq!(
            snap.worktree_path.as_deref(),
            Some("/local/o/r/.claude/worktrees/feat")
        );
        let remote = s
            .upsert_worktree_on(
                "alpha",
                f.project_id,
                "feat",
                "/home/alpha/p/o/r/.claude/worktrees/feat",
                Some("feat"),
            )
            .unwrap();
        let id = s
            .upsert_session(
                "dev-o-r--feat",
                "alpha",
                Some(f.project_id),
                Some(remote),
                1,
                1,
                "running",
                None,
            )
            .unwrap();
        assert_eq!(id, f.source_id);
        let snap = snapshot(&s, &args(&f, false)).unwrap();
        assert_eq!(snap.worktree_id, remote);
        assert_eq!(snap.worktree_path, None, "the layout path is used instead");
    }

    /// Accounts review finding 3: the login a moved session lands on is
    /// held to the project's forbidden accounts. The snapshot refuses (so
    /// the dry run does, and nothing was touched), or takes an allowed
    /// login on the target when the session's account has none there.
    #[test]
    fn a_move_never_lands_on_a_login_the_project_forbids() {
        use crate::service::account_limits::seed_usage;
        let f = fixture();
        let s = f.store.lock().unwrap();
        let now = crate::store::now_unix();
        seed_usage(&s, "alpha", None, "acct-w", 10.0, now);
        seed_usage(&s, "beta", None, "acct-x", 10.0, now);
        // Nothing forbidden: the target's own login takes it.
        assert_eq!(snapshot(&s, &args(&f, false)).unwrap().launch.profile, None);
        s.set_account_forbidden_projects("acct-x", &[f.project_id])
            .unwrap();
        let err = snapshot(&s, &args(&f, false)).err().expect("refused");
        assert_eq!(err.code, codes::E_ACCOUNT_FORBIDDEN, "{err:?}");
        // An allowed login on the target takes the session instead.
        seed_usage(&s, "beta", Some("work"), "acct-y", 10.0, now);
        assert_eq!(
            snapshot(&s, &args(&f, false))
                .unwrap()
                .launch
                .profile
                .as_deref(),
            Some("work")
        );
        // The session's own account, forbidden and signed in on the target:
        // refused rather than moved to another account.
        s.set_account_forbidden_projects("acct-w", &[f.project_id])
            .unwrap();
        seed_usage(&s, "beta", Some("same"), "acct-w", 10.0, now);
        let err = snapshot(&s, &args(&f, false)).err().expect("refused");
        assert_eq!(err.code, codes::E_ACCOUNT_FORBIDDEN, "{err:?}");
    }

    fn args(f: &Fixture, keep_source: bool) -> MoveSessionArgs {
        MoveSessionArgs {
            session_id: f.source_id,
            target_host_alias: "beta".into(),
            keep_source,
            strict: false,
            clean_target: false,
            dry_run: false,
            when: When::Now,
            force_cross_org: false,
        }
    }

    /// A real move's `MoveOutcome` is always `Moved` — `run`/`run_with` never
    /// take `dry_run`, so a `Preview` here would mean the branch in
    /// `move_session_with` took the wrong turn.
    fn expect_moved(out: MoveOutcome) -> MoveReport {
        match out {
            MoveOutcome::Moved(rep) => *rep,
            other => panic!("run/run_with never dry_run or cancel; got {other:?}"),
        }
    }

    /// `run`, with the args mutated before the call — for the flags `run`
    /// does not take.
    async fn run_with(
        f: &Fixture,
        hooks: &FakeHooks,
        edit: impl FnOnce(&mut MoveSessionArgs),
    ) -> Result<MoveReport, IpcError> {
        let mut a = args(f, false);
        edit(&mut a);
        move_session_with(a, &f.store, &f.fake, hooks, fast())
            .await
            .map(expect_moved)
    }

    async fn run(f: &Fixture, hooks: &FakeHooks, keep: bool) -> Result<MoveReport, IpcError> {
        move_session_with(args(f, keep), &f.store, &f.fake, hooks, fast())
            .await
            .map(expect_moved)
    }

    #[tokio::test]
    async fn a_clean_move_reports_all_nine_steps_in_order() {
        let (f, bus) = recorded_fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        run(&f, &hooks, false).await.expect("move");
        assert_eq!(
            progress_of(&f, &bus),
            [
                "check:started",
                "check:done",
                "transcript:started",
                "transcript:done",
                "workspace:started",
                "workspace:done",
                "git:started",
                "git:done",
                "replay:started",
                "replay:done",
                "ignored:started",
                "ignored:done",
                "claude_state:started",
                "claude_state:done",
                "start:started",
                "start:done",
                "handoff:started",
                "handoff:done",
            ]
        );
    }

    /// Review w04-8: the prep is told the login the TARGET resumes under
    /// (`target_login_in`), which decides the `projects` directory the
    /// transcript is written to. Not the source row's login, and not none:
    /// either brings back the empty conversation of 2026-12-13.
    #[tokio::test]
    async fn the_target_prep_is_told_the_login_the_target_resumes_under() {
        use crate::service::account_limits::seed_usage;
        let prof_of = |f: &Fixture| -> String {
            f.fake
                .calls()
                .iter()
                .filter(|c| c.host == "beta")
                .filter_map(|c| c.script().map(|s| s.to_string()))
                .find(|s| s.contains("# cf-move:prep"))
                .and_then(|s| {
                    s.lines()
                        .find_map(|l| l.strip_prefix("prof="))
                        .map(|p| p.trim_matches('\'').to_string())
                })
                .expect("the prep ran")
        };
        // The target's own login.
        let f = fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        run(&f, &hooks, false).await.expect("move");
        assert_eq!(prof_of(&f), "");

        // The project forbids the account of the target's own login, so
        // the session lands on `work` there, a login the source never had.
        let f = fixture();
        {
            let s = f.store.lock().unwrap();
            let now = crate::store::now_unix();
            seed_usage(&s, "alpha", None, "acct-w", 10.0, now);
            seed_usage(&s, "beta", None, "acct-x", 10.0, now);
            s.set_account_forbidden_projects("acct-x", &[f.project_id])
                .unwrap();
            seed_usage(&s, "beta", Some("work"), "acct-y", 10.0, now);
        }
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        // Whether the rest of the move goes through is other tests' matter.
        let _ = run(&f, &hooks, false).await;
        assert_eq!(prof_of(&f), "work");
    }

    /// The target starts sourcing the session's environment, and the
    /// session scope (a secret included) follows the session to its new row.
    #[tokio::test]
    async fn move_launches_the_target_with_its_environment() {
        use crate::store::{EnvSource, EnvValue, Secret};
        const ENV_PREFIX: &str = "__fleet_env_file=\"$HOME\"/'.claude-fleet/env/";
        let f = fixture();
        {
            let s = f.store.lock().unwrap();
            s.set_env_var("global", "", "FLEET_T", &EnvValue::Plain("1".into()))
                .unwrap();
            s.set_env_var(
                "session",
                &f.source_id.to_string(),
                "SESS_SECRET",
                &EnvValue::Secret(Secret::new("sess-secret-4471")),
            )
            .unwrap();
        }
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run(&f, &hooks, false).await.expect("move");
        let panes = hooks.panes.lock().unwrap().clone();
        assert_eq!(panes.len(), 1, "{panes:?}");
        assert!(panes[0].starts_with(ENV_PREFIX), "{}", panes[0]);
        assert!(!panes[0].contains("FLEET_T=1"), "{}", panes[0]);
        assert!(!panes[0].contains("sess-secret-4471"), "{}", panes[0]);
        let body = f
            .fake
            .calls_for("beta")
            .iter()
            .filter(|c| c.is_upload())
            .filter_map(|c| c.stdin_str())
            .find(|b| b.contains("export FLEET_T="))
            .expect("the env file was uploaded to the target");
        assert!(body.contains("export FLEET_T='1'"), "{body}");
        assert!(
            body.contains("export SESS_SECRET='sess-secret-4471'"),
            "{body}"
        );
        let on_target = f
            .store
            .lock()
            .unwrap()
            .env_for_launch("beta", None, None, Some(rep.target_session_id))
            .unwrap();
        let secret = on_target
            .iter()
            .find(|(n, _)| n == "SESS_SECRET")
            .map(|(_, src)| match src {
                EnvSource::Value(v) => v.expose().to_string(),
                EnvSource::Ref(r) => panic!("a reference: {r}"),
            });
        assert_eq!(
            secret.as_deref(),
            Some("sess-secret-4471"),
            "the session scope was copied to the target row"
        );
    }

    #[tokio::test]
    async fn a_moved_outcome_keeps_every_report_field_at_the_top_level() {
        let (f, _bus) = recorded_fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        // A real report from a real (faked) move, never one built field by field.
        let rep = run(&f, &hooks, false).await.expect("the fixture moves");
        let v = serde_json::to_value(MoveOutcome::Moved(Box::new(rep.clone()))).unwrap();
        assert_eq!(v["kind"], "moved");
        assert_eq!(v["target_session_id"], rep.target_session_id);
        // The session row's own `kind` sits under `target`, untouched by the tag.
        assert_eq!(v["target"]["kind"], rep.target.kind);
        let back: MoveOutcome = serde_json::from_value(v).unwrap();
        assert!(matches!(back, MoveOutcome::Moved(_)));
    }

    /// Multi-user M1 (T5, spec §4.3). A move carries the OWNER onto the target
    /// row and DROPS the source row's shares. The two halves are one decision:
    /// the session stays the owner's wherever it runs, and a grant is a
    /// statement about a row — the target is a new row with a new id, on a
    /// machine the grantee may be the unix owner of, so the shares end here and
    /// the owner re-grants if they still want to.
    ///
    /// `keep: true` on purpose: with the source reaped, its grants would go by
    /// cascade and the revoke would prove nothing.
    #[tokio::test]
    async fn a_move_carries_the_owner_and_drops_the_sources_shares() {
        let f = fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let (ann, bob) = {
            let s = f.store.lock().unwrap();
            let ann = s.create_person("ann", None).unwrap().id;
            let bob = s.create_person("bob", None).unwrap().id;
            s.conn_ref()
                .execute(
                    "UPDATE sessions SET owner_person_id = ?1, visibility = 'private' \
                      WHERE id = ?2",
                    rusqlite::params![ann, f.source_id],
                )
                .unwrap();
            s.grant_session(
                f.source_id,
                crate::store::GrantRecipient::Person(bob),
                crate::store::GRANT_WATCH,
                ann,
            )
            .expect("ann shares her session with bob");
            (ann, bob)
        };
        let rep = run(&f, &hooks, true).await.expect("the fixture moves");
        assert_eq!(
            rep.target.owner_person_id,
            Some(ann),
            "the moved session is still ann's"
        );
        assert_eq!(rep.target.visibility, crate::store::VISIBILITY_PRIVATE);

        let s = f.store.lock().unwrap();
        assert!(
            s.grants_for_person(bob).unwrap().is_empty(),
            "bob's share does not follow the session to another host"
        );
        // Revoked, not deleted: "ann shared this and the move took it back"
        // stays answerable.
        let revoked: i64 = s
            .conn_ref()
            .query_row(
                "SELECT COUNT(*) FROM session_grants \
                  WHERE session_id = ?1 AND person_id = ?2 AND revoked_at IS NOT NULL",
                rusqlite::params![f.source_id, bob],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(revoked, 1);
    }

    /// Review r18: a move that stops before the target is confirmed is
    /// partial with the source still live, so its shares still stand.
    #[tokio::test]
    async fn a_move_that_never_confirms_the_target_keeps_the_source_shares() {
        let f = fixture();
        let mut hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        hooks.target_status = "ghost";
        let bob = {
            let s = f.store.lock().unwrap();
            let ann = s.create_person("ann", None).unwrap().id;
            let bob = s.create_person("bob", None).unwrap().id;
            s.conn_ref()
                .execute(
                    "UPDATE sessions SET owner_person_id = ?1 WHERE id = ?2",
                    rusqlite::params![ann, f.source_id],
                )
                .unwrap();
            s.grant_session(
                f.source_id,
                crate::store::GrantRecipient::Person(bob),
                crate::store::GRANT_WATCH,
                ann,
            )
            .unwrap();
            bob
        };
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_PARTIAL, "{}", err.message);
        let s = f.store.lock().unwrap();
        assert_eq!(
            s.grants_for_person(bob).unwrap().len(),
            1,
            "bob still watches the live source"
        );
    }

    /// Migration 122: a moved session keeps who started it.
    #[tokio::test]
    async fn a_move_carries_the_origin() {
        let f = fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        f.store
            .lock()
            .unwrap()
            .set_session_origin(f.source_id, &crate::store::SessionOrigin::mission(7))
            .unwrap();
        let rep = run(&f, &hooks, true).await.expect("the fixture moves");
        assert_eq!(
            (
                rep.target.origin.as_deref(),
                rep.target.origin_ref.as_deref()
            ),
            (Some("mission"), Some("7"))
        );
    }

    /// The carry is a HARD failure: it is the one write in the target-row block
    /// that is not "soft-fail like new_session, the session is live either way".
    /// A soft-failed carry would leave the target `unclaimed` on the host the
    /// caller named, where an agent that can prove the pane claims it — a move
    /// that silently gave a private session away.
    ///
    /// Driven through the hooks: the fake's reconcile stamps somebody else as
    /// the target row's owner, which is exactly what `claim_if_unclaimed`
    /// refuses.
    #[tokio::test]
    async fn a_move_whose_owner_carry_fails_aborts_rather_than_leaving_the_target_unclaimed() {
        let f = fixture();
        let mut hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let ann = {
            let s = f.store.lock().unwrap();
            let ann = s.create_person("ann", None).unwrap().id;
            let cat = s.create_person("cat", None).unwrap().id;
            s.conn_ref()
                .execute(
                    "UPDATE sessions SET owner_person_id = ?1, visibility = 'private' \
                      WHERE id = ?2",
                    rusqlite::params![ann, f.source_id],
                )
                .unwrap();
            hooks.target_owner = Some(cat);
            ann
        };
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_PARTIAL);
        assert!(
            err.message.contains("carrying the owner to the target row"),
            "the refusal must name the step: {}",
            err.message
        );
        // The source is untouched — the carry runs long before the kill — so
        // the session is still ann's, still private, and still hers to move.
        let s = f.store.lock().unwrap();
        let src = s
            .get_session_by_id(f.source_id)
            .unwrap()
            .expect("the source");
        assert_eq!(src.owner_person_id, Some(ann));
        assert_eq!(src.visibility, crate::store::VISIBILITY_PRIVATE);
    }

    #[tokio::test]
    async fn an_unresolvable_environment_refuses_the_move_and_its_preview_before_anything_is_carried(
    ) {
        use crate::store::EnvValue;
        let f = fixture();
        // `/nonexistent` is not an absolute path on Windows, and the reference
        // must be one to be stored at all.
        let reference = if cfg!(windows) {
            r"file:C:\nonexistent\fleet-move-env-test"
        } else {
            "file:/nonexistent/fleet-move-env-test"
        };
        f.store
            .lock()
            .unwrap()
            .set_env_var("global", "", "TOKEN", &EnvValue::Ref(reference.into()))
            .unwrap();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let mut a = args(&f, false);
        a.dry_run = true;
        let e = move_session_with(a, &f.store, &f.fake, &hooks, fast())
            .await
            .unwrap_err();
        assert_eq!(e.code, codes::E_ENV_UNRESOLVED, "{}", e.message);
        assert!(
            e.message.contains("TOKEN") && !e.message.contains("nonexistent"),
            "{}",
            e.message
        );
        let e = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(e.code, codes::E_ENV_UNRESOLVED, "{}", e.message);
        assert!(hooks.panes.lock().unwrap().is_empty(), "nothing launched");
        assert!(
            f.fake.calls_for("beta").is_empty(),
            "nothing reached the target: {:?}",
            f.fake.calls_for("beta").len()
        );
    }

    #[tokio::test]
    async fn dry_run_returns_a_preview_and_the_real_move_is_unchanged() {
        let (f, _bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let mut a = args(&f, false);
        a.dry_run = true;
        let out = move_session_with(a, &f.store, &f.fake, &hooks, fast())
            .await
            .expect("a dry run");
        assert!(matches!(out, MoveOutcome::Preview(_)), "{out:?}");
        // The same session can still be moved for real afterwards — the dry run
        // took no claim and left nothing behind.
        let rep = run(&f, &hooks, false).await.expect("the real move");
        assert!(rep.source_killed);
    }

    #[tokio::test]
    async fn a_refusal_in_the_check_ends_the_stream_at_check_failed() {
        let (f, bus) = recorded_fixture();
        f.fake.on_host(
            "alpha",
            Match::script_contains("# cf-move:inspect"),
            Reply::ok(&inspection(" M a.rs", HEAD, "0")),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let mut a = args(&f, false);
        a.strict = true;
        let err = move_session_with(a, &f.store, &f.fake, &hooks, fast())
            .await
            .unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_DIRTY);
        assert_eq!(progress_of(&f, &bus), ["check:started", "check:failed"]);
    }

    /// hosts F4: every writer on the target fails with ENOSPC before anyone
    /// is told why. The check runs before the transcript is read.
    #[tokio::test]
    async fn a_target_low_on_disk_is_refused_in_the_check() {
        let (f, bus) = recorded_fixture();
        {
            let s = f.store.lock().unwrap();
            s.set_host_health(
                "beta",
                &crate::tmux::HostHealthSample {
                    disk_home_free_kb: Some(1_500_000),
                    disk_home_total_kb: Some(150_000_000),
                    ..Default::default()
                },
                1,
            )
            .unwrap();
        }
        f.fake.on_host(
            "alpha",
            Match::script_contains("# cf-move:wtsize"),
            Reply::ok("2097152\t/local/o/r/.claude/worktrees/feat\n"),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_INVALID, "{}", err.message);
        assert_eq!(err.details.as_ref().unwrap()["reason"], "target_disk_low");
        assert_eq!(
            err.details.as_ref().unwrap()["needed_kb"],
            2_097_152 + 1_048_576
        );
        assert_eq!(progress_of(&f, &bus), ["check:started", "check:failed"]);
    }

    /// mefistos, 2026-11-11: `du` over a pnpm `node_modules` on a loaded
    /// disk never finished, and the size probe's error failed every move
    /// (dry runs included) with E_SSH_TIMEOUT. A size that cannot be read
    /// is unknown: the move goes on, exactly as for an unsampled target.
    #[tokio::test]
    async fn a_source_size_that_cannot_be_read_does_not_block_the_move() {
        let f = fixture();
        {
            let s = f.store.lock().unwrap();
            s.set_host_health(
                "beta",
                &crate::tmux::HostHealthSample {
                    disk_home_free_kb: Some(1_500_000),
                    disk_home_total_kb: Some(150_000_000),
                    ..Default::default()
                },
                1,
            )
            .unwrap();
        }
        f.fake.on_host(
            "alpha",
            Match::script_contains("# cf-move:wtsize"),
            Reply::SpawnError {
                message: "agent on alpha did not answer within 40s".into(),
            },
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let report = run(&f, &hooks, false).await;
        assert!(report.is_ok(), "{report:?}");
        assert!(
            f.fake
                .calls_for("alpha")
                .iter()
                .any(|c| c.command().contains("# cf-move:wtsize")),
            "the size probe ran"
        );
    }

    /// The size the check weighs leaves out what the carry never recreates
    /// (git-ignored `carry::DENYLIST` entries), and only that: a tracked
    /// `build/` is recreated by the carry, so it is counted (review w07-2).
    #[cfg(unix)]
    #[test]
    fn the_worktree_size_script_leaves_out_only_the_ignored_denylisted_entries() {
        use carry::tests::{bash, git};
        if !carry::tests::require(&["bash", "git"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let wt = tmp.path().join("wt with space");
        std::fs::create_dir_all(wt.join("src")).unwrap();
        git(&wt, &["init", "-q"]);
        std::fs::write(wt.join(".gitignore"), "node_modules/\n.next/\n").unwrap();
        std::fs::write(wt.join("src/a.txt"), vec![b'a'; 64 * 1024]).unwrap();
        let measure = || {
            let out = bash(&worktree_size_script(wt.to_str().unwrap()), &home);
            assert!(out.status.success(), "{out:?}");
            crate::ssh::last_line(&out.stdout)
                .parse::<i64>()
                .unwrap_or_else(|_| panic!("a size, got {out:?}"))
        };
        let without = measure();
        // Random bytes, so git's compression does not shrink the tracked copy.
        let blob = |n: usize| (0..n).map(|i| (i * 7919 % 251) as u8).collect::<Vec<u8>>();
        for d in ["node_modules/.pnpm/pkg", ".next/cache", "pkg/node_modules"] {
            std::fs::create_dir_all(wt.join(d)).unwrap();
            std::fs::write(wt.join(d).join("big.bin"), blob(4 * 1024 * 1024)).unwrap();
        }
        let with = measure();
        assert!(
            with < without + 1024,
            "ignored denylisted dirs counted: {without} KiB before, {with} KiB after"
        );
        // A `build/` the repository tracks is recreated, so it counts.
        std::fs::create_dir_all(wt.join("build")).unwrap();
        std::fs::write(wt.join("build/assets.bin"), blob(4 * 1024 * 1024)).unwrap();
        git(&wt, &["add", "build"]);
        let tracked = measure();
        assert!(
            tracked >= with + 4000,
            "a tracked build/ went uncounted: {with} KiB before, {tracked} KiB after"
        );
    }

    /// Review w07-4: the measurement is cut off by the script's own
    /// watchdog, `timeout` or not, and a cut-off run prints nothing
    /// (unknown), promptly.
    #[cfg(unix)]
    #[test]
    fn a_slow_worktree_size_is_cut_off_without_timeout() {
        use std::os::unix::fs::PermissionsExt;
        if !carry::tests::require(&["bash"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join("f"), "x").unwrap();
        let bin = tmp.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let du = bin.join("du");
        std::fs::write(&du, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&du, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script = format!(
            "PATH={}:\"$PATH\"\n{}",
            quote(&bin.to_string_lossy()),
            worktree_size_script_within(wt.to_str().unwrap(), 1)
        );
        let started = std::time::Instant::now();
        let out = carry::tests::bash(&script, tmp.path());
        assert!(out.status.success(), "{out:?}");
        assert_eq!(crate::ssh::last_line(&out.stdout), "", "{out:?}");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(15),
            "took {:?}",
            started.elapsed()
        );
    }

    /// An unsampled target (no health row yet) or an unmeasurable source
    /// never refuses: unknown means proceed, as everywhere else in the move.
    #[tokio::test]
    async fn an_unsampled_target_does_not_block_the_move() {
        let f = fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        assert!(run(&f, &hooks, false).await.is_ok());
    }

    #[tokio::test]
    async fn a_carry_failure_ends_the_stream_at_the_step_that_failed() {
        let (f, bus) = recorded_fixture();
        f.fake.on_host(
            "beta",
            Match::script_contains("# cf-carry:fetch"),
            Reply::fail(5, &format!("{} fetch", carry::FAILED)),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_CARRY);
        let seen = progress_of(&f, &bus);
        assert_eq!(
            seen.last().map(String::as_str),
            Some("git:failed"),
            "{seen:?}"
        );
        assert!(!seen.iter().any(|e| e.starts_with("replay:")), "{seen:?}");
    }

    /// F9: the target worktree is created, fast-forwarded and checked AFTER
    /// the fetch, so a refusal there is `replay`'s — the `git` step is over,
    /// its commits are in the target's clone, and telling the user that
    /// "carrying the git work" failed sends them after the wrong thing.
    #[tokio::test]
    async fn a_target_dirty_refusal_ends_the_stream_at_replay_failed() {
        let (f, bus) = recorded_fixture();
        f.fake.on_host(
            "beta",
            Match::script_contains("# cf-move:prep"),
            Reply::fail(9, carry::TARGET_DIRTY),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_TARGET_DIRTY, "{}", err.message);
        let seen = progress_of(&f, &bus);
        assert_eq!(
            seen.last().map(String::as_str),
            Some("replay:failed"),
            "{seen:?}"
        );
        assert!(seen.contains(&"git:done".to_string()), "{seen:?}");
    }

    /// The state a move leaves when it fails after the replay: the target
    /// worktree already holds exactly what this move is carrying.
    fn target_already_replayed(f: &Fixture, porcelain: &str) {
        f.fake
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:apply"),
                Reply::fail(9, carry::TARGET_DIRTY),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:verify"),
                Reply::ok(&out(&format!("{porcelain}\n"))),
            );
    }

    #[tokio::test]
    async fn a_target_that_already_holds_this_work_is_adopted_and_the_move_completes() {
        let (f, bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        target_already_replayed(&f, " M src/lib.rs\n?? notes.txt");
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run(&f, &hooks, false).await.expect("the move completes");
        assert!(
            rep.warnings
                .iter()
                .any(|w| w.contains("already held exactly this work")),
            "{:?}",
            rep.warnings
        );
        let seen = progress_of(&f, &bus);
        assert!(seen.contains(&"replay:done".to_string()), "{seen:?}");
        assert!(!seen.iter().any(|e| e == "replay:failed"), "{seen:?}");
    }

    /// An adopted target still has to match the source exactly: the adopt
    /// only decides not to WRITE, never that the result is correct. When the
    /// verify script's porcelain differs from the source's own, the move
    /// must fail like any other replay mismatch — `E_MOVE_CARRY`, and the
    /// progress stream ending at `replay:failed`, not `replay:done` (closing
    /// the step early on the strength of the adopt, before this check runs,
    /// was exactly the bug this test guards against).
    #[tokio::test]
    async fn an_adopted_target_whose_porcelain_mismatches_still_fails_the_move() {
        let (f, bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        // The source's dirty set is " M src/lib.rs\n?? notes.txt"
        // (`dirty_unpushed_carry`); this verify payload swaps `notes.txt`
        // for an untracked file the source never had.
        target_already_replayed(&f, " M src/lib.rs\n?? other.txt");
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_CARRY, "{}", err.message);
        let seen = progress_of(&f, &bus);
        assert_eq!(
            seen.last().map(String::as_str),
            Some("replay:failed"),
            "{seen:?}"
        );
        assert!(!seen.iter().any(|e| e == "replay:done"), "{seen:?}");
    }

    #[tokio::test]
    async fn stale_leftovers_are_ours_and_name_their_paths() {
        let (f, _bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        f.fake
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:apply"),
                Reply::fail(9, carry::TARGET_DIRTY),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:verify"),
                Reply::fail(
                    11,
                    &format!("{}\nours\tsrc/lib.rs\0", carry::LEFTOVERS_DIFFER),
                ),
            );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_TARGET_DIRTY);
        let d = err.details.clone().unwrap();
        assert_eq!(d["leftovers"], "ours");
        assert_eq!(d["ours"][0], "src/lib.rs");
        assert!(err.message.contains("src/lib.rs"), "{}", err.message);
    }

    // R-T11-2: `carry::parse_leftovers` already counts what the cap left out
    // (`Leftovers::more_ours`/`more_theirs`) — `target_dirty` must forward
    // both into `details`, not just the capped path lists, or a caller
    // offering to replace "these paths" (a destructive cleanup) understates
    // how much it is about to touch.
    #[tokio::test]
    async fn ours_leftovers_beyond_the_cap_are_counted_in_details() {
        let (f, _bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        f.fake
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:apply"),
                Reply::fail(9, carry::TARGET_DIRTY),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:verify"),
                Reply::fail(
                    11,
                    &format!(
                        "{}\nours\tsrc/lib.rs\0more\tours\t200\0",
                        carry::LEFTOVERS_DIFFER
                    ),
                ),
            );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_TARGET_DIRTY);
        let d = err.details.clone().unwrap();
        assert_eq!(d["leftovers"], "ours");
        assert_eq!(d["more_ours"], 200);
        assert_eq!(d["more_theirs"], 0);
    }

    #[tokio::test]
    async fn the_targets_own_work_is_theirs_and_is_refused_outright() {
        let (f, _bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        f.fake
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:apply"),
                Reply::fail(9, carry::TARGET_DIRTY),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:verify"),
                Reply::fail(
                    11,
                    &format!(
                        "{}\nours\tsrc/lib.rs\0theirs\ttheir_notes.md\0more\ttheirs\t7\0",
                        carry::LEFTOVERS_DIFFER
                    ),
                ),
            );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_TARGET_DIRTY);
        let d = err.details.clone().unwrap();
        assert_eq!(d["leftovers"], "theirs");
        assert_eq!(d["theirs"][0], "their_notes.md");
        assert!(err.message.contains("their_notes.md"), "{}", err.message);
        assert!(err.message.contains("7 more"), "{}", err.message);
        // R-T11-2: the count the message already speaks of ("7 more") must
        // also be machine-readable in `details`, not just prose.
        assert_eq!(d["more_theirs"], 7);
        assert_eq!(d["more_ours"], 0);
    }

    #[tokio::test]
    async fn a_verify_that_cannot_answer_keeps_todays_refusal() {
        let (f, _bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        f.fake
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:apply"),
                Reply::fail(9, carry::TARGET_DIRTY),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:verify"),
                Reply::fail(5, &format!("{} no-snapshot", carry::FAILED)),
            );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_TARGET_DIRTY);
        assert_eq!(err.details.clone().unwrap()["leftovers"], "unknown");
        assert!(
            err.message.contains("inspect them there"),
            "{}",
            err.message
        );
    }

    #[tokio::test]
    async fn a_head_mismatch_from_verify_is_never_an_adopt() {
        let (f, _bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        f.fake
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:apply"),
                Reply::fail(9, carry::TARGET_DIRTY),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:verify"),
                Reply::fail(10, &format!("{} deadbeef", carry::HEAD_MISMATCH)),
            );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_TARGET_DIRTY);
        assert_eq!(err.details.clone().unwrap()["leftovers"], "unknown");
    }

    // ── clean_target ──

    /// `dirty_unpushed_carry` leaves a standing `# cf-carry:apply` rule that
    /// succeeds with the source's own porcelain — exactly the reply a
    /// retried apply should get once the leftovers are gone. `on_host_once`
    /// overrides it for the first, failing attempt only: the fake's rules
    /// are otherwise permanent, so a plain `on_host` fail here would make
    /// EVERY attempt fail, including the retry — there would be no way to
    /// tell "dirty first, then clean" apart from "dirty always".
    #[tokio::test]
    async fn clean_target_replaces_stale_leftovers_and_then_replays() {
        let (f, bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        f.fake
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:verify"),
                Reply::fail(
                    11,
                    &format!("{}\nours\tsrc/lib.rs\0", carry::LEFTOVERS_DIFFER),
                ),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:recover"),
                Reply::ok(&out("3\n")),
            )
            // Dirty for the first apply only; the standing rule from
            // `dirty_unpushed_carry` (the source's own porcelain) answers
            // the retry after the recover.
            .on_host_once(
                "beta",
                Match::script_contains("# cf-carry:apply"),
                Reply::fail(9, carry::TARGET_DIRTY),
            );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run_with(&f, &hooks, |a| a.clean_target = true)
            .await
            .expect("the move completes");
        assert!(
            rep.warnings.iter().any(|w| w.contains("3 path(s)")),
            "{:?}",
            rep.warnings
        );
        let seen = progress_of(&f, &bus);
        assert!(seen.contains(&"replay:warned".to_string()), "{seen:?}");
        assert_eq!(scripts_with(&f, "beta", "# cf-carry:recover").len(), 1);
    }

    /// A cleanup whose count could not be read must not borrow one from the
    /// `ours` list: that list is capped at `carry::LEFTOVER_CAP`, so 200
    /// leftovers with an unreadable count would report 50. No number is the
    /// honest answer.
    #[tokio::test]
    async fn a_cleanup_with_an_unreadable_count_claims_no_count() {
        let (f, _bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        f.fake
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:verify"),
                Reply::fail(
                    11,
                    &format!("{}\nours\tsrc/lib.rs\0", carry::LEFTOVERS_DIFFER),
                ),
            )
            // The recover ran, but its payload is not a number.
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:recover"),
                Reply::ok(&out("who knows\n")),
            )
            .on_host_once(
                "beta",
                Match::script_contains("# cf-carry:apply"),
                Reply::fail(9, carry::TARGET_DIRTY),
            );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run_with(&f, &hooks, |a| a.clean_target = true)
            .await
            .expect("the move completes");
        let replaced: Vec<&String> = rep
            .warnings
            .iter()
            .filter(|w| w.contains("unfinished earlier transfer had left"))
            .collect();
        assert_eq!(replaced.len(), 1, "{:?}", rep.warnings);
        assert!(
            !replaced[0].contains("path(s)"),
            "a count nobody could read must not be invented: {:?}",
            replaced[0]
        );
    }

    #[tokio::test]
    async fn clean_target_never_touches_the_targets_own_work() {
        let (f, _bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        f.fake
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:apply"),
                Reply::fail(9, carry::TARGET_DIRTY),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:verify"),
                Reply::fail(
                    11,
                    &format!("{}\ntheirs\ttheir_notes.md\0", carry::LEFTOVERS_DIFFER),
                ),
            );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run_with(&f, &hooks, |a| a.clean_target = true)
            .await
            .unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_TARGET_DIRTY);
        assert_eq!(err.details.clone().unwrap()["leftovers"], "theirs");
        assert!(
            scripts_with(&f, "beta", "# cf-carry:recover").is_empty(),
            "the recover script must never run for the target's own work"
        );
    }

    #[tokio::test]
    async fn without_the_flag_stale_leftovers_are_only_refused() {
        let (f, _bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        f.fake
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:apply"),
                Reply::fail(9, carry::TARGET_DIRTY),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:verify"),
                Reply::fail(
                    11,
                    &format!("{}\nours\tsrc/lib.rs\0", carry::LEFTOVERS_DIFFER),
                ),
            );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.details.clone().unwrap()["leftovers"], "ours");
        assert!(scripts_with(&f, "beta", "# cf-carry:recover").is_empty());
    }

    /// An unparseable `LEFTOVERS_DIFFER` reply also comes back from
    /// `classify_target` as `Adopted::Ours` with an EMPTY `ours` list (see
    /// `parse_leftovers`'s tolerance for a truncated/unknown stream) — so
    /// `clean_target` must never run the rollback on that verdict: nobody
    /// could actually read what it would be replacing.
    #[tokio::test]
    async fn clean_target_refuses_when_the_leftovers_could_not_be_read() {
        let (f, _bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        f.fake
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:apply"),
                Reply::fail(9, carry::TARGET_DIRTY),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:verify"),
                Reply::fail(
                    11,
                    &format!("{}\ngarbage-with-no-tabs", carry::LEFTOVERS_DIFFER),
                ),
            );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run_with(&f, &hooks, |a| a.clean_target = true)
            .await
            .unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_TARGET_DIRTY);
        assert_eq!(err.details.clone().unwrap()["leftovers"], "ours");
        assert!(
            scripts_with(&f, "beta", "# cf-carry:recover").is_empty(),
            "an unparseable reply must never drive the rollback"
        );
    }

    /// F8: the confirm wait is inside the `start` step, so a target that
    /// never comes up ends the stream there.
    #[tokio::test]
    async fn a_confirm_timeout_ends_the_stream_at_start_failed() {
        let (f, bus) = recorded_fixture();
        let mut hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        hooks.target_status = "ghost";
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_PARTIAL, "{}", err.message);
        let seen = progress_of(&f, &bus);
        assert_eq!(
            seen.last().map(String::as_str),
            Some("start:failed"),
            "{seen:?}"
        );
        assert!(!seen.iter().any(|e| e.starts_with("handoff:")), "{seen:?}");
    }

    /// F8: retiring the source is the `handoff` step; a kill that fails is
    /// that step failing, not the move never getting there.
    #[tokio::test]
    async fn a_kill_failure_ends_the_stream_at_handoff_failed() {
        let (f, bus) = recorded_fixture();
        let mut hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        hooks.kill_fails = true;
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_PARTIAL, "{}", err.message);
        let seen = progress_of(&f, &bus);
        assert_eq!(
            seen.last().map(String::as_str),
            Some("handoff:failed"),
            "{seen:?}"
        );
    }

    /// Review r18 M4: a kill that landed but whose trailing reconcile failed
    /// is a finished move with a warning, not "both alive".
    #[tokio::test]
    async fn a_kill_that_landed_before_its_reconcile_failed_finishes_the_move() {
        let f = fixture();
        let mut hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        hooks.kill_then_reconcile_fails = true;
        let rep = run(&f, &hooks, false).await.expect("the move finishes");
        assert!(
            rep.warnings
                .iter()
                .any(|w| w.contains("was killed, but the reconcile after the kill failed")),
            "{:?}",
            rep.warnings
        );
    }

    /// F8: `keep_source` skips the kill, not the step — the sheet must still
    /// see all nine steps finish.
    #[tokio::test]
    async fn keep_source_still_reports_all_nine_steps_done() {
        let (f, bus) = recorded_fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        run(&f, &hooks, true).await.expect("move");
        let seen = progress_of(&f, &bus);
        assert_eq!(
            seen,
            MoveStep::ALL
                .iter()
                .flat_map(|s| [
                    format!("{}:started", s.as_str()),
                    format!("{}:done", s.as_str())
                ])
                .collect::<Vec<_>>()
        );
    }

    /// A bus that keeps the whole [`crate::events::RowChange`] rather than
    /// the recorder's `<name>:<key>` line: the payload is what the frontend
    /// applies, and the recorder's key cannot show a wrong `index`, a
    /// missing `to_host` or a `detail` leaking onto a failure.
    struct CapturingBus(std::sync::Mutex<Vec<crate::events::RowChange>>);

    impl crate::events::EventBus for CapturingBus {
        fn emit(&self, e: &crate::events::RowChange) {
            self.0.lock().unwrap().push(e.clone());
        }
    }

    impl CapturingBus {
        /// Every `move:progress` payload, in emit order.
        fn move_payloads(&self) -> Vec<serde_json::Value> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .filter(|e| e.name() == "move:progress")
                .map(|e| e.payload())
                .collect()
        }
    }

    fn captured_fixture() -> (Fixture, std::sync::Arc<CapturingBus>) {
        let bus = std::sync::Arc::new(CapturingBus(std::sync::Mutex::new(Vec::new())));
        let dyn_bus: std::sync::Arc<dyn crate::events::EventBus> = bus.clone();
        let f = fixture_on(Store::open_with_bus_in_memory(dyn_bus).unwrap());
        bus.0.lock().unwrap().clear(); // the fixture's own row events
        (f, bus)
    }

    /// F8: the whole wire shape of one step boundary, not just its key —
    /// `index`/`total` are what the chip counts with, `to_host` is what the
    /// sheet titles itself with, and `detail` must carry a count on a
    /// success and nothing at all on a failure (it would be the first place
    /// a path or a stderr line could escape).
    #[tokio::test]
    async fn a_step_event_carries_its_index_host_and_count() {
        let (f, bus) = captured_fixture();
        dirty_unpushed_carry(&f);
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        run(&f, &hooks, false).await.expect("the carried move");
        let payloads = bus.move_payloads();
        let git_done = payloads
            .iter()
            .find(|p| p["step"] == "git" && p["state"] == "done")
            .unwrap_or_else(|| panic!("no git:done in {payloads:?}"));
        assert_eq!(git_done["session_id"], f.source_id);
        assert_eq!(git_done["to_host"], "beta");
        assert_eq!(git_done["index"], 4);
        assert_eq!(git_done["total"], 9);
        // `dirty_unpushed_carry` carries two commits AND two dirty entries
        // (` M src/lib.rs`, `?? notes.txt`). The detail names both: it used
        // to say only "2 commits", hiding the files the move carried.
        assert_eq!(git_done["detail"], "2 commits, 2 files");

        // And a failing move: every `failed` event says only which step.
        let (f, bus) = captured_fixture();
        f.fake.on_host(
            "beta",
            Match::script_contains("# cf-carry:fetch"),
            Reply::fail(5, &format!("{} fetch", carry::FAILED)),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        run(&f, &hooks, false).await.unwrap_err();
        let failed: Vec<serde_json::Value> = bus
            .move_payloads()
            .into_iter()
            .filter(|p| p["state"] == "failed")
            .collect();
        assert_eq!(failed.len(), 1, "{failed:?}");
        for p in &failed {
            assert_eq!(p["detail"], serde_json::Value::Null, "{p}");
        }
    }

    #[tokio::test]
    async fn a_step_that_only_warns_reports_warned_and_the_move_goes_on() {
        let (f, bus) = recorded_fixture();
        let mut listed = out("").into_bytes();
        listed.extend_from_slice(b"4\t.env\0");
        f.fake
            .on_host(
                "alpha",
                Match::script_contains("# cf-carry:ignored-list"),
                Reply::Exit {
                    code: 0,
                    stdout: listed,
                    stderr: Vec::new(),
                },
            )
            .on_host(
                "alpha",
                Match::script_contains("# cf-carry:ignored-pack"),
                Reply::fail(5, &format!("{} tar", carry::FAILED)),
            );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        run(&f, &hooks, false)
            .await
            .expect("the move still succeeds");
        let seen = progress_of(&f, &bus);
        assert!(seen.contains(&"ignored:warned".to_string()), "{seen:?}");
        assert_eq!(seen.last().map(String::as_str), Some("handoff:done"));
    }

    #[tokio::test]
    async fn a_refusal_before_the_first_step_reports_nothing() {
        let (f, bus) = recorded_fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let _claim = MoveClaim::acquire(&f.store, f.source_id).unwrap();
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_INVALID_STATE);
        assert!(progress_of(&f, &bus).is_empty());
    }

    fn events(f: &Fixture, id: i64) -> Vec<(String, Option<String>)> {
        f.store
            .lock()
            .unwrap()
            .list_session_events(id, 50)
            .unwrap()
            .into_iter()
            .map(|e| (e.kind, e.detail))
            .collect()
    }

    fn assert_source_untouched(f: &Fixture, hooks: &FakeHooks) {
        assert!(
            !hooks.log().iter().any(|l| l.starts_with("kill")),
            "source must not be killed: {:?}",
            hooks.log()
        );
        let s = f.store.lock().unwrap();
        let row = s.get_session_by_id(f.source_id).unwrap().unwrap();
        assert_eq!(row.status, "running");
        assert_eq!(row.host_alias, "alpha");
        drop(s);
        assert!(
            events(f, f.source_id).iter().all(|(k, _)| k != EVENT_MOVED),
            "no session_moved on a failed move"
        );
        assert!(
            f.fake
                .calls_for("alpha")
                .iter()
                .all(|c| !c.command().contains("kill-session")),
            "no tmux kill on the source"
        );
    }

    #[tokio::test]
    async fn the_target_inherits_the_usage_cursor_and_carries_totals_only_when_the_source_dies() {
        for keep_source in [false, true] {
            let f = fixture();
            f.store
                .lock()
                .unwrap()
                .apply_usage(
                    f.source_id,
                    "alpha",
                    &crate::store::UsageDelta {
                        reset: false,
                        totals: crate::store::UsageTotals {
                            input_tokens: 40,
                            cost_micros: 200,
                            ..Default::default()
                        },
                        model: Some("claude-opus-5".into()),
                        offset: 3,
                        source: "older.jsonl".into(),
                        last_msg_id: Some("msg_1".into()),
                        last_msg_usage: Some("40,0,0,0,0".into()),
                        now: 1,
                        by_day: Vec::new(),
                        backfill_until: None,
                    },
                )
                .unwrap();
            let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
            let rep = run(&f, &hooks, keep_source).await.expect("move");
            let s = f.store.lock().unwrap();
            let c = s
                .list_usage_cursors("beta")
                .unwrap()
                .into_iter()
                .find(|c| c.session_id == rep.target_session_id)
                .expect("target cursor");
            // The source was reading another file: the target starts after
            // the copied prefix, so only lines appended after the move count.
            assert_eq!(c.offset_bytes, TRANSCRIPT.len() as i64, "{keep_source}");
            assert_eq!(c.source.as_deref(), Some(format!("{SID}.jsonl").as_str()));
            let usage = s
                .get_session_by_id(rep.target_session_id)
                .unwrap()
                .unwrap()
                .usage;
            let expected = if keep_source { 0 } else { 40 };
            assert_eq!(usage.usage_input_tokens, expected, "{keep_source}");
        }
    }

    #[tokio::test]
    async fn the_work_follows_a_move_and_is_copied_to_a_fork() {
        for keep_source in [false, true] {
            let f = fixture();
            let link = f
                .store
                .lock()
                .unwrap()
                .link_session_work(
                    f.source_id,
                    crate::store::WorkTarget::Key("ABC-1"),
                    "manual",
                )
                .unwrap();
            let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
            let rep = run(&f, &hooks, keep_source).await.expect("move");
            let s = f.store.lock().unwrap();
            let links = s.session_work_links(rep.target_session_id).unwrap();
            assert_eq!(links.len(), 1, "{keep_source}");
            assert_eq!(links[0].ref_key.as_deref(), Some("ABC-1"));
            if keep_source {
                assert_eq!(links[0].source, "forked");
                assert_eq!(s.session_work_links(f.source_id).unwrap()[0].id, link.id);
            } else {
                assert_eq!(links[0].id, link.id, "the same link, re-pointed");
            }
        }
    }

    /// A live link that would cross the org boundary on the target (the
    /// source's host is in Company A, the target's in Company B) refuses the
    /// move — `E_FORBIDDEN`, the same `cross_org` details a refused link
    /// carries, before anything is copied — unless `force_cross_org`, which
    /// carries it as is and warns, naming it. Unassigned hosts, or one org
    /// for both, warn of nothing.
    #[tokio::test]
    async fn a_link_crossing_the_org_boundary_is_refused_unless_forced_and_then_warned() {
        let f = fixture();
        let (a, b) = {
            let s = f.store.lock().unwrap();
            let a = s.add_org("Company A", None, false).unwrap().id;
            let b = s.add_org("Company B", None, false).unwrap().id;
            s.set_host_org("alpha", Some(a)).unwrap();
            s.link_session_work(
                f.source_id,
                crate::store::WorkTarget::Key("ABC-1"),
                "manual",
            )
            .unwrap();
            (a, b)
        };
        // Same org on both hosts: no crossing.
        f.store
            .lock()
            .unwrap()
            .set_host_org("beta", Some(a))
            .unwrap();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run(&f, &hooks, true).await.expect("move");
        assert!(rep.warnings.is_empty(), "{:?}", rep.warnings);

        let f = fixture();
        {
            let s = f.store.lock().unwrap();
            let a = s.add_org("Company A", None, false).unwrap().id;
            let b = s.add_org("Company B", None, false).unwrap().id;
            s.set_host_org("alpha", Some(a)).unwrap();
            s.set_host_org("beta", Some(b)).unwrap();
            s.link_session_work(
                f.source_id,
                crate::store::WorkTarget::Key("ABC-1"),
                "manual",
            )
            .unwrap();
        }
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let e = run(&f, &hooks, false)
            .await
            .expect_err("the crossing is refused unless forced");
        assert_eq!(e.code, codes::E_FORBIDDEN, "{}", e.message);
        assert!(
            e.message.contains("ABC-1") && e.message.contains("beta"),
            "{}",
            e.message
        );
        assert!(e.message.contains("force_cross_org"), "{}", e.message);
        assert_eq!(
            e.details,
            Some(serde_json::json!({
                "cross_org": true, "work_org_id": a, "session_org_id": b
            })),
            "the shape `check_cross_org` gives a refused link"
        );
        assert_source_untouched(&f, &hooks);
        assert_eq!(
            f.store
                .lock()
                .unwrap()
                .session_work_links(f.source_id)
                .unwrap()
                .len(),
            1,
            "the link stays on the source"
        );
        assert!(
            !f.fake
                .calls_for("beta")
                .iter()
                .any(|c| c.stdin.is_some()
                    || c.script().is_some_and(|s| s.contains("tmux new-session"))),
            "nothing was copied to or started on the target before the refusal"
        );

        let rep = run_with(&f, &hooks, |a| a.force_cross_org = true)
            .await
            .expect("forced, the move is not refused");
        let w = rep
            .warnings
            .iter()
            .find(|w| w.contains("ABC-1") && w.contains("org boundary"))
            .unwrap_or_else(|| panic!("{:?}", rep.warnings));
        assert!(w.contains("beta"), "{w}");
        let s = f.store.lock().unwrap();
        let links = s.session_work_links(rep.target_session_id).unwrap();
        assert_eq!(links.len(), 1, "the link followed the move, as is");
    }

    #[tokio::test]
    async fn happy_path_copies_the_transcript_resumes_on_target_and_kills_the_source() {
        let f = fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run(&f, &hooks, false).await.expect("move");

        assert_eq!(rep.from_host, "alpha");
        assert_eq!(rep.to_host, "beta");
        assert_eq!(rep.tmux_name, "dev-o-r--feat");
        assert_eq!(rep.transcript_bytes, TRANSCRIPT.len() as u64);
        assert_eq!(rep.target_cwd, TGT_CWD);
        assert!(rep.source_killed);
        assert!(rep.warnings.is_empty(), "{:?}", rep.warnings);

        // The transcript went to the target through upload_file stdin, at the
        // path derived from the TARGET cwd.
        let uploads: Vec<_> = f
            .fake
            .calls_for("beta")
            .into_iter()
            .filter(|c| c.stdin.is_some())
            .collect();
        assert_eq!(uploads.len(), 2, "the bundle, then the transcript");
        assert_eq!(
            uploads[0].command(),
            format!("cat > {}", quote(&format!("{TGT_DIR}/carry.bundle")))
        );
        // The marker line was stripped, not relayed into the bundle.
        assert_eq!(uploads[0].stdin_str().as_deref(), Some(BUNDLE));
        assert_eq!(
            uploads[1].command(),
            format!("cat > {}", quote(&tgt_path()))
        );
        assert_eq!(uploads[1].stdin_str().as_deref(), Some(TRANSCRIPT));
        assert_eq!(rep.carried.commits, 0);

        // tmux on the target resumes the SAME conversation in the target cwd.
        let start = f
            .fake
            .calls_for("beta")
            .into_iter()
            .find_map(|c| c.script().filter(|s| s.contains("tmux new-session")))
            .expect("tmux new-session on beta");
        assert!(
            start.contains(&format!("--resume '\\''{SID}'\\''")),
            "{start}"
        );
        assert!(start.contains(&quote(TGT_CWD)), "{start}");
        // The workspace step got the layout-derived hint for the target.
        assert!(hooks.log().contains(&format!("ensure beta hint={TGT_CWD}")));

        // New row: parent = source, same claude id, friendly name carried.
        let s = f.store.lock().unwrap();
        let t = s.get_session_by_id(rep.target_session_id).unwrap().unwrap();
        assert_eq!(t.host_alias, "beta");
        assert_eq!(t.parent_session_id, Some(f.source_id));
        assert_eq!(t.claude_session_id.as_deref(), Some(SID));
        assert_eq!(t.friendly_name.as_deref(), Some("Feat work"));
        assert_eq!(t.tags, vec!["ABC-123".to_string(), "wip".to_string()]);
        assert!(t.started_at.is_some());
        drop(s);

        // session_moved on both rows, with hosts, new id and byte count.
        for id in [f.source_id, rep.target_session_id] {
            let ev = events(&f, id);
            let (_, detail) = ev
                .iter()
                .find(|(k, _)| k == EVENT_MOVED)
                .unwrap_or_else(|| panic!("session_moved on {id}: {ev:?}"));
            let d: serde_json::Value = serde_json::from_str(detail.as_deref().unwrap()).unwrap();
            assert_eq!(d["from_host"], "alpha");
            assert_eq!(d["to_host"], "beta");
            assert_eq!(d["to_session_id"], rep.target_session_id);
            assert_eq!(d["bytes"], TRANSCRIPT.len() as u64);
        }
        // Source killed through the normal path, after the target confirmed —
        // and session_moved was recorded only after that kill succeeded.
        assert_eq!(hooks.log().last().unwrap(), "kill alpha dev-o-r--feat");
        assert_eq!(
            *hooks.moved_at_kill.lock().unwrap(),
            Some(false),
            "session_moved must not be recorded before the kill"
        );
    }

    #[tokio::test]
    async fn a_write_between_the_final_check_and_the_kill_is_a_warning() {
        let f = fixture();
        let mut hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        hooks.grow_source_on_kill = true;
        let rep = run(&f, &hooks, false)
            .await
            .expect("the move still completes");
        assert!(rep.source_killed);
        assert!(
            rep.warnings
                .iter()
                .any(|w| w.contains("after the final check") && w.contains("last turn")),
            "{:?}",
            rep.warnings
        );
        assert!(events(&f, f.source_id)
            .iter()
            .any(|(k, _)| k == EVENT_MOVED));
    }

    #[tokio::test]
    async fn a_partial_move_records_session_move_partial_not_session_moved() {
        for case in ["kill_fails", "source_changed", "never_confirmed"] {
            let f = fixture();
            let mut hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
            match case {
                "kill_fails" => hooks.kill_fails = true,
                "source_changed" => hooks.grow_source_on_start = true,
                _ => hooks.target_status = "ghost",
            }
            let err = run(&f, &hooks, false).await.unwrap_err();
            assert_eq!(err.code, codes::E_MOVE_PARTIAL, "{case}: {}", err.message);
            let details = err.details.clone().expect("details");
            let tid = details["target_session_id"].as_i64().expect("target id");
            for id in [f.source_id, tid] {
                let ev = events(&f, id);
                assert!(
                    ev.iter().all(|(k, _)| k != EVENT_MOVED),
                    "{case}: no session_moved on {id}: {ev:?}"
                );
                let (_, detail) = ev
                    .iter()
                    .find(|(k, _)| k == EVENT_MOVE_PARTIAL)
                    .unwrap_or_else(|| panic!("{case}: session_move_partial on {id}: {ev:?}"));
                let d: serde_json::Value =
                    serde_json::from_str(detail.as_deref().unwrap()).unwrap();
                assert_eq!(d["step"], details["step"], "{case}");
                assert_eq!(d["to_session_id"], tid);
                assert_eq!(d["to_host"], "beta");
            }
        }
    }

    /// A re-point that fails before the kill puts back the ones before it:
    /// the source lives on, so its identity and its queued prompts must not
    /// stay on the target.
    #[tokio::test]
    async fn a_failed_task_repoint_puts_the_participant_and_prompts_back() {
        let (f, _bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        let (pid, prompt, task) = {
            let s = f.store.lock().unwrap();
            let pid = s.ensure_participant_for_session(f.source_id).unwrap();
            let prompt = s.insert_deferred_prompt(f.source_id, "later", 1).unwrap();
            let note = crate::store::NewReviewNote {
                path: "a.rs".into(),
                line: Some(1),
                side: "new".into(),
                quote: None,
                body: "x".into(),
            };
            s.insert_review_notes(f.source_id, "rn-1", &[note], "Ada", None, 1)
                .unwrap();
            s.record_prompt_author(f.source_id, "later", "Ada", None, 1)
                .unwrap();
            let task = s.insert_task(None, Some(f.source_id), "w", "n1").unwrap();
            s.conn_for_test()
                .execute_batch(
                    "CREATE TEMP TRIGGER no_task_repoint BEFORE UPDATE OF worker_session_id \
                     ON tasks BEGIN SELECT RAISE(ABORT, 'refused'); END;",
                )
                .unwrap();
            (pid, prompt, task)
        };
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_PARTIAL, "{}", err.message);
        let s = f.store.lock().unwrap();
        assert_eq!(
            s.participant_by_id(pid).unwrap().unwrap().session_id,
            Some(f.source_id)
        );
        assert_eq!(
            s.get_deferred_prompt(prompt).unwrap().unwrap().session_id,
            f.source_id
        );
        assert_eq!(s.review_notes(f.source_id).unwrap().len(), 1, "notes back");
        assert_eq!(
            s.prompt_authors(f.source_id, 0).unwrap().len(),
            1,
            "authors back"
        );
        assert_eq!(
            s.get_task(task.id).unwrap().unwrap().worker_session_id,
            Some(f.source_id)
        );
        assert!(s.get_session_by_id(f.source_id).unwrap().is_some());
    }

    /// Review w16-2: who sent each prompt follows a move (and is copied to
    /// a fork), so a colleague's prompts do not read as the reader's own;
    /// review w16-1: a lead with a finished and an open task on one mission
    /// is counted once by it after the move.
    #[tokio::test]
    async fn prompt_authors_and_mission_spend_follow_a_move() {
        for keep_source in [false, true] {
            let f = fixture();
            let (m, done) = {
                let s = f.store.lock().unwrap();
                s.record_prompt_author(f.source_id, "fix it", "Ada · phone", Some(2), 10)
                    .unwrap();
                let m = s
                    .create_mission(
                        &crate::store::NewMission {
                            name: "m",
                            goal: "g",
                            ..Default::default()
                        },
                        "fleet",
                    )
                    .unwrap()
                    .id;
                let mut tasks = Vec::new();
                for t in ["a", "b"] {
                    let item = s.create_local_work_item(None, t).unwrap().id;
                    s.set_mission_item(m, item, true, "fleet").unwrap();
                    let task = s.insert_task(None, Some(f.source_id), t, "n").unwrap();
                    s.set_task_run(task.id, item, 1, "implement").unwrap();
                    tasks.push(task.id);
                }
                s.conn_ref()
                    .execute(
                        "UPDATE tasks SET state = 'done', finished_at = 100 WHERE id = ?1",
                        [tasks[0]],
                    )
                    .unwrap();
                s.conn_ref()
                    .execute(
                        "UPDATE sessions SET usage_cost_micros = 40000000 WHERE id = ?1",
                        [f.source_id],
                    )
                    .unwrap();
                (m, tasks[0])
            };
            let mut hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
            hooks.delete_source_on_kill = true;
            let rep = run(&f, &hooks, keep_source).await.expect("move");
            let s = f.store.lock().unwrap();
            let authors = s.prompt_authors(rep.target_session_id, 0).unwrap();
            assert_eq!(authors.len(), 1, "{keep_source}");
            assert_eq!(authors[0].author, "Ada · phone");
            assert_eq!(
                s.prompt_authors(f.source_id, 0).unwrap().len(),
                usize::from(keep_source),
                "{keep_source}"
            );
            if !keep_source {
                assert!(s.get_session_by_id(f.source_id).unwrap().is_none());
                assert_eq!(s.get_task(done).unwrap().unwrap().worker_session_id, None);
                assert_eq!(s.mission_cost_micros(m).unwrap(), 40_000_000);
            }
        }
    }

    /// Review w01-3: the kill landed but its reconcile failed. The source
    /// row is removed by the move itself, so the mission still counts the
    /// lead's spend once.
    #[tokio::test]
    async fn mission_spend_is_counted_once_when_the_kills_reconcile_fails() {
        let f = fixture();
        let m = {
            let s = f.store.lock().unwrap();
            let m = s
                .create_mission(
                    &crate::store::NewMission {
                        name: "m",
                        goal: "g",
                        ..Default::default()
                    },
                    "fleet",
                )
                .unwrap()
                .id;
            let mut tasks = Vec::new();
            for t in ["a", "b"] {
                let item = s.create_local_work_item(None, t).unwrap().id;
                s.set_mission_item(m, item, true, "fleet").unwrap();
                let task = s.insert_task(None, Some(f.source_id), t, "n").unwrap();
                s.set_task_run(task.id, item, 1, "implement").unwrap();
                tasks.push(task.id);
            }
            s.conn_ref()
                .execute(
                    "UPDATE tasks SET state = 'done', finished_at = 100 WHERE id = ?1",
                    [tasks[0]],
                )
                .unwrap();
            s.conn_ref()
                .execute(
                    "UPDATE sessions SET usage_cost_micros = 40000000 WHERE id = ?1",
                    [f.source_id],
                )
                .unwrap();
            m
        };
        let mut hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        hooks.kill_then_reconcile_fails = true;
        run(&f, &hooks, false).await.expect("move");
        let s = f.store.lock().unwrap();
        assert!(s.get_session_by_id(f.source_id).unwrap().is_none());
        assert_eq!(s.mission_cost_micros(m).unwrap(), 40_000_000);
    }

    /// A pinned session whose move stops at a failed source kill keeps its
    /// pin: both sessions live on, and `resolve_move`'s undo kills the
    /// target trusting the source still holds its own.
    #[tokio::test]
    async fn a_failed_source_kill_puts_the_sources_pin_back() {
        let (f, _bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        f.store
            .lock()
            .unwrap()
            .set_session_pinned(f.source_id, Some(77))
            .unwrap();
        let mut hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        hooks.kill_fails = true;
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_PARTIAL);
        let src = f
            .store
            .lock()
            .unwrap()
            .get_session_by_id(f.source_id)
            .unwrap()
            .expect("source row");
        assert_eq!(src.pinned_at, Some(77));
    }

    /// Task 4: a partial move's `session_move_partial` detail carries
    /// everything a later `resolve_move` needs — the target identity, the
    /// source transcript as the copy was taken (size, mtime and path, so a
    /// recovery never has to guess the file), and the target's counters.
    #[tokio::test]
    async fn a_partial_records_everything_a_later_recovery_needs() {
        let (f, _bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        // The kill fails: the target is up, both rows are alive — a partial.
        let mut hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        hooks.kill_fails = true;
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_PARTIAL);

        let ev = events(&f, f.source_id);
        let (_, detail) = ev
            .iter()
            .find(|(k, _)| k == EVENT_MOVE_PARTIAL)
            .expect("session_move_partial on the source");
        let d: serde_json::Value = serde_json::from_str(detail.as_deref().unwrap()).unwrap();
        assert_eq!(d["from_host"], "alpha");
        assert_eq!(d["to_host"], "beta");
        assert_eq!(d["claude_session_id"], SID);
        assert_eq!(d["branch"], "feat");
        assert!(d["to_tmux_name"].is_string(), "{d}");
        // The SOURCE's tmux name, so `resolve_move` can tell the source
        // apart from whatever session inherits its rowid (multi-user M1,
        // T9d). Without it the source's recorded identity was `(host, id)`,
        // and `Finish` kills what it resolves.
        assert!(d["from_tmux_name"].is_string(), "{d}");
        assert!(d["source_transcript_size"].is_u64(), "{d}");
        assert!(d["source_transcript_mtime"].is_i64(), "{d}");
        assert!(d["source_transcript_path"].is_string(), "{d}");
        assert!(
            d["to_turn_seq"].is_i64() || d["to_turn_seq"].is_null(),
            "{d}"
        );
        assert!(d["step"].is_string(), "{d}");
    }

    /// Whether the move was told to KEEP the source is one of the facts a
    /// later recovery cannot re-derive: the run store is gone, and a retry
    /// rebuilt from this event would otherwise default to killing a source
    /// the original transfer was asked to leave running.
    #[tokio::test]
    async fn a_partial_records_whether_the_move_was_told_to_keep_the_source() {
        for keep in [true, false] {
            let f = fixture();
            let mut hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
            // Never confirmed: the target row exists, both sessions are alive.
            hooks.target_status = "ghost";
            let err = run(&f, &hooks, keep).await.unwrap_err();
            assert_eq!(err.code, codes::E_MOVE_PARTIAL, "{keep}: {}", err.message);
            let tid = err.details.clone().expect("details")["target_session_id"]
                .as_i64()
                .expect("target id");
            for id in [f.source_id, tid] {
                let ev = events(&f, id);
                let (_, detail) = ev
                    .iter()
                    .find(|(k, _)| k == EVENT_MOVE_PARTIAL)
                    .unwrap_or_else(|| panic!("{keep}: session_move_partial on {id}: {ev:?}"));
                let d: serde_json::Value =
                    serde_json::from_str(detail.as_deref().unwrap()).unwrap();
                assert_eq!(d["kept_source"], keep, "on {id}: {d}");
            }
        }
    }

    /// A partial that fails at the earliest possible call site (reconciling
    /// the target host, before any target row exists) still has the source
    /// transcript facts — the copy happens before the target ever starts —
    /// but must leave the not-yet-known target-row counters `null`, never a
    /// guessed `0`.
    #[tokio::test]
    async fn a_partial_before_any_target_row_records_nulls_rather_than_guesses() {
        let (f, _bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        let mut hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        hooks.refresh_target_fails = true;
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_PARTIAL);
        let ev = events(&f, f.source_id);
        let (_, detail) = ev.iter().find(|(k, _)| k == EVENT_MOVE_PARTIAL).unwrap();
        let d: serde_json::Value = serde_json::from_str(detail.as_deref().unwrap()).unwrap();
        // The transcript facts are known by then (the copy happens before the
        // start)...
        assert!(!d["source_transcript_size"].is_null(), "{d}");
        assert!(!d["source_transcript_mtime"].is_null(), "{d}");
        assert!(!d["source_transcript_path"].is_null(), "{d}");
        assert_eq!(d["from_host"], "alpha");
        // ...but a fact the move never reached must be null, never a guessed 0.
        assert!(d["to_turn_seq"].is_null(), "{d}");
        assert!(d["to_last_turn_at"].is_null(), "{d}");
    }

    /// Review w09-4: one failed reconcile right after the target starts is
    /// tried again; the move completes instead of leaving an unowned twin.
    #[tokio::test]
    async fn one_failed_reconcile_after_the_target_starts_is_retried() {
        let f = fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        hooks
            .refresh_target_fails_once
            .store(true, Ordering::SeqCst);
        let rep = run(&f, &hooks, true).await.expect("move");
        assert!(!rep.source_killed);
        assert!(events(&f, f.source_id)
            .iter()
            .all(|(k, _)| k != EVENT_MOVE_PARTIAL));
    }

    #[tokio::test]
    async fn keep_source_leaves_the_source_running() {
        let f = fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run(&f, &hooks, true).await.expect("move");
        assert!(!rep.source_killed);
        assert!(!hooks.log().iter().any(|l| l.starts_with("kill")));
        let ev = events(&f, f.source_id);
        let (_, detail) = ev
            .iter()
            .find(|(k, _)| k == EVENT_MOVED)
            .expect("session_moved");
        let d: serde_json::Value = serde_json::from_str(detail.as_deref().unwrap()).unwrap();
        assert_eq!(d["kept_source"], true);
    }

    /// Strict mode only: the carry takes an unpushed branch along.
    #[tokio::test]
    async fn unpushed_branch_is_refused_before_the_target_is_touched() {
        let f = fixture();
        f.fake.on_host(
            "alpha",
            Match::script_contains("# cf-move:inspect"),
            Reply::ok(&inspection("", "", "-1")),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let strict = |f: &Fixture| MoveSessionArgs {
            strict: true,
            ..args(f, false)
        };
        let err = move_session_with(strict(&f), &f.store, &f.fake, &hooks, fast())
            .await
            .unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_UNPUSHED, "{}", err.message);
        assert!(
            err.message.contains("git push -u origin feat"),
            "{}",
            err.message
        );
        assert!(err.message.contains("never pushes"));
        assert!(f.fake.calls_for("beta").is_empty(), "target untouched");
        assert!(hooks.log().is_empty());
        assert_source_untouched(&f, &hooks);

        // Pushed but ahead of origin: also refused.
        f.fake.on_host(
            "alpha",
            Match::script_contains("# cf-move:inspect"),
            Reply::ok(&inspection("", HEAD, "2")),
        );
        let err = move_session_with(strict(&f), &f.store, &f.fake, &hooks, fast())
            .await
            .unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_UNPUSHED);
        assert!(err.message.contains("2 commit(s)"), "{}", err.message);
        // The inspection never pushes anything itself.
        assert!(f
            .fake
            .calls_for("alpha")
            .iter()
            .all(|c| !c.script().unwrap_or_default().contains("git push")));
    }

    /// Strict mode only: the carry takes uncommitted work along.
    #[tokio::test]
    async fn dirty_source_is_refused_and_lists_the_files() {
        let f = fixture();
        f.fake.on_host(
            "alpha",
            Match::script_contains("# cf-move:inspect"),
            Reply::ok(&inspection(" M src/lib.rs\n?? notes.txt", HEAD, "0")),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = move_session_with(
            MoveSessionArgs {
                strict: true,
                ..args(&f, false)
            },
            &f.store,
            &f.fake,
            &hooks,
            fast(),
        )
        .await
        .unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_DIRTY);
        assert!(err.message.contains("src/lib.rs") && err.message.contains("notes.txt"));
        let details = err.details.expect("dirty_files details");
        assert_eq!(details["dirty_files"].as_array().unwrap().len(), 2);
        assert!(f.fake.calls_for("beta").is_empty());
        assert_source_untouched(&f, &hooks);
    }

    // ── the carry ──

    /// A source with two uncommitted entries, two unpushed commits, one
    /// carried ignored file and one left behind — the arrangement every
    /// "something was actually carried" assertion needs.
    fn dirty_unpushed_carry(f: &Fixture) {
        let porcelain = " M src/lib.rs\n?? notes.txt";
        let mut listed = out("").into_bytes();
        listed.extend_from_slice(b"4\t.env\0-1\tnode_modules/\0");
        f.fake
            .on_host(
                "alpha",
                Match::script_contains("# cf-move:inspect"),
                Reply::ok(&inspection(porcelain, "", "-1")),
            )
            .on_host(
                "alpha",
                Match::script_contains("# cf-carry:snapshot"),
                Reply::ok(&out(&snapshot_out(BUNDLE.len(), 2))),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:seed"),
                Reply::ok(&out("initialized\n")),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:apply"),
                Reply::ok(&out(&format!("{porcelain}\n"))),
            )
            .on_host(
                "alpha",
                Match::script_contains("# cf-carry:ignored-list"),
                Reply::Exit {
                    code: 0,
                    stdout: listed,
                    stderr: Vec::new(),
                },
            )
            .on_host(
                "alpha",
                Match::script_contains("# cf-carry:ignored-pack"),
                Reply::ok(&out(&format!("{}\t{SRC_DIR}/ignored.tgz\n", BUNDLE.len()))),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:ignored-extract"),
                Reply::ok("ok\n"),
            );
    }

    #[tokio::test]
    async fn a_dirty_unpushed_source_is_carried_and_reported() {
        let f = fixture();
        dirty_unpushed_carry(&f);
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run(&f, &hooks, false)
            .await
            .expect("a dirty, unpushed source now moves");

        assert_eq!(rep.carried.commits, 2);
        assert_eq!(rep.carried.bundle_bytes, BUNDLE.len() as u64);
        assert_eq!(rep.carried.dirty_entries.len(), 2);
        assert_eq!(rep.carried.target_seeded, carry::TargetSeed::Initialized);
        assert_eq!(rep.carried.ignored_carried[0].path, ".env");
        assert_eq!(rep.carried.ignored_left_behind[0].path, "node_modules/");
        assert!(
            rep.warnings
                .iter()
                .any(|w| w.contains("still holds a copy of the uncommitted work")),
            "{:?}",
            rep.warnings
        );
        assert!(
            rep.warnings
                .iter()
                .any(|w| w.contains("origin was unreachable")),
            "{:?}",
            rep.warnings
        );

        // The bundle reached the target's transfer dir through upload_file.
        let uploads: Vec<String> = f
            .fake
            .calls_for("beta")
            .into_iter()
            .filter(|c| c.stdin.is_some())
            .map(|c| c.command())
            .collect();
        assert_eq!(
            uploads[0],
            format!("cat > {}", quote(&format!("{TGT_DIR}/carry.bundle")))
        );
        // Nothing was pushed, committed or stashed on the source.
        for c in f.fake.calls_for("alpha") {
            let s = c.script().unwrap_or_default();
            assert!(
                !s.contains("git push") && !s.contains("git stash") && !s.contains("git commit "),
                "{s}"
            );
        }
        // Both sides were cleaned up, and the event carries the report.
        for host in ["alpha", "beta"] {
            assert!(
                f.fake
                    .calls_for(host)
                    .iter()
                    .any(|c| c.script().is_some_and(|s| s.contains("# cf-carry:cleanup"))),
                "{host}"
            );
        }
        let ev = events(&f, rep.target_session_id);
        let detail = ev
            .iter()
            .find(|(k, _)| k == EVENT_MOVED)
            .unwrap()
            .1
            .clone()
            .unwrap();
        let d: serde_json::Value = serde_json::from_str(&detail).unwrap();
        assert_eq!(d["carried"]["commits"], 2);
    }

    #[tokio::test]
    async fn strict_still_refuses_dirty_and_unpushed_before_the_target_is_touched() {
        let f = fixture();
        f.fake.on_host(
            "alpha",
            Match::script_contains("# cf-move:inspect"),
            Reply::ok(&inspection(" M a.rs", HEAD, "0")),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let mut a = args(&f, false);
        a.strict = true;
        let err = move_session_with(a, &f.store, &f.fake, &hooks, fast())
            .await
            .unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_DIRTY);
        assert!(f.fake.calls_for("beta").is_empty(), "target untouched");
        assert_source_untouched(&f, &hooks);
    }

    #[tokio::test]
    async fn a_midop_source_is_refused_before_anything_else_runs() {
        let f = fixture();
        f.fake.on_host(
            "alpha",
            Match::script_contains("# cf-move:inspect"),
            Reply::ok(&inspection_midop("UU a.rs", HEAD, "0", "merge")),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_MIDOP);
        assert!(f.fake.calls_for("beta").is_empty());
        assert_source_untouched(&f, &hooks);
    }

    #[tokio::test]
    async fn carry_failures_leave_the_source_untouched_and_still_clean_up() {
        struct Case {
            host: &'static str,
            /// The carry script whose reply is replaced.
            marker: &'static str,
            /// What distinguishes this case when the marker repeats.
            what: &'static str,
            reply: Reply,
            code: &'static str,
            step: Option<&'static str>,
            /// The transport code kept in `details.cause_code`, when the
            /// failure was one (a timeout must stay tellable from a parse
            /// failure even though both are `E_MOVE_CARRY`).
            cause: Option<&'static str>,
            /// Hosts that must be sent a cleanup script — and, just as
            /// importantly, the only ones: a host nothing was created on
            /// must never get one (an empty transfer id above all).
            cleaned: &'static [&'static str],
            /// Shorten the fake's wall clock, for a reply that never comes.
            wall_clock: Option<Duration>,
        }
        let case = |host, marker, what, reply, code, step, cleaned| Case {
            host,
            marker,
            what,
            reply,
            code,
            step,
            cause: None,
            cleaned,
            wall_clock: None,
        };
        let failed = |what: &str| format!("{} {what}", carry::FAILED);
        let cases = vec![
            // Seeding is the first carry step: nothing exists to clean yet.
            case(
                "beta",
                "# cf-carry:seed",
                "exit",
                Reply::fail(5, &failed("init")),
                codes::E_MOVE_CARRY,
                Some("seed"),
                &[][..],
            ),
            case(
                "beta",
                "# cf-carry:seed",
                "no marker",
                Reply::ok("cloned\n"),
                codes::E_MOVE_CARRY,
                Some("seed"),
                &[][..],
            ),
            // The haves script creates the target's transfer dir, so a
            // failure there — including one where the reply never arrives —
            // must still clean the target, and only the target.
            case(
                "beta",
                "# cf-carry:haves",
                "exit",
                Reply::fail(5, &failed("mkdir")),
                codes::E_MOVE_CARRY,
                Some("haves"),
                &["beta"][..],
            ),
            case(
                "beta",
                "# cf-carry:haves",
                "no marker",
                Reply::ok(&format!("{TGT_DIR}\n{HEAD}\n")),
                codes::E_MOVE_CARRY,
                Some("haves"),
                &["beta"][..],
            ),
            case(
                "beta",
                "# cf-carry:haves",
                "unreachable",
                Reply::Unreachable,
                codes::E_MOVE_CARRY,
                Some("haves"),
                &["beta"][..],
            ),
            // A transport failure on a carry step is still a carry failure:
            // the caller needs `details.step` and "the source was not
            // touched", with the original code kept in `cause_code`.
            Case {
                cause: Some("E_SSH"),
                ..case(
                    "beta",
                    "# cf-carry:haves",
                    "transport",
                    Reply::SpawnError {
                        message: "No such file or directory (os error 2)".into(),
                    },
                    codes::E_MOVE_CARRY,
                    Some("haves"),
                    &["beta"][..],
                )
            },
            Case {
                cause: Some("E_SSH_TIMEOUT"),
                wall_clock: Some(Duration::from_millis(50)),
                ..case(
                    "beta",
                    "# cf-carry:haves",
                    "never answers",
                    Reply::hang(),
                    codes::E_MOVE_CARRY,
                    Some("haves"),
                    &["beta"][..],
                )
            },
            // The same for a step that runs on the long wall clock
            // (`sh_long`, a different transport call).
            Case {
                cause: Some("E_SSH"),
                ..case(
                    "alpha",
                    "# cf-carry:snapshot",
                    "transport",
                    Reply::SpawnError {
                        message: "No such file or directory (os error 2)".into(),
                    },
                    codes::E_MOVE_CARRY,
                    Some("snapshot"),
                    &["alpha", "beta"][..],
                )
            },
            case(
                "alpha",
                "# cf-carry:snapshot",
                "exit",
                Reply::fail(5, &failed("bundle")),
                codes::E_MOVE_CARRY,
                Some("snapshot"),
                &["alpha", "beta"][..],
            ),
            case(
                "alpha",
                "# cf-carry:snapshot",
                "no marker",
                Reply::ok(&snapshot_out(BUNDLE.len(), 0)),
                codes::E_MOVE_CARRY,
                Some("snapshot"),
                &["alpha", "beta"][..],
            ),
            case(
                "alpha",
                "# cf-carry:snapshot",
                "over the cap",
                Reply::fail(8, &format!("{} 999999999", carry::BUNDLE_TOO_LARGE)),
                codes::E_MOVE_TOO_LARGE,
                None,
                &["alpha", "beta"][..],
            ),
            // No marker at all, and a marker with an empty payload: both are
            // a chunk that carried nothing.
            case(
                "alpha",
                "# cf-carry:chunk",
                "no marker",
                Reply::ok(""),
                codes::E_MOVE_CARRY,
                Some("download"),
                &["alpha", "beta"][..],
            ),
            case(
                "alpha",
                "# cf-carry:chunk",
                "empty payload",
                Reply::ok(&out("")),
                codes::E_MOVE_CARRY,
                Some("download"),
                &["alpha", "beta"][..],
            ),
            case(
                "beta",
                "# cf-carry:fetch",
                "exit",
                Reply::fail(5, &failed("verify")),
                codes::E_MOVE_CARRY,
                Some("fetch"),
                &["alpha", "beta"][..],
            ),
            case(
                "beta",
                "# cf-carry:apply",
                "target dirty",
                Reply::fail(9, carry::TARGET_DIRTY),
                codes::E_MOVE_TARGET_DIRTY,
                None,
                &["alpha", "beta"][..],
            ),
            case(
                "beta",
                "# cf-carry:apply",
                "porcelain mismatch",
                Reply::ok(&out("?? surprise.txt\n")),
                codes::E_MOVE_CARRY,
                Some("verify"),
                &["alpha", "beta"][..],
            ),
        ];
        for c in cases {
            let name = format!("{} ({})", c.marker, c.what);
            let f = fixture();
            f.fake
                .on_host(c.host, Match::script_contains(c.marker), c.reply);
            if let Some(w) = c.wall_clock {
                f.fake.set_wall_clock(w);
            }
            let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
            let err = run(&f, &hooks, false).await.unwrap_err();
            assert_eq!(err.code, c.code, "{name}: {}", err.message);
            if let Some(step) = c.step {
                assert_eq!(err.details.as_ref().unwrap()["step"], step, "{name}");
                assert!(
                    err.message.contains("the source session was not touched"),
                    "{name}: {}",
                    err.message
                );
            }
            match c.cause {
                Some(cause) => {
                    assert_eq!(
                        err.details.as_ref().unwrap()["cause_code"],
                        cause,
                        "{name}: {}",
                        err.message
                    );
                    assert!(err.message.contains(cause), "{name}: {}", err.message);
                }
                None => assert!(
                    err.details
                        .as_ref()
                        .is_none_or(|d| d["cause_code"].is_null()),
                    "{name}: no transport cause to report"
                ),
            }
            if c.code == codes::E_MOVE_TOO_LARGE {
                assert_eq!(err.details.as_ref().unwrap()["payload"], "bundle");
            }
            assert!(
                !f.fake
                    .calls_for("beta")
                    .iter()
                    .any(|c| c.script().is_some_and(|s| s.contains("tmux new-session"))),
                "{name}: the target session never started"
            );
            assert_source_untouched(&f, &hooks);
            for host in ["alpha", "beta"] {
                let cleaned = f
                    .fake
                    .calls_for(host)
                    .iter()
                    .any(|c| c.script().is_some_and(|s| s.contains("# cf-carry:cleanup")));
                assert_eq!(
                    cleaned,
                    c.cleaned.contains(&host),
                    "{name}: cleanup on {host}"
                );
                // The Claude-side state comes after every step in this table,
                // so none of its scripts may have gone out either.
                for marker in [
                    "# cf-carry:state-list",
                    "# cf-carry:state-pack",
                    "# cf-carry:state-merge",
                    "# cf-carry:memory-list",
                    "# cf-carry:pack",
                    "# cf-carry:memory-extract",
                    "# cf-carry:memory-index",
                    "# cf-carry:memory-append",
                ] {
                    assert!(
                        scripts_with(&f, host, marker).is_empty(),
                        "{name}: {marker} must not run on {host}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn a_clean_source_with_a_newer_target_skips_the_apply_and_warns() {
        let f = fixture();
        let newer = "2222222222222222222222222222222222222222";
        f.fake.on_host(
            "beta",
            Match::script_contains("# cf-move:prep"),
            Reply::ok(&format!("{newer}\t{TGT_ENC}\t{}\t-1\n", tgt_path())),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run(&f, &hooks, false).await.expect("move");
        assert!(rep.warnings.iter().any(|w| w.contains("newer on origin")));
        assert!(!f
            .fake
            .calls_for("beta")
            .iter()
            .any(|c| c.script().is_some_and(|s| s.contains("# cf-carry:apply"))));

        // The same with a dirty source cannot replay onto another base.
        let f = fixture();
        f.fake
            .on_host(
                "alpha",
                Match::script_contains("# cf-move:inspect"),
                Reply::ok(&inspection(" M a.rs", HEAD, "0")),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-move:prep"),
                Reply::ok(&format!("{newer}\t{TGT_ENC}\t{}\t-1\n", tgt_path())),
            );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_CARRY);
        assert_eq!(err.details.unwrap()["step"], "apply");
    }

    #[tokio::test]
    async fn an_ignored_files_failure_is_a_warning_not_a_failed_move() {
        let f = fixture();
        let mut listed = out("").into_bytes();
        listed.extend_from_slice(b"4\t.env\0");
        f.fake
            .on_host(
                "alpha",
                Match::script_contains("# cf-carry:ignored-list"),
                Reply::Exit {
                    code: 0,
                    stdout: listed,
                    stderr: Vec::new(),
                },
            )
            .on_host(
                "alpha",
                Match::script_contains("# cf-carry:ignored-pack"),
                Reply::fail(5, &format!("{} tar", carry::FAILED)),
            );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run(&f, &hooks, false)
            .await
            .expect("the move still succeeds");
        assert!(rep.carried.ignored_carried.is_empty());
        assert!(
            rep.warnings
                .iter()
                .any(|w| w.contains("ignored files were not carried")),
            "{:?}",
            rep.warnings
        );
    }

    /// Both halves of the Claude-side state, end to end: the per-session
    /// directory is packed from the source's Claude project dir and merged
    /// into the target's, and the memory adds only the file the target lacks
    /// — together with that file's index line, and no other.
    #[tokio::test]
    async fn the_claude_side_state_travels_and_is_reported() {
        let f = fixture();
        with_claude_state(&f);
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run(&f, &hooks, false).await.expect("move");
        assert!(rep.warnings.is_empty(), "{:?}", rep.warnings);

        let st = &rep.carried.session_state;
        assert_eq!(
            st.carried,
            vec![carry::IgnoredEntry {
                path: "subagents/agent-aa.jsonl".into(),
                bytes: 550
            }]
        );
        assert_eq!(st.kept_target, vec!["tool-results/out1.txt".to_string()]);
        assert!(st.left_behind.is_empty(), "{:?}", st.left_behind);

        let mem = &rep.carried.memory;
        assert_eq!(
            mem.carried,
            vec![carry::IgnoredEntry {
                path: "new.md".into(),
                bytes: 20
            }]
        );
        assert_eq!(mem.kept_target, vec!["differs.md".to_string()]);
        assert_eq!(mem.identical, 0);
        assert_eq!(mem.index_lines_added, 1);

        // The session directory is read where the transcript lives and merged
        // beside the target's copy of it.
        let packs = scripts_with(&f, "alpha", "# cf-carry:state-pack");
        assert_eq!(packs.len(), 1, "one pack of the session directory");
        assert!(
            packs[0].contains(&format!("d={}", quote(SRC_PROJECT_DIR))),
            "{}",
            packs[0]
        );
        let merges = scripts_with(&f, "beta", "# cf-carry:state-merge");
        assert_eq!(merges.len(), 1, "one merge on the target");
        assert!(
            merges[0].contains(&format!("d={}", quote(&tgt_project_dir()))),
            "{}",
            merges[0]
        );
        // The target's memory is keyed by the target project root.
        let listings = scripts_with(&f, "beta", "# cf-carry:memory-list");
        assert_eq!(listings.len(), 1, "one memory listing on the target");
        assert!(
            listings[0].contains(&format!("r={}", quote(TGT_ROOT))),
            "{}",
            listings[0]
        );
        // (E.2) The SOURCE's memory is keyed by the source WORKTREE in both
        // slots: `r=` (whose repo root the script resolves) and `fb=` (the
        // fallback tried when that root has no `memory/`). The target gets no
        // fallback at all.
        let src_listings = scripts_with(&f, "alpha", "# cf-carry:memory-list");
        assert_eq!(src_listings.len(), 1, "one memory listing on the source");
        assert!(
            src_listings[0].contains(&format!(
                "r={}\nfb={}\n",
                quote(SRC_WORKTREE),
                quote(SRC_WORKTREE)
            )),
            "{}",
            src_listings[0]
        );
        assert!(
            listings[0].contains(&format!("fb={}\n", quote(""))),
            "the target has no fallback: {}",
            listings[0]
        );
        // Exactly one append, carrying the carried file's line and no other.
        let appends = scripts_with(&f, "beta", "# cf-carry:memory-append");
        assert_eq!(appends.len(), 1, "exactly one index append");
        assert!(appends[0].contains("(new.md)"), "{}", appends[0]);
        assert!(!appends[0].contains("differs.md"), "{}", appends[0]);

        // Both reports travel on the timeline with the move.
        let ev = events(&f, f.source_id);
        let (_, detail) = ev
            .iter()
            .find(|(k, _)| k == EVENT_MOVED)
            .expect("session_moved");
        let d: serde_json::Value = serde_json::from_str(detail.as_deref().unwrap()).unwrap();
        assert_eq!(
            d["carried"]["session_state"]["carried"][0]["path"],
            "subagents/agent-aa.jsonl"
        );
        assert_eq!(
            d["carried"]["session_state"]["kept_target"][0],
            "tool-results/out1.txt"
        );
        assert_eq!(d["carried"]["memory"]["carried"][0]["path"], "new.md");
        assert_eq!(d["carried"]["memory"]["index_lines_added"], 1);
    }

    /// Neither half may fail a move, and neither may take the other down
    /// with it: whatever breaks, the move completes with exactly one warning
    /// and the other half's report is whole.
    #[tokio::test]
    async fn each_half_failing_is_a_warning_and_the_other_half_still_runs() {
        const STATE: &str = "session state was not carried:";
        const MEMORY: &str = "project memory was not carried:";
        struct Case {
            host: &'static str,
            /// The Claude-state script whose reply is replaced.
            marker: &'static str,
            /// What distinguishes this case when the marker repeats.
            what: &'static str,
            reply: Reply,
            /// The warning this row must produce — and the only one.
            half: &'static str,
        }
        let case = |host, marker, what, reply, half| Case {
            host,
            marker,
            what,
            reply,
            half,
        };
        let failed = |what: &str| format!("{} {what}", carry::FAILED);
        let cases = vec![
            case(
                "alpha",
                "# cf-carry:state-list",
                "exit",
                Reply::fail(5, &failed("cd")),
                STATE,
            ),
            // The transport itself: still only a warning.
            case(
                "alpha",
                "# cf-carry:state-list",
                "unreachable",
                Reply::Unreachable,
                STATE,
            ),
            case(
                "alpha",
                "# cf-carry:state-pack",
                "exit",
                Reply::fail(5, &failed("tar")),
                STATE,
            ),
            case(
                "beta",
                "# cf-carry:state-merge",
                "exit",
                Reply::fail(5, &failed("extract")),
                STATE,
            ),
            case(
                "beta",
                "# cf-carry:state-merge",
                "no marker",
                Reply::ok("carried\t550\tsubagents/agent-aa.jsonl\n"),
                STATE,
            ),
            // A file the merge could not place is a warning of its own, even
            // though the script itself succeeded.
            case(
                "beta",
                "# cf-carry:state-merge",
                "a file could not be placed",
                Reply::ok(&out(
                    "carried\t550\tsubagents/agent-aa.jsonl\nfailed\ttool-results/out1.txt\n",
                )),
                STATE,
            ),
            case(
                "alpha",
                "# cf-carry:memory-list",
                "exit",
                Reply::fail(5, &failed("not-a-repo")),
                MEMORY,
            ),
            case(
                "beta",
                "# cf-carry:memory-list",
                "exit",
                Reply::fail(5, &failed("cd")),
                MEMORY,
            ),
            case(
                "alpha",
                "# cf-carry:pack",
                "exit",
                Reply::fail(5, &failed("tar")),
                MEMORY,
            ),
            case(
                "beta",
                "# cf-carry:memory-extract",
                "exit",
                Reply::fail(5, &failed("corrupt archive")),
                MEMORY,
            ),
            case(
                "beta",
                "# cf-carry:memory-append",
                "exit",
                Reply::fail(5, &failed("append")),
                MEMORY,
            ),
        ];
        for c in cases {
            let name = format!("{} ({})", c.marker, c.what);
            let f = fixture();
            with_claude_state(&f);
            f.fake
                .on_host(c.host, Match::script_contains(c.marker), c.reply);
            let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
            let rep = run(&f, &hooks, false)
                .await
                .unwrap_or_else(|e| panic!("{name}: the move must still succeed: {}", e.message));
            let other = if c.half == STATE { MEMORY } else { STATE };
            assert_eq!(
                rep.warnings
                    .iter()
                    .filter(|w| w.starts_with(c.half))
                    .count(),
                1,
                "{name}: {:?}",
                rep.warnings
            );
            assert!(
                !rep.warnings.iter().any(|w| w.starts_with(other)),
                "{name}: {:?}",
                rep.warnings
            );
            if c.half == STATE {
                assert_eq!(rep.carried.memory.carried.len(), 1, "{name}");
                assert_eq!(rep.carried.memory.kept_target.len(), 1, "{name}");
                assert_eq!(rep.carried.memory.index_lines_added, 1, "{name}");
            } else {
                assert_eq!(rep.carried.session_state.carried.len(), 1, "{name}");
                assert_eq!(rep.carried.session_state.kept_target.len(), 1, "{name}");
            }
        }
    }

    /// The common case: no per-session directory and no project memory is not
    /// a problem to report, and nothing is packed or relayed for it.
    #[tokio::test]
    async fn a_source_with_no_claude_state_sends_no_pack_and_warns_nothing() {
        let f = fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run(&f, &hooks, false).await.expect("move");
        assert!(rep.warnings.is_empty(), "{:?}", rep.warnings);
        assert_eq!(
            rep.carried.session_state,
            carry::SessionStateReport::default()
        );
        assert_eq!(rep.carried.memory, carry::MemoryReport::default());
        for marker in [
            "# cf-carry:state-pack",
            "# cf-carry:state-merge",
            "# cf-carry:pack",
            "# cf-carry:memory-extract",
            "# cf-carry:memory-index",
            "# cf-carry:memory-append",
        ] {
            for host in ["alpha", "beta"] {
                assert!(
                    scripts_with(&f, host, marker).is_empty(),
                    "{marker} must not run on {host}"
                );
            }
        }
    }

    /// An index too large to read is left alone — but the files it describes
    /// have already travelled, and stay reported as carried.
    #[tokio::test]
    async fn an_index_over_the_read_bound_is_left_alone_with_a_warning() {
        let f = fixture();
        with_claude_state(&f);
        let huge = "x".repeat(claude_state::INDEX_READ_MAX_BYTES as usize + 1);
        f.fake.on_host(
            "beta",
            Match::script_contains("# cf-carry:memory-index"),
            Reply::ok(&out(&format!("present\n{huge}"))),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run(&f, &hooks, false)
            .await
            .expect("the move still succeeds");
        assert_eq!(rep.carried.memory.carried.len(), 1);
        assert_eq!(rep.carried.memory.index_lines_added, 0);
        assert!(
            scripts_with(&f, "beta", "# cf-carry:memory-append").is_empty(),
            "the index is left alone"
        );
        let warned: Vec<&String> = rep
            .warnings
            .iter()
            .filter(|w| w.starts_with("project memory was not carried:"))
            .collect();
        assert_eq!(warned.len(), 1, "{:?}", rep.warnings);
        assert!(warned[0].contains("index"), "{}", warned[0]);
    }

    /// (A.2) The merge's report must account for every path the selection
    /// chose to carry. A reply that simply omits one — an archive without
    /// `./<id>` whose `cd` failed, a file that vanished between the listing
    /// and the pack, a collateral `[!/]` exclude — is a warning, and the
    /// files that DID land stay reported.
    #[tokio::test]
    async fn a_merge_that_omits_a_selected_path_warns_and_still_reports_what_landed() {
        let f = fixture();
        with_claude_state(&f);
        // The selection chose both files; the merge mentions only one.
        f.fake.on_host(
            "beta",
            Match::script_contains("# cf-carry:state-merge"),
            Reply::ok(&out("carried\t550\tsubagents/agent-aa.jsonl\n")),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run(&f, &hooks, false)
            .await
            .expect("the move still succeeds");
        let warned: Vec<&String> = rep
            .warnings
            .iter()
            .filter(|w| w.starts_with("session state was not carried:"))
            .collect();
        assert_eq!(warned.len(), 1, "{:?}", rep.warnings);
        assert!(
            warned[0].contains("tool-results/out1.txt") && warned[0].contains("1 selected"),
            "{}",
            warned[0]
        );
        assert_eq!(
            rep.carried.session_state.carried,
            vec![carry::IgnoredEntry {
                path: "subagents/agent-aa.jsonl".into(),
                bytes: 550
            }],
            "what did land is still reported"
        );
        // The memory half is untouched by it.
        assert_eq!(rep.carried.memory.carried.len(), 1);
    }

    /// (A.2, the other direction) An empty merge report for a selection that
    /// carried nothing at all — the shape an archive without `./<id>`
    /// produces — warns instead of returning `Ok` with an empty report.
    #[tokio::test]
    async fn a_merge_that_reports_nothing_at_all_warns() {
        let f = fixture();
        with_claude_state(&f);
        f.fake.on_host(
            "beta",
            Match::script_contains("# cf-carry:state-merge"),
            Reply::ok(&out("")),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run(&f, &hooks, false).await.expect("move");
        let warned: Vec<&String> = rep
            .warnings
            .iter()
            .filter(|w| w.starts_with("session state was not carried:"))
            .collect();
        assert_eq!(warned.len(), 1, "{:?}", rep.warnings);
        assert!(warned[0].contains("2 selected"), "{}", warned[0]);
        assert!(rep.carried.session_state.carried.is_empty());
    }

    /// (A.3 / H1) An exit-0 listing WITHOUT the marker is not "there is no
    /// session directory" — the script prints the marker on every successful
    /// path, including that one. Something swallowed the output, so the half
    /// warns rather than silently carrying nothing.
    #[tokio::test]
    async fn a_marker_less_state_listing_warns_instead_of_carrying_nothing() {
        let f = fixture();
        with_claude_state(&f);
        f.fake.on_host(
            "alpha",
            Match::script_contains("# cf-carry:state-list"),
            Reply::ok("550\tsubagents/agent-aa.jsonl\0"),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run(&f, &hooks, false).await.expect("move");
        let warned: Vec<&String> = rep
            .warnings
            .iter()
            .filter(|w| w.starts_with("session state was not carried:"))
            .collect();
        assert_eq!(warned.len(), 1, "{:?}", rep.warnings);
        assert!(warned[0].contains("said nothing"), "{}", warned[0]);
        for marker in ["# cf-carry:state-pack", "# cf-carry:state-merge"] {
            for host in ["alpha", "beta"] {
                assert!(
                    scripts_with(&f, host, marker).is_empty(),
                    "{marker} must not run on {host}"
                );
            }
        }
        // The memory half still ran in full.
        assert_eq!(rep.carried.memory.carried.len(), 1);
    }

    /// (B / H2) Neither half takes the source's word for the size of what it
    /// is about to pull: an announced archive over the bound is a warning
    /// and NOTHING is downloaded — no `# cf-carry:chunk` script is sent.
    #[tokio::test]
    async fn an_oversized_announced_archive_is_never_downloaded() {
        struct Case {
            half: &'static str,
            marker: &'static str,
            bytes: u64,
            warning: &'static str,
        }
        let cases = [
            Case {
                half: "session",
                marker: "# cf-carry:state-pack",
                // the default 200 MiB cap plus more than the tar allowance
                bytes: 200 * 1024 * 1024 + claude_state::PACK_OVERHEAD_ALLOWANCE_BYTES + 1,
                warning: "session state was not carried:",
            },
            Case {
                half: "memory",
                marker: "# cf-carry:pack",
                bytes: claude_state::MEMORY_TOTAL_MAX_BYTES
                    + claude_state::PACK_OVERHEAD_ALLOWANCE_BYTES
                    + 1,
                warning: "project memory was not carried:",
            },
        ];
        for c in cases {
            let f = fixture();
            with_claude_state(&f);
            let archive = if c.half == "session" {
                format!("{SRC_DIR}/state.tgz")
            } else {
                format!("{SRC_DIR}/memory.tgz")
            };
            f.fake.on_host(
                "alpha",
                Match::script_contains(c.marker),
                Reply::ok(&out(&format!("{}\t{archive}\n", c.bytes))),
            );
            let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
            let rep = run(&f, &hooks, false).await.unwrap_or_else(|e| {
                panic!("{}: the move must still succeed: {}", c.half, e.message)
            });
            let warned: Vec<&String> = rep
                .warnings
                .iter()
                .filter(|w| w.starts_with(c.warning))
                .collect();
            assert_eq!(warned.len(), 1, "{}: {:?}", c.half, rep.warnings);
            assert!(
                warned[0].contains("over the") && warned[0].contains("nothing was relayed"),
                "{}: {}",
                c.half,
                warned[0]
            );
            // The git bundle is relayed earlier in the same move, so chunk
            // scripts do go out — none of them may name THIS archive.
            let quoted = quote(&archive);
            assert!(
                scripts_with(&f, "alpha", "# cf-carry:chunk")
                    .iter()
                    .all(|s| !s.contains(&quoted)),
                "{}: {archive} must never be downloaded",
                c.half
            );
        }
    }

    /// The cap is the setting, in MiB: over it, the largest files stay behind
    /// as `--exclude`s and are reported.
    #[tokio::test]
    async fn the_session_state_cap_comes_from_the_setting() {
        const BIG: u64 = 2 * 1024 * 1024;
        let f = fixture();
        with_claude_state(&f);
        f.store
            .lock()
            .unwrap()
            .set_setting(claude_state::SETTING_MAX_SESSION_STATE_MB, "1")
            .unwrap();
        f.fake
            .on_host(
                "alpha",
                Match::script_contains("# cf-carry:state-list"),
                records_out(&[
                    format!("{BIG}\tsubagents/big.jsonl"),
                    "10240\tcustom-title.json".into(),
                ]),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:state-merge"),
                Reply::ok(&out("carried\t10240\tcustom-title.json\n")),
            );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run(&f, &hooks, false).await.expect("move");
        let packs = scripts_with(&f, "alpha", "# cf-carry:state-pack");
        assert_eq!(packs.len(), 1);
        assert!(
            packs[0].contains(&quote(&format!("--exclude=./{SID}/subagents/big.jsonl"))),
            "{}",
            packs[0]
        );
        assert!(!packs[0].contains("custom-title.json"), "{}", packs[0]);
        assert_eq!(
            rep.carried.session_state.left_behind,
            vec![carry::LeftBehind {
                path: "subagents/big.jsonl".into(),
                bytes: Some(BIG),
                reason: carry::LeftReason::OverCap,
            }]
        );
        assert_eq!(
            rep.carried.session_state.carried,
            vec![carry::IgnoredEntry {
                path: "custom-title.json".into(),
                bytes: 10240
            }]
        );
    }

    /// (E.1) The half's stated central invariant: every `Err` carries the
    /// best report built so far, `left_behind` above all. With the cap
    /// forcing an exclusion AND the pack then failing, the over-cap file
    /// must still be reported as left behind — otherwise the warning says
    /// "not carried" and the report silently forgets what was dropped and
    /// why.
    #[tokio::test]
    async fn a_pack_failure_still_reports_what_the_cap_left_behind() {
        const BIG: u64 = 2 * 1024 * 1024;
        let f = fixture();
        with_claude_state(&f);
        f.store
            .lock()
            .unwrap()
            .set_setting(claude_state::SETTING_MAX_SESSION_STATE_MB, "1")
            .unwrap();
        f.fake
            .on_host(
                "alpha",
                Match::script_contains("# cf-carry:state-list"),
                records_out(&[
                    format!("{BIG}\tsubagents/big.jsonl"),
                    "10240\tcustom-title.json".into(),
                ]),
            )
            .on_host(
                "alpha",
                Match::script_contains("# cf-carry:state-pack"),
                Reply::fail(5, &format!("{} tar", carry::FAILED)),
            );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run(&f, &hooks, false)
            .await
            .expect("the move still succeeds");
        let warned: Vec<&String> = rep
            .warnings
            .iter()
            .filter(|w| w.starts_with("session state was not carried:"))
            .collect();
        assert_eq!(warned.len(), 1, "{:?}", rep.warnings);
        assert_eq!(
            rep.carried.session_state.left_behind,
            vec![carry::LeftBehind {
                path: "subagents/big.jsonl".into(),
                bytes: Some(BIG),
                reason: carry::LeftReason::OverCap,
            }],
            "the over-cap file is still reported although the pack failed"
        );
        assert!(rep.carried.session_state.carried.is_empty());
        assert!(rep.carried.session_state.kept_target.is_empty());
    }

    /// The relay loop itself: a payload larger than one chunk is pulled in
    /// order, the last request asks only for what is left, a chunk shorter
    /// than requested resumes from where it really ended (no skipped bytes),
    /// and more bytes than announced is a failure rather than a silent
    /// oversized file.
    #[tokio::test]
    async fn the_chunked_download_walks_the_payload_in_order() {
        const PAYLOAD: &str = "ABCDEFGHIJKLM"; // 13 bytes
        const REMOTE: &str = "/tmp/carry.bundle";
        /// Answer the request at `offset` (as the script spells it) with
        /// `reply` bytes.
        fn at(fake: &FakeSsh, offset: u64, reply: &str) {
            fake.on_host(
                "h",
                Match::script_contains(&format!("tail -c +{} ", offset + 1)),
                Reply::ok(&out(reply)),
            );
        }
        let chunk_scripts = |fake: &FakeSsh| -> Vec<String> {
            fake.calls_for("h")
                .iter()
                .filter_map(|c| c.script())
                .filter(|s| s.contains("# cf-carry:chunk"))
                .collect()
        };
        let expected = |pairs: &[(u64, u64)]| -> Vec<String> {
            pairs
                .iter()
                .map(|(off, len)| carry::chunk_script(REMOTE, *off, *len))
                .collect()
        };

        // Whole chunks, then a short final one asking for the remainder.
        let fake = FakeSsh::new();
        at(&fake, 0, "ABCDE");
        at(&fake, 5, "FGHIJ");
        at(&fake, 10, "KLM");
        let got = download_chunked(&fake, "h", REMOTE, PAYLOAD.len() as u64, "bundle", 5)
            .await
            .expect("the whole payload");
        assert_eq!(std::fs::read_to_string(&got.0).unwrap(), PAYLOAD);
        assert_eq!(
            chunk_scripts(&fake),
            expected(&[(0, 5), (5, 5), (10, 3)]),
            "offsets 0, 5, 10 and a 3-byte tail"
        );

        // A chunk shorter than requested: the next one resumes at 2, not 5.
        let fake = FakeSsh::new();
        at(&fake, 0, "AB");
        at(&fake, 2, "CDEFG");
        at(&fake, 7, "HIJKL");
        at(&fake, 12, "M");
        let got = download_chunked(&fake, "h", REMOTE, PAYLOAD.len() as u64, "bundle", 5)
            .await
            .expect("the whole payload");
        assert_eq!(std::fs::read_to_string(&got.0).unwrap(), PAYLOAD);
        assert_eq!(
            chunk_scripts(&fake),
            expected(&[(0, 5), (2, 5), (7, 5), (12, 1)])
        );

        // More than was announced: refused, not written off as fine.
        let fake = FakeSsh::new();
        at(&fake, 0, PAYLOAD);
        // (`TempFile` is deliberately not `Debug`, so no `unwrap_err`.)
        let err = match download_chunked(&fake, "h", REMOTE, 5, "bundle", 5).await {
            Ok(_) => panic!("more bytes than announced must be refused"),
            Err(e) => e,
        };
        assert_eq!(err.code, codes::E_MOVE_CARRY, "{}", err.message);
        assert_eq!(err.details.unwrap()["step"], "download");
        assert!(
            err.message.contains("gave 13 bytes, expected 5"),
            "{}",
            err.message
        );
    }

    /// Every carry script runs under `bash -lc`, so a login profile can print
    /// a banner before the script body ever does: the parsers anchor on the
    /// output marker, and the relayed bundle must be the payload alone.
    /// The move's own inspect, locate, read, prep and size scripts are
    /// marker-protected too (review r18 M3): the transcript that lands on the
    /// target is the transcript, not the banner plus it.
    #[tokio::test]
    async fn a_login_banner_before_every_carry_script_does_not_break_the_move() {
        let f = fixture();
        let banner = |payload: &str| format!("Welcome to alpha!\n{}", out(payload));
        f.fake
            .on_host(
                "alpha",
                Match::script_contains("# cf-move:inspect"),
                Reply::ok(&banner(&inspection("", HEAD, "0"))),
            )
            .on_host(
                "alpha",
                Match::script_contains("# cf-move:locate"),
                Reply::ok(&banner(&locate_out(TRANSCRIPT.len(), MTIME))),
            )
            .on_host(
                "alpha",
                Match::script_contains("# cf-move:read"),
                Reply::ok(&banner(TRANSCRIPT)),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-move:prep"),
                Reply::ok(&banner(&format!("{HEAD}\t{TGT_ENC}\t{}\t-1\n", tgt_path()))),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-move:size"),
                Reply::ok(&banner(&format!("{}\n", TRANSCRIPT.len()))),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:seed"),
                Reply::ok(&banner("existing\n")),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:haves"),
                Reply::ok(&banner(&format!("{TGT_DIR}\n{HEAD}\n"))),
            )
            .on_host(
                "alpha",
                Match::script_contains("# cf-carry:snapshot"),
                Reply::ok(&banner(&snapshot_out(BUNDLE.len(), 0))),
            )
            .on_host(
                "alpha",
                Match::script_contains("# cf-carry:chunk"),
                Reply::ok(&banner(BUNDLE)),
            )
            .on_host(
                "beta",
                Match::script_contains("# cf-carry:apply"),
                Reply::ok(&banner("")),
            )
            .on_host(
                "alpha",
                Match::script_contains("# cf-carry:ignored-list"),
                Reply::ok(&banner("")),
            );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let rep = run(&f, &hooks, false).await.expect("move");
        assert_eq!(rep.carried.commits, 0);
        assert_eq!(rep.carried.bundle_bytes, BUNDLE.len() as u64);
        assert_eq!(rep.carried.target_seeded, carry::TargetSeed::Existing);
        let uploads: Vec<_> = f
            .fake
            .calls_for("beta")
            .into_iter()
            .filter(|c| c.stdin.is_some())
            .collect();
        assert_eq!(uploads[0].stdin_str().as_deref(), Some(BUNDLE));
        assert!(
            uploads
                .iter()
                .any(|c| c.stdin_str().as_deref() == Some(TRANSCRIPT)),
            "the transcript upload carries no banner"
        );
    }

    #[tokio::test]
    async fn transcript_over_the_cap_is_refused_before_it_is_read() {
        let f = fixture();
        f.store
            .lock()
            .unwrap()
            .set_setting(SETTING_MAX_TRANSCRIPT_MB, "1")
            .unwrap();
        f.fake.on_host(
            "alpha",
            Match::script_contains("# cf-move:locate"),
            Reply::ok(&locate_out(2 * 1024 * 1024, MTIME)),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_TOO_LARGE);
        let details = err.details.unwrap();
        assert_eq!(details["cap_bytes"], 1024 * 1024);
        // The same code now also reports an over-cap bundle.
        assert_eq!(details["payload"], "transcript");
        assert!(
            f.fake
                .calls_for("alpha")
                .iter()
                .all(|c| !c.script().unwrap_or_default().contains("# cf-move:read")),
            "the body is never read"
        );
        assert!(f.fake.calls_for("beta").is_empty());
        assert_source_untouched(&f, &hooks);
    }

    #[tokio::test]
    async fn target_that_fails_to_start_leaves_the_source_untouched() {
        let f = fixture();
        f.fake.on_host(
            "beta",
            Match::script_contains("tmux new-session"),
            Reply::fail(1, "duplicate session: dev-o-r--feat"),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, "E_TMUX", "{}", err.message);
        assert!(
            err.message.contains("source session was not touched"),
            "{}",
            err.message
        );
        assert_source_untouched(&f, &hooks);
        let s = f.store.lock().unwrap();
        assert!(s.get_session("dev-o-r--feat", "beta").unwrap().is_none());
    }

    #[tokio::test]
    async fn target_never_confirmed_is_partial_and_keeps_both() {
        let f = fixture();
        let mut hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        hooks.target_status = "ghost";
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_PARTIAL, "{}", err.message);
        let d = err.details.expect("details");
        assert!(d["target_session_id"].is_i64());
        assert_eq!(d["target_host"], "beta");
        assert!(err.message.contains("source is untouched"));
        assert_source_untouched(&f, &hooks);
    }

    #[tokio::test]
    async fn kill_failure_is_partial_with_the_target_id() {
        let f = fixture();
        let mut hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        hooks.kill_fails = true;
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_PARTIAL, "{}", err.message);
        let d = err.details.expect("details");
        let tid = d["target_session_id"].as_i64().expect("target id set");
        assert_eq!(d["cause_code"], "E_TMUX");
        assert!(d["step"]
            .as_str()
            .unwrap()
            .starts_with("killing the source"));
        // The target is registered and running; the source row is intact.
        let s = f.store.lock().unwrap();
        let t = s.get_session_by_id(tid).unwrap().unwrap();
        assert_eq!(t.host_alias, "beta");
        assert_eq!(t.status, "running");
        assert!(s.get_session_by_id(f.source_id).unwrap().is_some());
    }

    #[tokio::test]
    async fn source_that_wrote_after_the_copy_is_not_killed() {
        let f = fixture();
        let mut hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        hooks.grow_source_on_start = true;
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_PARTIAL, "{}", err.message);
        let d = err.details.expect("details");
        assert_eq!(d["step"], "source transcript changed after copy");
        assert!(d["target_session_id"].is_i64());
        assert!(
            err.message.contains("retry move_session"),
            "{}",
            err.message
        );
        assert!(
            !hooks.log().iter().any(|l| l.starts_with("kill")),
            "the source must stay alive: {:?}",
            hooks.log()
        );
        // keep_source never re-checks: the user keeps both on purpose.
        let f = fixture();
        let mut hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        hooks.grow_source_on_start = true;
        assert!(run(&f, &hooks, true).await.is_ok());
    }

    /// The seam itself: `finalise_source` refuses when the source transcript
    /// has moved past the copy, and does not kill anything in that case.
    #[tokio::test]
    async fn finalise_refuses_a_source_that_wrote_after_the_copy() {
        let (f, _bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        // The re-locate answers a larger transcript than `copied` records.
        // `on_host_once` so only the FIRST `# cf-move:locate` call (the
        // initial copy in step 2) sees it; the recheck inside
        // `finalise_source` falls through to the fixture's standing reply,
        // which is smaller — the mismatch the seam must refuse on.
        f.fake.on_host_once(
            "alpha",
            Match::script_contains("# cf-move:locate"),
            Reply::ok("999999\t1700000000\t/home/a/.claude/projects/p/c.jsonl\n"),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_PARTIAL);
        assert!(
            err.message.contains("after it was copied"),
            "{}",
            err.message
        );
        assert!(
            !hooks.log().iter().any(|l| l.starts_with("kill")),
            "nothing is killed when the source moved on"
        );
    }

    /// F2 x the move's source check: a source the tick demoted for
    /// staleness reads `idle` only because nothing moved for
    /// `reconcile.stale_working_secs` — one long tool call looks the same.
    /// Its stored `idle` must not let a move copy a turn in flight: the pane
    /// is asked, and only a quiet pane lets the move proceed — keyed on the
    /// demotion (`stale_demoted_at`), which outlives the attention stamp.
    #[tokio::test]
    async fn a_stale_demoted_source_is_moved_only_when_its_pane_is_quiet() {
        for (pane, moves) in [
            (None, false),
            (Some("working"), false),
            (Some("idle"), true),
        ] {
            let f = fixture();
            let id = {
                let s = f.store.lock().unwrap();
                s.set_claude_status_by_session_id(SID, "idle").unwrap();
                let id = s.get_session_by_claude_id(SID).unwrap().unwrap().id;
                // Demoted, and the attention stamp since acknowledged (an
                // attach or the TTL): the demotion's memory alone must still
                // make the move ask the pane.
                s.conn_ref()
                    .execute(
                        "UPDATE sessions SET stale_demoted_at = 5, stale_working_at = NULL \
                         WHERE id = ?1",
                        [id],
                    )
                    .unwrap();
                id
            };
            let mut hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
            hooks.pane = pane;
            let out = run(&f, &hooks, false).await;
            assert!(
                hooks.log().contains(&format!("pane {id}")),
                "{pane:?}: the pane was asked"
            );
            if moves {
                out.expect("a quiet pane confirms the demotion");
            } else {
                let err = out.unwrap_err();
                assert_eq!(
                    err.code,
                    codes::E_INVALID_STATE,
                    "{pane:?}: {}",
                    err.message
                );
                assert!(err.message.contains("is not idle"), "{}", err.message);
                assert!(f.fake.calls().is_empty(), "{pane:?}: no ssh at all");
            }
        }
        // A row that was never demoted is not probed: its status stands.
        let f = fixture();
        f.store
            .lock()
            .unwrap()
            .set_claude_status_by_session_id(SID, "idle")
            .unwrap();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        run(&f, &hooks, false).await.expect("move");
        assert!(!hooks.log().iter().any(|l| l.starts_with("pane ")));
    }

    #[tokio::test]
    async fn busy_or_unknown_source_status_is_refused_before_anything_runs() {
        for status in ["working", "blocked"] {
            let f = fixture();
            f.store
                .lock()
                .unwrap()
                .set_claude_status_by_session_id(SID, status)
                .unwrap();
            let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
            let err = run(&f, &hooks, false).await.unwrap_err();
            assert_eq!(
                err.code,
                codes::E_INVALID_STATE,
                "{status}: {}",
                err.message
            );
            // `moveErrors.ts` matches this exact substring to offer "wait for
            // the turn to finish" instead of the raw sentence. Pin the whole
            // phrase, not just "not idle", or a reword breaks the frontend
            // silently.
            assert!(err.message.contains("is not idle"), "{}", err.message);
            assert!(f.fake.calls().is_empty(), "{status}: no ssh at all");
        }
        assert!(require_source_idle(None)
            .unwrap_err()
            .message
            .contains("unknown"));
        for ok in ["idle", "completed", "stopped", "failed"] {
            assert!(require_source_idle(Some(ok)).is_ok(), "{ok}");
        }
    }

    #[tokio::test]
    async fn diverged_target_worktree_is_refused_before_the_copy() {
        let f = fixture();
        f.fake.on_host(
            "beta",
            Match::script_contains("# cf-move:prep"),
            Reply::fail(
                6,
                &format!("{DIVERGED} 2222222222222222222222222222222222222222"),
            ),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_GIT, "{}", err.message);
        assert!(err.message.contains("diverged"), "{}", err.message);
        assert!(err.message.contains("source session was not touched"));
        let beta = f.fake.calls_for("beta");
        // The carry's bundle goes up before prep; the transcript never does.
        assert!(
            !beta
                .iter()
                .any(|c| c.stdin.is_some() && c.command().contains(".jsonl")),
            "the transcript was never copied"
        );
        assert!(beta
            .iter()
            .all(|c| !c.script().unwrap_or_default().contains("tmux new-session")));
        assert_source_untouched(&f, &hooks);
    }

    /// (I5 minimum) A target that is merely BEHIND the source and has
    /// uncommitted changes is not diverged — most often it is the copy this
    /// very session left behind when it moved away from that host. Telling
    /// the user to "reconcile the branch" sends them after a problem they
    /// do not have.
    #[tokio::test]
    async fn a_behind_and_dirty_target_is_reported_as_dirty_not_diverged() {
        let f = fixture();
        f.fake.on_host(
            "beta",
            Match::script_contains("# cf-move:prep"),
            Reply::fail(9, carry::TARGET_DIRTY),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_TARGET_DIRTY, "{}", err.message);
        assert!(
            err.message.contains("moved away from this host"),
            "the third case is named: {}",
            err.message
        );
        assert!(
            err.message.contains("never overwrites")
                && err.message.contains("source session was not touched"),
            "{}",
            err.message
        );
        assert!(!err.message.contains("diverged"), "{}", err.message);
        assert_source_untouched(&f, &hooks);
    }

    /// The same verdict through the real `target_prep_script`: behind and
    /// dirty is `TARGET_DIRTY`, a genuine divergence is still `DIVERGED`,
    /// and a clean target that is merely behind still fast-forwards.
    #[cfg(unix)]
    #[test]
    fn target_prep_script_separates_a_dirty_target_from_a_diverged_one() {
        if !carry::tests::require(&["git", "bash"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        let git = |args: &[&str]| -> std::process::Output {
            let out = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .env("HOME", &home)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            out
        };
        let sha = |rev: &str| {
            String::from_utf8_lossy(&git(&["rev-parse", rev]).stdout)
                .trim()
                .to_string()
        };
        let prep = |want: &str| -> std::process::Output {
            std::process::Command::new("bash")
                .arg("-c")
                .arg(target_prep_script(
                    repo.to_str().unwrap(),
                    want,
                    "feat",
                    SID,
                    None,
                ))
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", &home)
                .output()
                .unwrap()
        };

        git(&["init", "-q", "-b", "feat"]);
        std::fs::write(repo.join("f.txt"), "one\n").unwrap();
        git(&["add", "f.txt"]);
        git(&["commit", "-q", "-m", "one"]);
        let first = sha("HEAD");
        std::fs::write(repo.join("f.txt"), "two\n").unwrap();
        git(&["commit", "-q", "-am", "two"]);
        let want = sha("HEAD");
        git(&["branch", "later"]); // keep `want` reachable

        // Clean and behind: still fast-forwarded, as before.
        git(&["checkout", "-q", "-B", "feat", &first]);
        let out = prep(&want);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(sha("HEAD"), want, "a clean behind target fast-forwards");

        // Behind AND dirty: the target's own uncommitted work, not a
        // divergence — and nothing is merged over it.
        git(&["checkout", "-q", "-B", "feat", &first]);
        std::fs::write(repo.join("f.txt"), "local edit\n").unwrap();
        let out = prep(&want);
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(9), "{err}");
        assert!(err.contains(carry::TARGET_DIRTY), "{err}");
        assert!(!err.contains(DIVERGED), "{err}");
        assert_eq!(sha("HEAD"), first, "nothing was merged onto the dirty tree");
        assert_eq!(
            std::fs::read_to_string(repo.join("f.txt")).unwrap(),
            "local edit\n"
        );

        // A real divergence keeps DIVERGED.
        git(&["commit", "-q", "-am", "local"]);
        let out = prep(&want);
        let err = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.status.code(), Some(6), "{err}");
        assert!(err.contains(DIVERGED), "{err}");
    }

    /// The source script enforces `move.max_bundle_mb`, but the orchestrator
    /// must not take a source's word for it.
    #[tokio::test]
    async fn a_bundle_over_the_cap_is_refused_by_the_orchestrator_too() {
        let f = fixture();
        f.store
            .lock()
            .unwrap()
            .set_setting(carry::SETTING_MAX_BUNDLE_MB, "1")
            .unwrap();
        f.fake.on_host(
            "alpha",
            Match::script_contains("# cf-carry:snapshot"),
            Reply::ok(&out(&snapshot_out(2 * 1024 * 1024, 0))),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_TOO_LARGE, "{}", err.message);
        let d = err.details.expect("details");
        assert_eq!(d["payload"], "bundle");
        assert_eq!(d["cap_bytes"], 1024 * 1024);
        // Nothing of the bundle was pulled down or pushed up.
        assert!(
            !f.fake
                .calls_for("alpha")
                .iter()
                .any(|c| c.script().is_some_and(|s| s.contains("# cf-carry:chunk"))),
            "the bundle is never downloaded"
        );
        assert_source_untouched(&f, &hooks);
    }

    #[tokio::test]
    async fn a_second_concurrent_move_of_the_same_session_is_refused() {
        let f = fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let claim = MoveClaim::acquire(&f.store, f.source_id).unwrap();
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_INVALID_STATE);
        assert!(
            err.message.contains("already in progress"),
            "{}",
            err.message
        );
        assert!(f.fake.calls().is_empty());
        drop(claim);
        // Released on drop, including after a finished move.
        run(&f, &hooks, true).await.expect("move after release");
        assert!(MoveClaim::acquire(&f.store, f.source_id).is_ok());
    }

    /// `gather()` with no progress sink emits no `move:progress` event and takes
    /// no claim — the two properties Task 3's dry run depends on.
    #[tokio::test]
    async fn gather_without_progress_emits_nothing_and_takes_no_claim() {
        let (f, bus) = recorded_fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let a = args(&f, false);
        // Held alive across the second acquire below: a claim carried OUT of
        // gather() in its result (e.g. a field of `Gathered`) would still be
        // held at this point and would fail that acquire. A claim taken and
        // released entirely inside gather() blocks nothing, so it is
        // correctly not this assertion's concern.
        let g = gather(&a, &f.store, &f.fake, &hooks, None)
            .await
            .expect("the fixture's opening sequence succeeds");
        assert!(progress_of(&f, &bus).is_empty(), "no move:progress event");
        // No claim was taken: a real move of the same session can still start.
        MoveClaim::acquire(&f.store, a.session_id).expect("the claim is free");
        drop(g);
    }

    #[tokio::test]
    async fn preflight_refuses_wrong_kinds_and_offline_or_unprovisioned_targets() {
        let f = fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        {
            let s = f.store.lock().unwrap();
            s.set_host_provisioned("beta", false).unwrap();
        }
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_INVALID_STATE);
        assert!(err.message.contains("provision"));
        {
            let s = f.store.lock().unwrap();
            s.set_host_provisioned("beta", true).unwrap();
            s.update_host_probe("beta", false, None, None, 2).unwrap();
        }
        assert_eq!(
            run(&f, &hooks, false).await.unwrap_err().code,
            codes::E_HOST_OFFLINE
        );
        // Same host → E_INVALID.
        let same = MoveSessionArgs {
            session_id: f.source_id,
            target_host_alias: "alpha".into(),
            keep_source: false,
            strict: false,
            clean_target: false,
            dry_run: false,
            when: When::Now,
            force_cross_org: false,
        };
        assert_eq!(
            move_session_with(same, &f.store, &f.fake, &hooks, fast())
                .await
                .unwrap_err()
                .code,
            codes::E_INVALID
        );
        // A shell session has no conversation to carry.
        f.store
            .lock()
            .unwrap()
            .set_session_kind(f.source_id, "shell", None)
            .unwrap();
        assert_eq!(
            run(&f, &hooks, false).await.unwrap_err().code,
            codes::E_INVALID_STATE
        );
        assert!(f.fake.calls().iter().all(|c| c.host != "beta"));
    }

    /// A `keep_source` move leaves the origin running the SAME conversation in
    /// the SAME worktree, so a move "back" to that host would point the
    /// transfer at the live session's own worktree: `pick_target_name` steps
    /// around the tmux name clash, the dirty target is ADOPTED when the
    /// content matches (or `clean_target` resets it), and the transcript copy
    /// replaces the one that session is writing — two live sessions, one
    /// conversation, one worktree. The refusal lives in the preflight, where
    /// it covers the Tauri command, the MCP tool and the hub alike, not just
    /// the button that made it easy to click.
    #[tokio::test]
    async fn a_target_already_running_this_conversation_is_refused() {
        let f = fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let twin = {
            let s = f.store.lock().unwrap();
            let twin = s
                .upsert_session(
                    "dev-o-r--feat-moved",
                    "beta",
                    Some(f.project_id),
                    Some(f.worktree_id),
                    1,
                    1,
                    "running",
                    None,
                )
                .unwrap();
            s.set_claude_session_id(twin, SID).unwrap();
            twin
        };
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_INVALID_STATE, "{}", err.message);
        for want in ["beta", "dev-o-r--feat-moved", SID] {
            assert!(err.message.contains(want), "{want:?}: {}", err.message);
        }
        // Refused before a single command reached either host.
        assert!(f.fake.calls().is_empty(), "{:?}", f.fake.calls());
        assert_source_untouched(&f, &hooks);
        // A row that is no longer alive is not this conversation running
        // there: a retry after the target session was killed must still work.
        f.store
            .lock()
            .unwrap()
            .mark_session_killed(twin, 1)
            .unwrap();
        run(&f, &hooks, false)
            .await
            .expect("move after the twin died");
    }

    #[tokio::test]
    async fn a_larger_existing_target_transcript_is_never_overwritten() {
        let f = fixture();
        f.fake.on_host(
            "beta",
            Match::script_contains("# cf-move:prep"),
            Reply::ok(&format!("{HEAD}\t{TGT_ENC}\t{}\t99999\n", tgt_path())),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(err.code, codes::E_INVALID_STATE, "{}", err.message);
        // The carry's bundle goes up before prep; the transcript never does.
        assert!(
            !f.fake
                .calls_for("beta")
                .iter()
                .any(|c| c.stdin.is_some() && c.command().contains(".jsonl")),
            "the transcript was never copied"
        );
        assert_source_untouched(&f, &hooks);
    }

    // ── pure helpers ──

    #[test]
    fn encoding_matches_claude_code() {
        assert_eq!(
            encode_project_dir("/home/b/p/o/r/.claude/worktrees/feat"),
            TGT_ENC
        );
    }

    #[test]
    fn cap_defaults_and_parses() {
        assert_eq!(max_transcript_bytes(None), 200 * 1024 * 1024);
        assert_eq!(max_transcript_bytes(Some("0")), 200 * 1024 * 1024);
        assert_eq!(max_transcript_bytes(Some("junk")), 200 * 1024 * 1024);
        assert_eq!(max_transcript_bytes(Some(" 5 ")), 5 * 1024 * 1024);
    }

    #[test]
    fn partial_last_line_is_dropped() {
        let mut b = b"{\"a\":1}\n{\"b\":".to_vec();
        trim_to_last_newline(&mut b);
        assert_eq!(b, b"{\"a\":1}\n");
        let mut none = b"no newline".to_vec();
        trim_to_last_newline(&mut none);
        assert_eq!(none, b"no newline");
    }

    #[test]
    fn target_name_avoids_collisions() {
        assert_eq!(pick_target_name("x", &[]).unwrap(), "x");
        assert_eq!(pick_target_name("x", &["x".into()]).unwrap(), "x-moved");
        let taken: Vec<String> = ["x", "x-moved", "x-moved-2"].map(String::from).to_vec();
        assert_eq!(pick_target_name("x", &taken).unwrap(), "x-moved-3");
    }

    #[test]
    fn target_prep_output_is_validated() {
        let ok =
            parse_target_prep(&format!("{HEAD}\t{TGT_ENC}\t{}\t-1\n", tgt_path()), SID).unwrap();
        assert_eq!(ok.path, tgt_path());
        assert_eq!(ok.existing, -1);
        // A path that is not under ~/.claude/projects/<enc>/<id>.jsonl.
        assert!(parse_target_prep(&format!("{HEAD}\t{TGT_ENC}\t/etc/passwd\t-1"), SID).is_err());
        assert!(parse_target_prep(
            &format!("{HEAD}\t../x\t/h/.claude/projects/../x/{SID}.jsonl\t-1"),
            SID
        )
        .is_err());
        // Over-long encodings are shortened by Claude: refuse.
        let long = "-x".repeat(101);
        let err = parse_target_prep(
            &format!("{HEAD}\t{long}\t/h/.claude/projects/{long}/{SID}.jsonl\t-1"),
            SID,
        )
        .unwrap_err();
        assert!(err.message.contains("hash"));
    }

    #[test]
    fn inspection_parses_and_verdicts() {
        let st = parse_inspection(&inspection(" M a.rs", HEAD, "0")).unwrap();
        assert_eq!(st.dirty.len(), 1);
        assert_eq!(st.remote_sha.as_deref(), Some(HEAD));
        assert_eq!(
            preflight_verdict(&st, "feat").unwrap_err().code,
            codes::E_MOVE_DIRTY
        );
        let clean = parse_inspection(&inspection("", HEAD, "0")).unwrap();
        assert!(preflight_verdict(&clean, "feat").is_ok());
        assert_eq!(
            preflight_verdict(&clean, "other").unwrap_err().code,
            codes::E_INVALID_STATE
        );
        assert!(parse_inspection("garbage").is_err());
    }

    #[test]
    fn carry_verdict_accepts_dirty_and_unpushed_but_refuses_midop_and_wrong_branch() {
        let dirty_unpushed = parse_inspection(&inspection(" M a.rs\n?? n.txt", "", "-1")).unwrap();
        assert!(carry_verdict(&dirty_unpushed, "feat").is_ok());
        assert_eq!(
            preflight_verdict(&dirty_unpushed, "feat").unwrap_err().code,
            codes::E_MOVE_DIRTY,
            "strict still refuses"
        );

        let mid = parse_inspection(&inspection_midop("", HEAD, "0", "rebase")).unwrap();
        assert_eq!(mid.midop.as_deref(), Some("rebase"));
        for verdict in [carry_verdict(&mid, "feat"), preflight_verdict(&mid, "feat")] {
            let e = verdict.unwrap_err();
            assert_eq!(e.code, codes::E_MOVE_MIDOP);
            assert!(e.message.contains("rebase"), "{}", e.message);
            assert_eq!(e.details.unwrap()["operation"], "rebase");
        }

        let clean = parse_inspection(&inspection("", HEAD, "0")).unwrap();
        assert_eq!(clean.midop, None);
        assert_eq!(
            carry_verdict(&clean, "other").unwrap_err().code,
            codes::E_INVALID_STATE
        );

        // Review w91-3: a stash-pop conflict has no operation file.
        let popped = parse_inspection(&inspection("UU a.rs\n M b.rs", HEAD, "0")).unwrap();
        assert_eq!(popped.midop, None);
        let e = carry_verdict(&popped, "feat").unwrap_err();
        assert_eq!(e.code, codes::E_MOVE_MIDOP);
        assert!(
            e.message.contains("a.rs") && !e.message.contains("b.rs"),
            "{}",
            e.message
        );
        assert_eq!(e.details.unwrap()["operation"], "conflict");

        // Review w91-4: intent-to-add is refused before anything is written.
        let ita = parse_inspection(&inspection(" A n.txt", HEAD, "0")).unwrap();
        let e = carry_verdict(&ita, "feat").unwrap_err();
        assert_eq!(e.code, codes::E_INVALID_STATE);
        assert!(
            e.message.contains("n.txt") && e.message.contains("git add -N"),
            "{}",
            e.message
        );
    }

    #[test]
    fn inspect_script_probes_every_in_progress_operation() {
        let s = inspect_script("n", None, "feat");
        for marker in [
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "BISECT_LOG",
            "rebase-merge",
            "rebase-apply",
        ] {
            assert!(s.contains(marker), "{marker}: {s}");
        }
    }

    /// The dry run's inspection runs every git call under
    /// `GIT_OPTIONAL_LOCKS=0`; the move's runs none of them that way, on
    /// purpose (see [`inspect_script_with`]: its index rewrite is what the
    /// snapshot's copied index relies on).
    #[test]
    fn only_the_dry_runs_inspection_disables_optional_locks() {
        let dry = inspect_script_with("n", Some("/h"), "feat", false);
        let calls = dry.matches("git -C").count();
        assert!(calls >= 9, "{dry}");
        assert_eq!(
            dry.matches("GIT_OPTIONAL_LOCKS=0 git -C").count(),
            calls,
            "a git call in the dry run's inspection can take optional locks:\n{dry}"
        );
        assert!(!dry.contains("fetch"), "{dry}");
        let real = inspect_script("n", Some("/h"), "feat");
        assert!(!real.contains("GIT_OPTIONAL_LOCKS"), "{real}");
        assert!(
            real.contains(r#"fetch -q origin "refs/heads/$br""#),
            "{real}"
        );
    }

    /// Runs the generated `inspect_script` through real `git`/`bash` against a
    /// temp repo that is genuinely mid-merge (two branches editing the same
    /// line, `git merge` left conflicted), then again after `git merge
    /// --abort`. Nobody had run the probe against real git before this test.
    #[cfg(unix)]
    #[test]
    fn inspect_script_probe_detects_a_real_mid_merge() {
        if !carry::tests::require(&["git", "bash"]) {
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        let git = |args: &[&str]| -> std::process::Output {
            std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", &home)
                .output()
                .unwrap()
        };

        assert!(git(&["init", "-q", "-b", "main"]).status.success());
        assert!(git(&["config", "user.email", "a@example.com"])
            .status
            .success());
        assert!(git(&["config", "user.name", "A"]).status.success());
        std::fs::write(repo.join("f.txt"), "one\n").unwrap();
        assert!(git(&["add", "f.txt"]).status.success());
        assert!(git(&["commit", "-q", "-m", "base"]).status.success());
        assert!(git(&["checkout", "-q", "-b", "other"]).status.success());
        std::fs::write(repo.join("f.txt"), "other\n").unwrap();
        assert!(git(&["commit", "-q", "-am", "other change"])
            .status
            .success());
        assert!(git(&["checkout", "-q", "main"]).status.success());
        std::fs::write(repo.join("f.txt"), "main\n").unwrap();
        assert!(git(&["commit", "-q", "-am", "main change"])
            .status
            .success());
        // Both branches touched the same line, so this merge conflicts and
        // leaves MERGE_HEAD in place instead of completing.
        let merge = git(&["merge", "other"]);
        assert!(
            !merge.status.success(),
            "merge must conflict to leave MERGE_HEAD: {}",
            String::from_utf8_lossy(&merge.stderr)
        );

        let probe = || -> SourceState {
            // Empty tmux name: the script skips the tmux lookup and locates
            // the worktree from `hint` alone.
            let script = inspect_script("", Some(repo.to_str().unwrap()), "main");
            let out = std::process::Command::new("bash")
                .arg("-c")
                .arg(&script)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("HOME", &home)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            parse_inspection(&String::from_utf8_lossy(&out.stdout)).unwrap()
        };

        assert_eq!(probe().midop.as_deref(), Some("merge"));

        assert!(git(&["merge", "--abort"]).status.success());
        assert_eq!(probe().midop, None);
    }

    /// A source whose `origin/<br>` has moved on since it last fetched: the
    /// case where the move's inspection fetches origin's tip to count the
    /// unpushed commits. A dry run's inspection must not — no objects, no
    /// FETCH_HEAD, no moved tracking ref — and must not rewrite the index's
    /// stat cache through `git status` either. The count it cannot make is
    /// reported as unknown (`ahead == -1`), never guessed.
    #[cfg(unix)]
    #[test]
    fn a_dry_run_inspection_writes_nothing_when_origin_has_moved_on() {
        use carry::tests::{bash, git};
        if !carry::tests::require(&["git", "bash"]) {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let origin = tmp.path().join("origin.git");
        std::fs::create_dir_all(&origin).unwrap();
        git(&origin, &["init", "-q", "--bare", "-b", "feat"]);
        let seed = tmp.path().join("seed");
        std::fs::create_dir_all(&seed).unwrap();
        git(&seed, &["init", "-q", "-b", "feat"]);
        std::fs::write(seed.join("a.txt"), "a\n").unwrap();
        git(&seed, &["add", "a.txt"]);
        git(&seed, &["commit", "-q", "-m", "a"]);
        git(
            &seed,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git(&seed, &["push", "-q", "origin", "feat"]);
        let src = tmp.path().join("src");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                src.to_str().unwrap(),
            ],
        );
        // Origin moves on; the source never hears about it.
        std::fs::write(seed.join("b.txt"), "b\n").unwrap();
        git(&seed, &["add", "b.txt"]);
        git(&seed, &["commit", "-q", "-m", "b"]);
        git(&seed, &["push", "-q", "origin", "feat"]);
        let origin_tip = git(&seed, &["rev-parse", "HEAD"]).trim().to_string();
        assert!(
            std::process::Command::new("git")
                .args(["-C", src.to_str().unwrap(), "cat-file", "-e"])
                .arg(format!("{origin_tip}^{{commit}}"))
                .output()
                .is_ok_and(|o| !o.status.success()),
            "the fixture must leave origin's tip out of the source's object store"
        );
        // The racily-clean setup `probe.rs`'s writes-nothing test uses: a
        // settled index, then a tracked file's mtime bumped with its content
        // unchanged, so a `git status` without GIT_OPTIONAL_LOCKS=0 rewrites
        // the index's stat cache.
        git(&src, &["update-index", "-q", "--refresh"]);
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(120);
        std::fs::File::open(src.join("a.txt"))
            .unwrap()
            .set_modified(future)
            .unwrap();

        let gd = src.join(".git");
        let fetch_head = || std::fs::read(gd.join("FETCH_HEAD")).ok();
        let tracking = || git(&src, &["rev-parse", "refs/remotes/origin/feat"]);
        let objects = || git(&src, &["count-objects", "-v"]);
        let index = || std::fs::read(gd.join("index")).unwrap();
        let before = (fetch_head(), tracking(), objects(), index());

        let out = bash(
            &inspect_script_with("", Some(src.to_str().unwrap()), "feat", false),
            &home,
        );
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );

        let mut wrote = Vec::new();
        if fetch_head() != before.0 {
            wrote.push("FETCH_HEAD".to_string());
        }
        if tracking() != before.1 {
            wrote.push(format!(
                "refs/remotes/origin/feat ({} -> {})",
                before.1.trim(),
                tracking().trim()
            ));
        }
        if objects() != before.2 {
            wrote.push(format!("objects:\n{}\n->\n{}", before.2, objects()));
        }
        if index() != before.3 {
            wrote.push("the index".to_string());
        }
        assert!(
            wrote.is_empty(),
            "the dry run's inspection wrote: {wrote:#?}"
        );
        let st = parse_inspection(&String::from_utf8_lossy(&out.stdout)).unwrap();
        assert_eq!(st.remote_sha.as_deref(), Some(origin_tip.as_str()));
        assert_eq!(
            st.ahead, -1,
            "an unpushed count it could not make, not a guess"
        );
        assert!(st.origin_tip_not_local, "and it says why");
    }

    #[test]
    fn scripts_quote_every_interpolated_value() {
        let evil = "x'; rm -rf / #";
        let i = inspect_script(evil, Some(evil), evil);
        // Exact-match target: never a prefix-matched sibling like `<name>-bar`.
        assert!(i.contains(r#"-t "=$name:""#), "{i}");
        assert!(i.contains("name='x'\\''; rm -rf / #'"), "{i}");
        assert!(i.contains("hint='x'\\''; rm -rf / #'"));
        assert!(i.contains("br='x'\\''; rm -rf / #'"));
        let l = locate_script(Some(evil), SID);
        assert!(l.contains("sp='x'\\''; rm -rf / #'"));
        assert!(read_script(evil, 10).contains("head -c 10 -- 'x'\\''; rm -rf / #'"));
        let p = target_prep_script(evil, evil, evil, SID, Some(evil));
        // A profile name that fails validation never reaches the script.
        assert!(p.contains("prof=''"), "{p}");
        assert!(p.contains("cwd='x'\\''; rm -rf / #'"));
        assert!(p.contains("want='x'\\''; rm -rf / #'"));
        assert!(
            p.contains("sed 's/[^A-Za-z0-9]/-/g'"),
            "host encoding mirrors encode_project_dir"
        );
        assert!(prefetch_script(evil, evil).contains("r='x'\\''; rm -rf / #'"));
        assert!(size_script(evil).contains("f='x'\\''; rm -rf / #'"));
    }

    #[cfg(unix)]
    #[test]
    fn locate_script_prefers_the_stored_path_then_finds_by_id() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let dir = home.join(".claude/projects/-some-dir");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{SID}.jsonl")), "abc\n").unwrap();
        let run = |script: String| {
            std::process::Command::new("bash")
                .arg("-c")
                .arg(script)
                .env("HOME", &home)
                .output()
                .unwrap()
        };
        let out = run(locate_script(None, SID));
        let text = String::from_utf8_lossy(&out.stdout);
        let loc = parse_locate(&text).expect("parses");
        assert_eq!(loc.size, 4, "{text}");
        assert!(loc.mtime > 0, "stat gave an mtime: {text}");
        assert!(loc.path.ends_with(&format!("-some-dir/{SID}.jsonl")));
        let stored = tmp.path().join("stored.jsonl");
        std::fs::write(&stored, "stored!\n").unwrap();
        let out = run(locate_script(Some(&stored.to_string_lossy()), SID));
        assert_eq!(
            parse_locate(&String::from_utf8_lossy(&out.stdout))
                .unwrap()
                .size,
            8
        );
        let empty = tmp.path().join("none");
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(locate_script(None, SID))
            .env("HOME", &empty)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(4));
        assert!(String::from_utf8_lossy(&out.stderr).contains(NO_TRANSCRIPT));
    }

    /// A session run under a login profile whose `projects` is a real
    /// directory (2026-12-13: `tech_chuck` on apollo) keeps its transcript
    /// there: the source lookup finds it, and the target copy goes there too
    /// when the session resumes under such a profile.
    #[cfg(unix)]
    #[test]
    fn a_login_profiles_own_projects_dir_is_searched_and_written() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let dir = home.join(".claude-profiles/work/projects/-some-dir");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{SID}.jsonl")), "abc\n").unwrap();
        let bash = |script: String, cwd: &std::path::Path| {
            std::process::Command::new("bash")
                .arg("-c")
                .arg(script)
                .current_dir(cwd)
                .env("HOME", &home)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap()
        };
        // Source: found by id under the profile.
        let out = bash(locate_script(None, SID), tmp.path());
        let loc = parse_locate(&String::from_utf8_lossy(&out.stdout)).expect("found");
        assert!(
            loc.path.ends_with(&format!(
                ".claude-profiles/work/projects/-some-dir/{SID}.jsonl"
            )),
            "{loc:?}"
        );

        // Target: a repo at the wanted HEAD.
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [
            &["init", "-q", "-b", "feat"][..],
            &["commit", "-q", "--allow-empty", "-m", "one"][..],
        ] {
            assert!(bash(format!("git {}", args.join(" ")), &repo)
                .status
                .success());
        }
        let head = String::from_utf8_lossy(&bash("git rev-parse HEAD".into(), &repo).stdout)
            .trim()
            .to_string();
        let prep_with = |profile: Option<&str>| {
            let out = bash(
                target_prep_script(repo.to_str().unwrap(), &head, "feat", SID, profile),
                &repo,
            );
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            parse_target_prep(&String::from_utf8_lossy(&out.stdout), SID).expect("valid path")
        };
        // Profile with its own projects dir: the copy goes there.
        let p = prep_with(Some("work"));
        assert!(p.path.contains("/.claude-profiles/work/projects/"), "{p:?}");
        // No profile, or one without a projects dir: ~/.claude/projects.
        assert!(prep_with(None).path.contains("/.claude/projects/"));
        assert!(prep_with(Some("other")).path.contains("/.claude/projects/"));
        // A profile whose projects is the usual link: the same directory
        // as the host's, under the profile's name.
        let linked = home.join(".claude-profiles/linked");
        std::fs::create_dir_all(&linked).unwrap();
        std::os::unix::fs::symlink(home.join(".claude/projects"), linked.join("projects")).unwrap();
        let same = |a: &str, b: &str| {
            std::fs::canonicalize(std::path::Path::new(a).parent().unwrap()).unwrap()
                == std::fs::canonicalize(std::path::Path::new(b).parent().unwrap()).unwrap()
        };
        assert!(same(&prep_with(Some("linked")).path, &prep_with(None).path));
        // A link to somewhere else is where Claude under that login reads
        // (review w04-5): the copy goes there, not to `~/.claude/projects`.
        let away = home.join(".claude-profiles/away");
        let elsewhere = tmp.path().join("data/away-projects");
        std::fs::create_dir_all(&away).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, away.join("projects")).unwrap();
        let p = prep_with(Some("away"));
        assert!(p.path.contains("/.claude-profiles/away/projects/"), "{p:?}");
        assert!(
            std::fs::canonicalize(std::path::Path::new(&p.path).parent().unwrap())
                .unwrap()
                .starts_with(std::fs::canonicalize(&elsewhere).unwrap()),
            "{p:?}"
        );
        // One id under two roots: the newest is the source (review w04-6).
        let stale = home.join(".claude/projects/-some-dir");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join(format!("{SID}.jsonl")), "old\n").unwrap();
        let newer = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(dir.join(format!("{SID}.jsonl")))
            .unwrap()
            .set_modified(newer)
            .unwrap();
        let out = bash(locate_script(None, SID), tmp.path());
        let loc = parse_locate(&String::from_utf8_lossy(&out.stdout)).expect("found");
        assert!(
            loc.path.contains("/.claude-profiles/work/projects/"),
            "{loc:?}"
        );
    }

    #[test]
    fn parse_target_prep_accepts_only_a_well_formed_profile_path() {
        let ok = format!("/h/.claude-profiles/work/projects/{TGT_ENC}/{SID}.jsonl");
        let prep = parse_target_prep(&format!("{HEAD}\t{TGT_ENC}\t{ok}\t-1"), SID).unwrap();
        assert_eq!(prep.path, ok);
        for bad in [
            format!("/h/.claude-profiles/../x/projects/{TGT_ENC}/{SID}.jsonl"),
            format!("/h/.claude-profiles/a b/projects/{TGT_ENC}/{SID}.jsonl"),
            format!("/h/.claude-profiles/work/other/{TGT_ENC}/{SID}.jsonl"),
            format!("/h/.claude-profiles/work/projects/x/projects/{TGT_ENC}/{SID}.jsonl"),
            format!("/h/.claude-profiles/work/projects/{TGT_ENC}/other.jsonl"),
            format!("/h/x/projects/{TGT_ENC}/{SID}.jsonl"),
        ] {
            assert!(
                parse_target_prep(&format!("{HEAD}\t{TGT_ENC}\t{bad}\t-1"), SID).is_err(),
                "{bad}"
            );
        }
    }

    // ── preview (dry run) ──

    use super::preview::{preview, TargetState};

    /// Every marker the move's own scripts can print, scraped from the
    /// source text rather than copied by hand — so a newly added
    /// `# cf-carry:` / `# cf-move:` script is caught by the writes-nothing
    /// test below even if nobody remembers to add it to a literal list.
    /// `# cf-probe:*` markers are the preview's own reads, never the move's,
    /// and the pattern excludes them by construction.
    fn all_move_script_markers() -> std::collections::BTreeSet<String> {
        let re = regex::Regex::new(r"# cf-(?:carry|move):[a-z-]+").unwrap();
        [
            include_str!("mod.rs"),
            include_str!("carry.rs"),
            include_str!("claude_state.rs"),
        ]
        .iter()
        .flat_map(|src| re.find_iter(src).map(|m| m.as_str().to_string()))
        .collect()
    }

    /// The read-only markers a dry run legitimately sends: the move's own
    /// opening checks (`gather`, unconditionally) plus the preview's own
    /// source-side listings (step 2/3). Every other marker the move can
    /// print belongs to the write/carry flow — including ones that are
    /// arguably reads in isolation (`haves`, `chunk`, `read`, `size`,
    /// `verify`, `prep`) but that the move only ever sends from inside that
    /// flow, so their presence here would mean a dry run started carrying.
    const READ_ONLY_MARKERS: &[&str] = &[
        "# cf-move:inspect",
        "# cf-move:locate",
        "# cf-carry:ignored-list",
        "# cf-carry:state-list",
        "# cf-carry:memory-list",
    ];

    /// [`all_move_script_markers`] minus [`READ_ONLY_MARKERS`]: every script
    /// marker a dry run must never send.
    fn writing_markers() -> Vec<String> {
        let markers: Vec<String> = all_move_script_markers()
            .into_iter()
            .filter(|m| !READ_ONLY_MARKERS.contains(&m.as_str()))
            .collect();
        // A regex that stopped matching anything (a doc-comment reformat, a
        // marker syntax change) would make the writes-nothing test pass
        // vacuously; guard against that silently happening.
        assert!(
            markers.len() >= 15,
            "the marker scan found suspiciously few writing scripts: {markers:?}"
        );
        markers
    }

    #[tokio::test]
    async fn a_dry_run_writes_nothing_on_either_host() {
        let (f, bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        preview(&args(&f, false), &f.store, &f.fake, &hooks)
            .await
            .expect("a preview");
        let markers = writing_markers();
        for host in ["alpha", "beta"] {
            for m in &markers {
                assert!(
                    scripts_with(&f, host, m).is_empty(),
                    "a dry run sent {m} to {host}"
                );
            }
            // Starting the target is not a `# cf-*` script at all (it's a
            // bare `tmux new-session` over the same bash -lc transport), so
            // the marker scan above cannot see it.
            assert!(
                scripts_with(&f, host, "tmux new-session").is_empty(),
                "a dry run sent a tmux new-session to {host}"
            );
        }
        // `# cf-move:inspect` is on the read-only list only because a dry
        // run's copy of it cannot fetch: the move's own copy runs `git fetch`
        // when origin's tip is not in the source's object store, which writes
        // objects, FETCH_HEAD and the remote-tracking ref. Asserted on the
        // script text the fake recorded, not on the marker alone.
        let inspects = scripts_with(&f, "alpha", "# cf-move:inspect");
        assert!(
            !inspects.is_empty(),
            "the dry run never inspected the source"
        );
        for s in &inspects {
            assert!(
                !s.contains("fetch"),
                "a dry run's source inspection can fetch from origin:\n{s}"
            );
        }
        // No upload of any kind (the transcript copy is an upload).
        assert!(
            f.fake.calls().iter().all(|c| !c.is_upload()),
            "a dry run uploaded something"
        );
        assert!(
            hooks.started().is_empty(),
            "a dry run started a target session"
        );
        assert!(!hooks.killed_any(), "a dry run killed a session");
        assert!(
            !hooks.ensured_any(),
            "a dry run created or repaired a workspace"
        );
        assert!(
            progress_of(&f, &bus).is_empty(),
            "a dry run emitted move:progress"
        );
        // Nor a timeline row: a preview in the durable record 3d leans on would
        // be noise, and would read as a move that happened.
        assert!(
            events(&f, f.source_id).is_empty(),
            "a dry run recorded a timeline event"
        );
    }

    /// The preview cannot drift from the move: run both over ONE fixture and
    /// compare, rather than asserting two hand-written expectations that could
    /// drift together.
    #[tokio::test]
    async fn the_preview_reports_exactly_what_the_move_carries() {
        let (f, _bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let p = preview(&args(&f, false), &f.store, &f.fake, &hooks)
            .await
            .expect("a preview");
        let rep = run(&f, &hooks, false).await.expect("the real move");
        assert_eq!(p.dirty, rep.carried.dirty_entries);
        assert!(
            !p.dirty.is_empty(),
            "the fixture must exercise a non-empty case"
        );
        assert_eq!(p.ignored_carried, rep.carried.ignored_carried);
        assert!(
            !p.ignored_carried.is_empty(),
            "the fixture must exercise a non-empty case"
        );
        assert_eq!(p.ignored_left_behind, rep.carried.ignored_left_behind);
        assert!(
            !p.ignored_left_behind.is_empty(),
            "the fixture's denylisted node_modules/ must show up as left-behind on both sides, \
             or this comparison is empty-vs-empty and proves nothing"
        );
    }

    #[tokio::test]
    async fn a_refusal_is_the_error_the_move_would_return() {
        // A mid-operation source: gather() refuses before any carry step.
        let (f, _bus) = recorded_fixture();
        f.fake.on_host(
            "alpha",
            Match::script_contains("# cf-move:inspect"),
            Reply::ok(&inspection_midop("", "", "0", "merge")),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let from_preview = preview(&args(&f, false), &f.store, &f.fake, &hooks)
            .await
            .unwrap_err();
        let from_move = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(from_preview.code, from_move.code);
        assert_eq!(from_preview.message, from_move.message);
    }

    /// What a dry run's inspection prints in the ahead field when origin's
    /// tip is not in the source's object store and it did not fetch it.
    const NOT_LOCAL: &str = ORIGIN_TIP_NOT_LOCAL;

    /// The dry run cannot count the unpushed commits when origin has commits
    /// the source never fetched — so it says so, rather than reporting 0 (or
    /// a count against an older tip).
    #[tokio::test]
    async fn a_dry_run_names_an_unpushed_count_it_could_not_make_without_fetching() {
        let (f, _bus) = recorded_fixture();
        let moved_on = "2".repeat(40);
        f.fake.on_host(
            "alpha",
            Match::script_contains("# cf-move:inspect"),
            Reply::ok(&inspection("", &moved_on, NOT_LOCAL)),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let mut a = args(&f, false);
        a.dry_run = true;
        let p = preview(&a, &f.store, &f.fake, &hooks)
            .await
            .expect("a preview");
        assert_eq!(p.unpushed_commits, None);
        assert!(
            p.unknowns
                .iter()
                .any(|u| u.contains("has not fetched") && u.contains("origin/feat")),
            "{:?}",
            p.unknowns
        );
    }

    /// A strict move fetches origin's tip and then refuses only if the source
    /// has commits origin lacks. A dry run that did not fetch cannot decide
    /// that half, so it must neither refuse on it (the move might not) nor
    /// pass silently (the move might refuse): it decides everything else and
    /// names the half it could not decide.
    #[tokio::test]
    async fn a_strict_dry_run_names_the_unpushed_verdict_it_cannot_decide() {
        let (f, _bus) = recorded_fixture();
        let moved_on = "2".repeat(40);
        f.fake.on_host(
            "alpha",
            Match::script_contains("# cf-move:inspect"),
            Reply::ok(&inspection("", &moved_on, NOT_LOCAL)),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let mut a = args(&f, false);
        a.dry_run = true;
        a.strict = true;
        let p = preview(&a, &f.store, &f.fake, &hooks)
            .await
            .expect("undecidable is not a refusal");
        assert!(
            p.unknowns
                .iter()
                .any(|u| u.contains("strict") && u.contains("E_MOVE_UNPUSHED")),
            "{:?}",
            p.unknowns
        );

        // Everything the strict verdict CAN decide without the fetch is still
        // decided: a dirty source is refused exactly as a strict move refuses
        // it.
        let (f, _bus) = recorded_fixture();
        f.fake.on_host(
            "alpha",
            Match::script_contains("# cf-move:inspect"),
            Reply::ok(&inspection(" M a.rs", &moved_on, NOT_LOCAL)),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let err = preview(&a, &f.store, &f.fake, &hooks).await.unwrap_err();
        assert_eq!(err.code, codes::E_MOVE_DIRTY);
    }

    /// The other half of the dry run's fetch-free inspection: the real move
    /// still fetches origin's tip when the source lacks it, exactly as before.
    #[tokio::test]
    async fn the_real_move_still_fetches_origins_tip_when_the_source_lacks_it() {
        let (f, _bus) = recorded_fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        run(&f, &hooks, false).await.expect("the real move");
        let inspects = scripts_with(&f, "alpha", "# cf-move:inspect");
        assert!(!inspects.is_empty(), "the move never inspected the source");
        for s in &inspects {
            assert!(
                s.contains(r#"fetch -q origin "refs/heads/$br""#),
                "the move's inspection no longer fetches origin's tip:\n{s}"
            );
        }
    }

    // Spec test 3 asked for every store-level refusal class. Under correction 4
    // that holds by construction — the preview's refusal IS `gather()`'s error,
    // the same value the move returns — so one representative (above) plus the
    // alias-validation and target-$HOME tests (below) pin the mechanism rather
    // than re-testing each refusal a second time.

    #[tokio::test]
    async fn a_malformed_target_alias_is_the_same_refusal_as_the_move() {
        let (f, _bus) = recorded_fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let mut a = args(&f, false);
        a.target_host_alias = "-bad".into();
        let from_preview = preview(&a, &f.store, &f.fake, &hooks).await.unwrap_err();
        let from_move = move_session_with(a.clone(), &f.store, &f.fake, &hooks, fast())
            .await
            .unwrap_err();
        assert_eq!(from_preview.code, from_move.code);
        assert_eq!(from_preview.message, from_move.message);
    }

    /// `target_paths` fails on exactly one thing: the target's `$HOME`
    /// lookup. The move wraps that with `before_target(...)`; the preview
    /// must wrap it the same way, or the two errors share a code but not a
    /// message.
    #[tokio::test]
    async fn a_target_home_lookup_failure_is_the_same_refusal_as_the_move() {
        let (f, _bus) = recorded_fixture();
        // Overrides the fixture's blanket `with_home` reply for "beta" only —
        // the most recently added matching rule wins.
        f.fake.on_host(
            "beta",
            Match::prefix("printenv HOME"),
            Reply::fail(1, "no such user"),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let from_preview = preview(&args(&f, false), &f.store, &f.fake, &hooks)
            .await
            .unwrap_err();
        let from_move = run(&f, &hooks, false).await.unwrap_err();
        assert_eq!(from_preview.code, from_move.code);
        assert_eq!(from_preview.message, from_move.message);
    }

    #[tokio::test]
    async fn commits_ahead_is_unknown_without_a_target_clone() {
        let (f, _bus) = recorded_fixture();
        // The target has no clone: its tip lookup answers nothing.
        f.fake.on_host(
            "beta",
            Match::script_contains("# cf-probe:tip"),
            Reply::ok(&out("")),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let p = preview(&args(&f, false), &f.store, &f.fake, &hooks)
            .await
            .expect("a preview");
        assert_eq!(p.commits_ahead, None, "unknown, not zero");
    }

    #[tokio::test]
    async fn an_absent_target_worktree_is_reported_as_absent() {
        let (f, _bus) = recorded_fixture();
        f.fake.on_host(
            "beta",
            Match::script_contains("# cf-probe:target"),
            Reply::ok(&out("absent\n")),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let p = preview(&args(&f, false), &f.store, &f.fake, &hooks)
            .await
            .expect("a preview");
        assert!(matches!(p.target, TargetState::Absent), "{:?}", p.target);
        assert!(!p.target_path.is_empty(), "it says which path it looked at");
        assert!(
            p.unknowns.iter().any(|u| u.contains("does not exist yet")),
            "{:?}",
            p.unknowns
        );
    }

    #[tokio::test]
    async fn a_failed_target_probe_is_unknown_not_a_refusal() {
        let (f, _bus) = recorded_fixture();
        f.fake.on_host(
            "beta",
            Match::script_contains("# cf-probe:target"),
            Reply::fail(255, "ssh: connection reset"),
        );
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let p = preview(&args(&f, false), &f.store, &f.fake, &hooks)
            .await
            .expect("a probe failure must not fail the preview");
        assert!(matches!(p.target, TargetState::Unknown), "{:?}", p.target);
        assert!(
            p.unknowns
                .iter()
                .any(|u| u.contains("ssh: connection reset")),
            "the probe's own failure reason should be in unknowns: {:?}",
            p.unknowns
        );
    }

    /// `strict` is a read-only verdict `gather()` evaluates itself: a strict
    /// dry run over a dirty, unpushed source must refuse exactly like a
    /// strict move — nothing about `strict` is ignored by a preview.
    #[tokio::test]
    async fn a_strict_preview_refuses_dirty_work_exactly_like_a_strict_move() {
        let (f, _bus) = recorded_fixture();
        dirty_unpushed_carry(&f);
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let mut a = args(&f, false);
        a.strict = true;
        let from_preview = preview(&a, &f.store, &f.fake, &hooks).await.unwrap_err();
        let from_move = run_with(&f, &hooks, |a| a.strict = true).await.unwrap_err();
        assert_eq!(from_preview.code, from_move.code);
        assert_eq!(from_preview.message, from_move.message);
    }

    #[tokio::test]
    async fn the_bundle_size_and_clean_target_are_named_as_unknowns() {
        let (f, _bus) = recorded_fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let baseline = preview(&args(&f, false), &f.store, &f.fake, &hooks)
            .await
            .expect("a preview");
        let mut a = args(&f, false);
        a.clean_target = true;
        let with_clean_target = preview(&a, &f.store, &f.fake, &hooks)
            .await
            .expect("a preview");
        let all = with_clean_target.unknowns.join(" | ");
        assert!(all.contains("bundle"), "{all}");
        assert!(all.contains("clean_target"), "{all}");
        // Worded as what it actually does, not merely "ignored": it only
        // acts in the write phase a dry run never reaches.
        assert!(all.contains("write phase"), "{all}");
        // clean_target changes nothing else in the preview: it adds exactly
        // one unknowns line and nothing about the computed state.
        assert_eq!(
            with_clean_target.unknowns.len(),
            baseline.unknowns.len() + 1
        );
        assert_eq!(with_clean_target.dirty, baseline.dirty);
        assert_eq!(with_clean_target.ignored_carried, baseline.ignored_carried);
        assert_eq!(
            with_clean_target.ignored_left_behind,
            baseline.ignored_left_behind
        );
        assert_eq!(with_clean_target.target_path, baseline.target_path);
        assert_eq!(
            format!("{:?}", with_clean_target.target),
            format!("{:?}", baseline.target)
        );
        assert_eq!(with_clean_target.commits_ahead, baseline.commits_ahead);
    }

    // ── wait.rs (Transfer slice 3c, Task 2) ─────────────────────────────

    /// Set the fixture's source Claude status.
    fn set_status(f: &Fixture, status: &str) {
        f.store
            .lock()
            .unwrap()
            .set_claude_status_by_session_id(SID, status)
            .unwrap();
    }

    /// The wait-related events on the source, oldest first — `events()`
    /// itself is newest-first (it mirrors `list_session_events`), so this
    /// reverses the filtered slice to read the way the tests below want to:
    /// `first()` is the wait's own opening `session_move_waiting`, `last()`
    /// is however it ended.
    fn wait_events(f: &Fixture) -> Vec<(String, Option<String>)> {
        let mut v: Vec<_> = events(f, f.source_id)
            .into_iter()
            .filter(|(k, _)| k == wait::EVENT_MOVE_WAITING || k == wait::EVENT_MOVE_WAIT_ENDED)
            .collect();
        v.reverse();
        v
    }

    const POLL: Duration = Duration::from_millis(10);

    #[tokio::test]
    async fn a_wait_moves_the_session_once_it_goes_idle() {
        let (f, _bus) = recorded_fixture();
        set_status(&f, "working");
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let a = args(&f, false);
        let (guard, deadline, _) = wait::begin_wait(&a, &f.store).expect("registered");
        let (end, ()) = tokio::join!(
            wait::run_wait(
                a,
                &f.store,
                &f.fake,
                &hooks,
                fast(),
                guard.token(),
                deadline,
                POLL
            ),
            async {
                tokio::time::sleep(POLL * 5).await;
                set_status(&f, "idle");
            },
        );
        assert_eq!(end, wait::WaitEnd::Moved);
        assert!(
            events(&f, f.source_id)
                .iter()
                .any(|(k, _)| k == EVENT_MOVED),
            "the move happened"
        );
        let w = wait_events(&f);
        assert_eq!(
            w.first().map(|(k, _)| k.as_str()),
            Some(wait::EVENT_MOVE_WAITING)
        );
        let (_, ended) = w.last().unwrap();
        assert!(ended.as_deref().unwrap().contains("moved"), "{ended:?}");
    }

    #[tokio::test]
    async fn blocked_is_not_idle_and_does_not_end_the_wait() {
        let (f, _bus) = recorded_fixture();
        set_status(&f, "blocked");
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let a = args(&f, false);
        let (guard, deadline, _) = wait::begin_wait(&a, &f.store).unwrap();
        let (end, ()) = tokio::join!(
            wait::run_wait(
                a,
                &f.store,
                &f.fake,
                &hooks,
                fast(),
                guard.token(),
                deadline,
                POLL
            ),
            async {
                tokio::time::sleep(POLL * 5).await;
                // Still waiting after a while spent blocked: no move yet.
                assert!(!events(&f, f.source_id)
                    .iter()
                    .any(|(k, _)| k == EVENT_MOVED));
                set_status(&f, "idle");
            },
        );
        assert_eq!(end, wait::WaitEnd::Moved);
    }

    #[tokio::test]
    async fn the_deadline_ends_the_wait_without_a_move() {
        let (f, _bus) = recorded_fixture();
        set_status(&f, "working");
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let a = args(&f, false);
        let (guard, _, _) = wait::begin_wait(&a, &f.store).unwrap();
        let deadline = wait::now_unix() - 1;
        let end = wait::run_wait(
            a,
            &f.store,
            &f.fake,
            &hooks,
            fast(),
            guard.token(),
            deadline,
            POLL,
        )
        .await;
        assert_eq!(end, wait::WaitEnd::TimedOut);
        assert!(!events(&f, f.source_id)
            .iter()
            .any(|(k, _)| k == EVENT_MOVED));
    }

    /// I3: the deadline is wall-clock. macOS's monotonic clock stops while
    /// the machine sleeps, so a deadline kept as a `tokio::time::Instant`
    /// fires hours late after a lid close. Here the injected wall clock jumps
    /// past the deadline while almost no monotonic time passes: the wait must
    /// notice within one slice and end `timed_out`.
    #[tokio::test]
    async fn the_wall_clock_passing_the_deadline_ends_the_wait_even_if_monotonic_time_did_not() {
        use std::sync::atomic::AtomicI64;
        let (f, _bus) = recorded_fixture();
        set_status(&f, "working");
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let a = args(&f, false);
        let (guard, _, _) = wait::begin_wait(&a, &f.store).unwrap();
        const T0: i64 = 1_800_000_000;
        let wall = AtomicI64::new(T0);
        let clock = || wall.load(Ordering::SeqCst);
        let run = async {
            let (end, ()) = tokio::join!(
                wait::run_wait_with(
                    a,
                    &f.store,
                    &f.fake,
                    &hooks,
                    fast(),
                    guard.token(),
                    T0 + 3600,
                    POLL,
                    POLL * 2,
                    &clock,
                ),
                async {
                    tokio::time::sleep(POLL * 3).await;
                    // The machine "slept" for an hour and a bit.
                    wall.store(T0 + 3600, Ordering::SeqCst);
                },
            );
            end
        };
        let end = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .expect("the wait must end on the wall-clock deadline, not an hour of monotonic time");
        assert_eq!(end, wait::WaitEnd::TimedOut);
        assert!(!events(&f, f.source_id)
            .iter()
            .any(|(k, _)| k == EVENT_MOVED));
    }

    #[tokio::test]
    async fn cancel_ends_the_wait_without_a_move() {
        let (f, _bus) = recorded_fixture();
        set_status(&f, "working");
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let a = args(&f, false);
        let (guard, deadline, _) = wait::begin_wait(&a, &f.store).unwrap();
        let (end, cancelled) = tokio::join!(
            wait::run_wait(
                a,
                &f.store,
                &f.fake,
                &hooks,
                fast(),
                guard.token(),
                deadline,
                POLL
            ),
            async {
                tokio::time::sleep(POLL * 3).await;
                wait::cancel_wait(&f.store, f.source_id)
            },
        );
        assert!(cancelled, "a pending wait was found and cancelled");
        assert_eq!(end, wait::WaitEnd::Cancelled);
        assert!(!events(&f, f.source_id)
            .iter()
            .any(|(k, _)| k == EVENT_MOVED));
        // Once the guard that backed the registration is dropped, there is
        // nothing left to cancel.
        drop(guard);
        assert!(!wait::cancel_wait(&f.store, f.source_id));
    }

    /// M2: once the waiter has started the real move, there is no wait
    /// left to cancel — `cancel_wait` must say so (`was_waiting: false`)
    /// rather than claim a cancel the move will ignore. A second wait is
    /// still refused while that move is in flight.
    #[tokio::test]
    async fn a_cancel_that_arrives_once_the_move_has_started_answers_not_waiting() {
        let (f, _bus) = recorded_fixture(); // idle: the move starts at once
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let a = args(&f, false);
        *hooks.probe_wait_mid_move.lock().unwrap() = Some(a.clone());
        let (guard, deadline, _) = wait::begin_wait(&a, &f.store).unwrap();
        let end = wait::run_wait(
            a,
            &f.store,
            &f.fake,
            &hooks,
            fast(),
            guard.token(),
            deadline,
            POLL,
        )
        .await;
        assert_eq!(end, wait::WaitEnd::Moved);
        let (cancelled, second) = hooks
            .mid_move_answers
            .lock()
            .unwrap()
            .clone()
            .expect("the probe ran during the move");
        assert!(!cancelled, "the move had started: nothing was waiting");
        assert_eq!(
            second.as_deref(),
            Some(codes::E_INVALID_STATE),
            "a second wait is refused while the move is in flight"
        );
    }

    /// M4: a waiter dropped (or panicked) without recording its end still
    /// closes its `session_move_waiting` — at once, not at the next startup.
    #[test]
    fn a_waiter_dropped_without_an_end_records_one() {
        let (f, _bus) = recorded_fixture();
        let a = args(&f, false);
        let (guard, _, _) = wait::begin_wait(&a, &f.store).unwrap();
        drop(guard);
        let w = wait_events(&f);
        let ended: Vec<_> = w
            .iter()
            .filter(|(k, _)| k == wait::EVENT_MOVE_WAIT_ENDED)
            .collect();
        assert_eq!(ended.len(), 1, "{w:?}");
        assert!(
            ended[0].1.as_deref().unwrap().contains("hub_restarted"),
            "{ended:?}"
        );
    }

    /// M4's other half: a waiter that recorded its own end writes nothing
    /// more when its guard drops.
    #[tokio::test]
    async fn a_waiter_that_recorded_its_end_records_nothing_more_on_drop() {
        let (f, _bus) = recorded_fixture();
        set_status(&f, "working");
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let a = args(&f, false);
        let (guard, _, _) = wait::begin_wait(&a, &f.store).unwrap();
        let end = wait::run_wait(
            a,
            &f.store,
            &f.fake,
            &hooks,
            fast(),
            guard.token(),
            wait::now_unix() - 1,
            POLL,
        )
        .await;
        assert_eq!(end, wait::WaitEnd::TimedOut);
        drop(guard);
        let ended: Vec<_> = wait_events(&f)
            .into_iter()
            .filter(|(k, _)| k == wait::EVENT_MOVE_WAIT_ENDED)
            .collect();
        assert_eq!(ended.len(), 1, "{ended:?}");
        assert!(ended[0].1.as_deref().unwrap().contains("timed_out"));
    }

    #[tokio::test]
    async fn a_second_wait_for_the_same_session_is_refused() {
        let (f, _bus) = recorded_fixture();
        let a = args(&f, false);
        let _first = wait::begin_wait(&a, &f.store).unwrap();
        let err = wait::begin_wait(&a, &f.store).err().expect("refused");
        assert_eq!(err.code, codes::E_INVALID_STATE);
    }

    #[tokio::test]
    async fn a_wait_is_refused_while_a_move_of_the_session_is_in_flight() {
        let (f, _bus) = recorded_fixture();
        let a = args(&f, false);
        let _claim = MoveClaim::acquire(&f.store, a.session_id).unwrap();
        let err = wait::begin_wait(&a, &f.store).err().expect("refused");
        assert_eq!(err.code, codes::E_INVALID_STATE);
    }

    #[test]
    fn the_startup_sweep_closes_waits_nothing_is_honouring() {
        let (f, _bus) = recorded_fixture();
        // A previous process recorded the wait and died: no guard's drop
        // ran (a dropped guard now closes its own wait, see
        // `a_waiter_dropped_without_an_end_records_one`), no entry is
        // registered here, only the event is left.
        f.store
            .lock()
            .unwrap()
            .insert_session_event(f.source_id, wait::EVENT_MOVE_WAITING, Some("{}"))
            .unwrap();
        assert_eq!(wait::sweep_unresolved_waits(&f.store).unwrap(), 1);
        let (_, ended) = wait_events(&f).last().cloned().unwrap();
        assert!(ended.unwrap().contains("hub_restarted"));
        assert_eq!(
            wait::sweep_unresolved_waits(&f.store).unwrap(),
            0,
            "idempotent"
        );
    }

    #[test]
    fn the_startup_sweep_never_closes_a_wait_still_registered() {
        let (f, _bus) = recorded_fixture();
        let a = args(&f, false);
        // Not dropped: this wait is still live in this process.
        let (_guard, _, _) = wait::begin_wait(&a, &f.store).unwrap();
        assert_eq!(
            wait::sweep_unresolved_waits(&f.store).unwrap(),
            0,
            "a live wait must never be marked hub_restarted"
        );
        assert!(
            wait_events(&f)
                .iter()
                .all(|(k, _)| k != wait::EVENT_MOVE_WAIT_ENDED),
            "no ended event for a wait nothing has abandoned"
        );
    }

    #[tokio::test]
    async fn the_session_disappearing_mid_wait_ends_it_as_session_gone() {
        let (f, _bus) = recorded_fixture();
        set_status(&f, "working");
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let a = args(&f, false);
        let (guard, deadline, _) = wait::begin_wait(&a, &f.store).unwrap();
        let (end, ()) = tokio::join!(
            wait::run_wait(
                a,
                &f.store,
                &f.fake,
                &hooks,
                fast(),
                guard.token(),
                deadline,
                POLL
            ),
            async {
                tokio::time::sleep(POLL * 3).await;
                f.store.lock().unwrap().delete_session(f.source_id).unwrap();
            },
        );
        assert_eq!(end, wait::WaitEnd::SessionGone);
    }

    #[tokio::test]
    async fn busy_again_refuses_the_retry_and_the_wait_resumes_until_a_later_idle_moves_it() {
        let (f, _bus) = recorded_fixture();
        // The fixture's source starts idle: the wait's first check succeeds
        // at once and the move attempt runs immediately, where `refresh_host`
        // flips the source back to `working` exactly once.
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        hooks.busy_once_on_refresh.store(true, Ordering::SeqCst);
        let a = args(&f, false);
        let (guard, deadline, _) = wait::begin_wait(&a, &f.store).expect("registered");
        let (end, ()) = tokio::join!(
            wait::run_wait(
                a,
                &f.store,
                &f.fake,
                &hooks,
                fast(),
                guard.token(),
                deadline,
                POLL
            ),
            async {
                // Give the busy-again refusal time to land and the wait to
                // observe the (still) non-idle status at least once before
                // it goes idle again for good.
                tokio::time::sleep(POLL * 5).await;
                set_status(&f, "idle");
            },
        );
        assert_eq!(end, wait::WaitEnd::Moved);
        assert!(events(&f, f.source_id)
            .iter()
            .any(|(k, _)| k == EVENT_MOVED));
        // The busy-again refusal must never appear as the wait's own ending.
        let w = wait_events(&f);
        let (_, ended) = w.last().unwrap();
        assert!(ended.as_deref().unwrap().contains("moved"), "{ended:?}");
    }

    // ── `when`, Task 3 ───────────────────────────────────────────────────

    #[tokio::test]
    async fn when_idle_on_an_idle_source_moves_at_once() {
        let (f, _bus) = recorded_fixture(); // the fixture's source is idle
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let mut a = args(&f, false);
        a.when = When::Idle;
        let out = move_session_with(a, &f.store, &f.fake, &hooks, fast())
            .await
            .unwrap();
        assert!(matches!(out, MoveOutcome::Moved(_)), "{out:?}");
        assert!(wait_events(&f).is_empty(), "no wait was registered");
    }

    /// Task 13's regression test for the pre-existing data-loss defect: a
    /// real end-to-end move (not just the store-level repoint) must not
    /// destroy mail still addressed to the source when the source is
    /// killed. Before the fix, `delete_session` unconditionally deleted
    /// every `session_messages` row addressed to the source, so this
    /// assertion failed with an empty Vec.
    #[tokio::test]
    async fn a_move_keeps_the_sources_undelivered_inbox() {
        let (f, _bus) = recorded_fixture();
        let (peer, msg) = {
            let s = f.store.lock().unwrap();
            let peer = s
                .upsert_session("peer", "alpha", None, None, 1, 1, "running", None)
                .unwrap();
            let msg = s
                .insert_message(peer, f.source_id, "follow me", "message", None)
                .unwrap();
            (peer, msg)
        };
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let out = move_session_with(args(&f, false), &f.store, &f.fake, &hooks, fast())
            .await
            .unwrap();
        let rep = expect_moved(out);
        assert!(rep.source_killed, "the source must actually be killed here");

        let s = f.store.lock().unwrap();
        assert!(
            s.get_message(msg).unwrap().is_some(),
            "the move must not destroy undelivered mail"
        );
        let pending = s
            .list_undelivered_for_session(rep.target_session_id, 10)
            .unwrap();
        assert_eq!(
            pending.iter().map(|m| m.id).collect::<Vec<_>>(),
            vec![msg],
            "the moved session inherits its undelivered mail"
        );
        let _ = peer;
    }

    #[tokio::test]
    async fn cancel_with_nothing_pending_says_so_and_moves_nothing() {
        let (f, _bus) = recorded_fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let mut a = args(&f, false);
        a.when = When::Cancel;
        let out = move_session_with(a, &f.store, &f.fake, &hooks, fast())
            .await
            .unwrap();
        let MoveOutcome::WaitCancelled(c) = out else {
            panic!("{out:?}")
        };
        assert!(!c.was_waiting);
        assert!(!events(&f, f.source_id)
            .iter()
            .any(|(k, _)| k == EVENT_MOVED));
        assert!(f.fake.calls().is_empty(), "a cancel touches no host");
    }

    #[tokio::test]
    async fn a_dry_run_cancel_is_refused() {
        let (f, _bus) = recorded_fixture();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let mut a = args(&f, false);
        a.when = When::Cancel;
        a.dry_run = true;
        let err = move_session_with(a, &f.store, &f.fake, &hooks, fast())
            .await
            .unwrap_err();
        assert_eq!(err.code, codes::E_INVALID);
    }

    #[tokio::test]
    async fn a_dry_run_for_idle_on_a_busy_source_previews_and_says_it_will_wait() {
        let (f, _bus) = recorded_fixture();
        set_status(&f, "working");
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let mut a = args(&f, false);
        a.dry_run = true;
        a.when = When::Idle;
        let out = move_session_with(a, &f.store, &f.fake, &hooks, fast())
            .await
            .unwrap();
        let MoveOutcome::Preview(p) = out else {
            panic!("{out:?}")
        };
        assert!(
            p.unknowns.iter().any(|u| u.contains("busy")),
            "{:?}",
            p.unknowns
        );
    }

    #[tokio::test]
    async fn a_dry_run_for_now_on_a_busy_source_is_still_the_moves_refusal() {
        let (f, _bus) = recorded_fixture();
        set_status(&f, "working");
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let mut a = args(&f, false);
        a.dry_run = true; // when defaults to Now
        let err = move_session_with(a, &f.store, &f.fake, &hooks, fast())
            .await
            .unwrap_err();
        assert!(err.message.contains(SOURCE_NOT_IDLE), "{}", err.message);
    }

    // ── the public branch (`move_or_wait`), fix wave I5 ──────────────────

    type Started<'a> =
        std::cell::RefCell<Option<(wait::WaitGuard<&'a Mutex<Store>>, MoveSessionArgs, i64)>>;

    /// I5b: a dry run of `when: idle` on a busy source is a preview, through
    /// the public branch too — never a wait, and no `session_move_waiting`.
    #[tokio::test]
    async fn the_public_branch_previews_a_dry_run_idle_on_a_busy_source_without_waiting() {
        let (f, _bus) = recorded_fixture();
        set_status(&f, "working");
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let mut a = args(&f, false);
        a.dry_run = true;
        a.when = When::Idle;
        let started: Started = Default::default();
        let out = move_or_wait(a, &f.store, &f.fake, &hooks, fast(), |g, a, d| {
            *started.borrow_mut() = Some((g, a, d));
        })
        .await
        .unwrap();
        assert!(matches!(out, MoveOutcome::Preview(_)), "{out:?}");
        assert!(started.borrow().is_none(), "no waiter was started");
        assert!(wait_events(&f).is_empty(), "{:?}", wait_events(&f));
    }

    /// I5b: `when: idle` on a busy source answers `Waiting`, touches no
    /// host, and hands the waiter a plain `when: now` move to run.
    #[tokio::test]
    async fn the_public_branch_waits_for_idle_on_a_busy_source() {
        let (f, _bus) = recorded_fixture();
        set_status(&f, "working");
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let mut a = args(&f, false);
        a.when = When::Idle;
        let started: Started = Default::default();
        let out = move_or_wait(a, &f.store, &f.fake, &hooks, fast(), |g, a, d| {
            *started.borrow_mut() = Some((g, a, d));
        })
        .await
        .unwrap();
        let MoveOutcome::Waiting(w) = out else {
            panic!("{out:?}")
        };
        assert_eq!(w.session_id, f.source_id);
        let started = started.borrow();
        let (_, run, deadline) = started.as_ref().expect("a waiter was started");
        assert_eq!(run.when, When::Now);
        assert!(!run.dry_run);
        assert_eq!(*deadline, w.deadline_unix);
        assert!(f.fake.calls().is_empty(), "waiting touches no host");
        assert_eq!(
            wait_events(&f).first().map(|(k, _)| k.as_str()),
            Some(wait::EVENT_MOVE_WAITING)
        );
    }

    /// Review w91-5: a refusal that does not depend on the source being
    /// idle (here an unprovisioned target) is answered now, not when a wait
    /// of hours ends.
    #[tokio::test]
    async fn the_public_branch_refuses_a_doomed_wait_at_once() {
        let (f, _bus) = recorded_fixture();
        set_status(&f, "working");
        lock(&f.store)
            .unwrap()
            .set_host_provisioned("beta", false)
            .unwrap();
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        let mut a = args(&f, false);
        a.when = When::Idle;
        let started: Started = Default::default();
        let err = move_or_wait(a, &f.store, &f.fake, &hooks, fast(), |g, a, d| {
            *started.borrow_mut() = Some((g, a, d));
        })
        .await
        .unwrap_err();
        assert!(err.message.contains("not provisioned"), "{}", err.message);
        assert!(started.borrow().is_none(), "no waiter was started");
        assert!(wait_events(&f).is_empty(), "{:?}", wait_events(&f));
    }

    /// I5a: the store said idle (stale), so the move ran — and its own
    /// fresh check found the source busy. `when: idle` means wait for
    /// exactly that, so the refusal becomes a wait instead of an error.
    #[tokio::test]
    async fn the_public_branch_waits_when_a_stale_idle_source_is_found_busy() {
        let (f, _bus) = recorded_fixture(); // stored status: idle
        let hooks = FakeHooks::new(&f.fake, f.project_id, f.worktree_id);
        hooks.busy_once_on_refresh.store(true, Ordering::SeqCst);
        let mut a = args(&f, false);
        a.when = When::Idle;
        let started: Started = Default::default();
        let out = move_or_wait(a, &f.store, &f.fake, &hooks, fast(), |g, a, d| {
            *started.borrow_mut() = Some((g, a, d));
        })
        .await;
        let out = out.expect("a wait, not the busy refusal");
        assert!(matches!(out, MoveOutcome::Waiting(_)), "{out:?}");
        assert!(started.borrow().is_some(), "a waiter was started");
        assert!(!events(&f, f.source_id)
            .iter()
            .any(|(k, _)| k == EVENT_MOVED));
    }

    #[test]
    fn every_outcome_round_trips_on_the_wire() {
        for o in [
            MoveOutcome::Waiting(Box::new(wait::MoveWaiting {
                session_id: 7,
                to_host: "beta".into(),
                deadline_unix: 1_700_000_000,
            })),
            MoveOutcome::WaitCancelled(Box::new(MoveWaitCancelled {
                session_id: 7,
                was_waiting: true,
            })),
        ] {
            let v = serde_json::to_value(&o).unwrap();
            assert!(v["kind"].is_string(), "{v}");
            let back: MoveOutcome = serde_json::from_value(v.clone()).unwrap();
            assert_eq!(serde_json::to_value(&back).unwrap(), v);
        }
    }
}

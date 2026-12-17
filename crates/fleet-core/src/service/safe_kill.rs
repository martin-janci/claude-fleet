//! Safe-kill flow: ask the running Claude session to persist its work safely
//! (commit + push to main, or open a PR) before fleet deletes its worktree
//! and tmux session.
//!
//! Lifecycle (column = `sessions.safe_kill_state`):
//!   NULL → "requested" → ("ready" → row gone) | "failed" → user resolves
//!
//! A request whose marker never arrives (Esc, a question back, a limit, an
//! omitted line) settles as "failed" once it is [`REQUEST_TIMEOUT_SECS`]
//! old and the session is not mid-turn ([`expire_stale_requests`], on the
//! reconcile tick), and `safe_kill_session` re-arms such a request at once.
//! A relaunch (restart, recreate, restore) drops a "requested" one.
//!
//! Detection runs on the Stop hook: when Claude finishes a turn, fleet
//! captures pane scrollback, finds the last line containing the per-request
//! nonce, and branches on whether the marker says READY or FAILED.

use crate::ipc_error::lock;
use crate::ipc_error::{codes, IpcError};
use crate::service::move_session::carry::OUT_MARKER;
use crate::shell::quote;
use crate::ssh::SshClient;
use crate::store::{SessionRow, Store};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

/// Markers Claude is asked to emit. The nonce is appended at request time so
/// the marker scan can distinguish the assistant's emission from the prompt
/// echo still visible in the pane.
const READY_PREFIX: &str = "SAFE_REMOVE_READY_";
const FAILED_PREFIX: &str = "SAFE_REMOVE_FAILED_";

/// The FAILED line's placeholder in the prompt. The scan anchors on it: the
/// echoed prompt's FAILED line is its last marker line, so a marker counts as
/// Claude's only below it.
const FAILED_PLACEHOLDER: &str = "<one-line reason>";

/// Pane scrollback depth (lines) consulted when scanning for the marker. Big
/// enough to cover a multi-step push-and-PR turn without dragging in unrelated
/// history.
const MARKER_SCAN_LINES: u32 = 3000;

/// How long a "requested" safe remove waits for its marker before it
/// settles as "failed" (review w27-5): the stale-working timeout's default
/// (`reconcile.stale_working_secs`, 1800 s), the time after which fleet
/// already reads a silent turn as over. A session still `working` keeps
/// waiting, so a long commit-and-push turn is not cut short.
pub(crate) const REQUEST_TIMEOUT_SECS: i64 = 1800;

/// The `safe_kill_detail` of a request settled by the timeout.
pub(crate) const TIMED_OUT_DETAIL: &str =
    "no safe-remove report came back within 30 minutes; try again or kill the session";

/// Whether a "requested" row has waited out [`REQUEST_TIMEOUT_SECS`] and is
/// not mid-turn — the same test [`Store::expire_safe_kill_requests`] applies.
fn request_timed_out(row: &SessionRow, now: i64) -> bool {
    row.safe_kill_requested_at.unwrap_or(0) < now - REQUEST_TIMEOUT_SECS
        && row.claude_status.as_deref() != Some("working")
}

/// The tick: settle every request older than [`REQUEST_TIMEOUT_SECS`] whose
/// session is not mid-turn as "failed" ([`TIMED_OUT_DETAIL`]), so the pill
/// stops saying "in progress" and Safe remove can be pressed again. Returns
/// the number settled. Best-effort.
pub fn expire_stale_requests(store: &Mutex<Store>, now: i64) -> usize {
    let Ok(s) = lock(store) else { return 0 };
    match s.expire_safe_kill_requests(now - REQUEST_TIMEOUT_SECS, TIMED_OUT_DETAIL) {
        Ok(ids) => {
            for &id in &ids {
                let _ = s.insert_session_event(id, "safe_kill_timed_out", None);
                tracing::info!(
                    session_id = id,
                    "[safe_kill] request timed out; settled as failed"
                );
            }
            ids.len()
        }
        Err(e) => {
            tracing::warn!(error = %e, "[safe_kill] expiring stale requests failed");
            0
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct SafeKillSessionArgs {
    pub host_alias: String,
    pub tmux_name: String,
}

/// A single uncommitted entry from `git status --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirtyFile {
    /// Two-letter porcelain code (e.g. " M", "??", "AM"). Trimmed of trailing
    /// whitespace but preserves leading spaces — they encode index/worktree
    /// status separately.
    pub status: String,
    pub path: String,
}

/// Pre-flight snapshot consumed by the UI before deciding which remove path
/// to take. All git fields are `None` / empty when the session has no
/// worktree attached (e.g. orphan or in-repo session).
#[derive(Debug, Clone, Serialize)]
pub struct SafeKillInspection {
    pub has_worktree: bool,
    pub worktree_path: Option<String>,
    pub branch: Option<String>,
    /// e.g. `"origin/feature"` — `None` if no upstream tracking branch is set.
    pub upstream: Option<String>,
    pub dirty_files: Vec<DirtyFile>,
    /// Commits in HEAD that are not on the upstream. `0` when fully pushed,
    /// `-1` when we couldn't determine (no upstream, or the branch isn't
    /// pushed at all).
    pub unpushed_commits: i32,
    /// True iff worktree is clean AND branch has upstream AND no unpushed
    /// commits. When true, the UI can skip the Claude prompt entirely and
    /// just remove + kill.
    pub safe_to_remove: bool,
    /// The session's PR is merged and the worktree's HEAD is the PR's head
    /// commit (review w30-7): its work is on the base branch even when
    /// the remote branch was deleted and pruned (no upstream). Then
    /// `unpushed_commits` is 0 and a clean tree is `safe_to_remove`.
    #[serde(default)]
    pub merged: bool,
    /// If we couldn't inspect (path missing, git error), this is the message
    /// to surface. Frontend should fall back to the Claude prompt flow when
    /// set.
    pub error: Option<String>,
}

#[derive(Deserialize)]
pub struct InspectSafeKillArgs {
    pub host_alias: String,
    pub tmux_name: String,
}

#[derive(Deserialize)]
pub struct DiscardKillSessionArgs {
    pub host_alias: String,
    pub tmux_name: String,
}

use crate::store::now_unix as now_secs;

/// 8 random hex chars — enough entropy to make collision with arbitrary pane
/// text vanishingly unlikely while keeping the marker short for the prompt.
fn make_nonce() -> String {
    use rand::Rng;
    let mut bytes = [0u8; 4];
    rand::rng().fill_bytes(&mut bytes);
    let mut s = String::with_capacity(8);
    for b in bytes {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// The literal prompt sent to the session. The two markers (nonce-tagged)
/// give fleet a deterministic signal regardless of how Claude phrases the
/// rest of its reply.
pub fn build_safe_kill_prompt(nonce: &str) -> String {
    build_safe_kill_prompt_for(nonce, None, false)
}

/// [`build_safe_kill_prompt`] for a session whose pull request `merged_pr`
/// is already merged (review w20-1). Read literally, "committed on a
/// feature branch with an open PR" made Claude commit a leftover untracked
/// file, push (recreating the deleted branch) and open a second PR of
/// commits that were already merged.
///
/// `removes_tree`: fleet will remove the session's tracked worktree once
/// the reply is READY (no other session works in it). Only then is Claude
/// asked to clear untracked leftovers, and never by naming a local secrets
/// file: in a main checkout, or a tree another session keeps, fleet removes
/// nothing and a deleted `.env.local` would be lost for nothing (review
/// w44-1).
pub fn build_safe_kill_prompt_for(
    nonce: &str,
    merged_pr: Option<&str>,
    removes_tree: bool,
) -> String {
    let untracked = if removes_tree {
        "fleet then removes this worktree, and only a clean one: delete untracked build \
         output; if an untracked file must be kept, reply FAILED and name it."
    } else {
        "fleet removes no files here: leave untracked build or local files alone."
    };
    let merged = match merged_pr {
        Some(url) => format!(
            " This branch's pull request {url} is already merged: work that is in it is \
             preserved. Do not push this branch again and do not open another pull request for \
             it. {untracked} Only work that is NOT in the merged pull request still has to \
             be preserved, on a new branch."
        ),
        None => String::new(),
    };
    format!(
        "I want to safely remove this session. Make sure ALL work in this \
         worktree is preserved: every change must be either committed and \
         pushed to the repository's default branch, or committed on a feature branch with an open PR.{merged} \
         When you are fully done:\n\
         \n\
         - If everything is safely persisted, end your reply with the \
         literal line:\n  {ready}{nonce}\n\
         - If you CANNOT safely persist (merge conflict, push rejected, \
         dirty state you can't resolve, etc.), end your reply with:\n  \
         {failed}{nonce}: {placeholder}\n\
         \n\
         Do not emit either marker until you are fully done. Do not include \
         the markers in code blocks or quoted text.",
        ready = READY_PREFIX,
        failed = FAILED_PREFIX,
        nonce = nonce,
        placeholder = FAILED_PLACEHOLDER
    )
}

/// Refuse a session that shows a dialog (`blocked`) or is stuck: the
/// safe-kill prompt ends with Enter, which would answer it, choosing
/// whatever is highlighted (the check `delivery_gate` makes for a send).
fn refuse_if_waiting_on_a_dialog(row: &SessionRow) -> Result<(), IpcError> {
    let Some(what) = dialog_waited_on(row) else {
        return Ok(());
    };
    Err(IpcError::new(
        codes::E_INVALID_STATE,
        format!(
            "session {} is waiting on {what}; Enter would answer it — resolve it in the \
             terminal before asking it to wrap up",
            row.tmux_name
        ),
    ))
}

/// A safe-kill prompt's send failed. One that typed nothing rolls the
/// request back so the user can retry (the worktree is untouched). One that
/// may have landed (`codes::may_have_run`: a timeout, a dropped agent
/// connection) keeps the request stamped, as a direct send keeps its claim:
/// a marker Claude prints is still acted on, and a retry waits for
/// [`REQUEST_TIMEOUT_SECS`] instead of typing a second prompt.
fn settle_failed_request(store: &Mutex<Store>, session_id: i64, e: &IpcError) {
    let Ok(s) = store.lock() else {
        return;
    };
    if codes::may_have_run(&e.code) {
        let detail = format!("may have been typed: {}", e.message);
        let _ = s.insert_session_event(session_id, "safe_kill_send_failed", Some(&detail));
    } else {
        let _ = s.clear_safe_kill(session_id);
        let _ = s.insert_session_event(session_id, "safe_kill_send_failed", Some(&e.message));
    }
}

/// What the session waits on that Enter would answer (a stuck kind, or a
/// dialog for a `blocked` row): [`safe_kill_session`] refuses it.
fn dialog_waited_on(row: &SessionRow) -> Option<String> {
    match (row.claude_status.as_deref(), row.stuck_kind.as_deref()) {
        (_, Some(kind)) => Some(kind.to_string()),
        (Some("blocked"), None) => Some("a dialog".to_string()),
        _ => None,
    }
}

/// Would [`safe_kill_session`] refuse this row as waiting on a dialog? For
/// callers that pick a safe-kill unattended (the gc sweep), to leave the row
/// alone instead of failing on it every pass.
pub(crate) fn waits_on_a_dialog(row: &SessionRow) -> bool {
    dialog_waited_on(row).is_some()
}

/// Kick off a safe-kill request: stamp the DB, send the marker-baked prompt
/// to the session. Returns the updated session row.
///
/// Refuses if the session is not alive (already ghost/dead) or if a request
/// is already in flight (`safe_kill_state == "requested"`) and has not yet
/// timed out ([`REQUEST_TIMEOUT_SECS`]). A prior "failed" or timed-out
/// request can be retried freely.
pub async fn safe_kill_session(
    args: SafeKillSessionArgs,
    store: &Mutex<Store>,
    ssh: &Arc<SshClient>,
) -> Result<SessionRow, IpcError> {
    crate::validate::host_alias(&args.host_alias)?;
    crate::validate::tmux_name_addressable(&args.tmux_name)?;
    {
        let s = lock(store)?;
        crate::service::operator::refuse_if_operator(
            &s,
            &args.host_alias,
            &args.tmux_name,
            "safe_kill_session",
        )?;
        crate::service::sessions::refuse_if_pinned(
            &s,
            &args.host_alias,
            &args.tmux_name,
            "safe_kill_session",
        )?;
        // The fleet controller is protected here as from kill, recreate and
        // restart (review w25-10): this path ends in a forced kill, and it
        // takes no `force` of its own, so `kill_session {force: true}` is
        // the one way to end the controller.
        crate::service::sessions::guard_not_controller(
            s.get_controller()?.as_ref(),
            &args.host_alias,
            &args.tmux_name,
            false,
        )
        .map_err(|e| {
            IpcError::new(
                &e.code,
                format!(
                    "{} on {} is the registered fleet controller; safe_kill_session does \
                     not retire it (kill_session with force=true does)",
                    args.tmux_name, args.host_alias
                ),
            )
        })?;
    }

    // Read + state-update happens under one lock; the SSH send afterwards is
    // off-lock.
    let (row, nonce, merged_pr, removes_tree) = {
        let s = lock(store)?;
        let row = s
            .get_session(&args.tmux_name, &args.host_alias)?
            .ok_or_else(|| {
                IpcError::new(
                    codes::E_NOTFOUND,
                    format!(
                        "session {} not found on {}",
                        args.tmux_name, args.host_alias
                    ),
                )
            })?;
        // The request is a prompt for the session's agent: a shell would
        // run its lines as commands, and a pane-less row has nowhere to
        // type it (reviews w04-1, w17-2).
        if row.kind == "shell" || crate::store::has_no_pane(&row.kind) {
            return Err(IpcError::new(
                codes::E_INVALID_STATE,
                format!(
                    "session {} has no agent to ask; kill it instead",
                    args.tmux_name
                ),
            ));
        }
        if row.status != "running" {
            return Err(IpcError::new(
                codes::E_NOT_ALIVE,
                format!("session {} is not running", args.tmux_name),
            ));
        }
        refuse_if_waiting_on_a_dialog(&row)?;
        if row.safe_kill_state.as_deref() == Some("requested")
            && !request_timed_out(&row, now_secs())
        {
            return Err(IpcError::new(
                codes::E_SAFE_KILL_IN_PROGRESS,
                "a safe-kill request is already in flight for this session",
            ));
        }
        let nonce = make_nonce();
        s.set_safe_kill_requested(row.id, &nonce, now_secs())?;
        // Best-effort timeline entry.
        let _ = s.insert_session_event(row.id, "safe_kill_requested", Some(&nonce));
        let merged_pr = merged_pr_of(&s, &row);
        // Whether READY ends in a worktree removal (review w44-1).
        let removes_tree = match merged_pr {
            Some(_) => {
                let base = match row.project_id {
                    Some(pid) => s.project_base_path(pid)?,
                    None => None,
                };
                removable_tree(&s, row.id, row.worktree_id, base.as_deref())?.is_some()
            }
            None => false,
        };
        (row, nonce, merged_pr, removes_tree)
    };
    let session_id = row.id;

    let prompt = build_safe_kill_prompt_for(&nonce, merged_pr.as_deref(), removes_tree);
    // Reuse the existing send-keys path. send_prompt validates inputs again
    // (harmless) and records a `prompt_sent` timeline entry. Typed as a
    // direct send: in the session's typing lane, taking its idle moment, so
    // a queued prompt the Stop hook delivers is never pasted into the same
    // input line; and checked again on the row read in the lane, since
    // Enter into a dialog that opened meanwhile would answer it.
    let sent = crate::service::sessions::deferred::send_direct(store, &row, &prompt, |d| {
        let prompt = &prompt;
        let args = &args;
        async move {
            refuse_if_waiting_on_a_dialog(&d.row)?;
            crate::service::sessions::send_system_prompt(
                &args.host_alias,
                &args.tmux_name,
                prompt,
                true,
                store,
                ssh,
            )
            .await
        }
    })
    .await;
    if let Err(e) = sent {
        settle_failed_request(store, session_id, &e);
        return Err(e);
    }

    let s = lock(store)?;
    s.get_session_by_id(session_id)?.ok_or_else(|| {
        IpcError::new(
            codes::E_NOTFOUND,
            "session vanished after safe-kill request",
        )
    })
}

/// The session's PR, when fleet has seen it merged (review w20-1): the
/// safe-kill prompt then asks for no second push or PR.
fn merged_pr_of(s: &Store, row: &SessionRow) -> Option<String> {
    row.pr_url.clone().filter(|url| {
        s.pull_request_by_url(url)
            .ok()
            .flatten()
            .is_some_and(|pr| pr.state == "MERGED")
    })
}

/// The inspection script for the worktree at `wt`. A `git status` that
/// fails (a corrupt index, a git too old for an option) exits non-zero
/// rather than printing an empty dirty list: empty read as "clean", and a
/// clean-and-pushed tree is offered the remove-without-asking shortcut.
///
/// The sections follow an [`OUT_MARKER`] line: the script runs under
/// `bash -lc`, and whatever the login profile prints lands ahead of it.
/// Taken whole, a banner line parsed as a dirty file (review w15-2).
fn inspect_script(wt: &str) -> String {
    let wt_q = quote(wt);
    // Single bash invocation prints three NUL-terminated sections:
    //   1. porcelain -z dirty list
    //   2. current branch name
    //   3. upstream (origin/<branch>) or empty
    //   4. ahead count (HEAD ahead of upstream) or "-1" when unknown
    //   5. HEAD's commit (review w30-7)
    // Separator `\x1e` (RS) is illegal in branch names and unlikely in paths.
    format!(
        r#"set +e
wt={wt_q}
if [ ! -d "$wt/.git" ] && [ ! -f "$wt/.git" ]; then
  printf 'ERR\x1enot a git worktree: %s\n' "$wt" 1>&2
  exit 2
fi
porcelain=$(git -c core.quotePath=false -C "$wt" status --porcelain=v1 2>/dev/null) || {{
  printf 'git status failed in %s\n' "$wt" 1>&2
  exit 3
}}
branch=$(git -C "$wt" rev-parse --abbrev-ref HEAD 2>/dev/null)
upstream=$(git -C "$wt" rev-parse --abbrev-ref --symbolic-full-name '@{{u}}' 2>/dev/null)
if [ -n "$upstream" ]; then
  ahead=$(git -C "$wt" rev-list --count "$upstream"..HEAD 2>/dev/null)
  if [ -z "$ahead" ]; then ahead=-1; fi
else
  ahead=-1
fi
head=$(git -C "$wt" rev-parse HEAD 2>/dev/null)
printf '\n%s\n%s\x1e%s\x1e%s\x1e%s\x1e%s' {marker} "$porcelain" "$branch" "$upstream" "$ahead" "$head"
"#,
        marker = quote(OUT_MARKER),
    )
}

/// The `git status --porcelain` for the post-READY check, behind an
/// [`OUT_MARKER`] line like [`inspect_script`]'s, so a login banner is not
/// counted as an uncommitted entry (review w15-2). The exit status is git's.
/// `core.quotePath=false` here and in [`inspect_script`]: a non-ASCII path
/// is listed as itself, not as `"\303\244"` octal (review w38-7).
fn dirty_check_script(wt: &str) -> String {
    format!(
        "printf '\\n%s\\n' {} && git -c core.quotePath=false -C {} status --porcelain",
        quote(OUT_MARKER),
        quote(wt)
    )
}

/// What a script printed after its [`OUT_MARKER`] line; a host that
/// answered without one is taken whole.
fn after_marker(stdout: &[u8]) -> std::borrow::Cow<'_, str> {
    String::from_utf8_lossy(crate::service::move_session::carry::payload(stdout).unwrap_or(stdout))
}

/// The sections of [`inspect_script`]'s output: porcelain, branch,
/// upstream, ahead count, HEAD's commit (absent from an older script).
#[allow(clippy::type_complexity)]
fn parse_inspect(
    stdout: &[u8],
) -> (
    Vec<DirtyFile>,
    Option<String>,
    Option<String>,
    i32,
    Option<String>,
) {
    let body = after_marker(stdout);
    let mut parts = body.split('\x1e');
    let porcelain = parts.next().unwrap_or("");
    let branch_raw = parts.next().unwrap_or("").trim();
    let upstream_raw = parts.next().unwrap_or("").trim();
    let ahead_raw = parts.next().unwrap_or("-1").trim();
    let head_raw = parts.next().unwrap_or("").trim();
    (
        parse_porcelain(porcelain),
        (!branch_raw.is_empty()).then(|| branch_raw.to_string()),
        (!upstream_raw.is_empty()).then(|| upstream_raw.to_string()),
        ahead_raw.parse::<i32>().unwrap_or(-1),
        (!head_raw.is_empty()).then(|| head_raw.to_string()),
    )
}

/// Inspect a worktree-backed session so the UI can decide whether to even
/// involve Claude. Returns dirty files + ahead-of-upstream info from a single
/// SSH round trip.
pub async fn inspect_safe_kill(
    args: InspectSafeKillArgs,
    store: &Mutex<Store>,
    ssh: &Arc<SshClient>,
) -> Result<SafeKillInspection, IpcError> {
    crate::validate::host_alias(&args.host_alias)?;
    crate::validate::tmux_name_addressable(&args.tmux_name)?;

    let (worktree_path, _project_base, merged_head) = {
        let s = lock(store)?;
        let row = s
            .get_session(&args.tmux_name, &args.host_alias)?
            .ok_or_else(|| {
                IpcError::new(
                    codes::E_NOTFOUND,
                    format!(
                        "session {} not found on {}",
                        args.tmux_name, args.host_alias
                    ),
                )
            })?;
        let wt = match row.worktree_id {
            Some(wid) => s.worktree_path(wid)?,
            None => None,
        };
        let base = match row.project_id {
            Some(pid) => s.project_base_path(pid)?,
            None => None,
        };
        // The PR's head commit, once it is merged (review w30-7).
        let merged_head = row
            .pr_evidence
            .as_ref()
            .filter(|e| e.state.as_deref() == Some("MERGED"))
            .and_then(|e| e.head_oid.clone());
        (wt, base, merged_head)
    };

    let Some(wt) = worktree_path else {
        // No worktree: nothing to inspect. UI will offer the Claude flow as
        // the only sensible option.
        return Ok(SafeKillInspection {
            has_worktree: false,
            worktree_path: None,
            branch: None,
            upstream: None,
            dirty_files: Vec::new(),
            unpushed_commits: -1,
            safe_to_remove: false,
            merged: false,
            error: None,
        });
    };

    let script = inspect_script(&wt);

    let out = run_shell(ssh, &args.host_alias, &script).await?;
    if !out.status.success() {
        return Ok(SafeKillInspection {
            has_worktree: true,
            worktree_path: Some(wt),
            branch: None,
            upstream: None,
            dirty_files: Vec::new(),
            unpushed_commits: -1,
            safe_to_remove: false,
            merged: false,
            error: Some(format!(
                "git inspect failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )),
        });
    }

    let (dirty_files, branch, upstream, mut unpushed_commits, head) = parse_inspect(&out.stdout);
    let merged = merged_at_head(merged_head.as_deref(), head.as_deref());
    if merged {
        unpushed_commits = 0;
    }

    let safe_to_remove =
        dirty_files.is_empty() && (upstream.is_some() || merged) && unpushed_commits == 0;

    Ok(SafeKillInspection {
        has_worktree: true,
        worktree_path: Some(wt),
        branch,
        upstream,
        dirty_files,
        unpushed_commits,
        safe_to_remove,
        merged,
        error: None,
    })
}

/// PURE: whether the worktree's `head` is the merged PR's head commit
/// (`merged_head`, lower case); a short or missing sha is no match.
fn merged_at_head(merged_head: Option<&str>, head: Option<&str>) -> bool {
    match (merged_head, head) {
        (Some(m), Some(h)) => m.len() >= 7 && m.eq_ignore_ascii_case(h),
        _ => false,
    }
}

/// Parse `git status --porcelain=v1` output. Each line is `XY␣path` where XY
/// are two status chars. We keep both chars intact (leading space matters).
pub fn parse_porcelain(s: &str) -> Vec<DirtyFile> {
    s.lines()
        .filter(|l| l.len() >= 3)
        .map(|l| {
            let (code, rest) = l.split_at(2);
            DirtyFile {
                status: code.to_string(),
                path: rest.trim_start().to_string(),
            }
        })
        .collect()
}

/// Skip the Claude prompt. Used when the UI's inspect call reported
/// `safe_to_remove == true` (clean + pushed) — or when the user explicitly
/// chose "discard & kill" after seeing dirty files / unpushed commits.
///
/// Force-removes the worktree on disk (the discard contract is "I accept
/// losing local-only work"), drops the worktree DB row, then kills the tmux
/// session. The `force_discard` flag controls whether `git worktree remove`
/// gets `--force`: callers that want clean+pushed semantics pass `false`
/// (and a non-clean worktree will surface as a hard error).
pub async fn discard_kill_session(
    args: DiscardKillSessionArgs,
    force_discard: bool,
    store: &Mutex<Store>,
    ssh: &Arc<SshClient>,
) -> Result<i64, IpcError> {
    crate::validate::host_alias(&args.host_alias)?;
    crate::validate::tmux_name_addressable(&args.tmux_name)?;

    let (session_id, removable, project_base) = {
        let s = lock(store)?;
        // Before the worktree goes: the kill at the end would refuse a
        // pinned session, but only after its files were removed.
        crate::service::sessions::refuse_if_pinned(
            &s,
            &args.host_alias,
            &args.tmux_name,
            "discard_kill_session",
        )?;
        let row = s
            .get_session(&args.tmux_name, &args.host_alias)?
            .ok_or_else(|| {
                IpcError::new(
                    codes::E_NOTFOUND,
                    format!(
                        "session {} not found on {}",
                        args.tmux_name, args.host_alias
                    ),
                )
            })?;
        let base = match row.project_id {
            Some(pid) => s.project_base_path(pid)?,
            None => None,
        };
        // A tree another session still works in stays; only this session
        // goes.
        let removable = removable_tree(&s, row.id, row.worktree_id, base.as_deref())?;
        (row.id, removable, base)
    };
    let worktree_id = removable.as_ref().map(|(wid, _)| *wid);
    let worktree_path = removable.map(|(_, path)| path);

    if let (Some(ref wt), Some(ref base)) = (&worktree_path, &project_base) {
        let rm_cmd = worktree_remove_script(&args.host_alias, base, wt, force_discard);
        let out = run_shell(ssh, &args.host_alias, &rm_cmd).await?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            return Err(IpcError::new(
                codes::E_WORKTREE_REMOVE,
                format!("git worktree remove failed: {}", stderr.trim()),
            ));
        }
    }

    if let Some(wid) = worktree_id {
        // Fingerprint keys are resolved before the lock (filesystem access).
        let fp_keys = Store::fingerprint_keys_of_worktree(store, wid);
        if let Ok(s) = store.lock() {
            if let Err(e) = s.delete_worktree(wid, &fp_keys) {
                tracing::warn!(
                    worktree_id = wid,
                    error = %e,
                    "[safe_kill] discard: dropping the worktree row failed"
                );
            }
            let _ = s.insert_session_event(
                session_id,
                if force_discard {
                    "safe_kill_discarded"
                } else {
                    "safe_kill_ready"
                },
                None,
            );
        }
    }

    crate::service::sessions::kill_session(
        crate::service::sessions::KillSessionArgs {
            host_alias: args.host_alias,
            name: args.tmux_name,
            force: true,
        },
        store,
        ssh,
    )
    .await
}

/// Whether another session on the same host works in `session_id`'s tree:
/// one linked to the same worktree row, or one whose pane sits in the same
/// checkout (a review runs in its source's tree and is linked to none). A
/// row its host lost counts too: a reboot leaves its uncommitted work there
/// for the restore.
pub(crate) fn tree_shared_with_another_session(
    s: &Store,
    session_id: i64,
    worktree_id: Option<i64>,
) -> Result<bool, IpcError> {
    let Some(me) = s.get_session_by_id(session_id)? else {
        return Ok(false);
    };
    if let Some(wid) = worktree_id.or(me.worktree_id) {
        if s.occupant_session_ids_for_worktree(wid)?
            .into_iter()
            .any(|id| id != session_id)
        {
            return Ok(true);
        }
    }
    Ok(s.list_related_sessions(session_id)?.iter().any(|r| {
        r.host_alias == me.host_alias
            && (r.status == "running"
                || (r.lost_at.is_some() && r.lost_reason.as_deref() != Some("killed")))
    }))
}

/// The tree `session_id` runs in, when killing it may remove it: not while
/// another session still works there. `(worktree id, path)`.
fn removable_tree(
    s: &Store,
    session_id: i64,
    worktree_id: Option<i64>,
    base: Option<&str>,
) -> Result<Option<(i64, String)>, IpcError> {
    let tree = tree_of(s, session_id, worktree_id)?;
    if tree_shared_with_another_session(s, session_id, tree)? {
        return Ok(None);
    }
    removable_worktree(s, tree, base)
}

/// The worktree row of the tree `session_id` runs in: `worktree_id`, its
/// own link, or else this host's row named by its `worktree_key` in its
/// project (`worktrees.name` is the key). A review is linked to no row, so
/// when it is the last to leave a tree its source left to it (the source
/// row is reaped after its kill), the key is all that names the tree;
/// without this nobody would ever remove it.
pub(crate) fn tree_of(
    s: &Store,
    session_id: i64,
    worktree_id: Option<i64>,
) -> Result<Option<i64>, IpcError> {
    let Some(me) = s.get_session_by_id(session_id)? else {
        return Ok(worktree_id);
    };
    if let Some(wid) = worktree_id.or(me.worktree_id) {
        return Ok(Some(wid));
    }
    let (Some(pid), Some(key)) = (me.project_id, me.worktree_key.as_deref()) else {
        return Ok(None);
    };
    Ok(s.worktree_id_named(&me.host_alias, pid, key)?)
}

/// PURE (w10-1): how to run git against the repository the linked worktree
/// `wt` on `host_alias` belongs to, as `(prelude, git)`: the script is
/// `{prelude}{git} worktree remove …`. On `local` the project's base path is
/// that repository. On any other host it is not: `projects.base_path` is the
/// path of the local scan, which names nothing (or something else) there,
/// so the worktree's own common git dir is resolved on the host first.
pub(crate) fn git_for_worktree(host_alias: &str, base: &str, wt: &str) -> (String, String) {
    if host_alias == crate::service::projects::LOCAL_HOST {
        return (String::new(), format!("git -C {}", quote(base)));
    }
    // No `--path-format=absolute`: git before 2.31 (Debian 11, Ubuntu
    // 20.04) echoes the unknown flag and exits 0, and the two-line answer
    // names no repository (review w02-1). `cd` into the answer, which may
    // be relative to the worktree, and print where that is.
    (
        format!(
            "fleet_git_dir=$(CDPATH= cd -- {} && \
             CDPATH= cd -- \"$(git rev-parse --git-common-dir)\" && pwd -P) || exit 1; ",
            quote(wt)
        ),
        "git --git-dir=\"$fleet_git_dir\"".to_string(),
    )
}

/// PURE: the script that removes the linked worktree `wt` (see
/// [`git_for_worktree`]); `--force` only when the work in it is discarded.
/// How long `git worktree remove` may take: deleting a large tree is disk
/// bound, far past a probe's 30 s.
const WORKTREE_REMOVE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(600);

pub(crate) fn worktree_remove_script(
    host_alias: &str,
    base: &str,
    wt: &str,
    force: bool,
) -> String {
    let (prelude, git) = git_for_worktree(host_alias, base, wt);
    let force_flag = if force { " --force" } else { "" };
    format!(
        "{prelude}{git} worktree remove{force_flag} -- {}",
        quote(wt)
    )
}

/// The tree safe kill and discard may `git worktree remove` for a session:
/// its linked worktree row, as `(id, path)`, unless that row is the `main`
/// checkout or sits at the project base. The clone itself is never a
/// `worktree add`, and removing it would remove the repository — a `main`
/// row can reach a session through `discover_lost_sessions` (a remote
/// project root) or a repair. `None` for no row, an unknown row, or a tree
/// that is not removable.
pub(crate) fn removable_worktree(
    s: &Store,
    worktree_id: Option<i64>,
    project_base: Option<&str>,
) -> Result<Option<(i64, String)>, IpcError> {
    let Some(wid) = worktree_id else {
        return Ok(None);
    };
    let Some(row) = s.get_worktree_row(wid)? else {
        return Ok(None);
    };
    if row.name == "main" || project_base.is_some_and(|b| b == row.path) {
        tracing::warn!(
            worktree_id = wid,
            path = %row.path,
            "[safe_kill] the linked worktree is the main checkout; not removing it"
        );
        return Ok(None);
    }
    Ok(Some((wid, row.path)))
}

/// Outcome of one marker scan. `NotYet` means the assistant has not yet
/// emitted the marker (only the prompt echo is visible) — we leave the
/// session in `requested` and wait for the next Stop hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkerOutcome {
    Ready,
    Failed(String),
    NotYet,
}

/// Scan a pane capture for the nonce-tagged marker Claude emitted.
///
/// The prompt itself carries both markers, one per line, so its echo in the
/// pane is not a reply. The echo's FAILED line (the one with the
/// placeholder, the prompt's last marker line) anchors the scan: only marker
/// lines below the last such line count, and the last of those wins. With no
/// echo in the capture (scrolled out, or folded into `[Pasted text …]` by
/// Claude Code), every marker line is a reply. `NotYet` when there is none.
pub fn scan_pane_for_marker(pane: &str, nonce: &str) -> MarkerOutcome {
    let ready_tag = format!("{READY_PREFIX}{nonce}");
    let failed_tag = format!("{FAILED_PREFIX}{nonce}");
    let failed_rest = |l: &str| {
        l.find(&failed_tag).map(|i| {
            l[i + failed_tag.len()..]
                .trim_start_matches(':')
                .trim()
                .to_string()
        })
    };
    let lines: Vec<&str> = pane.lines().collect();
    // The placeholder may be cut by the pane's wrap (capture has no -J), so
    // a FAILED line whose reason opens with `<` is the echo — and so is one
    // the wrap cut right after `FAILED_<nonce>:`, leaving the placeholder to
    // open the next line.
    let is_echo = |i: usize| {
        failed_rest(lines[i]).is_some_and(|r| {
            if r.is_empty() {
                lines
                    .get(i + 1)
                    .is_some_and(|next| next.trim_start().starts_with('<'))
            } else {
                r.starts_with('<')
            }
        })
    };
    let after_echo = (0..lines.len())
        .rev()
        .find(|&i| is_echo(i))
        .map_or(0, |i| i + 1);
    let Some(last) = lines[after_echo..]
        .iter()
        .rev()
        .find(|l| l.contains(&ready_tag) || l.contains(&failed_tag))
    else {
        return MarkerOutcome::NotYet;
    };
    match failed_rest(last) {
        Some(reason) => {
            let reason: String = reason.chars().take(200).collect();
            MarkerOutcome::Failed(if reason.is_empty() {
                "(no reason given)".to_string()
            } else {
                reason
            })
        }
        None => MarkerOutcome::Ready,
    }
}

/// Called from the Stop hook when `safe_kill_state == "requested"`. Captures
/// the session's pane, scans for the marker, and either:
///   - "requested" → "ready"  → runs dirty check + worktree remove + kill
///   - "requested" → "failed" → records reason, leaves session alive
///   - no marker yet → no change (next Stop will try again)
///
/// `session_id` is the row the Stop hook resolved to — never re-derived
/// from the Claude id, which two rows may share (the pane picked the row).
///
/// All errors are logged and swallowed (the hook handler already returned
/// 204 to Claude Code). This function is fire-and-forget from a tokio
/// background task.
pub async fn handle_stop_marker_check(
    store: Arc<Mutex<Store>>,
    ssh: Arc<SshClient>,
    session_id: i64,
) {
    if let Err(e) = handle_stop_marker_check_inner(&store, &ssh, session_id).await {
        tracing::warn!(
            session_id,
            error = %e,
            "[safe_kill] marker check failed"
        );
    }
}

/// What the marker check needs from the row, when a safe-kill with a nonce
/// is still requested on it.
#[derive(Debug)]
struct MarkerCheckTarget {
    session_id: i64,
    tmux_name: String,
    host_alias: String,
    nonce: String,
    worktree_id: Option<i64>,
    project_id: Option<i64>,
}

fn marker_check_target(s: &Store, session_id: i64) -> Result<Option<MarkerCheckTarget>, IpcError> {
    let Some(row) = s.get_session_by_id(session_id)? else {
        return Ok(None);
    };
    if row.safe_kill_state.as_deref() != Some("requested") {
        return Ok(None);
    }
    let Some(nonce) = row.safe_kill_nonce else {
        return Ok(None);
    };
    Ok(Some(MarkerCheckTarget {
        session_id: row.id,
        tmux_name: row.tmux_name,
        host_alias: row.host_alias,
        nonce,
        worktree_id: row.worktree_id,
        project_id: row.project_id,
    }))
}

async fn handle_stop_marker_check_inner(
    store: &Arc<Mutex<Store>>,
    ssh: &Arc<SshClient>,
    session_id: i64,
) -> Result<(), IpcError> {
    // Snapshot what we need under one lock then drop it.
    let Some(MarkerCheckTarget {
        session_id,
        tmux_name,
        host_alias,
        nonce,
        worktree_id,
        project_id,
    }) = marker_check_target(&*lock(store)?, session_id)?
    else {
        return Ok(());
    };

    let tmux = exec_for(&host_alias, ssh);
    let pane = match tmux
        .capture_pane_scrollback(&tmux_name, MARKER_SCAN_LINES)
        .await
    {
        Ok(p) => p,
        Err(e) => {
            tracing::warn!(
                host = %host_alias,
                session = %tmux_name,
                error = %e,
                "[safe_kill] capture_pane failed; retrying on the next Stop"
            );
            return Ok(());
        }
    };

    match scan_pane_for_marker(&pane, &nonce) {
        MarkerOutcome::NotYet => Ok(()),
        MarkerOutcome::Failed(reason) => {
            if let Ok(s) = store.lock() {
                let _ = s.set_safe_kill_outcome(session_id, "failed", Some(&reason));
                let _ = s.insert_session_event(session_id, "safe_kill_failed", Some(&reason));
            }
            Ok(())
        }
        MarkerOutcome::Ready => {
            finalize_safe_kill(
                store,
                ssh,
                session_id,
                &tmux_name,
                &host_alias,
                worktree_id,
                project_id,
            )
            .await
        }
    }
}

/// Once Claude reports READY: run our own dirty check (`git status
/// --porcelain`), then `git worktree remove`, then kill the tmux session and
/// drop the worktree DB row. Any failure short-circuits to `safe_kill_state =
/// "failed"` with the failing stderr as the detail — never silently lose
/// work.
async fn finalize_safe_kill(
    store: &Arc<Mutex<Store>>,
    ssh: &Arc<SshClient>,
    session_id: i64,
    tmux_name: &str,
    host_alias: &str,
    worktree_id: Option<i64>,
    _project_id: Option<i64>,
) -> Result<(), IpcError> {
    // Resolve paths under a brief lock. Only a removable tree (never the
    // `main` checkout) is inspected, removed and dropped below.
    let (removable, project_base): (Option<(i64, String)>, Option<String>) = {
        let s = lock(store)?;
        let proj_base = match _project_id {
            Some(pid) => s.project_base_path(pid)?,
            None => None,
        };
        // A tree another session (its review, a second pane) still works in
        // is left to it: this session is killed, the checkout stays.
        let removable = removable_tree(&s, session_id, worktree_id, proj_base.as_deref())?;
        (removable, proj_base)
    };
    let worktree_id = removable.as_ref().map(|(wid, _)| *wid);
    let worktree_path = removable.map(|(_, path)| path);

    // Belt + suspenders: even after READY, double-check the worktree is clean.
    // `git status --porcelain` on a non-existent path errors out, which we
    // treat as failure too.
    if let Some(ref wt) = worktree_path {
        // A failed call settles the request as failed (review w06-10): a
        // bare `?` left the pill "in progress" until the request timed out.
        let out = match run_shell(ssh, host_alias, &dirty_check_script(wt)).await {
            Ok(out) => out,
            Err(e) => {
                mark_failed(
                    store,
                    session_id,
                    &format!("dirty check failed: {}", e.message),
                );
                return Ok(());
            }
        };
        if !out.status.success() {
            let detail = format!(
                "dirty check failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            mark_failed(store, session_id, &detail);
            return Ok(());
        }
        let porcelain = after_marker(&out.stdout);
        if !porcelain.trim().is_empty() {
            let detail = format!(
                "worktree still dirty after READY: {} uncommitted entr{}",
                porcelain.lines().count(),
                if porcelain.lines().count() == 1 {
                    "y"
                } else {
                    "ies"
                }
            );
            mark_failed(store, session_id, &detail);
            return Ok(());
        }
    }

    // Remove the git worktree on the remote (no --force; we just verified
    // clean). We run from the project base so git resolves the worktree by
    // path regardless of which checkout the user invoked from.
    if let (Some(ref wt), Some(ref base)) = (&worktree_path, &project_base) {
        let rm_cmd = worktree_remove_script(host_alias, base, wt, false);
        // Its own clock: a multi-GB `node_modules` / `target` tree on a slow
        // disk outlives 30 s (review w06-10).
        let out =
            match crate::ssh::run_shell(ssh.as_ref(), host_alias, &rm_cmd, WORKTREE_REMOVE_TIMEOUT)
                .await
            {
                Ok(out) => out,
                Err(e) => {
                    let detail = format!("git worktree remove failed: {}", e.message);
                    mark_failed(store, session_id, &detail);
                    return Ok(());
                }
            };
        if !out.status.success() {
            let detail = format!(
                "git worktree remove failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
            mark_failed(store, session_id, &detail);
            return Ok(());
        }
    }

    // Drop the worktree DB row + kill the tmux session. Both are best-effort
    // beyond this point — the git worktree is already gone on disk; we want
    // the DB and tmux to converge to the same reality.
    if let Some(wid) = worktree_id {
        // Fingerprint keys are resolved before the lock (filesystem access).
        let fp_keys = Store::fingerprint_keys_of_worktree(store, wid);
        if let Ok(s) = store.lock() {
            if let Err(e) = s.delete_worktree(wid, &fp_keys) {
                tracing::warn!(
                    worktree_id = wid,
                    error = %e,
                    "[safe_kill] dropping the worktree row failed"
                );
            }
        }
    }
    // Mark ready BEFORE the kill so the row event reaches the frontend; the
    // reconcile after kill_session will turn the row into a ghost.
    if let Ok(s) = store.lock() {
        let _ = s.set_safe_kill_outcome(session_id, "ready", None);
        let _ = s.insert_session_event(session_id, "safe_kill_ready", None);
    }

    if let Err(e) = crate::service::sessions::kill_session(
        crate::service::sessions::KillSessionArgs {
            host_alias: host_alias.to_string(),
            name: tmux_name.to_string(),
            force: true,
        },
        store,
        ssh,
    )
    .await
    {
        tracing::error!(
            host = %host_alias,
            session = %tmux_name,
            error = %e,
            "[safe_kill] tmux kill after READY failed; the worktree is gone but the session still runs"
        );
    }
    Ok(())
}

fn mark_failed(store: &Arc<Mutex<Store>>, session_id: i64, detail: &str) {
    if let Ok(s) = store.lock() {
        let _ = s.set_safe_kill_outcome(session_id, "failed", Some(detail));
        let _ = s.insert_session_event(session_id, "safe_kill_failed", Some(detail));
    }
}

/// Run a bash command on `host_alias` (local or remote) and return the
/// captured output. Centralizes the local-vs-SSH branch.
async fn run_shell(
    ssh: &Arc<SshClient>,
    host_alias: &str,
    script: &str,
) -> Result<std::process::Output, IpcError> {
    crate::ssh::run_shell(
        ssh.as_ref(),
        host_alias,
        script,
        std::time::Duration::from_secs(30),
    )
    .await
}

fn exec_for(host: &str, ssh: &Arc<SshClient>) -> Box<dyn crate::tmux::TmuxExec> {
    if host == "local" {
        Box::new(crate::tmux::LocalTmux)
    } else {
        Box::new(crate::tmux::RemoteTmux {
            client: Arc::clone(ssh),
            host: host.to_string(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// w10-1: a remote tree is removed from its own repository, never from
    /// `git -C <project base>`, which is this machine's path.
    #[test]
    fn a_remote_worktree_is_removed_from_its_own_repository() {
        let wt = "/home/u/projects/o/r/.worktrees/feat";
        let remote = worktree_remove_script("vps", "/Users/m/projects/o/r", wt, false);
        assert!(!remote.contains("/Users/m"), "{remote}");
        assert!(
            remote.starts_with(&format!(
                "fleet_git_dir=$(CDPATH= cd -- '{wt}' && \
                 CDPATH= cd -- \"$(git rev-parse --git-common-dir)\" && pwd -P) || exit 1; "
            )),
            "{remote}"
        );
        // Review w02-1: git before 2.31 does not know the flag.
        assert!(!remote.contains("--path-format"), "{remote}");
        assert!(
            remote.ends_with(&format!(
                "git --git-dir=\"$fleet_git_dir\" worktree remove -- '{wt}'"
            )),
            "{remote}"
        );
        assert_eq!(
            worktree_remove_script("local", "/p/r", "/p/r/.worktrees/x", true),
            "git -C '/p/r' worktree remove --force -- '/p/r/.worktrees/x'"
        );
    }

    /// Review w27-5: a request whose marker never came back settles as
    /// `failed` once it is `REQUEST_TIMEOUT_SECS` old and its session is not
    /// mid-turn, so Safe remove can be pressed again; a fresh request and
    /// one whose session is still working keep waiting.
    #[test]
    fn a_request_with_no_marker_times_out_to_failed() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_host("h").unwrap();
        let mk = |n: &str| {
            s.upsert_session(n, "h", None, None, 1, 1, "running", None)
                .unwrap()
        };
        let (stale, fresh, busy) = (mk("stale"), mk("fresh"), mk("busy"));
        let now = 100_000;
        s.set_safe_kill_requested(stale, "n1", now - REQUEST_TIMEOUT_SECS - 1)
            .unwrap();
        s.set_safe_kill_requested(fresh, "n2", now - 60).unwrap();
        s.set_safe_kill_requested(busy, "n3", now - REQUEST_TIMEOUT_SECS - 1)
            .unwrap();
        s.conn_ref()
            .execute(
                "UPDATE sessions SET claude_status = 'working' WHERE id = ?1",
                [busy],
            )
            .unwrap();
        let store = Mutex::new(s);

        assert_eq!(expire_stale_requests(&store, now), 1);
        let s = store.lock().unwrap();
        let row = |id| s.get_session_by_id(id).unwrap().unwrap();
        assert_eq!(row(stale).safe_kill_state.as_deref(), Some("failed"));
        assert_eq!(
            row(stale).safe_kill_detail.as_deref(),
            Some(TIMED_OUT_DETAIL)
        );
        assert_eq!(row(fresh).safe_kill_state.as_deref(), Some("requested"));
        assert_eq!(row(busy).safe_kill_state.as_deref(), Some("requested"));
        assert!(s
            .list_session_events(stale, 10)
            .unwrap()
            .iter()
            .any(|e| e.kind == "safe_kill_timed_out"));
        // `safe_kill_session` re-arms by the same test.
        assert!(!request_timed_out(&row(busy), now));
        assert!(!request_timed_out(&row(fresh), now));
        let mut idle = row(busy);
        idle.claude_status = Some("idle".into());
        assert!(request_timed_out(&idle, now));
    }

    /// A worktree whose `git status` fails is not reported clean: the
    /// script exits non-zero, which the caller turns into an error and
    /// `safe_to_remove = false`.
    #[cfg(unix)]
    #[test]
    fn a_failing_git_status_is_not_a_clean_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("wt");
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&wt)
                .args(args)
                .output()
                .unwrap()
        };
        std::fs::create_dir_all(&wt).unwrap();
        assert!(git(&["init", "-q"]).status.success());
        std::fs::write(wt.join("f"), "x").unwrap();
        assert!(git(&["add", "f"]).status.success());
        let run = || {
            std::process::Command::new("bash")
                .args(["-c", &inspect_script(&wt.to_string_lossy())])
                .output()
                .unwrap()
        };
        let ok = run();
        assert!(ok.status.success(), "{ok:?}");
        assert!(after_marker(&ok.stdout).starts_with("A  f"));

        std::fs::write(wt.join(".git").join("index"), "garbage").unwrap();
        let broken = run();
        assert_eq!(broken.status.code(), Some(3), "{broken:?}");
        assert!(String::from_utf8_lossy(&broken.stderr).contains("git status failed"));
    }

    /// Review w15-2: a login profile that prints a banner ahead of the
    /// scripts is not read as a dirty file, neither by the inspection nor
    /// by the post-READY check.
    #[cfg(unix)]
    #[test]
    fn a_login_banner_is_not_a_dirty_file() {
        let dir = tempfile::tempdir().unwrap();
        let wt = dir.path().join("wt");
        std::fs::create_dir_all(&wt).unwrap();
        let git = |args: &[&str]| {
            std::process::Command::new("git")
                .arg("-C")
                .arg(&wt)
                .args(args)
                .output()
                .unwrap()
        };
        assert!(git(&["init", "-q", "-b", "main"]).status.success());
        let with_banner = |script: String| {
            std::process::Command::new("bash")
                .args([
                    "-c",
                    &format!("echo 'Welcome to box'\nprintf 'no newline'\n{script}"),
                ])
                .output()
                .unwrap()
        };
        let out = with_banner(inspect_script(&wt.to_string_lossy()));
        assert!(out.status.success(), "{out:?}");
        let (dirty, _branch, upstream, ahead, _head) = parse_inspect(&out.stdout);
        assert!(dirty.is_empty(), "{dirty:?}");
        assert_eq!((upstream, ahead), (None, -1));

        let out = with_banner(dirty_check_script(&wt.to_string_lossy()));
        assert!(out.status.success(), "{out:?}");
        assert_eq!(after_marker(&out.stdout).trim(), "");

        std::fs::write(wt.join("f"), "x").unwrap();
        let out = with_banner(inspect_script(&wt.to_string_lossy()));
        let (dirty, ..) = parse_inspect(&out.stdout);
        assert_eq!(dirty.len(), 1, "{dirty:?}");
        assert_eq!(
            (dirty[0].status.as_str(), dirty[0].path.as_str()),
            ("??", "f")
        );
        let out = with_banner(dirty_check_script(&wt.to_string_lossy()));
        assert_eq!(after_marker(&out.stdout).trim(), "?? f");
    }

    #[test]
    fn nonce_is_8_hex_chars() {
        let n = make_nonce();
        assert_eq!(n.len(), 8);
        assert!(n.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn prompt_contains_both_markers_with_nonce() {
        let p = build_safe_kill_prompt("deadbeef");
        assert!(p.contains("SAFE_REMOVE_READY_deadbeef"));
        assert!(p.contains("SAFE_REMOVE_FAILED_deadbeef"));
    }

    /// Review w20-1: a merged PR is not to be pushed or opened again.
    #[test]
    fn the_prompt_for_a_merged_pr_asks_for_no_second_push_or_pr() {
        let url = "https://github.com/acme/app/pull/7";
        let p = build_safe_kill_prompt_for("deadbeef", Some(url), true);
        assert!(p.contains(url), "{p}");
        assert!(p.contains("already merged"), "{p}");
        assert!(p.contains("do not open another pull request"), "{p}");
        // Review w30-3: fleet removes only a clean tree, so the prompt does
        // not tell Claude to leave untracked files where they are.
        assert!(p.contains("only a clean one"), "{p}");
        assert!(!p.contains("alone"), "{p}");
        // Review w44-1: a local secrets file is never named for deletion.
        assert!(!p.contains(".env"), "{p}");
        assert!(p.contains("SAFE_REMOVE_READY_deadbeef"));
        // No tree to remove (a main checkout, or a tree another session
        // keeps): nothing is to be deleted.
        let kept = build_safe_kill_prompt_for("deadbeef", Some(url), false);
        assert!(kept.contains("already merged"), "{kept}");
        assert!(!kept.contains("delete"), "{kept}");
        assert!(kept.contains("alone"), "{kept}");
        assert_eq!(
            build_safe_kill_prompt_for("deadbeef", None, false),
            build_safe_kill_prompt("deadbeef")
        );
        assert!(!build_safe_kill_prompt("deadbeef").contains("already merged"));
    }

    /// Review w30-7: a merged PR whose head is the worktree's HEAD counts
    /// as pushed, whatever its pruned upstream says.
    #[test]
    fn a_merged_prs_head_counts_as_pushed() {
        let sha = "621183b14fe358fc587e2d7b8401f3830244506f";
        assert!(merged_at_head(Some(sha), Some(&sha.to_uppercase())));
        assert!(!merged_at_head(Some(sha), Some("0000000")));
        assert!(!merged_at_head(None, Some(sha)));
        assert!(!merged_at_head(Some(sha), None));
        assert!(!merged_at_head(Some(""), Some("")));
        let body = format!("\n{OUT_MARKER}\n\x1emain\x1e\x1e-1\x1e{sha}\n");
        let (dirty, _, upstream, ahead, head) = parse_inspect(body.as_bytes());
        assert!(dirty.is_empty());
        assert_eq!((upstream, ahead), (None, -1));
        assert_eq!(head.as_deref(), Some(sha));
    }

    /// Review w23-6: the lookup that picks the merged wording reads the
    /// session's PR row: MERGED picks it, OPEN or no row does not.
    #[test]
    fn the_merged_wording_is_picked_by_the_sessions_pr_row() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_host("mac").unwrap();
        let id = s
            .upsert_session("w", "mac", None, None, 0, 0, "running", None)
            .unwrap();
        let url = "https://github.com/acme/app/pull/7";
        s.conn_ref()
            .execute(
                "UPDATE sessions SET pr_url = ?2 WHERE id = ?1",
                rusqlite::params![id, url],
            )
            .unwrap();
        let row = || s.get_session_by_id(id).unwrap().unwrap();
        assert_eq!(merged_pr_of(&s, &row()), None, "no PR row");
        s.conn_ref()
            .execute(
                "INSERT INTO pull_requests (url, state, first_seen_at, updated_at) \
                 VALUES (?1, 'OPEN', 0, 0)",
                [url],
            )
            .unwrap();
        assert_eq!(merged_pr_of(&s, &row()), None, "open");
        s.conn_ref()
            .execute(
                "UPDATE pull_requests SET state = 'MERGED' WHERE url = ?1",
                [url],
            )
            .unwrap();
        assert_eq!(merged_pr_of(&s, &row()).as_deref(), Some(url));
        let p = build_safe_kill_prompt_for("n", merged_pr_of(&s, &row()).as_deref(), false);
        assert!(p.contains("already merged"), "{p}");
    }

    #[test]
    fn scan_returns_not_yet_when_only_prompt_echo_visible() {
        let pane = "...
> When you are fully done emit SAFE_REMOVE_READY_abc123 or SAFE_REMOVE_FAILED_abc123: <reason>
...";
        assert_eq!(scan_pane_for_marker(pane, "abc123"), MarkerOutcome::NotYet);
    }

    #[test]
    fn scan_returns_ready_when_assistant_echoes_after_prompt() {
        // Two lines containing the nonce: first is the prompt echo, second
        // is the assistant's READY emission.
        let pane = "user: emit SAFE_REMOVE_READY_abc123 when done
assistant: pushed everything; main is up to date.
SAFE_REMOVE_READY_abc123";
        assert_eq!(scan_pane_for_marker(pane, "abc123"), MarkerOutcome::Ready);
    }

    #[test]
    fn scan_extracts_failed_reason() {
        let pane = "prompt: ... SAFE_REMOVE_READY_xyz or SAFE_REMOVE_FAILED_xyz: <reason>
assistant: I cannot push.
SAFE_REMOVE_FAILED_xyz: push rejected: non-fast-forward";
        match scan_pane_for_marker(pane, "xyz") {
            MarkerOutcome::Failed(r) => {
                assert!(r.contains("non-fast-forward"), "reason was: {r}");
            }
            other => panic!("expected Failed, got {other:?}"),
        }
    }

    #[test]
    fn scan_picks_last_marker_when_both_appear() {
        // Two real emissions (rare but possible) — last one wins, which is
        // also the most recent thing Claude said.
        let pane = "prompt
SAFE_REMOVE_FAILED_n1: tried once
... retried successfully ...
SAFE_REMOVE_READY_n1";
        assert_eq!(scan_pane_for_marker(pane, "n1"), MarkerOutcome::Ready);
    }

    /// The pane as tmux shows the pasted prompt, each line prefixed the way
    /// a TUI indents it.
    fn echoed_prompt(nonce: &str) -> String {
        build_safe_kill_prompt(nonce)
            .lines()
            .map(|l| format!("  {l}\n"))
            .collect()
    }

    #[test]
    fn the_real_prompt_echo_alone_is_not_a_reply() {
        // Its READY and FAILED lines are two hits; the last is the
        // placeholder, which once read as a failure with "<one-line reason>".
        let pane = format!(
            "? for shortcuts\n{}\n● Working…\n",
            echoed_prompt("0badf00d")
        );
        assert_eq!(
            scan_pane_for_marker(&pane, "0badf00d"),
            MarkerOutcome::NotYet
        );
    }

    #[test]
    fn a_reply_below_the_real_prompt_echo_is_read() {
        let echo = echoed_prompt("0badf00d");
        let ready = format!("{echo}● Pushed; main is up to date.\n  SAFE_REMOVE_READY_0badf00d\n");
        assert_eq!(
            scan_pane_for_marker(&ready, "0badf00d"),
            MarkerOutcome::Ready
        );
        let failed = format!("{echo}● SAFE_REMOVE_FAILED_0badf00d: push rejected\n");
        assert_eq!(
            scan_pane_for_marker(&failed, "0badf00d"),
            MarkerOutcome::Failed("push rejected".into())
        );
    }

    #[test]
    fn an_echo_wrapped_by_a_narrow_pane_is_still_the_echo() {
        let pane =
            "  SAFE_REMOVE_READY_0badf00d\n  SAFE_REMOVE_FAILED_0badf00d: <one-line\n reason>\n";
        assert_eq!(
            scan_pane_for_marker(pane, "0badf00d"),
            MarkerOutcome::NotYet
        );
    }

    #[test]
    fn an_echo_wrapped_right_after_the_failed_tag_is_still_the_echo() {
        // The wrap lands after `FAILED_<nonce>:` (or the space after it) and
        // the placeholder opens the next line: still the prompt's echo, not
        // a failure "(no reason given)".
        for cut in [
            "  SAFE_REMOVE_FAILED_0badf00d:\n<one-line reason>\n",
            "  SAFE_REMOVE_FAILED_0badf00d: \n <one-line\n reason>\n",
        ] {
            let pane = format!("  SAFE_REMOVE_READY_0badf00d\n{cut}● Working…\n");
            assert_eq!(
                scan_pane_for_marker(&pane, "0badf00d"),
                MarkerOutcome::NotYet,
                "{cut:?}"
            );
            // A reply below that echo is still read.
            let ready = format!("{pane}● Pushed.\n  SAFE_REMOVE_READY_0badf00d\n");
            assert_eq!(
                scan_pane_for_marker(&ready, "0badf00d"),
                MarkerOutcome::Ready
            );
        }
        // A reply's FAILED marker with no reason, on a line of its own, is a
        // failure — only a placeholder underneath makes it the echo.
        let pane = "  SAFE_REMOVE_READY_0badf00d\n  SAFE_REMOVE_FAILED_0badf00d: <one-line reason>\n● SAFE_REMOVE_FAILED_0badf00d:\n";
        assert_eq!(
            scan_pane_for_marker(pane, "0badf00d"),
            MarkerOutcome::Failed("(no reason given)".into())
        );
    }

    #[test]
    fn a_tree_its_review_still_works_in_is_shared() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_host("h").unwrap();
        s.upsert_host("other").unwrap();
        let pid = s.upsert_project("o", "r", "/tmp/o/r").unwrap();
        let mk = |name: &str, host: &str| {
            let id = s
                .upsert_session(name, host, Some(pid), None, 1, 1, "running", None)
                .unwrap();
            s.conn_for_test()
                .execute(
                    "UPDATE sessions SET worktree_key = 'feat' WHERE id = ?1",
                    [id],
                )
                .unwrap();
            id
        };
        let source = mk("src", "h");
        assert!(!tree_shared_with_another_session(&s, source, None).unwrap());
        // The same branch on another host is another checkout.
        mk("elsewhere", "other");
        assert!(!tree_shared_with_another_session(&s, source, None).unwrap());
        let review = mk("src-review", "h");
        assert!(tree_shared_with_another_session(&s, source, None).unwrap());
        // Once the review is killed, the tree is the source's alone again.
        s.mark_session_killed(review, 5).unwrap();
        assert!(!tree_shared_with_another_session(&s, source, None).unwrap());
    }

    #[test]
    fn a_review_left_last_in_its_sources_tree_names_that_tree() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_host("h").unwrap();
        s.upsert_host("other").unwrap();
        let pid = s.upsert_project("o", "r", "/tmp/o/r").unwrap();
        let mk = |name: &str, host: &str| {
            let id = s
                .upsert_session(name, host, Some(pid), None, 1, 1, "running", None)
                .unwrap();
            s.conn_for_test()
                .execute(
                    "UPDATE sessions SET worktree_key = 'feat' WHERE id = ?1",
                    [id],
                )
                .unwrap();
            id
        };
        let source = mk("src", "h");
        let review = mk("src-review", "h");
        assert_eq!(tree_of(&s, review, None).unwrap(), None);
        // Another host's checkout of the branch is not this tree.
        s.upsert_worktree_on("other", pid, "feat", "/x/r-feat", Some("feat"))
            .unwrap();
        assert_eq!(tree_of(&s, review, None).unwrap(), None);
        let wid = s
            .upsert_worktree_on("h", pid, "feat", "/tmp/o/r-feat", Some("feat"))
            .unwrap();
        s.link_session_worktree(source, wid).unwrap();
        // The source was killed (and reaped) while its review ran: the tree
        // stayed, and the review's key still names it.
        s.mark_session_killed(source, 5).unwrap();
        s.conn_for_test()
            .execute("DELETE FROM sessions WHERE id = ?1", [source])
            .unwrap();
        assert_eq!(tree_of(&s, review, None).unwrap(), Some(wid));
        assert!(!tree_shared_with_another_session(&s, review, Some(wid)).unwrap());
        assert_eq!(
            removable_worktree(&s, Some(wid), Some("/tmp/o/r")).unwrap(),
            Some((wid, "/tmp/o/r-feat".to_string()))
        );
        // A link of its own wins.
        assert_eq!(tree_of(&s, review, Some(99)).unwrap(), Some(99));
    }

    #[test]
    fn a_reply_with_no_echo_in_the_pane_is_read() {
        // Claude Code folds a long paste into one line, so the reply's
        // marker is the only one in the capture.
        let pane = "> [Pasted text #1 +12 lines]\n● Done.\n  SAFE_REMOVE_READY_0badf00d\n";
        assert_eq!(scan_pane_for_marker(pane, "0badf00d"), MarkerOutcome::Ready);
    }

    #[test]
    fn an_earlier_request_echo_does_not_anchor_this_one() {
        // A retry: the first request's echo and failure are above, with
        // another nonce; only this nonce's echo anchors.
        let pane = format!(
            "{}SAFE_REMOVE_FAILED_11111111: conflict\n{}",
            echoed_prompt("11111111"),
            echoed_prompt("22222222")
        );
        assert_eq!(
            scan_pane_for_marker(&pane, "22222222"),
            MarkerOutcome::NotYet
        );
    }

    #[test]
    fn the_main_checkout_is_never_the_tree_to_remove() {
        // A session linked to the `main` row, or to a row at the project
        // base, has nothing to `git worktree remove`: the clone itself.
        let s = Store::open_in_memory().unwrap();
        s.upsert_host("local").unwrap();
        let pid = s.upsert_project("o", "r", "/p/o/r").unwrap();
        let main = s
            .upsert_worktree(pid, "main", "/p/o/r", Some("main"))
            .unwrap();
        let at_base = s
            .upsert_worktree(pid, "root-alias", "/p/o/r", Some("main"))
            .unwrap();
        let feature = s
            .upsert_worktree(pid, "abc-1", "/p/o/r/.worktrees/abc-1", Some("abc-1"))
            .unwrap();
        let base = Some("/p/o/r");
        assert_eq!(removable_worktree(&s, None, base).unwrap(), None);
        assert_eq!(removable_worktree(&s, Some(9999), base).unwrap(), None);
        assert_eq!(removable_worktree(&s, Some(main), base).unwrap(), None);
        assert_eq!(removable_worktree(&s, Some(main), None).unwrap(), None);
        assert_eq!(removable_worktree(&s, Some(at_base), base).unwrap(), None);
        assert_eq!(
            removable_worktree(&s, Some(feature), base).unwrap(),
            Some((feature, "/p/o/r/.worktrees/abc-1".to_string()))
        );
    }

    #[test]
    fn scan_returns_not_yet_when_no_marker_at_all() {
        let pane = "nothing relevant here";
        assert_eq!(scan_pane_for_marker(pane, "n1"), MarkerOutcome::NotYet);
    }

    #[test]
    fn the_marker_check_targets_the_row_the_stop_resolved_to() {
        // Two rows share one claude id; the Stop resolved (by pane) to the
        // one with the safe-kill in flight, and the check must read it.
        let s = Store::open_in_memory().unwrap();
        s.upsert_host("local").unwrap();
        let other = s
            .upsert_session("other", "local", None, None, 0, 0, "running", None)
            .unwrap();
        let killed = s
            .upsert_session("killed", "local", None, None, 0, 0, "running", None)
            .unwrap();
        for id in [other, killed] {
            s.set_claude_session_id(id, "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa")
                .unwrap();
        }
        s.set_safe_kill_requested(killed, "n1", 0).unwrap();
        let t = marker_check_target(&s, killed).unwrap().unwrap();
        assert_eq!((t.session_id, t.tmux_name.as_str()), (killed, "killed"));
        assert_eq!(t.nonce, "n1");
        assert!(marker_check_target(&s, other).unwrap().is_none());
    }

    /// Review r3: the safe-kill prompt ends with Enter, so a session showing
    /// a dialog or stuck is refused before anything is stamped or typed.
    #[tokio::test]
    async fn safe_kill_refuses_a_session_waiting_on_a_dialog() {
        for (status, stuck) in [("blocked", None), ("idle", Some("trust"))] {
            let s = Store::open_in_memory().unwrap();
            s.upsert_host("mac").unwrap();
            let id = s
                .upsert_session("w", "mac", None, None, 0, 0, "running", None)
                .unwrap();
            s.conn_ref()
                .execute(
                    "UPDATE sessions SET claude_status = ?2, stuck_kind = ?3 WHERE id = ?1",
                    rusqlite::params![id, status, stuck],
                )
                .unwrap();
            let store = Mutex::new(s);
            let ssh = Arc::new(SshClient::new());
            let err = safe_kill_session(
                SafeKillSessionArgs {
                    host_alias: "mac".into(),
                    tmux_name: "w".into(),
                },
                &store,
                &ssh,
            )
            .await
            .expect_err("Enter would answer the dialog");
            assert_eq!(
                err.code,
                codes::E_INVALID_STATE,
                "{status}: {}",
                err.message
            );
            let row = lock(&store)
                .unwrap()
                .get_session_by_id(id)
                .unwrap()
                .unwrap();
            assert!(
                row.safe_kill_state.is_none(),
                "{status}: nothing was stamped"
            );
        }
    }

    /// Reviews w04-1 / w17-2: a shell session (and a pane-less row) has no
    /// agent to ask; nothing is stamped or typed into it.
    #[tokio::test]
    async fn safe_kill_refuses_a_shell_and_a_pane_less_row() {
        for kind in ["shell", "bg"] {
            let s = Store::open_in_memory().unwrap();
            s.upsert_host("mac").unwrap();
            let id = s
                .upsert_session("w", "mac", None, None, 0, 0, "running", None)
                .unwrap();
            s.conn_ref()
                .execute(
                    "UPDATE sessions SET kind = ?2, claude_status = 'idle' WHERE id = ?1",
                    rusqlite::params![id, kind],
                )
                .unwrap();
            let store = Mutex::new(s);
            let ssh = Arc::new(SshClient::new());
            let err = safe_kill_session(
                SafeKillSessionArgs {
                    host_alias: "mac".into(),
                    tmux_name: "w".into(),
                },
                &store,
                &ssh,
            )
            .await
            .expect_err("no agent to ask");
            assert_eq!(err.code, codes::E_INVALID_STATE, "{kind}: {}", err.message);
            let row = lock(&store)
                .unwrap()
                .get_session_by_id(id)
                .unwrap()
                .unwrap();
            assert!(row.safe_kill_state.is_none(), "{kind}: nothing was stamped");
        }
    }

    /// Review r5: a dialog that opens while the safe-kill waits on the
    /// session's typing lane is caught by the re-check on the row read in
    /// the lane: nothing typed, the request rolled back, the moment free.
    #[tokio::test]
    async fn safe_kill_refuses_a_dialog_that_opened_while_it_waited_on_the_lane() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_host("mac").unwrap();
        let id = s
            .upsert_session("w", "mac", None, None, 0, 0, "running", None)
            .unwrap();
        let now = now_secs();
        s.conn_ref()
            .execute(
                "UPDATE sessions SET claude_status = 'idle', idle_since = ?2 WHERE id = ?1",
                rusqlite::params![id, now - 30],
            )
            .unwrap();
        let store = Mutex::new(s);
        let ssh = Arc::new(SshClient::new());
        let lane = crate::service::sessions::deferred::typing_lane(&store, id).await;
        let kill = safe_kill_session(
            SafeKillSessionArgs {
                host_alias: "mac".into(),
                tmux_name: "w".into(),
            },
            &store,
            &ssh,
        );
        let open_dialog = async {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            lock(&store)
                .unwrap()
                .conn_ref()
                .execute(
                    "UPDATE sessions SET claude_status = 'blocked' WHERE id = ?1",
                    [id],
                )
                .unwrap();
            drop(lane);
        };
        let (res, ()) = tokio::join!(kill, open_dialog);
        let err = res.expect_err("Enter would answer the dialog");
        assert_eq!(err.code, codes::E_INVALID_STATE, "{}", err.message);
        let row = lock(&store)
            .unwrap()
            .get_session_by_id(id)
            .unwrap()
            .unwrap();
        assert!(row.safe_kill_state.is_none(), "the request was rolled back");
        assert_eq!(
            lock(&store).unwrap().latest_deferred_claim_at(id).unwrap(),
            None,
            "the idle moment it claimed was handed back"
        );
    }

    /// Review r5: a send that may have typed the safe-kill prompt keeps the
    /// request stamped, so its marker is acted on; one that typed nothing
    /// rolls it back for a retry.
    #[test]
    fn a_failed_safe_kill_send_keeps_the_request_only_when_it_may_have_typed() {
        for (code, kept) in [
            (codes::E_TMUX, false),
            (codes::E_TIMEOUT, true),
            (codes::E_SSH_TIMEOUT, true),
        ] {
            let s = Store::open_in_memory().unwrap();
            s.upsert_host("mac").unwrap();
            let id = s
                .upsert_session("w", "mac", None, None, 0, 0, "running", None)
                .unwrap();
            s.set_safe_kill_requested(id, "n0nce", now_secs()).unwrap();
            let store = Mutex::new(s);
            settle_failed_request(&store, id, &IpcError::new(code, "x"));
            let row = lock(&store)
                .unwrap()
                .get_session_by_id(id)
                .unwrap()
                .unwrap();
            assert_eq!(
                row.safe_kill_state.as_deref() == Some("requested"),
                kept,
                "{code}"
            );
        }
    }

    /// Review w25-10: safe-kill ends in a forced kill, so it refuses the
    /// registered fleet controller as kill/recreate/restart do, before it
    /// stamps the row or types anything into the pane.
    #[tokio::test]
    async fn safe_kill_refuses_the_fleet_controller() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_host("mac").unwrap();
        s.upsert_session("ctl", "mac", None, None, 0, 0, "running", None)
            .unwrap();
        s.set_controller("mac", "ctl").unwrap();
        let store = Mutex::new(s);
        let ssh = Arc::new(SshClient::new());
        let err = safe_kill_session(
            SafeKillSessionArgs {
                host_alias: "mac".into(),
                tmux_name: "ctl".into(),
            },
            &store,
            &ssh,
        )
        .await
        .expect_err("the controller is protected");
        assert_eq!(err.code, codes::E_SELF_TARGET, "{}", err.message);
        assert!(err.message.contains("force=true"), "{}", err.message);
        let row = lock(&store)
            .unwrap()
            .get_session("ctl", "mac")
            .unwrap()
            .unwrap();
        assert!(row.safe_kill_state.is_none(), "nothing was stamped");
    }
}

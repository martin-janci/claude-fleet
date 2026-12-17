//! PR shepherd: watch the pull requests fleet's own sessions opened and ask
//! the session that opened one to fix it when it conflicts with its base,
//! falls behind, or goes red. Design:
//! `docs/superpowers/specs/2026-10-08-pr-shepherd-design.md`.
//!
//! **Nothing happens without a person's rule.** A project with no row in
//! `pr_shepherd_rules` (migration 136) is never looked at, and only a person
//! writes that row (`fleet-hub shepherd grant`). The rule's level says how
//! far the shepherd goes:
//!
//! | level   | what the shepherd does                                       |
//! |---------|--------------------------------------------------------------|
//! | `watch` | records the episode on the session's timeline, sends nothing |
//! | `nudge` | also sends the session's own Claude one fix prompt           |
//! | `merge` | also merges a green PR, one per project at a time (`merge.rs`) |
//!
//! It reads what the reconcile pass already probed (`sessions.pr_evidence`,
//! the PR probe in `outcome.rs`): no extra GitHub call. An **episode** is one
//! problem on one pushed commit, keyed `(session, head commit, condition)`,
//! and the shepherd acts on an episode at most once: a push that fixes or
//! changes things is a new head and so a new episode.
//!
//! A nudge waits for a quiet session (idle for [`IDLE_GRACE_SECS`], no
//! pending question, not stuck, nobody attached to the pane) and for the
//! worktree to match the PR's head (local commits not yet pushed mean a fix
//! is under way). A session gets at most [`MAX_NUDGES_PER_DAY`] nudges per
//! 24 h; past that the episode is recorded `skipped:budget` and left to a
//! person. The registered controller session is never nudged.
//!
//! The planner is pure; the executor is injected, as in `playbooks.rs`.

pub mod admin;
pub mod merge;
pub mod prompts;
#[cfg(test)]
mod tests;

use crate::ipc_error::IpcError;
use crate::service::outcome::PrEvidence;
use crate::ssh::SshClient;
use crate::store::{SessionRow, ShepherdEpisodeRow, ShepherdMergeRow, ShepherdRuleRow, Store};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

/// How long a session must have been idle before it is nudged: a turn that
/// just ended may be about to push.
pub const IDLE_GRACE_SECS: i64 = 60;

/// Nudges one session may get per [`NUDGE_WINDOW_SECS`].
pub const MAX_NUDGES_PER_DAY: u32 = 3;

pub const NUDGE_WINDOW_SECS: i64 = 86_400;

/// What is wrong with a PR, in the order the shepherd deals with it: a
/// conflicting PR's CI is moot until the conflict is gone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Condition {
    Conflict,
    Behind,
    CiRed,
}

impl Condition {
    pub fn as_str(self) -> &'static str {
        match self {
            Condition::Conflict => "conflict",
            Condition::Behind => "behind",
            Condition::CiRed => "ci_red",
        }
    }
}

/// The one condition the shepherd would act on for this PR reading, or
/// `None` when nothing is wrong (or the PR is merged or closed).
pub fn condition_of(ev: &PrEvidence) -> Option<Condition> {
    if ev.is_finished() {
        return None;
    }
    match ev.merge_state.as_deref() {
        Some("DIRTY") => return Some(Condition::Conflict),
        Some("BEHIND") => return Some(Condition::Behind),
        _ => {}
    }
    (ev.checks.failing_total > 0).then_some(Condition::CiRed)
}

/// The parts of a session row the planner reads.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub session_id: i64,
    pub host_alias: String,
    pub tmux_name: String,
    pub project_id: i64,
    /// The session's org, for Jev's consent (step 4).
    pub org_id: Option<i64>,
    pub pr_url: Option<String>,
    pub evidence: PrEvidence,
    /// A live tmux session with a pane fleet can type into.
    pub live: bool,
    /// Its kind has no pane at all (it can never be nudged), as opposed to
    /// a session that is not running for now (a ghost auto-restore may
    /// bring back, w40-5).
    pub paneless: bool,
    /// Mid-turn, blocked on a question or stuck: not now.
    pub busy: bool,
    pub idle_since: Option<i64>,
    pub is_controller: bool,
    /// When the PR was last really read (`sessions.pr_checked_at`). A
    /// failed probe keeps the stored evidence, so without this the
    /// shepherd acted on a reading of any age (w17-7).
    pub checked_at: Option<i64>,
}

impl Candidate {
    /// `None` for a row with no project or no PR reading.
    pub fn from_row(r: &SessionRow, controller: Option<&(String, String)>) -> Option<Self> {
        let project_id = r.project_id?;
        let evidence = r.pr_evidence.clone()?;
        let busy = matches!(
            r.claude_status.as_deref(),
            Some("working") | Some("blocked")
        ) || r.pending_input.is_some()
            || r.stuck_kind.is_some();
        Some(Candidate {
            session_id: r.id,
            host_alias: r.host_alias.clone(),
            tmux_name: r.tmux_name.clone(),
            project_id,
            org_id: r.org_id,
            pr_url: r.pr_url.clone(),
            evidence,
            live: r.status == "running" && !crate::store::has_no_pane(&r.kind),
            paneless: crate::store::has_no_pane(&r.kind),
            busy,
            idle_since: r.idle_since,
            is_controller: controller.is_some_and(|(h, t)| h == &r.host_alias && t == &r.tmux_name),
            checked_at: r.pr_checked_at,
        })
    }
}

/// The candidate's PR reading is older than
/// [`PR_EVIDENCE_STALE_SECS`](crate::service::outcome::PR_EVIDENCE_STALE_SECS).
/// A reading with no stamp (a row from before the stamp) is not judged old.
pub(crate) fn stale_reading(c: &Candidate, now: i64) -> bool {
    c.checked_at
        .is_some_and(|t| now - t > crate::service::outcome::PR_EVIDENCE_STALE_SECS)
}

/// What the shepherd does about one episode this tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Record the episode with this outcome and send nothing.
    Record(String),
    /// Send this prompt, then record the outcome of the send.
    Nudge(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Planned {
    pub session_id: i64,
    pub host_alias: String,
    pub tmux_name: String,
    pub head_oid: String,
    pub pr_url: Option<String>,
    pub condition: Condition,
    pub action: Action,
    /// For Jev's `pr_triage` (step 4), asked once the episode is recorded.
    pub org_id: Option<i64>,
    pub evidence: PrEvidence,
    /// Its project, whose rule is read again before a nudge goes out.
    pub project_id: i64,
}

/// What the planner needs besides the candidates, read under one lock.
#[derive(Debug, Default)]
pub struct Seen {
    /// Episodes already recorded: `(session, head, condition)`.
    pub episodes: HashSet<(i64, String, &'static str)>,
    /// Nudges per session within [`NUDGE_WINDOW_SECS`].
    pub nudges: HashMap<i64, u32>,
    /// Heads the merge queue already tried: `(session, head)`.
    pub merges_tried: HashSet<(i64, String)>,
    /// When the merge queue last acted on each project.
    pub last_merge: HashMap<i64, i64>,
    /// `(session, head, condition)` whose PR another session was already
    /// nudged about, in an earlier tick (w40-1).
    pub nudged_elsewhere: HashSet<(i64, String, &'static str)>,
    /// When a nudge last found a person attached to the session's pane,
    /// by `(session, head, condition)` (review w30-5).
    pub attached: HashMap<(i64, String, &'static str), i64>,
}

/// How long a pane found attached is left alone before it is probed
/// again (review w30-5): each probe is an SSH round trip per tick.
pub const ATTACHED_RECHECK_SECS: i64 = crate::service::outcome::PR_PROBE_TTL.as_secs() as i64;

type AttachedKey = (usize, i64, String, &'static str);

/// Process-local: when a nudge found a person attached, keyed by the store
/// (parallel tests keep their own) and `(session, head, condition)`.
fn attached_seen() -> &'static Mutex<HashMap<AttachedKey, i64>> {
    static SEEN: std::sync::OnceLock<Mutex<HashMap<AttachedKey, i64>>> = std::sync::OnceLock::new();
    SEEN.get_or_init(Default::default)
}

fn store_key(s: &Store) -> usize {
    s as *const Store as usize
}

/// What the planner makes of one candidate this tick.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Judged {
    /// Nothing to do about it, in words: no rule, nothing wrong, or this
    /// episode is already recorded.
    Ignored(String),
    /// Something to do, not yet ripe, in words: looked at again next tick.
    Waiting(String),
    /// Do this.
    Act(Box<Planned>),
}

/// Pure: decide what to do this tick. `rules` are the rules in force,
/// by project id. A candidate whose episode is not yet ripe (the session
/// is busy, just went idle, or holds unpushed commits) gets nothing and is
/// looked at again next tick.
pub fn plan(
    candidates: &[Candidate],
    rules: &HashMap<i64, ShepherdRuleRow>,
    seen: &Seen,
    now: i64,
) -> Vec<Planned> {
    let mut planned: Vec<Planned> = candidates
        .iter()
        .filter_map(|c| match judge(c, rules, seen, now) {
            Judged::Act(p) => Some(*p),
            _ => None,
        })
        .collect();
    // One nudge per pull request (w17-4): two sessions on the same PR (a
    // second session in one worktree, or the branch checked out on two
    // hosts) would both be told to merge the base and push, at once. The
    // lowest session id is nudged; the others' episodes are recorded.
    let mut nudged: HashMap<String, i64> = HashMap::new();
    for p in &planned {
        if let (Action::Nudge(_), Some(url)) = (&p.action, &p.pr_url) {
            let first = nudged.entry(url.clone()).or_insert(p.session_id);
            *first = (*first).min(p.session_id);
        }
    }
    for p in &mut planned {
        if let (Action::Nudge(_), Some(url)) = (&p.action, &p.pr_url) {
            if nudged.get(url).is_some_and(|first| *first != p.session_id) {
                p.action = Action::Record("skipped:other_session".into());
            }
        }
    }
    planned
}

/// Pure: [`plan`] for one candidate, saying why when it does nothing.
pub fn judge(
    c: &Candidate,
    rules: &HashMap<i64, ShepherdRuleRow>,
    seen: &Seen,
    now: i64,
) -> Judged {
    let Some(rule) = rules.get(&c.project_id) else {
        return Judged::Ignored("its project has no rule in force".into());
    };
    let Some(condition) = condition_of(&c.evidence) else {
        return Judged::Ignored("its PR has no conflict, is not behind and is not red".into());
    };
    let Some(head) = c.evidence.head_oid.clone().filter(|h| !h.is_empty()) else {
        return Judged::Ignored("its PR reading has no head commit".into());
    };
    if seen
        .episodes
        .contains(&(c.session_id, head.clone(), condition.as_str()))
    {
        return Judged::Ignored(format!(
            "its {} on {} is already recorded: a new push starts a new episode",
            condition.as_str(),
            short(&head)
        ));
    }
    // A reading that old describes a PR that may have moved since (a
    // probe that fails keeps the stored one): wait for a fresh one.
    if stale_reading(c, now) {
        return Judged::Waiting("its PR reading is too old to act on".into());
    }
    // The worktree is ahead of what GitHub judged: a fix is under way,
    // and this reading is about to be stale.
    let unpushed = c.evidence.ahead.is_some_and(|a| a > 0)
        || c.evidence
            .local_head
            .as_deref()
            .is_some_and(|l| !l.is_empty() && l != head);
    if unpushed {
        return Judged::Waiting("its worktree holds commits not pushed yet".into());
    }
    let action = if rule.level == "watch" {
        Action::Record("watched".into())
    } else if seen
        .nudged_elsewhere
        .contains(&(c.session_id, head.clone(), condition.as_str()))
    {
        Action::Record("skipped:other_session".into())
    } else if !c.live && c.paneless {
        Action::Record("skipped:no_session".into())
    } else if !c.live {
        // A ghost or lost session can come back under the same id; a skip
        // recorded now would be final for this head (w40-5). The staleness
        // check above takes over if it never does.
        return Judged::Waiting("its session is not running".into());
    } else if c.is_controller {
        Action::Record("skipped:controller".into())
    } else if c.busy {
        return Judged::Waiting("it is mid-turn, asking a question or stuck".into());
    } else if c.idle_since.is_none_or(|t| now - t < IDLE_GRACE_SECS) {
        return Judged::Waiting(format!("it has not been idle for {IDLE_GRACE_SECS} s yet"));
    } else if seen.nudges.get(&c.session_id).copied().unwrap_or(0) >= MAX_NUDGES_PER_DAY {
        Action::Record("skipped:budget".into())
    } else if seen
        .attached
        .get(&(c.session_id, head.clone(), condition.as_str()))
        .is_some_and(|at| now - at < ATTACHED_RECHECK_SECS)
    {
        return Judged::Waiting("a person is attached to its pane".into());
    } else {
        let failing: Vec<String> = c
            .evidence
            .checks
            .failing
            .iter()
            .map(|f| f.name.clone())
            .collect();
        Action::Nudge(prompts::prompt_for(
            condition,
            c.pr_url.as_deref(),
            &head,
            &failing,
            rule.recipes.as_deref(),
        ))
    };
    Judged::Act(Box::new(Planned {
        session_id: c.session_id,
        host_alias: c.host_alias.clone(),
        tmux_name: c.tmux_name.clone(),
        head_oid: head,
        pr_url: c.pr_url.clone(),
        condition,
        action,
        org_id: c.org_id,
        evidence: c.evidence.clone(),
        project_id: c.project_id,
    }))
}

/// A commit's first 8 characters.
fn short(oid: &str) -> &str {
    oid.get(..8).unwrap_or(oid)
}

/// One session in a project with a rule, as `pr_shepherd { action:
/// explain }` reads it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SessionVerdict {
    pub session_id: i64,
    pub host_alias: String,
    pub tmux_name: String,
    pub project_id: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_url: Option<String>,
    /// conflict | behind | ci_red, when its PR has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    /// `ignored` | `waiting` | `acts`.
    pub verdict: String,
    /// Why, or what it would do: `nudge`, or the outcome it would record.
    pub detail: String,
    /// At the `merge` level only: `ready`, or why the merge queue does not
    /// take its PR (`merge::merge_wait`), e.g. `not_clean: ...` (w17-8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge: Option<String>,
}

/// `pr_shepherd { action: explain }`: what the next tick would make of
/// each session in a project with a rule in force, and why. Nothing is sent.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ShepherdExplain {
    /// `automation.paused`: the shepherd sends and merges nothing.
    pub automation_paused: bool,
    /// The `pr_shepherd` loop in the process that answered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduler: Option<crate::service::loops::LoopHealth>,
    #[serde(default)]
    pub sessions: Vec<SessionVerdict>,
}

/// [`ShepherdExplain`], from a store the caller holds.
pub fn explain(s: &Store, now: i64) -> ShepherdExplain {
    let (candidates, rules, seen) = snapshot(s, now);
    let mut sessions = Vec::new();
    // A session in a ruled project with no PR reading is no candidate:
    // say so, rather than leave it out.
    let read: HashSet<i64> = candidates.iter().map(|c| c.session_id).collect();
    for r in s.list_all_sessions().unwrap_or_default() {
        let Some(pid) = r.project_id.filter(|p| rules.contains_key(p)) else {
            continue;
        };
        if !read.contains(&r.id) {
            sessions.push(SessionVerdict {
                session_id: r.id,
                host_alias: r.host_alias.clone(),
                tmux_name: r.tmux_name.clone(),
                project_id: pid,
                pr_url: r.pr_url.clone(),
                condition: None,
                verdict: "ignored".into(),
                detail: "reconcile has no PR reading for it yet".into(),
                merge: None,
            });
        }
    }
    for c in &candidates {
        let (verdict, detail) = match judge(c, &rules, &seen, now) {
            Judged::Ignored(why) => ("ignored", why),
            Judged::Waiting(why) => ("waiting", why),
            Judged::Act(p) => (
                "acts",
                match p.action {
                    Action::Nudge(_) => "nudge: send its session one fix prompt".to_string(),
                    Action::Record(o) => format!("record {o}"),
                },
            ),
        };
        sessions.push(SessionVerdict {
            session_id: c.session_id,
            host_alias: c.host_alias.clone(),
            tmux_name: c.tmux_name.clone(),
            project_id: c.project_id,
            pr_url: c.pr_url.clone(),
            condition: condition_of(&c.evidence).map(|k| k.as_str().to_string()),
            verdict: verdict.into(),
            detail,
            merge: (rules.get(&c.project_id).map(|r| r.level.as_str()) == Some("merge")).then(
                || {
                    merge::merge_wait(c, &seen.merges_tried, &seen.last_merge, now)
                        .unwrap_or_else(|| "ready".into())
                },
            ),
        });
    }
    sessions.sort_by_key(|v| v.session_id);
    ShepherdExplain {
        automation_paused: crate::service::loops::paused(s),
        scheduler: crate::service::loops::registry()
            .snapshot()
            .into_iter()
            .find(|l| l.name == "pr_shepherd"),
        sessions,
    }
}

/// What a send did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NudgeOutcome {
    Sent,
    /// A person is attached to the pane; nothing was typed. The episode is
    /// left open and tried again on a later tick.
    Attached,
    /// The session turned busy (a dialog, a move) between the plan and the
    /// send; nothing was typed, and the next tick plans it again.
    NotNow,
    /// The attach probe failed (no such pane): nothing was typed.
    NoPane,
}

/// What a merge attempt did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeOutcome {
    Merged,
    /// GitHub's live answer disagreed with the stored reading; nothing was
    /// merged. The reason is a vocabulary word ([`merge::live_refusal`]).
    Refused(String),
}

/// The shepherd's side effects, injected so the runner is testable.
#[async_trait::async_trait]
pub trait ShepherdExec: Send + Sync {
    async fn nudge(
        &self,
        host_alias: &str,
        tmux_name: &str,
        prompt: &str,
    ) -> Result<NudgeOutcome, IpcError>;

    /// Ask GitHub again and merge only if it agrees (see `merge.rs`).
    async fn merge_if_green(
        &self,
        host_alias: &str,
        pr_url: &str,
        head_oid: &str,
    ) -> Result<MergeOutcome, IpcError>;

    /// A new episode was recorded: Jev's `pr_triage` (step 4) may ask what
    /// it needs, in shadow. Must not hold up the tick. Default: nothing.
    async fn triage(
        &self,
        _session_id: i64,
        _org_id: Option<i64>,
        _condition: Condition,
        _evidence: &PrEvidence,
    ) {
    }
}

/// Production executor: skip an attached pane (as `press_enter` does), else
/// deliver the prompt as fleet's own (`send_system_prompt`).
pub struct RealShepherdExec {
    pub store: Arc<Mutex<Store>>,
    pub ssh: Arc<SshClient>,
}

#[async_trait::async_trait]
impl ShepherdExec for RealShepherdExec {
    async fn triage(
        &self,
        session_id: i64,
        org_id: Option<i64>,
        condition: Condition,
        evidence: &PrEvidence,
    ) {
        let off = match self.store.lock() {
            Ok(s) => {
                crate::service::decide::FeatureMode::of(
                    &s,
                    crate::service::decide::Feature::PrTriage,
                ) == crate::service::decide::FeatureMode::Off
            }
            Err(_) => true,
        };
        if off {
            return;
        }
        let ctx = crate::service::decide::DecideCtx::jev(Arc::clone(&self.store));
        let evidence = evidence.clone();
        crate::rt::spawn(async move {
            crate::service::decide::pr_triage::triage(
                &ctx, session_id, org_id, condition, &evidence,
            )
            .await;
        });
    }

    async fn nudge(
        &self,
        host_alias: &str,
        tmux_name: &str,
        prompt: &str,
    ) -> Result<NudgeOutcome, IpcError> {
        crate::validate::tmux_name_addressable(tmux_name)?;
        let attached = crate::service::sessions::run_host_script(
            &self.ssh,
            host_alias,
            &crate::service::playbooks::attached_probe_script(tmux_name),
            std::time::Duration::from_secs(10),
        )
        .await?;
        // A probe that fails found no pane, which is not a person attached
        // (review w30-5): tried again next tick.
        if !attached.status.success() {
            return Ok(NudgeOutcome::NoPane);
        }
        if crate::service::playbooks::pane_is_attached(&String::from_utf8_lossy(&attached.stdout)) {
            return Ok(NudgeOutcome::Attached);
        }
        // A dialog that opened since the tick's snapshot is "not now", as
        // an attached pane is: recorded `failed:`, it spent the episode for
        // this head (review w44-4).
        match crate::service::sessions::send_system_prompt_in_lane_unless_busy(
            host_alias,
            tmux_name,
            prompt,
            true,
            &self.store,
            &self.ssh,
        )
        .await?
        {
            crate::service::sessions::LaneSend::Sent => Ok(NudgeOutcome::Sent),
            crate::service::sessions::LaneSend::NotNow(_) => Ok(NudgeOutcome::NotNow),
        }
    }

    async fn merge_if_green(
        &self,
        host_alias: &str,
        pr_url: &str,
        head_oid: &str,
    ) -> Result<MergeOutcome, IpcError> {
        let timeout = std::time::Duration::from_secs(60);
        let view = crate::service::sessions::run_host_script(
            &self.ssh,
            host_alias,
            &merge::view_script(pr_url)?,
            timeout,
        )
        .await;
        // The live read failing (SSH, a timeout, GitHub's 502 or rate
        // limit) is not a merge that failed: nothing was attempted. A
        // refusal is retried after `REFUSAL_RETRY_SECS`; an `Err` here was
        // recorded `failed:` and final for the head, so a green PR waited
        // for a push that would never come (w17-5).
        let view = match view {
            Ok(v) if v.status.success() => v,
            Ok(v) => {
                tracing::warn!(
                    host = %host_alias,
                    pr = %pr_url,
                    error = %String::from_utf8_lossy(&v.stderr).trim(),
                    "[pr_shepherd] the live PR read failed; the merge waits"
                );
                return Ok(MergeOutcome::Refused("view_failed".into()));
            }
            Err(e) => {
                tracing::warn!(host = %host_alias, pr = %pr_url, error = %e, "[pr_shepherd] the live PR read failed; the merge waits");
                return Ok(MergeOutcome::Refused("view_failed".into()));
            }
        };
        if let Some(why) = merge::live_refusal(&String::from_utf8_lossy(&view.stdout), head_oid) {
            return Ok(MergeOutcome::Refused(why));
        }
        // A merge call that met a passing failure (the SSH link, GitHub's
        // 5xx or rate limit, a base that moved under it) is retried after
        // `REFUSAL_RETRY_SECS` like a refusal, not recorded `failed:` and
        // final for the head (w32-5). Each retry re-reads the PR live first,
        // and `--match-head-commit` guards the merge itself.
        let out = match crate::service::sessions::run_host_script(
            &self.ssh,
            host_alias,
            &merge::merge_script(pr_url, head_oid)?,
            timeout,
        )
        .await
        {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!(host = %host_alias, pr = %pr_url, error = %e, "[pr_shepherd] the merge call failed; it is tried again");
                return Ok(MergeOutcome::Refused("merge_failed".into()));
            }
        };
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if merge_failure_is_passing(&stderr) {
                tracing::warn!(host = %host_alias, pr = %pr_url, error = %stderr, "[pr_shepherd] the merge call failed; it is tried again");
                return Ok(MergeOutcome::Refused("merge_failed".into()));
            }
            return Err(IpcError::new(crate::ipc_error::codes::E_SHELL, stderr));
        }
        Ok(MergeOutcome::Merged)
    }
}

/// `gh pr merge`'s stderr names a failure that may pass on its own: GitHub's
/// 5xx, a rate limit, the network, or a base branch that moved meanwhile.
pub(crate) fn merge_failure_is_passing(stderr: &str) -> bool {
    let e = stderr.to_ascii_lowercase();
    [
        "http 500",
        "http 502",
        "http 503",
        "http 504",
        "rate limit",
        "timed out",
        "timeout",
        "error connecting",
        "connection reset",
        "connection refused",
        "base branch was modified",
        "something went wrong",
    ]
    .iter()
    .any(|n| e.contains(n))
}

/// Read the rules in force, the candidates and what was seen, under one lock.
fn snapshot(s: &Store, now: i64) -> (Vec<Candidate>, HashMap<i64, ShepherdRuleRow>, Seen) {
    let rules: HashMap<i64, ShepherdRuleRow> = s
        .list_shepherd_rules()
        .unwrap_or_default()
        .into_iter()
        .filter(|r| r.active_at(now))
        .map(|r| (r.project_id, r))
        .collect();
    if rules.is_empty() {
        return (Vec::new(), rules, Seen::default());
    }
    let controller = s.get_controller().ok().flatten();
    let candidates: Vec<Candidate> = s
        .list_all_sessions()
        .unwrap_or_default()
        .iter()
        .filter_map(|r| Candidate::from_row(r, controller.as_ref()))
        .filter(|c| rules.contains_key(&c.project_id))
        .collect();
    let mut seen = Seen::default();
    for c in &candidates {
        if let Some(head) = c.evidence.head_oid.as_deref() {
            if let Ok(true) =
                s.shepherd_merge_tried(c.session_id, head, now - merge::REFUSAL_RETRY_SECS)
            {
                seen.merges_tried.insert((c.session_id, head.to_string()));
            }
        }
        if let std::collections::hash_map::Entry::Vacant(e) = seen.last_merge.entry(c.project_id) {
            if let Ok(Some(t)) = s.last_shepherd_merge_at(c.project_id) {
                e.insert(t);
            }
        }
        let (Some(cond), Some(head)) = (condition_of(&c.evidence), c.evidence.head_oid.as_deref())
        else {
            continue;
        };
        if let Ok(Some(_)) = s.shepherd_episode_outcome(c.session_id, head, cond.as_str()) {
            seen.episodes
                .insert((c.session_id, head.to_string(), cond.as_str()));
        }
        if let Some(url) = c.pr_url.as_deref() {
            if let Ok(true) = s.shepherd_pr_nudged_elsewhere(url, head, cond.as_str(), c.session_id)
            {
                seen.nudged_elsewhere
                    .insert((c.session_id, head.to_string(), cond.as_str()));
            }
        }
        if let Ok(n) = s.count_shepherd_nudges_since(c.session_id, now - NUDGE_WINDOW_SECS) {
            seen.nudges.insert(c.session_id, n);
        }
        let key = (store_key(s), c.session_id, head.to_string(), cond.as_str());
        if let Some(at) = attached_seen()
            .lock()
            .ok()
            .and_then(|m| m.get(&key).copied())
        {
            seen.attached
                .insert((c.session_id, head.to_string(), cond.as_str()), at);
        }
    }
    (candidates, rules, seen)
}

/// Whether, read now, automation is not paused and `project_id`'s rule is
/// in force at one of `levels`.
fn still_allowed(store: &Mutex<Store>, project_id: i64, levels: &[&str], now: i64) -> bool {
    let Ok(s) = store.lock() else {
        return false;
    };
    if crate::service::loops::paused(&s) {
        return false;
    }
    s.list_shepherd_rules().unwrap_or_default().iter().any(|r| {
        r.project_id == project_id && r.active_at(now) && levels.contains(&r.level.as_str())
    })
}

/// Plan and apply one tick: nudges first, then at most one merge per
/// project. Returns the number of episodes and merges recorded.
pub async fn run_with(store: &Mutex<Store>, exec: &dyn ShepherdExec, now: i64) -> usize {
    let (store_key, planned, merges) = {
        let Ok(s) = store.lock() else {
            return 0;
        };
        // Pause all (redesign 8.1): no nudge, no merge.
        if crate::service::loops::paused(&s) {
            return 0;
        }
        let (candidates, rules, seen) = snapshot(&s, now);
        let key = store_key(&s);
        // Forget what no longer applies: past the recheck, or a store gone.
        if let Ok(mut m) = attached_seen().lock() {
            m.retain(|k, at| k.0 != key || now - *at < ATTACHED_RECHECK_SECS);
        }
        (
            key,
            plan(&candidates, &rules, &seen, now),
            merge::plan_merges(
                &candidates,
                &rules,
                &seen.merges_tried,
                &seen.last_merge,
                now,
            ),
        )
    };
    let mut recorded = 0;
    for p in planned {
        // A Pause all, a `pause_all` or a rule lowered while this tick's
        // earlier actions ran over SSH stops what it planned (w40-4).
        if matches!(p.action, Action::Nudge(_))
            && !still_allowed(store, p.project_id, &["nudge", "merge"], now)
        {
            continue;
        }
        let outcome = match &p.action {
            Action::Record(o) => o.clone(),
            Action::Nudge(prompt) => match exec.nudge(&p.host_alias, &p.tmux_name, prompt).await {
                Ok(NudgeOutcome::Sent) => "nudged".to_string(),
                Ok(NudgeOutcome::Attached) => {
                    // Left alone for a while, not probed every tick, and
                    // `explain` says why (review w30-5).
                    if let Ok(mut m) = attached_seen().lock() {
                        m.insert(
                            (
                                store_key,
                                p.session_id,
                                p.head_oid.clone(),
                                p.condition.as_str(),
                            ),
                            now,
                        );
                    }
                    continue;
                }
                Ok(NudgeOutcome::NotNow | NudgeOutcome::NoPane) => continue,
                Err(e) => {
                    tracing::warn!(
                        host = %p.host_alias,
                        session = %p.tmux_name,
                        error = %e,
                        "[pr_shepherd] nudge failed"
                    );
                    format!("failed:{}", e.message)
                }
            },
        };
        tracing::info!(
            host = %p.host_alias,
            session = %p.tmux_name,
            condition = p.condition.as_str(),
            outcome = %outcome,
            "[pr_shepherd] episode"
        );
        let fresh = {
            let Ok(s) = store.lock() else {
                continue;
            };
            match s.record_shepherd_episode(&ShepherdEpisodeRow {
                session_id: p.session_id,
                head_oid: p.head_oid,
                condition: p.condition.as_str().to_string(),
                pr_url: p.pr_url,
                at: now,
                outcome,
            }) {
                Ok(fresh) => fresh,
                Err(e) => {
                    tracing::warn!(
                        session_id = p.session_id,
                        error = %e,
                        "[pr_shepherd] recording the episode failed"
                    );
                    false
                }
            }
        };
        if fresh {
            recorded += 1;
            exec.triage(p.session_id, p.org_id, p.condition, &p.evidence)
                .await;
        }
    }
    for m in merges {
        // The merges were planned before the nudges went out over SSH: a
        // Pause all pressed meanwhile stops them (review r06 F5).
        if store
            .lock()
            .map_or(true, |s| crate::service::loops::paused(&s))
        {
            break;
        }
        // The shepherd's own stop (`pause_all` deletes the rules) and a rule
        // lowered from `merge` meanwhile stop it too (w40-4).
        if !still_allowed(store, m.project_id, &["merge"], now) {
            continue;
        }
        let outcome = match exec
            .merge_if_green(&m.host_alias, &m.pr_url, &m.head_oid)
            .await
        {
            Ok(MergeOutcome::Merged) => "merged".to_string(),
            Ok(MergeOutcome::Refused(why)) => format!("skipped:{why}"),
            Err(e) => {
                tracing::warn!(
                    host = %m.host_alias,
                    pr = %m.pr_url,
                    error = %e,
                    "[pr_shepherd] merge failed"
                );
                format!("failed:{}", e.message)
            }
        };
        tracing::info!(pr = %m.pr_url, outcome = %outcome, "[pr_shepherd] merge");
        let Ok(s) = store.lock() else {
            continue;
        };
        match s.record_shepherd_merge(&ShepherdMergeRow {
            session_id: m.session_id,
            head_oid: m.head_oid,
            project_id: m.project_id,
            pr_url: m.pr_url,
            at: now,
            outcome,
        }) {
            Ok(true) => recorded += 1,
            Ok(false) => {}
            Err(e) => tracing::warn!(
                session_id = m.session_id,
                error = %e,
                "[pr_shepherd] recording the merge failed"
            ),
        }
    }
    recorded
}

/// Reconcile-tick hook: [`run`] in its own single-flight task, as
/// `gc::spawn_sweep` and `usage::spawn_collect` do. A merge awaits two `gh`
/// calls over SSH with 60 s bounds, and inline they held the tick body, which
/// skips missed ticks, so every session's status went stale behind a slow
/// GitHub (review r16). A spawn while one is still running is a no-op.
pub fn spawn_run(store: &Arc<Mutex<Store>>, ssh: &Arc<SshClient>, period: std::time::Duration) {
    use std::sync::atomic::{AtomicBool, Ordering};
    static RUNNING: AtomicBool = AtomicBool::new(false);
    struct Flight;
    impl Drop for Flight {
        fn drop(&mut self) {
            RUNNING.store(false, Ordering::SeqCst);
        }
    }
    if RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    let flight = Flight;
    let (store, ssh) = (Arc::clone(store), Arc::clone(ssh));
    crate::service::loops::kick("pr_shepherd", Some(period), async move {
        let _flight = flight;
        let n = run(&store, &ssh).await;
        if n > 0 {
            tracing::info!("pr shepherd: recorded {n} episode(s)");
        }
        crate::service::loops::report("pr_shepherd", Ok::<_, String>(()), Some(period));
    });
}

/// Tick entry point with the real executor.
pub async fn run(store: &Arc<Mutex<Store>>, ssh: &Arc<SshClient>) -> usize {
    let exec = RealShepherdExec {
        store: Arc::clone(store),
        ssh: Arc::clone(ssh),
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    run_with(store, &exec, now).await
}

//! "Since 13:20" (Orbit Fleet redesign step 11.11): a short summary of what
//! a session did since a time, for whoever watches it — a person a share
//! reaches at the Read level, or its owner (the same summary tops Details ›
//! Facts).
//!
//! * **On demand only.** A person presses Summarise; opening a session runs
//!   nothing.
//! * **Its own toggle, not Jev's consent.** The summary runs on the host's
//!   own Claude account and needs only *Catch-up summaries* and the
//!   watcher's reach (review 23b w12-7, option b). The org's consent to
//!   Jev is asked only by the check: with it at `assist`, a session whose
//!   check the gate refuses is refused before the run (`E_FORBIDDEN`).
//! * **On the session's own host and account.** The excerpt — the turns
//!   since the time, read from the transcript the Conversation tab reads —
//!   goes to one `claude -p` on the session's host, under its credential
//!   profile, with the shared [`claude_print::isolation_flags`] (no tools,
//!   no MCP, no hooks, no transcript). The run is booked in `aux_usage`
//!   ([`crate::store::AUX_ORIGIN_WATCH_SUMMARY`]).
//! * **Checked before it shows (J9).** [`summary_check::check`] asks Jev
//!   whether the transcript supports the summary; in `assist` a summary it
//!   finds unsupported, or cannot check, is not shown ([`WatchSummary::text`]
//!   is `None` and [`WatchSummary::check`] says why).
//! * **Untrusted and bounded.** The excerpt is the newest
//!   [`EXCERPT_MAX_BYTES`]; the summary is redacted and capped at
//!   [`SUMMARY_MAX_CHARS`]; nothing is stored but the run's cost and the
//!   check's decision run.

use crate::ipc_error::{codes, lock, IpcError};
use crate::service::claude_print;
use crate::service::decide::summary_check::{self, Check};
use crate::service::decide::DecideCtx;
use crate::service::headless::{self, HeadlessJob, RunAt};
use crate::service::settings;
use crate::service::transcript::{ConvItem, ConvTurn};
use crate::shell::quote;
use crate::ssh::SshExec;
use crate::store::{SessionRow, Store};
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The tag the script prints before its answer.
pub const SINCE_TAG: &str = "fleet-since=";

/// The newest bytes of the excerpt the model reads. The excerpt rides the
/// script as base64, so the remote command stays far below the 128 KiB a
/// single argument may be.
pub const EXCERPT_MAX_BYTES: usize = 40_000;

/// The longest summary kept, in characters.
pub const SUMMARY_MAX_CHARS: usize = 1_500;

/// Turns read from the transcript's tail, at most.
pub const READ_TURNS: usize = 40;

/// Characters of one turn's text kept in the excerpt.
const TURN_TEXT_MAX_CHARS: usize = 4_000;

const CONNECT: Duration = Duration::from_secs(10);
const WALL_CLOCK: Duration = Duration::from_secs(120);
const HOST_TIMEOUT_SECS: u64 = 110;
const OUTPUT_CAP_BYTES: usize = 65_536;

/// The fixed prompt. Nothing from the caller goes into it.
pub const SINCE_PROMPT: &str = "The text on stdin is an excerpt of a coding agent's session: the \
person's prompts, the agent's replies and one line per tool call. Summarise it for a teammate \
who is watching the session and missed it. At most 6 short lines: what was asked, what was \
done, and what is still open or waiting on someone. Use only the excerpt; do not invent. Plain \
text: no headings, no code fences, no preamble. Do not use tools.";

/// What `session_summary_since` answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchSummary {
    /// The summary; `None` when nothing happened since, or when the check
    /// hid it (see [`Self::check`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// What J9 said. [`Check::Off`] also when nothing ran.
    pub check: Check,
    /// The start of the window, unix seconds.
    pub since: i64,
    /// Turns in the window.
    pub turns: u32,
    /// The window reaches back past the newest [`READ_TURNS`] turns, so
    /// [`Self::turns`] and the summary cover only those (review r01).
    /// Additive: absent (false) on an older hub, and an older client ignores
    /// it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub turns_capped: bool,
    /// Where it ran; empty when nothing ran.
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub host_alias: String,
    /// When it was drafted, unix seconds.
    pub at: i64,
}

/// The session the summary runs for, read under one short lock.
#[derive(Debug, Clone)]
pub struct Plan {
    pub session_id: i64,
    pub host: String,
    pub profile: Option<String>,
    pub model: String,
    pub org_id: Option<i64>,
    pub claude_session_id: Option<String>,
}

/// The plan for `row`. The summary runs on the host's own Claude account,
/// not at TypeSafe, so it needs only its own toggle (checked by the caller)
/// and the watcher's reach; Jev's consent is asked only when the summary
/// check would hide it ([`refuse_unshowable`], review 23b w12-7).
pub fn plan(s: &Store, row: &SessionRow) -> Result<Plan, IpcError> {
    refuse_unshowable(s, row.org_id)?;
    crate::validate::host_alias(&row.host_alias)?;
    let (_, _, profile) = s.session_launch(row.id)?;
    // The account rules (review w14-2): the transcript excerpt goes to
    // this login (the host's own for a Codex or Hermes row).
    crate::service::run_login::refuse(
        s,
        row.project_id,
        &row.host_alias,
        profile.as_deref(),
        crate::store::now_unix(),
    )?;
    Ok(Plan {
        session_id: row.id,
        host: row.host_alias.clone(),
        profile: profile.filter(|p| crate::validate::claude_profile(p).is_ok()),
        model: settings::get_string_for(s, settings::WORK_SUMMARY_MODEL, row.org_id),
        org_id: row.org_id,
        claude_session_id: row.claude_session_id.clone(),
    })
}

/// With the summary check at `assist` a summary shows only once Jev passed
/// it, so one whose check the gate refuses for a policy reason (Jev off, no
/// key, the org's consent to Jev or to Claude's own text missing) would be
/// run, paid for and always hidden (review 23b w12-4). Refuse before the
/// run instead, naming what is missing. A call that fails (a time-out, the
/// breaker, the budget) still hides one: that is the check's own answer.
fn refuse_unshowable(s: &Store, org_id: Option<i64>) -> Result<(), IpcError> {
    use crate::service::decide::{Fallback, Feature, FeatureMode};
    if FeatureMode::of(s, Feature::SummaryCheck) != FeatureMode::Assist {
        return Ok(());
    }
    let missing = match crate::service::decide::gate(s, Feature::SummaryCheck, org_id) {
        Err(Fallback::NotOwner) => "this window cannot ask Jev itself (the hub it shows does)",
        Err(Fallback::FlagOff) => "Decisions (Jev) is off",
        Err(Fallback::NoKey) => "no Jev key is configured",
        Err(Fallback::OrgOff) => match org_id {
            Some(_) => {
                "this session's organisation has not allowed Jev and Claude's own text \
                 (Settings → Organisations)"
            }
            None => {
                "sessions outside every organisation are not sent to Jev, or not with \
                 Claude's own text (decide.jev.unassigned, decide.jev.unassigned_reply)"
            }
        },
        _ => return Ok(()),
    };
    Err(IpcError::new(
        codes::E_FORBIDDEN,
        format!(
            "a summary would be hidden: the summary check is on (decide.jev.summary_check = \
             assist), and {missing}"
        ),
    ))
}

/// PURE: a turn's time: its last reply, else its prompt.
fn turn_time(t: &ConvTurn) -> Option<i64> {
    t.ended_at
        .as_deref()
        .or(t.at.as_deref())
        .and_then(crate::service::account_usage::parse_rfc3339)
}

fn cut(text: &str, max: usize) -> String {
    let mut s: String = text.chars().take(max).collect();
    if text.chars().count() > max {
        s.push('…');
    }
    s
}

/// PURE: the turns that ended at or after `since`, as plain text, and how
/// many there were. A turn with no time is left out.
pub fn excerpt_since(turns: &[ConvTurn], since: i64) -> (String, u32) {
    let (out, n) = excerpt_parts(turns, since);
    (out.join("\n\n"), n)
}

/// PURE: [`excerpt_since`] held to `max_bytes`, whole turns, newest first
/// (review w14-8): the text, how many turns it holds, and whether older
/// turns of the window were left out. The window used to be cut to its
/// newest bytes without a word, so the label said "from 25 turns" over a
/// summary of the last few, and the check compared it against text the
/// model never saw. The newest turn is always kept, whatever its size (the
/// script cuts that one to its tail).
pub fn excerpt_within(turns: &[ConvTurn], since: i64, max_bytes: usize) -> (String, u32, bool) {
    let (parts, n) = excerpt_parts(turns, since);
    let mut kept = 0usize;
    let mut bytes = 0usize;
    for p in parts.iter().rev() {
        let add = p.len() + if kept == 0 { 0 } else { 2 };
        if kept > 0 && bytes + add > max_bytes {
            break;
        }
        bytes += add;
        kept += 1;
    }
    let text = parts[parts.len() - kept..].join("\n\n");
    (text, kept as u32, (kept as u32) < n)
}

/// PURE: one text per turn that ended at or after `since`, oldest first,
/// and how many there were.
fn excerpt_parts(turns: &[ConvTurn], since: i64) -> (Vec<String>, u32) {
    let mut out = Vec::new();
    let mut n = 0;
    for t in turns
        .iter()
        .filter(|t| turn_time(t).is_some_and(|at| at >= since))
    {
        n += 1;
        let mut lines = Vec::new();
        let when = t.at.as_deref().unwrap_or("");
        if let Some(p) = t.prompt.as_deref().filter(|p| !p.trim().is_empty()) {
            lines.push(format!(
                "[{when}] Person: {}",
                cut(p.trim(), TURN_TEXT_MAX_CHARS)
            ));
        }
        for item in &t.items {
            match item {
                ConvItem::Text { text } if !text.trim().is_empty() => {
                    lines.push(format!("Agent: {}", cut(text.trim(), TURN_TEXT_MAX_CHARS)));
                }
                ConvItem::Tool { summary, error, .. } => {
                    let failed = if *error { " (failed)" } else { "" };
                    lines.push(format!("  tool: {summary}{failed}"));
                }
                ConvItem::Subagent { description, .. } => {
                    lines.push(format!(
                        "  subagent: {}",
                        description.as_deref().unwrap_or("a task")
                    ));
                }
                _ => {}
            }
        }
        out.push(lines.join("\n"));
    }
    (out, n)
}

/// PURE: the script: the excerpt (its newest [`EXCERPT_MAX_BYTES`], as
/// base64) into a temp file, then one isolated `claude -p` reading it on
/// stdin. Every value is validated and quoted.
pub fn since_script(model: &str, profile: Option<&str>, excerpt: &str) -> Result<String, String> {
    if !settings::SUMMARY_MODELS.contains(&model) {
        return Err(format!("refusing summary model {model:?}"));
    }
    let agent = headless::default_agent();
    let env = match profile {
        Some(_) => format!(
            "{}{}",
            agent.login_env(profile)?,
            crate::tmux::PROFILE_API_KEY
        ),
        None => String::new(),
    };
    let b64 = base64::engine::general_purpose::STANDARD
        .encode(summary_check::tail_bytes(excerpt, EXCERPT_MAX_BYTES));
    let claude = agent.command(&HeadlessJob {
        model,
        prompt: Some(SINCE_PROMPT),
        stdin_file: Some("d"),
        fork_of: None,
        ..Default::default()
    });
    let t = SINCE_TAG;
    Ok(format!(
        "{noclaude} \
         d=$(mktemp); trap 'rm -f \"$d\"' EXIT; \
         printf %s {b64} | {{ base64 -d 2>/dev/null || base64 -D; }} >\"$d\"; \
         {env}{run}",
        noclaude = agent.missing_check(t),
        b64 = quote(&b64),
        run = claude_print::run_capped(t, &claude, HOST_TIMEOUT_SECS, OUTPUT_CAP_BYTES, false),
    ))
}

/// PURE: the summary as a person sees it: redacted, trimmed, capped.
pub fn clean_summary(text: &str) -> String {
    let redacted = crate::logging::redact(text.trim());
    redacted.chars().take(SUMMARY_MAX_CHARS).collect()
}

fn book(store: &Mutex<Store>, p: &Plan, usage: Option<&claude_print::Envelope>) {
    let row = crate::store::NewAuxUsage {
        origin: crate::store::AUX_ORIGIN_WATCH_SUMMARY,
        host_alias: p.host.clone(),
        model: p.model.clone(),
        mission_id: None,
        org_id: p.org_id,
        claude_session_id: p.claude_session_id.clone(),
        input_tokens: usage.and_then(|u| u.input_tokens),
        output_tokens: usage.and_then(|u| u.output_tokens),
        cost_micros: usage.and_then(|u| u.cost_microusd).unwrap_or(0),
        at: crate::store::now_unix(),
    };
    if let Err(e) = lock(store).and_then(|s| s.insert_aux_usage(&row)) {
        tracing::warn!(error = %e.message, "[watch_summary] cost not booked");
    }
}

/// Summarise `excerpt` (`turns` turns since `since`) on the plan's host,
/// then check it. Nothing in the window runs nothing.
pub async fn summarize_excerpt(
    store: &Mutex<Store>,
    exec: &dyn SshExec,
    decide: &DecideCtx,
    p: &Plan,
    since: i64,
    excerpt: &str,
    turns: u32,
) -> Result<WatchSummary, IpcError> {
    let mut out = WatchSummary {
        text: None,
        check: Check::Off,
        since,
        turns,
        turns_capped: false,
        model: String::new(),
        host_alias: String::new(),
        at: crate::store::now_unix(),
    };
    if turns == 0 || excerpt.trim().is_empty() {
        return Ok(out);
    }
    let script = since_script(&p.model, p.profile.as_deref(), excerpt)
        .map_err(|e| IpcError::new(codes::E_INVALID, e))?;
    let run = crate::ssh::run_shell_bounded(exec, &p.host, &script, CONNECT, WALL_CLOCK).await?;
    let stdout = String::from_utf8_lossy(&run.stdout);
    let text = match claude_print::parse_tagged(&stdout, SINCE_TAG, &["noclaude", "run"]) {
        Some(("noclaude", _)) => {
            return Err(IpcError::new(
                codes::E_CLAUDE_CLI,
                format!("claude is not on {}'s login PATH", p.host),
            ))
        }
        Some((_, t)) if !t.is_empty() => t,
        Some(_) if run.status.code() == Some(124) => {
            return Err(IpcError::new(
                codes::E_TIMEOUT,
                format!("the summary took longer than {HOST_TIMEOUT_SECS}s"),
            ))
        }
        _ if claude_print::run_signed_out(None, "", &run.stderr) => {
            return Err(claude_print::signed_out_error(
                &p.host,
                p.profile.as_deref(),
            ))
        }
        _ => {
            return Err(IpcError::new(
                codes::E_CLAUDE_CLI,
                format!(
                    "the summary run failed: {}",
                    crate::service::work::summary::last_error_line(&run.stderr)
                ),
            ))
        }
    };
    let (text, _) = headless::read_reply(
        headless::default_agent(),
        text,
        &run.stderr,
        RunAt {
            host: &p.host,
            profile: p.profile.as_deref(),
            what: "the summary run",
        },
        |usage| book(store, p, usage),
    )?;
    let summary = clean_summary(&text);
    out.check = summary_check::check(decide, p.session_id, p.org_id, &summary, excerpt).await;
    out.text = out.check.shows().then_some(summary);
    out.model = p.model.clone();
    out.host_alias = p.host.clone();
    Ok(out)
}

/// `session_summary_since`: what `row` did since `since`, for someone who
/// may read it (the caller checked the reach). The store is locked only to
/// plan; the reads and the run are off the lock.
pub async fn summarize_since(
    store: &Arc<Mutex<Store>>,
    ssh: &Arc<crate::ssh::SshClient>,
    decide: &DecideCtx,
    row: &SessionRow,
    since: i64,
) -> Result<WatchSummary, IpcError> {
    let p = {
        let s = lock(store)?;
        crate::service::settings::require_writing_help(
            &s,
            crate::service::settings::WORK_CATCH_UP_SUMMARIES,
        )?;
        plan(&s, row)?
    };
    let conv = crate::service::transcript::fetch_conversation_for_row(
        store,
        ssh,
        row,
        None,
        READ_TURNS,
        crate::service::transcript::CONV_MAX_CHARS,
        0,
    )
    .await?;
    let (excerpt, turns, left_out) = excerpt_within(&conv.turns, since, EXCERPT_MAX_BYTES);
    let mut out =
        summarize_excerpt(store, ssh.as_ref(), decide, &p, since, &excerpt, turns).await?;
    out.turns_capped = left_out || window_capped(&conv.turns, conv.truncated, since);
    Ok(out)
}

/// PURE: whether the read dropped turns that fall in the window: the read
/// was cut short and its oldest turn is already inside the window.
pub fn window_capped(turns: &[ConvTurn], truncated: bool, since: i64) -> bool {
    truncated
        && turns
            .first()
            .is_some_and(|t| turn_time(t).is_some_and(|at| at >= since))
}

#[cfg(test)]
mod tests;

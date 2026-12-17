//! Read a session's Claude Code JSONL transcript and render the last
//! assistant turn(s) as plain text (MCP-4), or as structured turns for the
//! app's Conversation tab (`session_conversation`).
//!
//! Claude Code writes one transcript per session at
//! `~/.claude/projects/<encoded cwd>/<claude_session_id>.jsonl`, where the
//! cwd is encoded by replacing every character outside `[A-Za-z0-9]` with
//! `-` (verified against a live install: `/mnt/sda4/projects/github.com/x/y/
//! .worktrees/z` → `-mnt-sda4-projects-github-com-x-y--worktrees-z`).
//!
//! The file is read over ssh (or a local `bash`) with every interpolated
//! value shell-quoted, bounded by the ssh wall clock and a byte cap; the
//! parse then keeps only `assistant` entries, splitting turns on human
//! `user` prompts. Tool calls become one summary line each so a caller gets
//! the reply text without the tool-result noise (and without the pane's
//! TUI chrome that `capture_session` returns).

use crate::ipc_error::lock;
use crate::ipc_error::{codes, IpcError};
use crate::service::fresh;
// A tag the harness wraps its own blocks in is exactly the list the hook's
// prompt reader uses (`prompt_origin::is_harness_tag`), so an entry this
// parser folds away is never stored as a conversation's first prompt, and a
// person's `<my-widget>…</my-widget>` stays their prompt in both. (A shape
// rule — "lowercase kebab-case" — used to stand in here, and the two readers
// disagreed on every tag one accepted and the other did not.)
use crate::service::prompt_origin::{self, is_harness_tag};
use crate::shell::quote;
use crate::ssh::SshClient;
use crate::store::{SessionEvent, SessionRow, Store};
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

/// Default / hard cap on the characters returned by `session_transcript`.
pub const DEFAULT_MAX_CHARS: usize = 8_000;
pub const MAX_MAX_CHARS: usize = 64_000;

/// Bytes of the JSONL tail read for a given character budget. Assistant
/// entries carry thinking signatures and usage blobs, so a turn's text is a
/// small fraction of its on-disk size.
const MIN_READ_BYTES: usize = 256 * 1024;
const MAX_READ_BYTES: usize = 4 * 1024 * 1024;

/// Wall-clock bound for the remote read. Reading a few MB over an
/// established ControlMaster is sub-second; this only bounds a wedged host.
const READ_WALL_CLOCK: std::time::Duration = std::time::Duration::from_secs(20);

/// Cap on a single tool_use summary line.
const TOOL_SUMMARY_CHARS: usize = 160;

/// Chars kept of a tool target (plus "…").
const TOOL_TARGET_MAX_CHARS: usize = 120;
/// Chars kept of a subagent's final text.
const SUBAGENT_RESULT_MAX_CHARS: usize = 1_500;
/// `tool_use` names that get their own [`ConvItem::Subagent`] item instead
/// of a plain [`ConvItem::Tool`]: a call that is a whole piece of work,
/// whose result is the part somebody scrolls back for.
///
/// `Workflow` is not a subagent — it is a script that orchestrates them —
/// but it is one of these, and it deliberately shares the `subagent` wire
/// kind rather than getting one of its own. A workflow runs for hours and
/// reports once; folded into a run of tool one-liners (and summarised as
/// `Workflow({"script":"export const meta = …` — its input carries the whole
/// script) it was the least visible thing in the turn while being the
/// largest. A new `kind` would have shown as "(unsupported item: workflow)"
/// on every phone already shipped, exactly the drift
/// `the_wire_kinds_a_phone_must_also_understand` is about; reusing this one
/// draws the block on both surfaces with no client change at all.
const BLOCK_TOOLS: [&str; 3] = ["Task", "Agent", "Workflow"];

/// Of [`BLOCK_TOOLS`], the ones that ALWAYS run in the background: their
/// `tool_result` is the launch acknowledgement, never the report, so there
/// is no ack text to recognise — the name is enough.
const ALWAYS_BACKGROUND_TOOLS: [&str; 1] = ["Workflow"];

/// The `tool_result` of a backgrounded `Agent` call is an acknowledgement
/// that the agent was launched, not its report — the report arrives later in
/// a `<task-notification>`. Recognising it keeps the block reading as running
/// until the real one lands. (A foreground `Agent` call's result IS its
/// report, which is why the text has to be read at all; see
/// [`ALWAYS_BACKGROUND_TOOLS`] for the tools that need no such test.)
const AGENT_LAUNCH_ACK: &str = "Async agent launched successfully";

/// Encode a working directory the way Claude Code names its per-project
/// transcript directory: every UTF-16 code unit outside `[A-Za-z0-9]`
/// becomes `-` (Claude's JS `replace(/[^a-zA-Z0-9]/g, "-")`), so one `-`
/// for a character in the BMP and two for one beyond it (an emoji). The
/// host scripts do this with [`ENC_SH`] (after `pwd -P`); this is the
/// tested reference for that rule, and what a fork into a new worktree
/// names its copy's directory with (the new tree's path is known here, as
/// `pwd -P` printed it). Claude also composes the path (NFC) first; a
/// directory name stored decomposed is a known gap on both sides.
pub fn encode_project_dir(cwd: &str) -> String {
    let mut out = String::with_capacity(cwd.len());
    for c in cwd.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else {
            out.extend(std::iter::repeat_n('-', c.len_utf16()));
        }
    }
    out
}

/// The shell fragment every host script pipes a physical path through to
/// get [`encode_project_dir`]'s name, whatever the host's locale (review
/// w49-1): under `C`, `sed` would write one `-` per byte of a non-ASCII
/// character, under UTF-8 one per character. Bytewise, it drops UTF-8
/// continuation bytes, writes two dashes for a 4-byte lead and one for
/// every other byte outside `[A-Za-z0-9]`. POSIX `tr`/`sed` only (GNU, BSD,
/// busybox). Used as `printf '%s' "$p" | {ENC_SH}`.
pub(crate) const ENC_SH: &str = r#"LC_ALL=C tr -d '\200-\277' | LC_ALL=C sed -e "s/$(printf '[\360-\367]')/--/g" -e 's/[^A-Za-z0-9-]/-/g'"#;

/// Bytes to read for `max_chars` of rendered text.
pub fn read_bytes_for(max_chars: usize) -> usize {
    (max_chars.saturating_mul(64)).clamp(MIN_READ_BYTES, MAX_READ_BYTES)
}

/// Sentinel the read script prints (on stderr) so the caller can map a
/// missing transcript to a code instead of parsing prose.
///
/// `pub(crate)`: `service::rewind` matches on it too (the rewind script
/// reuses `locate_script`, which prints the same sentinel for the same
/// reason).
pub(crate) const NO_TRANSCRIPT: &str = "__CF_NO_TRANSCRIPT__";

/// The bash script that prints the last `max_bytes` of the transcript.
///
/// Resolution order, all on the host:
/// 1. `stored_path` — the `transcript_path` Claude Code reported in a hook
///    (exact; immune to symlinks and name truncation);
/// 2. the cwd (the pane's `#{pane_current_path}`, else `fallback_dir`),
///    resolved to its PHYSICAL path with `cd -- "$p" && pwd -P` (a checkout
///    reached through a symlink, e.g. `~/projects → /mnt/sda4/projects`, is
///    recorded by Claude under its physical path), then encoded with the
///    same rule as [`encode_project_dir`];
/// 3. `~/.claude/projects/*/<id>.jsonl` — session ids are UUIDs, unique
///    across projects, so this finds the file when the cwd is unknown (dead
///    pane) or when Claude truncated an encoded directory name longer than
///    200 chars and added a hash suffix we cannot reproduce.
///
/// Steps 2 and 3 also look under every login profile's
/// `~/.claude-profiles/<name>/projects`: a session run with that
/// `CLAUDE_CONFIG_DIR` writes there whenever the profile's `projects` is a
/// real directory and not the usual link to `~/.claude/projects`.
///
/// Every interpolated value is shell-quoted; the session id is validated by
/// the caller (`validate::claude_session_id`).
pub fn read_script(
    tmux_name: Option<&str>,
    stored_path: Option<&str>,
    fallback_dir: Option<&str>,
    claude_session_id: &str,
    max_bytes: usize,
) -> String {
    let mut s = locate_script(tmux_name, stored_path, fallback_dir, claude_session_id);
    s.push_str(&format!("tail -c {max_bytes} \"$f\"\n"));
    s
}

/// The bash script that prints the transcript lines mentioning
/// `tool_use_id` (a fixed-string grep), at most `max_bytes` of them. A
/// missing id prints nothing and still exits 0; a missing transcript exits
/// 4 as in [`read_script`]. `tool_use_id` is validated by the caller
/// (`validate::tool_use_id`) and quoted here.
pub fn tool_lines_script(
    tmux_name: Option<&str>,
    stored_path: Option<&str>,
    fallback_dir: Option<&str>,
    claude_session_id: &str,
    tool_use_id: &str,
    max_bytes: usize,
) -> String {
    let mut s = locate_script(tmux_name, stored_path, fallback_dir, claude_session_id);
    s.push_str(&format!(
        "{{ grep -F -- {} \"$f\" || true; }} | head -c {max_bytes}\n",
        quote(tool_use_id)
    ));
    s
}

/// The shared prefix of [`read_script`] / [`tool_lines_script`]: locate the
/// transcript (resolution order documented on [`read_script`]) and leave it
/// in `$f`, or print the `NO_TRANSCRIPT` sentinel on stderr and `exit 4`.
pub(crate) fn locate_script(
    tmux_name: Option<&str>,
    stored_path: Option<&str>,
    fallback_dir: Option<&str>,
    claude_session_id: &str,
) -> String {
    let tmux_q = quote(tmux_name.unwrap_or(""));
    // Exact pane target: a bare name would let tmux prefix-match another session.
    let tmux_target_q = quote(&crate::tmux::exact_pane(tmux_name.unwrap_or("")));
    let stored_q = quote(stored_path.unwrap_or(""));
    let fallback_q = quote(fallback_dir.unwrap_or(""));
    let id_q = quote(claude_session_id);
    format!(
        r#"set +e
id={id_q}
f=''
sp={stored_q}
if [ -n "$sp" ] && [ -f "$sp" ]; then f="$sp"; fi
if [ -z "$f" ]; then
  cwd=''
  if [ -n {tmux_q} ]; then
    cwd=$(tmux -u display-message -p -t {tmux_target_q} '#{{pane_current_path}}' 2>/dev/null)
  fi
  if [ -z "$cwd" ]; then cwd={fallback_q}; fi
  if [ -n "$cwd" ]; then
    phys=$(cd -- "$cwd" 2>/dev/null && pwd -P)
    if [ -n "$phys" ]; then cwd="$phys"; fi
    enc=$(printf '%s' "$cwd" | {ENC_SH})
    for r in "$HOME/.claude/projects" "$HOME"/.claude-profiles/*/projects; do
      c="$r/$enc/$id.jsonl"
      if [ -f "$c" ] && {{ [ -z "$f" ] || [ "$c" -nt "$f" ]; }}; then f="$c"; fi
    done
  fi
fi
if [ -z "$f" ]; then
  for c in "$HOME"/.claude/projects/*/"$id".jsonl "$HOME"/.claude-profiles/*/projects/*/"$id".jsonl; do
    if [ -f "$c" ] && {{ [ -z "$f" ] || [ "$c" -nt "$f" ]; }}; then f="$c"; fi
  done
fi
if [ -z "$f" ]; then printf '{NO_TRANSCRIPT} %s\n' "$id" >&2; exit 4; fi
"#
    )
}

/// Prefix of a tool call's line in the plain-text rendering.
const TOOL_USE_PREFIX: &str = "[tool_use] ";

/// One-line summary of a `tool_use` block: `Name(input…)`, capped so the
/// prefixed text line stays within [`TOOL_SUMMARY_CHARS`] (+ `"…)"`).
fn tool_summary(block: &serde_json::Value) -> String {
    let name = block.get("name").and_then(|v| v.as_str()).unwrap_or("tool");
    let input = block
        .get("input")
        .map(|v| match v {
            serde_json::Value::Object(map) => {
                // Prefer the fields that identify what the tool touched.
                let mut parts: Vec<String> = Vec::new();
                for key in [
                    "command",
                    "file_path",
                    "path",
                    "pattern",
                    "query",
                    "description",
                    "skill",
                    "prompt",
                ] {
                    if let Some(s) = map.get(key).and_then(|x| x.as_str()) {
                        parts.push(format!("{key}={}", one_line(s)));
                        break;
                    }
                }
                if parts.is_empty() {
                    one_line(&v.to_string())
                } else {
                    parts.join(" ")
                }
            }
            other => one_line(&other.to_string()),
        })
        .unwrap_or_default();
    let s = format!("{name}({input})");
    let cap = TOOL_SUMMARY_CHARS - TOOL_USE_PREFIX.chars().count();
    if s.chars().count() > cap {
        s.chars().take(cap).collect::<String>() + "…)"
    } else {
        s
    }
}

/// The plain-text line for a tool call: `[tool_use] Name(input…)`.
#[cfg(test)]
fn summarize_tool_use(block: &serde_json::Value) -> String {
    format!("{TOOL_USE_PREFIX}{}", tool_summary(block))
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What a tool call touched, for its compact line: a path, a pattern, a
/// URL, a query or the first line of a command — and, for a `SendMessage`,
/// the agent it was sent to, which its input names in `to` and nothing
/// else. `None` when nothing identifying is in the input.
pub fn tool_target(name: &str, input: Option<&serde_json::Value>) -> Option<String> {
    let map = input?.as_object()?;
    // fleet's own `debug_devices`: what it did to which device
    // (`screenshot · bench pixel`), as the chat's device card reads it.
    if name.ends_with("__debug_devices") {
        let s = |k: &str| map.get(k).and_then(|v| v.as_str()).map(str::trim);
        let action = match (s("action"), map.get("queue").and_then(|q| q.as_bool())) {
            (Some("claim"), Some(true)) => "wait in line",
            (Some(a), _) if !a.is_empty() => a,
            _ => return None,
        };
        let what = s("device")
            .filter(|d| !d.is_empty())
            .map(str::to_string)
            .or_else(|| match (s("host"), s("name")) {
                (Some(h), Some(n)) => Some(format!("{h}/{n}")),
                (Some(h), None) => Some(h.to_string()),
                _ => None,
            });
        let line = match what {
            Some(w) => format!("{action} · {w}"),
            None => action.to_string(),
        };
        return Some(cap_chars(one_line(&line).as_str(), TOOL_TARGET_MAX_CHARS));
    }
    // Only `SendMessage`: a `to` in some other tool's input is not known to
    // name what that tool touched.
    let addressee: &[&str] = if name == "SendMessage" { &["to"] } else { &[] };
    for key in addressee.iter().copied().chain([
        "file_path",
        "notebook_path",
        "pattern",
        "url",
        "query",
        "command",
        "path",
        "skill",
        "description",
    ]) {
        if let Some(s) = map.get(key).and_then(|v| v.as_str()) {
            let first = s.lines().next().unwrap_or("").trim();
            if first.is_empty() {
                continue;
            }
            return Some(cap_chars(first, TOOL_TARGET_MAX_CHARS));
        }
    }
    None
}

/// Chars of a `Workflow` script read when looking for its `meta` literal.
/// The literal is required to be the script's first statement, so a window
/// is enough and a long script is never scanned.
const WORKFLOW_META_WINDOW: usize = 1_200;

static WORKFLOW_META_START: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r"export\s+const\s+meta\s*=\s*\{").expect("workflow meta regex")
});
static WORKFLOW_META_DESCRIPTION: std::sync::LazyLock<regex::Regex> =
    std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"\bdescription\s*:\s*['"`]([^'"`\n]{1,200})['"`]"#)
            .expect("workflow meta description regex")
    });
static WORKFLOW_META_NAME: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
    regex::Regex::new(r#"\bname\s*:\s*['"`]([^'"`\n]{1,200})['"`]"#)
        .expect("workflow meta name regex")
});

/// PURE: the label in a `Workflow` script's own `meta` block — its
/// `description` (the sentence the permission dialog shows), else its
/// `name`. `None` when the script has no readable `meta` literal.
///
/// A deliberately small reader, not a JavaScript parser: the tool's contract
/// is that `meta` is the first statement and a pure literal with no
/// variables, calls or interpolation, so the two fields are string literals
/// at a known place. Anything else reads as absent and the caller falls back
/// to the call's other inputs — a wrong label would be worse than none.
fn workflow_meta_label(script: &str) -> Option<String> {
    let start = WORKFLOW_META_START.find(script)?.end();
    let rest = &script[start..];
    // On a char boundary: a script is full of prose (one em dash in an agent
    // prompt is enough) and slicing bytes would panic.
    let cut = (0..=rest.len().min(WORKFLOW_META_WINDOW))
        .rev()
        .find(|i| rest.is_char_boundary(*i))
        .unwrap_or(0);
    let mut window = &rest[..cut];
    // And never past the literal's own closing brace at the start of a line
    // (`}` in column 0): past there are the script's agent prompts, which
    // have `description`s of their own.
    if let Some(end) = window.find("\n}") {
        window = &window[..end];
    }
    let pick = |re: &regex::Regex| {
        re.captures(window)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().trim())
            .filter(|s| !s.is_empty())
            .map(String::from)
    };
    pick(&WORKFLOW_META_DESCRIPTION).or_else(|| pick(&WORKFLOW_META_NAME))
}

/// What a [`BLOCK_TOOLS`] call says it is doing, for its block's heading.
///
/// `Task` / `Agent` carry it in `description`. A `Workflow` call usually
/// does not — the tool ignores that input and the workflow names itself in
/// the `meta` literal of the `script` it is handed — so for a workflow the
/// script is read, then the `name` of a predefined workflow, then its
/// `scriptPath`. One of those four is almost always there; when none is,
/// the block still draws, headed by the tool's own name.
///
/// Flattened to one line and capped like a tool row's target: a description
/// is a label, and a block's heading is one line.
fn block_description(name: &str, input: Option<&serde_json::Value>) -> Option<String> {
    let map = input?.as_object()?;
    let str_at = |k: &str| {
        map.get(k)
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let label = match str_at("description") {
        Some(d) => d.to_string(),
        None if name == "Workflow" => str_at("script")
            .and_then(workflow_meta_label)
            .or_else(|| str_at("name").map(String::from))
            .or_else(|| str_at("scriptPath").map(String::from))?,
        None => return None,
    };
    let one = one_line(&label);
    (!one.is_empty()).then(|| cap_chars(&one, TOOL_TARGET_MAX_CHARS))
}

/// The text of a tool_result's content (a string, or its text blocks
/// joined); images are skipped.
fn tool_result_text(block: &serde_json::Value) -> Option<String> {
    match block.get("content") {
        Some(serde_json::Value::String(s)) => Some(s.clone()),
        Some(serde_json::Value::Array(parts)) => {
            let texts: Vec<&str> = parts
                .iter()
                .filter(|p| p.get("type").and_then(|t| t.as_str()) == Some("text"))
                .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                .collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
        _ => None,
    }
}

/// Turns kept by `session_conversation`, and its character budget.
pub const CONV_TURNS: usize = 10;
/// Most turns the Conversation tab may ask for with "Load older".
pub const CONV_MAX_TURNS: usize = 100;
/// Char budget ceiling when more turns are requested (the read itself is
/// capped at `MAX_READ_BYTES`).
pub const CONV_MAX_CHARS_CEILING: usize = 512_000;

/// PURE: the (turns, max_chars) budget for a Conversation read. `None`
/// means the default window; a request is clamped to `1..=CONV_MAX_TURNS`
/// and the char budget grows with it so extra turns are not immediately
/// trimmed away again.
/// The window [`conv_limits`] should open for a caller that says where it got
/// to.
///
/// An explicit `turns` wins — it is the caller naming a window, and
/// `since_turn` is the caller naming a position. Otherwise the window is the
/// turns completed since `since_turn`, **plus one**: the turn that is running
/// now has not incremented `turn_seq` yet, and it is the one the caller is
/// waiting to see. A caller that is fully caught up therefore asks for that
/// one turn rather than the default ten.
///
/// A `since_turn` from the future — a compaction, a `/clear`, a resumed
/// conversation, or simply a stale client — yields the default window rather
/// than an empty one: the honest answer to "I am ahead of you" is the whole
/// picture, not nothing.
pub fn conv_turns_for(
    turns: Option<usize>,
    since_turn: Option<i64>,
    turn_seq: i64,
) -> Option<usize> {
    match (turns, since_turn) {
        (Some(t), _) => Some(t),
        (None, Some(since)) if since >= 0 && since <= turn_seq => Some(
            usize::try_from(turn_seq - since)
                .unwrap_or(0)
                .saturating_add(1),
        ),
        _ => None,
    }
}

pub fn conv_limits(turns: Option<usize>) -> (usize, usize) {
    let turns = turns.unwrap_or(CONV_TURNS).clamp(1, CONV_MAX_TURNS);
    let chars = (CONV_MAX_CHARS.saturating_mul(turns) / CONV_TURNS)
        .clamp(CONV_MAX_CHARS, CONV_MAX_CHARS_CEILING);
    (turns, chars)
}
pub const CONV_MAX_CHARS: usize = 64_000;
/// Bytes of JSONL tail `session_conversation` reads per fetch. Fixed (not
/// [`read_bytes_for`]`(CONV_MAX_CHARS)`, a 4 MB tail): the Conversation panel
/// polls every 5 s, over ssh for remote hosts. `session_transcript` keeps its
/// char-derived budget.
pub const CONV_READ_BYTES: usize = 1_048_576;

/// The smallest tail [`conv_read_bytes`] will read, however narrow the window.
///
/// **Measured, not chosen.** Across 263 real transcripts over 50 KB (the
/// largest 22 MB), the bytes of tail that actually contain a given number of
/// complete turns:
///
/// | turns | p50 | p90 | max |
/// |---|---|---|---|
/// | 1 | 8 KB | 18 KB | 159 KB |
/// | 2 | 16 KB | 52 KB | 171 KB |
/// | 5 | 59 KB | 116 KB | 399 KB |
/// | 10 | 98 KB | 171 KB | 421 KB |
///
/// So 256 KB is above the worst single-turn and two-turn tail seen, with
/// headroom, and a quarter of what a one-turn window used to cost. The
/// default ten-turn window is unchanged — its budget was already
/// [`CONV_READ_BYTES`] and still is.
///
/// Reading short is not silent: `fetch_conversation` sets
/// [`Conversation::truncated`] when the tail filled its budget, and a caller
/// that wants more asks with `turns`, which wins over `since_turn`.
pub const MIN_CONV_READ_BYTES: usize = 256 * 1024;

/// One turn of a conversation: the human prompt that opened it and what the
/// assistant said / did in reply.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ConvTurn {
    /// `None` for assistant output whose prompt lies before the read tail.
    #[serde(default)]
    pub prompt: Option<String>,
    /// ISO timestamp of the prompt entry (else of the first assistant entry).
    #[serde(default)]
    pub at: Option<String>,
    /// ISO timestamp of the turn's latest assistant entry: with `at`, how
    /// long the reply took so far. `None` for a turn with no assistant entry.
    #[serde(default)]
    pub ended_at: Option<String>,
    /// Deserialised leniently: an item whose `kind` this build does not
    /// know degrades to one [`unsupported_item`] line instead of failing the
    /// whole `Conversation`. See [`ConvItem`].
    #[serde(default, deserialize_with = "items_tolerant")]
    pub items: Vec<ConvItem>,
    /// `<system-reminder>` bodies that rode this turn's prompt entry (or
    /// arrived alone just before it). Harness noise, never the human's
    /// words — the panel folds them into a chip instead of printing them.
    #[serde(default)]
    pub reminders: Vec<String>,
    /// The JSONL `uuid` of the entry that OPENED this turn — the anchor every
    /// truncation is expressed against ("keep strictly before this prompt").
    ///
    /// `None` for a turn no prompt opened: a compact boundary, a
    /// notification-only turn, or assistant output whose prompt lies before
    /// the read tail. Those turns offer no Rewind and no Retry, which is
    /// right on its own terms — there is no prompt to put back in the
    /// composer.
    ///
    /// `serde(default)` because a client may read a hub that predates it.
    #[serde(default)]
    pub prompt_uuid: Option<String>,
    /// `true` when `prompt` is NOT the whole prompt that opened this turn:
    /// its head was cut to fit the char budget ([`fit_last_turn`]), or the
    /// entry carried blocks the text cannot hold (an image, a document) that
    /// [`prompt_text`] / [`user_text`] drop. Retry re-sends `prompt` as "the
    /// same prompt", so a client must not offer it on such a turn — it would
    /// send something different from what the user approved.
    ///
    /// `serde(default)` because a client may read a hub that predates it; an
    /// older hub's `false` is the old behaviour, not a new lie.
    #[serde(default)]
    pub prompt_partial: bool,
    /// Who sent this turn's prompt, when a hub tool typed it
    /// (`store::prompt_authors`, migration 224): `None` for a prompt typed
    /// in the terminal, by an older hub, or not matched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<TurnAuthor>,
}

/// Who sent a turn's prompt ([`ConvTurn::author`]).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct TurnAuthor {
    /// As the conversation shows it: "Ada · phone".
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub person_id: Option<i64>,
    /// The person reading is the one who sent it: the client says "You".
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub mine: bool,
}

/// Mark each turn whose author is `reader` as [`TurnAuthor::mine`] (a
/// `None` reader owns none). The hub's tool does it for its caller; the
/// desktop's own read, with no hub, for the hub's personal owner.
pub fn stamp_mine(conv: &mut Conversation, reader: Option<i64>) {
    for a in conv.turns.iter_mut().filter_map(|t| t.author.as_mut()) {
        a.mine = reader.is_some() && a.person_id == reader;
    }
}

/// How long before a turn's prompt shows up its author row may have been
/// written: a queued prompt is typed when the turn before it ends, or when
/// the account's limit resets.
const AUTHOR_MATCH_BEFORE_SECS: i64 = 7 * 86_400;
/// How far after the turn's timestamp a row may be: the hub's clock and the
/// host's need not agree.
const AUTHOR_MATCH_SKEW_SECS: i64 = 120;

/// Give each turn the author of its prompt: the oldest unused row (`rows`
/// come oldest first) whose head IS the prompt's head, written no later
/// than the turn (give or take [`AUTHOR_MATCH_SKEW_SECS`]) and no earlier
/// than the previous prompt turn (the same skew), or, for the first one
/// read, [`AUTHOR_MATCH_BEFORE_SECS`] before it. So a row nobody's turn took
/// (a send that never landed) is never handed to a later prompt typed in
/// the terminal. A turn whose prompt's head was cut
/// ([`ConvTurn::prompt_partial`]) is left alone, though it still bounds the
/// next one.
pub fn attach_prompt_authors(turns: &mut [ConvTurn], rows: &[crate::store::PromptAuthorRow]) {
    let mut used = vec![false; rows.len()];
    let mut prev_at: Option<i64> = None;
    for t in turns.iter_mut() {
        let (Some(prompt), Some(at)) = (t.prompt.as_deref(), t.at.as_deref()) else {
            continue;
        };
        let Some(at) = crate::service::account_usage::parse_rfc3339(at) else {
            continue;
        };
        let since = match prev_at.replace(at) {
            Some(prev) => prev - AUTHOR_MATCH_SKEW_SECS,
            None => at - AUTHOR_MATCH_BEFORE_SECS,
        };
        if t.prompt_partial {
            continue;
        }
        let head = crate::store::prompt_head(prompt);
        let hit = rows
            .iter()
            .enumerate()
            .find(|(i, r)| {
                !used[*i] && r.at <= at + AUTHOR_MATCH_SKEW_SECS && r.at >= since && r.head == head
            })
            .map(|(i, _)| i);
        if let Some(i) = hit {
            used[i] = true;
            t.author = Some(TurnAuthor {
                name: rows[i].author.clone(),
                person_id: rows[i].author_person_id,
                mine: false,
            });
        }
    }
}

/// One line of a turn's reply.
///
/// # An older client must survive a newer hub
///
/// This is an internally tagged enum, so serde fails the **whole**
/// `Conversation` on a `kind` it does not know — and every release that
/// teaches the parser a new shape (`bash` and `harness` in this one) hands
/// exactly that payload to every client still on the previous build. The
/// Conversation tab would show a parse error instead of one degraded line.
///
/// So `ConvTurn::items` is deserialised through [`items_tolerant`], which
/// turns an item this build cannot read into an [`unsupported_item`]
/// placeholder — the same kindness `fleet-mobile` has always done for its
/// own copy of this enum (see the tests below).
///
/// The placeholder is a [`ConvItem::Harness`] block rather than a variant of
/// its own on purpose: `harness` is a kind every renderer on the wire
/// already folds into one quiet labelled line, so the degraded item is
/// *visible* — named, and honest about why it is there — in the desktop
/// panel and on a phone without either of them shipping a new branch first.
/// A dedicated `Unsupported` kind would have been silently skipped by every
/// renderer that predates it, which is the failure this exists to avoid.
///
/// Adding a variant here is still a wire change: bump `CONTRACT_REVISION`
/// (`crates/fleet-core/src/wire_contract.rs`) so a client outside the range
/// says so out loud instead of quietly drawing placeholders.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConvItem {
    Text {
        text: String,
    },
    /// The tool one-liner, without the `[tool_use] ` prefix. `error` is set
    /// when the matching `tool_result` came back with `is_error: true`.
    Tool {
        summary: String,
        #[serde(default)]
        error: bool,
        /// The `tool_use` id, so a lazy detail fetch can find it again.
        #[serde(default)]
        id: Option<String>,
        /// The tool's name: `"Bash"`, `"Edit"`, `"mcp__x__y"`, …
        #[serde(default)]
        name: String,
        /// What the tool touched; see [`tool_target`].
        #[serde(default)]
        target: Option<String>,
        /// ISO timestamp of the `tool_use` entry.
        #[serde(default)]
        at: Option<String>,
        /// ISO timestamp of its `tool_result` entry.
        #[serde(default)]
        ended_at: Option<String>,
        /// A `tool_result` was seen for this call. Defaults to `true` for
        /// a hub that predates the field, so its lines render as finished
        /// rather than as a call that never got a result.
        #[serde(default = "serde_true")]
        done: bool,
    },
    /// A `Task` / `Agent` call, kept apart from other tools so its final
    /// text can be shown without cramming a subagent transcript into the
    /// tool one-liner.
    Subagent {
        /// The `tool_use` id.
        #[serde(default)]
        id: Option<String>,
        /// `"Task"` or `"Agent"`.
        #[serde(default)]
        name: String,
        /// `input.subagent_type`.
        #[serde(default)]
        agent_type: Option<String>,
        /// `input.description`.
        #[serde(default)]
        description: Option<String>,
        /// The final text of its `tool_result`, capped at
        /// [`SUBAGENT_RESULT_MAX_CHARS`].
        #[serde(default)]
        result: Option<String>,
        #[serde(default)]
        error: bool,
        /// ISO timestamp of the `tool_use` entry.
        #[serde(default)]
        at: Option<String>,
        /// ISO timestamp of its `tool_result` entry.
        #[serde(default)]
        ended_at: Option<String>,
        /// A `tool_result` was seen for this call.
        #[serde(default)]
        done: bool,
    },
    /// A compaction (`system/compact_boundary`). `summary` is the text of
    /// the following `isCompactSummary` user entry when the read tail has
    /// it.
    Compact {
        #[serde(default)]
        trigger: Option<String>,
        #[serde(default)]
        pre_tokens: Option<i64>,
        #[serde(default)]
        summary: Option<String>,
    },
    /// A slash command the user ran (`<command-name>` user entry); `output`
    /// is the following `<local-command-stdout>` / `<local-command-stderr>`.
    Command {
        name: String,
        #[serde(default)]
        args: Option<String>,
        #[serde(default)]
        output: Option<String>,
    },
    /// A `<task-notification>` user entry: a background agent, command,
    /// monitor or workflow reporting in. `tool_use_id` names the `tool_use`
    /// that launched it, which `join_notifications` uses to fill that call's
    /// block in; it is absent on a mid-stream Monitor event, which reports
    /// progress rather than completion.
    Notification {
        #[serde(default)]
        task_id: Option<String>,
        #[serde(default)]
        tool_use_id: Option<String>,
        /// `completed` | `failed` | `stopped` | `killed`; `None` on a
        /// mid-stream event.
        #[serde(default)]
        status: Option<String>,
        /// The harness's own one-line sentence. Always present in practice.
        #[serde(default)]
        summary: Option<String>,
        /// The agent's report, capped at [`NOTIFICATION_RESULT_MAX_CHARS`].
        #[serde(default)]
        result: Option<String>,
        /// Path to the task's full output, on the session's host.
        #[serde(default)]
        output_file: Option<String>,
        /// Monitor's streamed line.
        #[serde(default)]
        event: Option<String>,
        /// ISO timestamp of the notification's own entry. Coalesced
        /// notifications share a turn, so the turn's `at` is the first
        /// one's — a joined block must take its finish time from here.
        #[serde(default)]
        at: Option<String>,
    },
    /// A `!` bash line the user ran in the REPL: one entry carrying
    /// `<bash-input>` and its `<bash-stdout>` / `<bash-stderr>`.
    Bash {
        command: String,
        #[serde(default)]
        stdout: Option<String>,
        #[serde(default)]
        stderr: Option<String>,
    },
    /// A user entry that is nothing but one harness `<tag>…</tag>` block we
    /// have no dedicated item for. Folded so the panel never prints raw XML
    /// at the reader; `tag` labels it, `body` is the text inside.
    Harness {
        tag: String,
        body: String,
    },
    /// `[Request interrupted by user]` (`during_tool`: "… for tool use").
    Interrupt {
        #[serde(default)]
        during_tool: bool,
    },
}

fn serde_true() -> bool {
    true
}

/// Chars of an unknown `kind` kept in the placeholder: a tag is a short
/// snake_case word, and the string arrives from the far end of the wire.
const UNSUPPORTED_KIND_MAX_CHARS: usize = 40;

/// The one line an item this build cannot read degrades to. `kind` is the
/// tag the far end sent (`""` when it sent none).
///
/// It is a [`ConvItem::Harness`] block, which every renderer already draws
/// as one folded, labelled line — see the type docs on [`ConvItem`].
pub fn unsupported_item(kind: &str) -> ConvItem {
    let kind = kind.trim();
    let kind = if kind.is_empty() {
        "unknown".to_string()
    } else {
        cap_chars(kind, UNSUPPORTED_KIND_MAX_CHARS)
    };
    ConvItem::Harness {
        tag: format!("unsupported item: {kind}"),
        body: format!(
            "This build cannot read a `{kind}` conversation item. It came from a newer hub; \
             update claude-fleet to see what it says."
        ),
    }
}

/// [`ConvTurn::items`], with an unreadable item degraded to one
/// [`unsupported_item`] line instead of failing the whole `Conversation`.
/// Applies to an unknown `kind` and to a known one whose payload this build
/// cannot parse — both are "a newer hub said something we do not
/// understand", and both used to take the entire tab down with them.
fn items_tolerant<'de, D>(d: D) -> Result<Vec<ConvItem>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Vec::<serde_json::Value>::deserialize(d)?;
    Ok(raw
        .into_iter()
        .map(|v| {
            ConvItem::deserialize(&v).unwrap_or_else(|_| {
                unsupported_item(v.get("kind").and_then(|k| k.as_str()).unwrap_or(""))
            })
        })
        .collect())
}

/// Cap on a compaction's carried summary text (chars).
const COMPACT_SUMMARY_MAX_CHARS: usize = 20_000;
/// Cap on a slash command's carried output text (chars).
const COMMAND_OUTPUT_MAX_CHARS: usize = 4_000;
/// Cap on one `<system-reminder>` body carried beside a turn (chars). The
/// panel folds these into a chip and never prints them inline, and a project
/// -instructions reminder is routinely several KB — so this is the slash
/// command's output budget, not the compaction summary's.
const REMINDER_MAX_CHARS: usize = 4_000;
/// Cap on a task notification's carried report (chars). A background
/// agent's report is routinely several KB, so this is the compaction
/// summary's budget rather than [`SUBAGENT_RESULT_MAX_CHARS`], which was
/// sized for a tool one-liner's neighbour.
const NOTIFICATION_RESULT_MAX_CHARS: usize = 20_000;

/// Text between `<tag>` and `</tag>`, trimmed; `None` when absent or empty.
fn tag_text(s: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = s.find(&open)? + open.len();
    let end = s[start..].find(&close)? + start;
    let t = s[start..end].trim();
    (!t.is_empty()).then(|| t.to_string())
}

/// The plain text of a user entry's content (string body, or its text
/// blocks joined), without deciding whether it is a prompt.
fn user_text(content: Option<&serde_json::Value>) -> Option<String> {
    match content {
        Some(serde_json::Value::String(s)) => Some(s.clone()),
        Some(serde_json::Value::Array(blocks)) => {
            if blocks
                .iter()
                .any(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_result"))
            {
                return None;
            }
            let texts: Vec<&str> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect();
            (!texts.is_empty()).then(|| texts.join("\n"))
        }
        _ => None,
    }
}

fn cap_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max).collect();
    out.push('…');
    out
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Conversation {
    pub turns: Vec<ConvTurn>,
    /// Older turns or items were dropped to fit the turn / char budget.
    pub truncated: bool,
    /// Current-conversation context size, from this same read's tail.
    /// `None` when the tail carried no usage (nothing yet, or a compaction
    /// with no reply since).
    pub context: Option<ContextView>,
    /// This conversation's timeline events, oldest first. Empty wherever a
    /// `Conversation` is built without a store (e.g. `trim_conversation`
    /// alone); [`fetch_conversation_for_row`] fills it in. Defaulted so a
    /// hub that predates events still deserializes.
    #[serde(default)]
    pub events: Vec<SessionEvent>,
}

/// The context size shown in the Conversation payload (spec §1.5), derived
/// from a [`crate::service::context::ContextUsage`] read at the same time as
/// the transcript tail.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ContextView {
    pub tokens: i64,
    pub window: i64,
    pub pct: f64,
    /// Always `false` here: a value freshly read from the transcript is
    /// never stale.
    pub stale: bool,
}

impl From<&crate::service::context::ContextUsage> for ContextView {
    fn from(u: &crate::service::context::ContextUsage) -> Self {
        ContextView {
            tokens: u.tokens,
            window: u.window,
            pct: ((u.tokens as f64) * 100.0 / (u.window.max(1) as f64)).round(),
            stale: false,
        }
    }
}

/// The prompt text of a human `user` entry, or `None` when the entry is not
/// a prompt (a `tool_result` carrier, or no content). A string body is used
/// as is; a content array joins its text blocks with newlines.
fn prompt_text(content: Option<&serde_json::Value>) -> Option<String> {
    match content {
        Some(serde_json::Value::String(s)) => Some(s.trim().to_string()),
        Some(serde_json::Value::Array(blocks)) => {
            if blocks
                .iter()
                .any(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_result"))
            {
                return None;
            }
            let texts: Vec<&str> = blocks
                .iter()
                .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect();
            Some(texts.join("\n").trim().to_string())
        }
        _ => None,
    }
}

/// Whether a user entry's content holds any block that is not `text` — an
/// image, a document — which [`user_text`] and [`prompt_text`] drop. The
/// prompt text of such an entry is only part of what was sent
/// ([`ConvTurn::prompt_partial`]).
fn has_non_text_blocks(content: Option<&serde_json::Value>) -> bool {
    match content {
        Some(serde_json::Value::Array(blocks)) => blocks
            .iter()
            .any(|b| b.get("type").and_then(|t| t.as_str()) != Some("text")),
        _ => false,
    }
}

const REMINDER_OPEN: &str = "<system-reminder>";
const REMINDER_CLOSE: &str = "</system-reminder>";

/// One `<system-reminder>…</system-reminder>` block at the very start of
/// `s` (leading whitespace allowed): its body and what follows it.
fn peel_leading_reminder(s: &str) -> Option<(&str, &str)> {
    let after_open = s.trim_start().strip_prefix(REMINDER_OPEN)?;
    let end = after_open.find(REMINDER_CLOSE)?;
    Some((
        &after_open[..end],
        &after_open[end + REMINDER_CLOSE.len()..],
    ))
}

/// The same at the very end of `s`: its body and what precedes it.
fn peel_trailing_reminder(s: &str) -> Option<(&str, &str)> {
    let before_close = s.trim_end().strip_suffix(REMINDER_CLOSE)?;
    let start = before_close.rfind(REMINDER_OPEN)?;
    Some((&before_close[start + REMINDER_OPEN.len()..], &s[..start]))
}

/// Split off the `<system-reminder>…</system-reminder>` blocks the harness
/// stapled onto an entry: the text the human actually wrote, and the
/// reminder bodies in order, each capped at [`REMINDER_MAX_CHARS`].
///
/// **Only the edges.** The harness prepends or appends its reminders (and
/// sometimes sends one alone); it never injects one into the middle of a
/// sentence. A block surrounded by the human's own words is therefore quoted
/// text — a pasted transcript excerpt someone is asking about — and excising
/// it would rewrite their prompt. That is the same rule commands, bash lines
/// and notifications follow: only an entry that *starts* with the tag is the
/// harness talking.
fn split_reminders(text: &str) -> (String, Vec<String>) {
    let mut found: Vec<String> = Vec::new();
    let mut rest = text;
    while let Some((body, tail)) = peel_leading_reminder(rest) {
        found.push(body.trim().to_string());
        rest = tail;
    }
    let mut trailing: Vec<String> = Vec::new();
    while let Some((body, head)) = peel_trailing_reminder(rest) {
        trailing.push(body.trim().to_string());
        rest = head;
    }
    trailing.reverse();
    found.append(&mut trailing);
    found.retain(|b| !b.is_empty());
    for body in &mut found {
        *body = cap_chars(body, REMINDER_MAX_CHARS);
    }
    (rest.to_string(), found)
}

/// Unwrap `<pasted_content …>…</pasted_content …>` to the text inside.
/// Both tags carry attributes and the close tag is **not** well formed
/// (`</pasted_content id="8f92">`), so this scans for the delimiters rather
/// than using [`tag_text`].
fn unwrap_pasted(text: &str) -> String {
    const OPEN: &str = "<pasted_content";
    const CLOSE: &str = "</pasted_content";
    let mut out = String::new();
    let mut i = 0;
    while let Some(off) = text[i..].find(OPEN) {
        let open_at = i + off;
        let Some(off) = text[open_at..].find('>') else {
            break;
        };
        let body_at = open_at + off + 1;
        let Some(off) = text[body_at..].find(CLOSE) else {
            break;
        };
        let close_at = body_at + off;
        let Some(off) = text[close_at..].find('>') else {
            break;
        };
        out.push_str(&text[i..open_at]);
        out.push_str(text[body_at..close_at].trim());
        i = close_at + off + 1;
    }
    out.push_str(&text[i..]);
    out
}

/// An entry made only of listed harness blocks that [`lone_block`] does not
/// take (several of them, one left unclosed, one with an attribute): the
/// same "nobody's words" test the hook applies
/// ([`prompt_origin::is_harness`]), folded under its first tag. A stray
/// `<local-command-stdout>` with no open command lands here rather than
/// reading as a prompt.
fn harness_only(text: &str) -> Option<(String, String)> {
    if !prompt_origin::is_harness(text) {
        return None;
    }
    let (tag, inner) = prompt_origin::head_block(text.trim())?;
    Some((tag.to_string(), inner.trim().to_string()))
}

/// A user entry that is nothing but one `<tag>…</tag>` element — the harness
/// talking, not the human. Returns the tag name and the text inside.
///
/// Deliberately narrow: the element must be the whole entry, the tag must
/// be one of the harness's own ([`is_harness_tag`]), and the open tag
/// must carry no attributes — the harness writes none, and requiring that is
/// also what keeps an attribute holding a `>` (`<a-b title="x>y">`) from
/// leaking its tail into the body. A pasted HTML snippet (`<div>`, `<p>`),
/// a pasted config (`<my_config>`) and a prompt that merely *mentions* a tag
/// all stay prompts.
fn lone_block(text: &str) -> Option<(String, String)> {
    let t = text.trim();
    let rest = t.strip_prefix('<')?;
    // The first `>` closes the open tag, because a harness tag holds nothing
    // but its own name: anything else (a space, an attribute, a quote) fails
    // `is_harness_tag` below rather than being parsed around.
    let name_end = rest.find('>')?;
    let tag = &rest[..name_end];
    if !is_harness_tag(tag) {
        return None;
    }
    let open_len = 1 + name_end + 1;
    let close = format!("</{tag}>");
    let body = t.strip_suffix(&close)?.get(open_len..)?;
    // A second copy of the close tag means this was not one lone element.
    if body.contains(&close) {
        return None;
    }
    Some((tag.to_string(), body.trim().to_string()))
}

/// Split a transcript (JSONL text; a leading partial line is tolerated)
/// into turns. A turn starts at every human `user` prompt (a string body,
/// or a content array without `tool_result` blocks); every `assistant`
/// entry until the next prompt contributes its text blocks and one tool
/// summary per `tool_use`. Assistant output before the first prompt forms a
/// prompt-less turn. Thinking blocks, tool results and sidechain (subagent)
/// entries are excluded; a turn with neither prompt nor items is dropped.
pub fn parse_conversation(jsonl: &str) -> Vec<ConvTurn> {
    fn push(turns: &mut Vec<ConvTurn>, turn: Option<ConvTurn>) {
        if let Some(t) = turn {
            if t.prompt.is_some() || !t.items.is_empty() {
                turns.push(t);
            }
        }
    }
    let mut turns: Vec<ConvTurn> = Vec::new();
    let mut current: Option<ConvTurn> = None;
    // `<system-reminder>` bodies seen but not yet attached: they ride the
    // turn their entry opens, or — when the harness sent one alone — the
    // next turn to open (the last one, if none follows).
    let mut pending_reminders: Vec<String> = Vec::new();
    // tool_use id → index of its item in `current`, so a later tool_result
    // carrying `is_error` can flag the line. Results always land inside the
    // turn that issued the call, so the map resets with the turn.
    let mut tool_items: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for line in jsonl.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("isSidechain").and_then(|b| b.as_bool()) == Some(true) {
            continue;
        }
        let kind = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        let content = v.get("message").and_then(|m| m.get("content"));
        let at = || {
            v.get("timestamp")
                .and_then(|t| t.as_str())
                .map(String::from)
        };
        match kind {
            "system" if v.get("subtype").and_then(|s| s.as_str()) == Some("compact_boundary") => {
                push(&mut turns, current.take());
                tool_items.clear();
                let meta = v.get("compactMetadata");
                current = Some(ConvTurn {
                    prompt: None,
                    at: at(),
                    ended_at: None,
                    reminders: std::mem::take(&mut pending_reminders),
                    prompt_uuid: None,
                    prompt_partial: false,
                    author: None,
                    items: vec![ConvItem::Compact {
                        trigger: meta
                            .and_then(|m| m.get("trigger"))
                            .and_then(|t| t.as_str())
                            .map(String::from),
                        pre_tokens: meta
                            .and_then(|m| m.get("preTokens"))
                            .and_then(|t| t.as_i64()),
                        summary: None,
                    }],
                });
            }
            "user" => {
                if let Some(serde_json::Value::Array(blocks)) = content {
                    for b in blocks
                        .iter()
                        .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_result"))
                    {
                        let is_err = b.get("is_error").and_then(|e| e.as_bool()) == Some(true);
                        let idx = b
                            .get("tool_use_id")
                            .and_then(|i| i.as_str())
                            .and_then(|i| tool_items.get(i).copied());
                        if let (Some(idx), Some(turn)) = (idx, current.as_mut()) {
                            let ended = at();
                            match turn.items.get_mut(idx) {
                                Some(ConvItem::Tool {
                                    error,
                                    done,
                                    ended_at,
                                    ..
                                }) => {
                                    *error |= is_err;
                                    *done = true;
                                    *ended_at = ended;
                                }
                                Some(ConvItem::Subagent {
                                    name,
                                    error,
                                    done,
                                    ended_at,
                                    result,
                                    ..
                                }) => {
                                    *error |= is_err;
                                    // A failed result is the call's own end,
                                    // never a launch: a workflow whose script
                                    // would not load reports here and nowhere
                                    // else.
                                    let ack = !is_err
                                        && (ALWAYS_BACKGROUND_TOOLS.contains(&name.as_str())
                                            || tool_result_text(b)
                                                .map(|t| t.trim().starts_with(AGENT_LAUNCH_ACK))
                                                .unwrap_or(false));
                                    if ack {
                                        // Backgrounded: this result only says
                                        // the agent started. Leave the block
                                        // open for its notification to fill.
                                        *done = false;
                                        *ended_at = None;
                                    } else {
                                        *done = true;
                                        *ended_at = ended;
                                        if let Some(t) = tool_result_text(b) {
                                            *result = Some(cap_chars(
                                                t.trim(),
                                                SUBAGENT_RESULT_MAX_CHARS,
                                            ));
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                if v.get("isMeta").and_then(|b| b.as_bool()) == Some(true) {
                    continue;
                }
                if v.get("isCompactSummary").and_then(|b| b.as_bool()) == Some(true) {
                    if let (Some(text), Some(turn)) = (user_text(content), current.as_mut()) {
                        if let Some(ConvItem::Compact { summary, .. }) = turn.items.last_mut() {
                            if summary.is_none() {
                                *summary = Some(cap_chars(text.trim(), COMPACT_SUMMARY_MAX_CHARS));
                            }
                        }
                    }
                    continue;
                }
                // The human's words, with every `<system-reminder>` block
                // lifted out: the harness staples those onto a prompt (and
                // sometimes sends one on its own), and printed verbatim they
                // bury the prompt under a screen of XML.
                let mut stripped: Option<String> = None;
                if let Some(raw) = user_text(content) {
                    let (text, reminders) = split_reminders(&raw);
                    let had_reminder = !reminders.is_empty();
                    pending_reminders.extend(reminders);
                    // A reminder-only entry is not a turn; it rides the next.
                    if had_reminder && text.trim().is_empty() {
                        continue;
                    }
                    // Only an entry that *starts* with the tag is a command
                    // (or its output); a human prompt that merely contains
                    // one (a pasted transcript) stays a prompt.
                    let head = text.trim_start();
                    // Only an entry that *starts* with the tag is a
                    // notification — the same rule slash commands follow, so
                    // a pasted transcript stays a prompt.
                    if head.starts_with("<task-notification>") {
                        let item = ConvItem::Notification {
                            task_id: tag_text(&text, "task-id"),
                            tool_use_id: tag_text(&text, "tool-use-id"),
                            status: tag_text(&text, "status"),
                            summary: tag_text(&text, "summary"),
                            result: tag_text(&text, "result")
                                .map(|r| cap_chars(&r, NOTIFICATION_RESULT_MAX_CHARS)),
                            output_file: tag_text(&text, "output-file"),
                            event: tag_text(&text, "event"),
                            at: at(),
                        };
                        // Notifications that arrive back to back, with no
                        // assistant output between them, share one turn: three
                        // agents finishing together should not make three
                        // near-empty turns.
                        let coalesce = current.as_ref().is_some_and(|t| {
                            t.prompt.is_none()
                                && !t.items.is_empty()
                                && t.items
                                    .iter()
                                    .all(|i| matches!(i, ConvItem::Notification { .. }))
                        });
                        if !coalesce {
                            push(&mut turns, current.take());
                            tool_items.clear();
                            current = Some(ConvTurn {
                                prompt: None,
                                at: at(),
                                ended_at: None,
                                reminders: std::mem::take(&mut pending_reminders),
                                prompt_uuid: None,
                                prompt_partial: false,
                                author: None,
                                items: Vec::new(),
                            });
                        }
                        if let Some(t) = current.as_mut() {
                            t.items.push(item);
                        }
                        continue;
                    }
                    let is_command =
                        head.starts_with("<command-name>") || head.starts_with("<command-message>");
                    let is_output = head.starts_with("<local-command-stdout>")
                        || head.starts_with("<local-command-stderr>");
                    if let Some(name) = is_command
                        .then(|| tag_text(&text, "command-name"))
                        .flatten()
                    {
                        push(&mut turns, current.take());
                        tool_items.clear();
                        current = Some(ConvTurn {
                            prompt: None,
                            at: at(),
                            ended_at: None,
                            reminders: std::mem::take(&mut pending_reminders),
                            prompt_uuid: None,
                            prompt_partial: false,
                            author: None,
                            items: vec![ConvItem::Command {
                                name,
                                args: tag_text(&text, "command-args"),
                                output: None,
                            }],
                        });
                        continue;
                    }
                    // Command output is consumed only by an open command
                    // (the current turn's); without one it is a prompt.
                    let open_command = current.as_mut().and_then(|t| {
                        t.items
                            .iter_mut()
                            .rev()
                            .find(|i| matches!(i, ConvItem::Command { .. }))
                    });
                    if let (true, Some(ConvItem::Command { output, .. })) =
                        (is_output, open_command)
                    {
                        if output.is_none() {
                            *output = tag_text(&text, "local-command-stdout")
                                .or_else(|| tag_text(&text, "local-command-stderr"))
                                .map(|out| cap_chars(&out, COMMAND_OUTPUT_MAX_CHARS));
                        }
                        continue;
                    }
                    // A `!` bash line: one entry carrying the command and
                    // its output. Like a slash command, it opens its own turn.
                    if head.starts_with("<bash-input>") {
                        if let Some(command) = tag_text(&text, "bash-input") {
                            push(&mut turns, current.take());
                            tool_items.clear();
                            current = Some(ConvTurn {
                                prompt: None,
                                at: at(),
                                ended_at: None,
                                reminders: std::mem::take(&mut pending_reminders),
                                prompt_uuid: None,
                                prompt_partial: false,
                                author: None,
                                items: vec![ConvItem::Bash {
                                    command,
                                    stdout: tag_text(&text, "bash-stdout")
                                        .map(|o| cap_chars(&o, COMMAND_OUTPUT_MAX_CHARS)),
                                    stderr: tag_text(&text, "bash-stderr")
                                        .map(|o| cap_chars(&o, COMMAND_OUTPUT_MAX_CHARS)),
                                }],
                            });
                            continue;
                        }
                    }
                    // Anything else that is one lone harness block: folded
                    // under its tag rather than printed as raw XML.
                    if let Some((tag, body)) = lone_block(&text).or_else(|| harness_only(&text)) {
                        push(&mut turns, current.take());
                        tool_items.clear();
                        current = Some(ConvTurn {
                            prompt: None,
                            at: at(),
                            ended_at: None,
                            reminders: std::mem::take(&mut pending_reminders),
                            prompt_uuid: None,
                            prompt_partial: false,
                            author: None,
                            items: vec![ConvItem::Harness {
                                tag,
                                body: cap_chars(&body, COMMAND_OUTPUT_MAX_CHARS),
                            }],
                        });
                        continue;
                    }
                    stripped = Some(unwrap_pasted(&text));
                    if text
                        .trim_start()
                        .starts_with("[Request interrupted by user")
                    {
                        let turn = current.get_or_insert_with(|| ConvTurn {
                            prompt: None,
                            at: at(),
                            ended_at: None,
                            items: Vec::new(),
                            reminders: Vec::new(),
                            prompt_uuid: None,
                            prompt_partial: false,
                            author: None,
                        });
                        turn.items.push(ConvItem::Interrupt {
                            during_tool: text.contains("for tool use"),
                        });
                        continue;
                    }
                }
                if let Some(prompt) = stripped
                    .map(|t| t.trim().to_string())
                    .or_else(|| prompt_text(content))
                {
                    push(&mut turns, current.take());
                    tool_items.clear();
                    current = Some(ConvTurn {
                        // An image-only prompt still opens a turn, unquoted.
                        prompt: (!prompt.is_empty()).then_some(prompt),
                        at: at(),
                        ended_at: None,
                        items: Vec::new(),
                        reminders: std::mem::take(&mut pending_reminders),
                        prompt_uuid: v.get("uuid").and_then(|u| u.as_str()).map(String::from),
                        prompt_partial: has_non_text_blocks(content),
                        author: None,
                    });
                }
            }
            "assistant" => {
                if let Some(serde_json::Value::Array(blocks)) = content {
                    let turn = current.get_or_insert_with(|| ConvTurn {
                        prompt: None,
                        at: at(),
                        ended_at: None,
                        items: Vec::new(),
                        reminders: std::mem::take(&mut pending_reminders),
                        prompt_uuid: None,
                        prompt_partial: false,
                        author: None,
                    });
                    if let Some(ts) = at() {
                        turn.ended_at = Some(ts);
                    }
                    for b in blocks {
                        match b.get("type").and_then(|t| t.as_str()) {
                            Some("text") => {
                                if let Some(t) = b.get("text").and_then(|t| t.as_str()) {
                                    if !t.trim().is_empty() {
                                        turn.items.push(ConvItem::Text {
                                            text: t.trim_end().to_string(),
                                        });
                                    }
                                }
                            }
                            Some("tool_use") => {
                                let id = b.get("id").and_then(|i| i.as_str()).map(String::from);
                                let name = b
                                    .get("name")
                                    .and_then(|n| n.as_str())
                                    .unwrap_or("tool")
                                    .to_string();
                                if let Some(id) = &id {
                                    tool_items.insert(id.clone(), turn.items.len());
                                }
                                let input = b.get("input");
                                if BLOCK_TOOLS.contains(&name.as_str()) {
                                    turn.items.push(ConvItem::Subagent {
                                        id,
                                        agent_type: input
                                            .and_then(|v| v.get("subagent_type"))
                                            .and_then(|v| v.as_str())
                                            .map(String::from),
                                        description: block_description(&name, input),
                                        result: None,
                                        error: false,
                                        at: at(),
                                        ended_at: None,
                                        done: false,
                                        name,
                                    });
                                } else {
                                    let target = tool_target(&name, input);
                                    turn.items.push(ConvItem::Tool {
                                        summary: tool_summary(b),
                                        error: false,
                                        id,
                                        name,
                                        target,
                                        at: at(),
                                        ended_at: None,
                                        done: false,
                                    });
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }
    push(&mut turns, current);
    if !pending_reminders.is_empty() {
        if let Some(last) = turns.last_mut() {
            last.reminders.append(&mut pending_reminders);
        }
    }
    join_notifications(&mut turns);
    turns
}

/// Fill each launching call's block from the notification that reports on
/// it. A notification always lands in a later turn than its call (it is a
/// user entry, which closes the turn in progress), so the map is built over
/// the finished turns and applied in a second walk — the notification and
/// its target are in different turns and cannot both be borrowed mutably.
///
/// A notification with no `tool_use_id`, or one naming a call outside the
/// loaded window, is left standing on its own. So is a mid-stream event:
/// no `status` means progress, not completion.
///
/// `((turn index, item index), report, failed, arrived_at)` for one join.
type NotificationJoin = ((usize, usize), Option<String>, bool, Option<String>);

fn join_notifications(turns: &mut [ConvTurn]) {
    let mut launched: std::collections::HashMap<String, (usize, usize)> =
        std::collections::HashMap::new();
    for (ti, turn) in turns.iter().enumerate() {
        for (ii, item) in turn.items.iter().enumerate() {
            let id = match item {
                ConvItem::Tool { id, .. } | ConvItem::Subagent { id, .. } => id.as_deref(),
                _ => None,
            };
            if let Some(id) = id {
                launched.insert(id.to_string(), (ti, ii));
            }
        }
    }
    // In transcript order, so a resumed agent's later notification
    // overwrites its earlier one.
    let mut updates: Vec<NotificationJoin> = Vec::new();
    for turn in turns.iter() {
        for item in turn.items.iter() {
            let ConvItem::Notification {
                tool_use_id,
                status,
                result,
                at,
                ..
            } = item
            else {
                continue;
            };
            let Some(status) = status.as_deref() else {
                continue;
            };
            let Some(target) = tool_use_id
                .as_deref()
                .and_then(|i| launched.get(i))
                .copied()
            else {
                continue;
            };
            // Coalesced notifications share a turn, whose `at` is the
            // first one's — take the finish time from the notification's
            // own timestamp, falling back to the turn's for a hub that
            // predates the field.
            let ended = at.clone().or_else(|| turn.at.clone());
            updates.push((target, result.clone(), status != "completed", ended));
        }
    }
    // Applied in transcript order, so the newest report wins every field —
    // `error` included. A notification arriving at all is proof the launch
    // succeeded, so there is no launch-time error worth carrying forward: an
    // agent that failed, was resumed and then finished is not a failure.
    for ((ti, ii), report, failed, ended) in updates {
        match turns[ti].items.get_mut(ii) {
            Some(ConvItem::Subagent {
                result,
                error,
                ended_at,
                done,
                ..
            }) => {
                if report.is_some() {
                    *result = report;
                }
                *error = failed;
                *done = true;
                *ended_at = ended;
            }
            // A tool line keeps its own summary — `Bash(command=…)` is the
            // useful text, and the notification's sentence has its own row.
            Some(ConvItem::Tool {
                error,
                ended_at,
                done,
                ..
            }) => {
                *error = failed;
                *done = true;
                *ended_at = ended;
            }
            _ => {}
        }
    }
}

/// Render one turn's items as plain text: text blocks verbatim, one summary
/// line per tool call / subagent / notification / etc. Shared by
/// [`parse_turns`] (whole-file, turn-count based) and
/// [`fetch_transcript_after`] (anchor-positioned, `fresh_for` deltas) so the
/// two never drift into rendering a turn two different ways.
fn render_turn_text(turn: &ConvTurn) -> String {
    turn.items
        .iter()
        .map(|i| match i {
            ConvItem::Text { text } => text.clone(),
            ConvItem::Tool { summary, .. } => format!("{TOOL_USE_PREFIX}{summary}"),
            ConvItem::Subagent {
                name, description, ..
            } => format!(
                "{TOOL_USE_PREFIX}{name}(description={})",
                one_line(description.as_deref().unwrap_or(""))
            ),
            ConvItem::Compact { trigger, .. } => {
                format!("[compacted] {}", trigger.as_deref().unwrap_or("unknown"))
            }
            ConvItem::Command { name, args, .. } => match args {
                Some(a) => format!("[command] {name} {a}"),
                None => format!("[command] {name}"),
            },
            ConvItem::Notification { summary, .. } => format!(
                "[notification] {}",
                one_line(summary.as_deref().unwrap_or(""))
            ),
            ConvItem::Bash { command, .. } => format!("[bash] {command}"),
            ConvItem::Harness { tag, body } => {
                format!("[{tag}] {}", one_line(body))
            }
            ConvItem::Interrupt { .. } => "[interrupted]".to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_string()
}

/// Split a transcript into assistant turns rendered as plain text: each
/// turn's text blocks and `[tool_use] ` summary lines joined with newlines.
/// Turns without assistant content are dropped. Built on
/// [`parse_conversation`].
pub fn parse_turns(jsonl: &str) -> Vec<String> {
    parse_conversation(jsonl)
        .into_iter()
        .filter(|t| !t.items.is_empty())
        .map(|t| render_turn_text(&t))
        .collect()
}

fn item_chars(item: &ConvItem) -> usize {
    match item {
        ConvItem::Text { text } => text.chars().count(),
        ConvItem::Tool {
            summary, target, ..
        } => summary.chars().count() + target.as_deref().map_or(0, |s| s.chars().count()),
        ConvItem::Subagent {
            description,
            result,
            ..
        } => {
            description.as_deref().map_or(0, |s| s.chars().count())
                + result.as_deref().map_or(0, |s| s.chars().count())
        }
        ConvItem::Compact { summary, .. } => summary.as_deref().map_or(0, |s| s.chars().count()),
        ConvItem::Command { name, args, output } => {
            name.chars().count()
                + args.as_deref().map_or(0, |s| s.chars().count())
                + output.as_deref().map_or(0, |s| s.chars().count())
        }
        ConvItem::Notification {
            summary,
            result,
            event,
            ..
        } => {
            summary.as_deref().map_or(0, |s| s.chars().count())
                + result.as_deref().map_or(0, |s| s.chars().count())
                + event.as_deref().map_or(0, |s| s.chars().count())
        }
        ConvItem::Bash {
            command,
            stdout,
            stderr,
        } => {
            command.chars().count()
                + stdout.as_deref().map_or(0, |s| s.chars().count())
                + stderr.as_deref().map_or(0, |s| s.chars().count())
        }
        ConvItem::Harness { tag, body } => tag.chars().count() + body.chars().count(),
        ConvItem::Interrupt { .. } => 0,
    }
}

fn prompt_chars(turn: &ConvTurn) -> usize {
    turn.prompt.as_deref().map_or(0, |p| p.chars().count())
}

/// The reminder bodies a turn carries. They are serialised with the turn
/// (on the hub wire, in the `session_conversation` answer, in the panel), so
/// a budget that does not count them is not a budget: before they moved out
/// of `ConvTurn::prompt` they were counted, and a `/clear`-heavy session
/// carries one multi-KB project-instructions block per cycle.
fn reminder_chars(turn: &ConvTurn) -> usize {
    turn.reminders.iter().map(|r| r.chars().count()).sum()
}

/// Everything a turn puts on the wire that the char budget governs.
fn turn_chars(turn: &ConvTurn) -> usize {
    prompt_chars(turn) + reminder_chars(turn) + turn.items.iter().map(item_chars).sum::<usize>()
}

/// Keep the last `max_turns` turns, then drop the oldest items (and a turn
/// once it has none left) until prompts + items + reminders fit `max_chars`.
/// The newest item is never dropped; see [`fit_last_turn`] for what happens
/// when the last turn alone is over budget.
pub fn trim_conversation(
    mut turns: Vec<ConvTurn>,
    max_turns: usize,
    max_chars: usize,
) -> Conversation {
    let mut truncated = false;
    if turns.len() > max_turns {
        turns.drain(..turns.len() - max_turns);
        truncated = true;
    }
    let mut total: usize = turns.iter().map(turn_chars).sum();
    while total > max_chars && !turns.is_empty() {
        if turns.len() == 1 && turns[0].items.len() <= 1 {
            truncated |= fit_last_turn(&mut turns[0], max_chars);
            break;
        }
        let first = &mut turns[0];
        if !first.items.is_empty() {
            total -= item_chars(&first.items.remove(0));
        }
        if first.items.is_empty() {
            total -= prompt_chars(first) + reminder_chars(first);
            turns.remove(0);
        }
        truncated = true;
    }
    Conversation {
        turns,
        truncated,
        context: None,
        events: Vec::new(),
    }
}

/// Fit a lone turn holding at most one item into `max_chars`. Its reminders
/// go first (nobody wrote them, and the panel folds them away anyway). The
/// reply then keeps what the prompt leaves over, but never less than half
/// the budget (and never less than one char, so a Text item is never
/// blanked); its text is cut from the front, since the end of a reply is
/// what a reader waits for. The prompt then gets the rest and keeps its
/// head. Tool summaries are one short line and are left whole. Returns
/// whether anything was cut.
fn fit_last_turn(turn: &mut ConvTurn, max_chars: usize) -> bool {
    let mut cut = false;
    // The reminders go first. They are harness noise the panel folds into a
    // chip, they are the one text here nobody wrote, and leaving them would
    // make `truncated` a lie: the loop above can strip this turn to a single
    // item and still hand back kilobytes of stapled-on reminder.
    if reminder_chars(turn) > 0 && turn_chars(turn) > max_chars {
        turn.reminders.clear();
        cut = true;
    }
    let item_len = turn.items.first().map_or(0, item_chars);
    let item_budget = item_len
        .min(
            max_chars
                .saturating_sub(prompt_chars(turn))
                .max(max_chars / 2),
        )
        .max(item_len.min(1));
    if let Some(ConvItem::Text { text }) = turn.items.first_mut() {
        if item_len > item_budget {
            *text = text.chars().skip(item_len - item_budget).collect();
            cut = true;
        }
    }
    let prompt_budget = max_chars.saturating_sub(turn.items.first().map_or(0, item_chars));
    if let Some(prompt) = turn.prompt.as_mut() {
        if prompt.chars().count() > prompt_budget {
            *prompt = prompt.chars().take(prompt_budget).collect();
            // What is left is not the prompt that was sent: Retry must not
            // re-send it as if it were.
            turn.prompt_partial = true;
            cut = true;
        }
    }
    if turn.prompt.as_deref() == Some("") {
        turn.prompt = None;
    }
    cut
}

/// The last `count` turns joined with a separator, trimmed from the FRONT
/// to `max_chars` (the end of the reply is what a caller waited for).
pub fn render_tail(turns: &[String], count: usize, max_chars: usize) -> String {
    let count = count.max(1);
    let start = turns.len().saturating_sub(count);
    let joined = turns[start..].join("\n\n---\n\n");
    let total = joined.chars().count();
    if total <= max_chars {
        return joined;
    }
    let dropped = total - max_chars;
    let tail: String = joined.chars().skip(dropped).collect();
    format!("[session_transcript: {dropped} chars dropped from the start — raise max_chars to see more]\n{tail}")
}

/// What to read and how much to render.
#[derive(Debug)]
pub struct TranscriptArgs {
    pub host_alias: String,
    /// tmux session whose pane cwd locates the transcript (interactive
    /// sessions). `None` for background sessions.
    pub tmux_name: Option<String>,
    /// The hook-reported transcript path, tried first when present.
    pub transcript_path: Option<String>,
    /// Fallback cwd when the pane lookup fails / there is no pane.
    pub cwd: Option<String>,
    pub claude_session_id: String,
    /// Number of most-recent turns to return (≥ 1).
    pub turns: usize,
    pub max_chars: usize,
}

/// Build the [`TranscriptArgs`] for a fleet row: the fallback cwd (the
/// worktree, else the project root), the hook-reported transcript path, and
/// the pane name — `None` for rows without a pane (`bg` / `external`).
/// `E_INVALID_STATE` when the row has no `claude_session_id` yet. The store
/// lock is released before returning.
pub fn resolve_args(
    store: &Mutex<Store>,
    row: &SessionRow,
    turns: usize,
    max_chars: usize,
) -> Result<TranscriptArgs, IpcError> {
    let claude_session_id = row.claude_session_id.clone().ok_or_else(|| {
        IpcError::new(
            codes::E_INVALID_STATE,
            format!(
                "session {} has no claude_session_id yet (not reconciled, or not a Claude session)",
                row.id
            ),
        )
    })?;
    let (cwd, transcript_path) = {
        let s = lock(store)?;
        let wt = match row.worktree_id {
            Some(wid) => s.worktree_path(wid).ok().flatten(),
            None => None,
        };
        let cwd = match wt {
            Some(p) => Some(p),
            None => match row.project_id {
                Some(pid) => s.project_base_path(pid).ok().flatten(),
                None => None,
            },
        };
        (cwd, s.session_transcript_path(row.id).ok().flatten())
    };
    let no_pane = crate::store::has_no_pane(&row.kind) || row.tmux_name.starts_with("bg:");
    Ok(TranscriptArgs {
        host_alias: row.host_alias.clone(),
        tmux_name: (!no_pane).then(|| row.tmux_name.clone()),
        transcript_path,
        cwd,
        claude_session_id,
        turns,
        max_chars,
    })
}

/// [`resolve_args`] for a specific conversation of the row. `E_INVALID` when
/// `claude_session_id` is not one of the row's conversations. The transcript
/// path is that conversation's (falls back to the cwd search). The row need
/// not have a current id for an earlier one to be read.
pub fn resolve_args_for(
    store: &Mutex<Store>,
    row: &SessionRow,
    claude_session_id: &str,
    turns: usize,
    max_chars: usize,
) -> Result<TranscriptArgs, IpcError> {
    crate::validate::claude_session_id(claude_session_id)?;
    if row.claude_session_id.as_deref() == Some(claude_session_id) {
        return resolve_args(store, row, turns, max_chars);
    }
    let conv = lock(store)?
        .get_conversation(row.id, claude_session_id)?
        .ok_or_else(|| {
            IpcError::new(
                codes::E_INVALID,
                "claude_session_id is not a conversation of this session",
            )
        })?;
    // Everything but the id and path comes from the row; `resolve_args`
    // only needs an id to proceed.
    let mut probe = row.clone();
    probe.claude_session_id = Some(conv.claude_session_id.clone());
    let mut args = resolve_args(store, &probe, turns, max_chars)?;
    args.claude_session_id = conv.claude_session_id;
    args.transcript_path = conv.transcript_path;
    Ok(args)
}

/// `session_conversation` (Tauri command and MCP tool): read the row's
/// current conversation, or the earlier one `claude_session_id` names, and
/// write the context size back so the row's meter is right immediately —
/// only when the conversation read is the row's current one. The store lock
/// is never held across the fetch.
pub async fn fetch_conversation_for_row(
    store: &Mutex<Store>,
    ssh: &Arc<SshClient>,
    row: &SessionRow,
    claude_session_id: Option<&str>,
    turns: usize,
    max_chars: usize,
    events_limit: i64,
) -> Result<Conversation, IpcError> {
    let args = match claude_session_id {
        Some(id) => resolve_args_for(store, row, id, turns, max_chars)?,
        None => resolve_args(store, row, turns, max_chars)?,
    };
    let claude_id = args.claude_session_id.clone();
    // Read before the fetch, so the match runs over every turn the tail
    // parsed rather than the window kept: a turn trimmed away still takes
    // its row, which is then no later turn's.
    let authors = match lock(store) {
        Ok(s) => s.prompt_authors(row.id, 0).unwrap_or_else(|e| {
            tracing::warn!(
                session_id = row.id,
                code = %e.code,
                "prompt authors query failed; turns go without"
            );
            Vec::new()
        }),
        Err(_) => Vec::new(),
    };
    let mut conv = fetch_conversation_as(args, row_adapter(row), ssh, &authors).await?;
    if let Ok(s) = lock(store) {
        // Zero means the caller draws no timeline, so the query is skipped
        // rather than run and thrown away — one fewer statement under the
        // global store lock on a call the Conversation panel makes every 5 s.
        conv.events = if events_limit == 0 {
            Vec::new()
        } else {
            match s.list_conversation_events(row.id, &claude_id, events_limit) {
                Ok(events) => events,
                Err(e) => {
                    tracing::warn!(
                        session_id = row.id,
                        code = %e.code,
                        "conversation events query failed; returning none"
                    );
                    Vec::new()
                }
            }
        };
        if row.claude_session_id.as_deref() == Some(claude_id.as_str()) {
            // The row knows a 1M window the transcript cannot name (w47-1);
            // read now, so a window this poll proved a moment ago counts.
            if let Some(v) = &mut conv.context {
                let now = s.get_session_by_id(row.id).ok().flatten();
                let window = crate::service::context::window_for_row(
                    now.as_ref().unwrap_or(row),
                    &claude_id,
                    v.window,
                );
                if window != v.window {
                    v.window = window;
                    v.pct = ((v.tokens as f64) * 100.0 / (window.max(1) as f64)).round();
                }
            }
            if let Some(v) = &conv.context {
                let _ = s.set_context(row.id, &claude_id, v.tokens, v.window, "transcript", None);
            }
        }
    }
    Ok(conv)
}

/// Cap on every text field of a [`ToolDetail`] (chars; "…" appended when cut).
pub const TOOL_DETAIL_MAX_CHARS: usize = 8_000;
/// Most bytes of matching transcript lines [`fetch_tool_detail`] reads:
/// room for a result carrying a screenshot ([`TOOL_DETAIL_IMAGE_BYTES`]).
pub const TOOL_DETAIL_READ_BYTES: usize = 6 * 1_048_576;
/// Most images a [`ToolDetail`] carries, and the most base64 bytes of each;
/// a result with more, or a bigger one, counts it in `images_omitted`.
pub const TOOL_DETAIL_MAX_IMAGES: usize = 2;
pub const TOOL_DETAIL_IMAGE_BYTES: usize = 4 * 1_048_576;

/// One tool call's input and result, read on demand (`session_tool_detail`)
/// so the conversation poll never carries them.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolDetail {
    pub id: String,
    pub name: String,
    /// Pretty JSON of the input, ≤ 8 000 chars ("…" when cut).
    pub input: String,
    /// Edit / MultiEdit / Write: the file path and the before/after text,
    /// each ≤ 8 000 chars; None for other tools.
    pub edit: Option<EditDetail>,
    /// Bash: the full command (≤ 8 000 chars); None otherwise.
    pub command: Option<String>,
    /// Result text (string or joined text blocks), ≤ 8 000 chars; None until it arrives.
    pub result: Option<String>,
    pub is_error: bool,
    /// The result's image blocks (a debug device's screenshot), each as
    /// base64 with its type: at most [`TOOL_DETAIL_MAX_IMAGES`], each at
    /// most [`TOOL_DETAIL_IMAGE_BYTES`] of base64.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ToolImage>,
    /// Images of the result left out by those caps.
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub images_omitted: u32,
}

/// One image of a tool result.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolImage {
    /// `image/png`, `image/jpeg`, ...
    pub mime: String,
    /// Base64, as the transcript holds it.
    pub data: String,
}

use crate::serde_util::is_zero_u32;

/// PURE: the image blocks of a tool_result's content, within the caps,
/// and how many were left out. Claude Code writes an image as
/// `{"type":"image","source":{"type":"base64","media_type","data"}}`; an
/// MCP-shaped `{"type":"image","mimeType","data"}` is read too.
fn tool_result_images(block: &serde_json::Value) -> (Vec<ToolImage>, u32) {
    let Some(parts) = block.get("content").and_then(|c| c.as_array()) else {
        return (vec![], 0);
    };
    let mut kept = Vec::new();
    let mut omitted = 0u32;
    for p in parts
        .iter()
        .filter(|p| p.get("type").and_then(|t| t.as_str()) == Some("image"))
    {
        let src = p.get("source").unwrap_or(p);
        let mime = src
            .get("media_type")
            .or_else(|| src.get("mimeType"))
            .and_then(|m| m.as_str())
            .filter(|m| m.starts_with("image/") && m.len() <= 64);
        let data = src.get("data").and_then(|d| d.as_str());
        match (mime, data) {
            (Some(mime), Some(data))
                if kept.len() < TOOL_DETAIL_MAX_IMAGES && data.len() <= TOOL_DETAIL_IMAGE_BYTES =>
            {
                kept.push(ToolImage {
                    mime: mime.to_string(),
                    data: data.to_string(),
                });
            }
            _ => omitted += 1,
        }
    }
    (kept, omitted)
}

/// The file change of an Edit / MultiEdit / Write call.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct EditDetail {
    pub file_path: String,
    pub old: String,
    pub new: String,
}

/// PURE: [`EditDetail`] for a file-editing tool's `input`; `None` for other
/// tools. MultiEdit joins its edits' strings with `"\n…\n"`; Write has an
/// empty `old`.
fn edit_detail(name: &str, input: &serde_json::Value) -> Option<EditDetail> {
    let str_of = |v: &serde_json::Value, k: &str| {
        v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_string()
    };
    let (old, new) = match name {
        "Edit" => (str_of(input, "old_string"), str_of(input, "new_string")),
        "MultiEdit" => {
            let edits: &[serde_json::Value] = input
                .get("edits")
                .and_then(|e| e.as_array())
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let join = |k: &str| {
                edits
                    .iter()
                    .map(|e| str_of(e, k))
                    .collect::<Vec<_>>()
                    .join("\n…\n")
            };
            (join("old_string"), join("new_string"))
        }
        "Write" => (String::new(), str_of(input, "content")),
        _ => return None,
    };
    Some(EditDetail {
        file_path: str_of(input, "file_path"),
        old: cap_chars(&old, TOOL_DETAIL_MAX_CHARS),
        new: cap_chars(&new, TOOL_DETAIL_MAX_CHARS),
    })
}

/// PURE: the detail of tool call `id` from transcript JSONL `lines` (the
/// whole file or just the lines mentioning the id). `None` when no
/// `tool_use` block has that id. Unparseable lines (a cut last line) and
/// blocks of other ids are skipped.
pub fn parse_tool_detail(lines: &str, id: &str) -> Option<ToolDetail> {
    let mut detail: Option<ToolDetail> = None;
    // The result's text, whether it is an error, and its images.
    type ToolResult = (Option<String>, bool, (Vec<ToolImage>, u32));
    let mut result: Option<ToolResult> = None;
    for line in lines.lines() {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let Some(blocks) = v
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(|c| c.as_array())
        else {
            continue;
        };
        for b in blocks {
            match b.get("type").and_then(|t| t.as_str()) {
                Some("tool_use")
                    if detail.is_none() && b.get("id").and_then(|x| x.as_str()) == Some(id) =>
                {
                    let name = b
                        .get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or("")
                        .to_string();
                    let input = b.get("input").cloned().unwrap_or(serde_json::Value::Null);
                    let pretty = serde_json::to_string_pretty(&input).unwrap_or_default();
                    let command = (name == "Bash")
                        .then(|| input.get("command").and_then(|c| c.as_str()))
                        .flatten()
                        .map(|c| cap_chars(c, TOOL_DETAIL_MAX_CHARS));
                    detail = Some(ToolDetail {
                        id: id.to_string(),
                        edit: edit_detail(&name, &input),
                        name,
                        input: cap_chars(&pretty, TOOL_DETAIL_MAX_CHARS),
                        command,
                        result: None,
                        is_error: false,
                        images: vec![],
                        images_omitted: 0,
                    });
                }
                Some("tool_result")
                    if b.get("tool_use_id").and_then(|x| x.as_str()) == Some(id) =>
                {
                    let is_error = b.get("is_error").and_then(|e| e.as_bool()) == Some(true);
                    result = Some((tool_result_text(b), is_error, tool_result_images(b)));
                }
                _ => {}
            }
        }
    }
    let mut d = detail?;
    if let Some((text, is_error, (images, omitted))) = result {
        // A result with no text blocks (e.g. only an image) still arrived.
        d.result = Some(cap_chars(&text.unwrap_or_default(), TOOL_DETAIL_MAX_CHARS));
        d.is_error = is_error;
        d.images = images;
        d.images_omitted = omitted;
    }
    Some(d)
}

/// `session_tool_detail`: the input and result of one tool call of the
/// row's current conversation (or the earlier one `claude_session_id`
/// names), grepped from its transcript on the host. Errors: `E_INVALID`
/// (bad id / not one of the row's conversations), `E_INVALID_STATE`,
/// `E_NO_TRANSCRIPT`, `E_NOTFOUND` (the call is not in the transcript),
/// transport codes. The store lock is never held across the read.
pub async fn fetch_tool_detail(
    store: &Mutex<Store>,
    ssh: &Arc<SshClient>,
    row: &SessionRow,
    claude_session_id: Option<&str>,
    tool_use_id: &str,
) -> Result<ToolDetail, IpcError> {
    crate::validate::tool_use_id(tool_use_id)?;
    let args = match claude_session_id {
        Some(id) => resolve_args_for(store, row, id, CONV_TURNS, CONV_MAX_CHARS)?,
        None => resolve_args(store, row, CONV_TURNS, CONV_MAX_CHARS)?,
    };
    validate_args(&args)?;
    let script = tool_lines_script(
        args.tmux_name.as_deref(),
        args.transcript_path.as_deref(),
        args.cwd.as_deref(),
        &args.claude_session_id,
        tool_use_id,
        TOOL_DETAIL_READ_BYTES,
    );
    let lines = read_tail(&args, &script, ssh).await?;
    row_adapter(row)
        .tool_detail(&lines, tool_use_id)
        .ok_or_else(|| IpcError::new(codes::E_NOTFOUND, "tool call not in transcript"))
}

/// Most timeline events [`fetch_conversation_for_row`] attaches to a
/// `Conversation` for the UI (the `session_conversation` Tauri command).
pub const CONV_EVENTS_LIMIT_UI: i64 = 200;
/// Most timeline events the `session_conversation` MCP tool returns — kept
/// small so an assistant's context is not flooded.
pub const CONV_EVENTS_LIMIT_MCP: i64 = 50;

/// The `session_conversation` tool's `events_limit`: default
/// [`CONV_EVENTS_LIMIT_MCP`], clamped to `0..=CONV_EVENTS_LIMIT_UI` (the
/// desktop asks for the UI window when it reads through a hub).
pub fn conv_events_limit(requested: Option<i64>) -> i64 {
    // Zero is askable, which it was not: the floor was 1, so a caller that
    // draws no timeline still received one event and parsed it. A phone's
    // `Conversation` model has two fields, `turns` and `truncated` — the
    // whole events block came off the wire to be dropped, on every poll.
    requested
        .unwrap_or(CONV_EVENTS_LIMIT_MCP)
        .clamp(0, CONV_EVENTS_LIMIT_UI)
}

/// Validate the values of `args` that are interpolated into a read script.
/// Errors: `E_INVALID` (bad id / host / pane name).
fn validate_args(args: &TranscriptArgs) -> Result<(), IpcError> {
    crate::validate::host_alias(&args.host_alias)?;
    crate::validate::claude_session_id(&args.claude_session_id)?;
    if let Some(name) = args.tmux_name.as_deref() {
        crate::validate::tmux_name_addressable(name)?;
    }
    Ok(())
}

/// Validate `args` and build the script that prints the last `max_bytes` of
/// its transcript. Errors: `E_INVALID` (bad id / host / pane name).
fn tail_script(args: &TranscriptArgs, max_bytes: usize) -> Result<String, IpcError> {
    validate_args(args)?;
    Ok(read_script(
        args.tmux_name.as_deref(),
        args.transcript_path.as_deref(),
        args.cwd.as_deref(),
        &args.claude_session_id,
        max_bytes,
    ))
}

/// `session_transcript`'s read: `read_bytes_for(max_chars)` bytes.
fn transcript_read_script(args: &TranscriptArgs) -> Result<String, IpcError> {
    tail_script(args, read_bytes_for(args.max_chars.clamp(1, MAX_MAX_CHARS)))
}

/// `session_conversation`'s read: a fixed [`CONV_READ_BYTES`] tail.
#[cfg(test)]
fn conversation_read_script(args: &TranscriptArgs) -> Result<String, IpcError> {
    tail_script(args, conv_read_bytes(args.turns))
}

/// PURE: bytes of tail to read for a `turns` window. The default window
/// reads [`CONV_READ_BYTES`]; a wider one ("Load older") scales with it,
/// capped at [`MAX_READ_BYTES`]; a narrower one scales down to
/// [`MIN_CONV_READ_BYTES`].
///
/// The floor used to be [`CONV_READ_BYTES`] itself, which made sense while
/// ten turns was the only window anyone asked for. `since_turn` changed that:
/// a caller that is caught up asks for one turn, and was still costing a
/// megabyte of `tail -c` over SSH on every poll to render it.
pub fn conv_read_bytes(turns: usize) -> usize {
    (CONV_READ_BYTES.saturating_mul(turns.max(1)) / CONV_TURNS)
        .clamp(MIN_CONV_READ_BYTES, MAX_READ_BYTES)
}

/// Run a read `script` built for `args`. Errors: `E_NO_TRANSCRIPT` (file
/// absent — the session has not written a turn yet, or runs on another cwd),
/// `E_SHELL` / `E_SSH*` for transport failures.
async fn read_tail(
    args: &TranscriptArgs,
    script: &str,
    ssh: &Arc<SshClient>,
) -> Result<String, IpcError> {
    let out = run_shell(ssh, &args.host_alias, script).await?;
    if !out.status.success() {
        // ssh's own 255: the host was not reached. `E_SSH`, as the composer
        // on the same screen says it, not `E_SHELL` with ssh's raw line
        // (review w18-1). `local` runs bash here; its 255 is the script's.
        if args.host_alias != "local" {
            if let Some(e) = crate::ssh::host_unreached(&args.host_alias, &out) {
                return Err(e);
            }
        }
        let stderr = String::from_utf8_lossy(&out.stderr);
        if stderr.contains(NO_TRANSCRIPT) {
            return Err(IpcError::new(
                codes::E_NO_TRANSCRIPT,
                format!(
                    "no transcript for claude session {} on {}: {}",
                    args.claude_session_id,
                    args.host_alias,
                    stderr.trim()
                ),
            ));
        }
        return Err(IpcError::new(
            codes::E_SHELL,
            format!("transcript read failed: {}", stderr.trim()),
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Read the last `max_bytes` of `args`' transcript (shared with
/// `service::context`). Errors as [`tail_script`] / [`read_tail`].
pub(crate) async fn read_tail_bytes(
    args: &TranscriptArgs,
    max_bytes: usize,
    ssh: &Arc<SshClient>,
) -> Result<String, IpcError> {
    let script = tail_script(args, max_bytes)?;
    read_tail(args, &script, ssh).await
}

/// Fetch and render a transcript as plain text. Errors as [`tail_script`] /
/// [`read_tail`].
pub async fn fetch_transcript(
    args: TranscriptArgs,
    ssh: &Arc<SshClient>,
) -> Result<String, IpcError> {
    let script = transcript_read_script(&args)?;
    let text = read_tail(&args, &script, ssh).await?;
    let turns = parse_turns(&text);
    Ok(render_tail(
        &turns,
        args.turns,
        args.max_chars.clamp(1, MAX_MAX_CHARS),
    ))
}

/// Where a `session_transcript fresh_for` cursor was left: the opening
/// `at` of the last-served turn, and a fingerprint of that turn's
/// RENDERED TEXT **at the time it was served**.
///
/// `turn_seq` (Stop-hook count) is not a position in the transcript FILE —
/// an in-progress turn, an interrupt, a slash command or a queued prompt
/// each add a parsed [`ConvTurn`] with no Stop behind it, so counting
/// "turn_seq − watermark" turns from the end of the file can land on the
/// wrong entries entirely (see [`fetch_transcript_after`]). Positioning by
/// `at` instead finds the exact turn again regardless of how many
/// un-Stopped turns came and went around it.
///
/// `at` alone is not unique: a command, bash input, harness block,
/// notification or compact boundary each open a turn stamped from the same
/// millisecond timestamp as another entry, so more than one turn can share
/// an `at`. `fingerprint` — [`fresh::snapshot_hash`] of the turn's
/// [`render_turn_text`] — is both the disambiguator (an exact `at` +
/// `fingerprint` match is unambiguously the turn last served, even among
/// duplicates) and the growth detector: `ended_at` only moves on an
/// assistant entry, so an `Interrupt` item or a merged notification could
/// add rendered text with `ended_at` unchanged. A fingerprint mismatch
/// catches ANY change to what the turn renders as, not just a later
/// timestamp.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptAnchor {
    pub at: String,
    pub fingerprint: String,
}

/// One page of a `session_transcript fresh_for` read.
pub struct TranscriptDelta {
    /// The served turns' text, oldest first, joined like [`render_tail`].
    /// Empty when nothing new had renderable content.
    pub text: String,
    /// `true` when turns remain past this page's `max_chars` budget — the
    /// caller re-reads with the SAME `fresh_for` (the anchor already
    /// advanced past everything in `text`) to continue.
    pub more: bool,
    /// The last turn actually served, to store as the next read's
    /// position. `None` only when nothing was ever served (no turn in the
    /// window had both an `at` and content) — there is then nothing to
    /// advance to, and a caller should keep whatever anchor it already had.
    pub anchor: Option<TranscriptAnchor>,
    /// `true` when an `anchor` was given but not found in this read's tail
    /// window (or had no `at` to match against): the cursor cannot be
    /// trusted to position from, so `text`/`anchor` above are instead the
    /// same default window a first, anchor-less read would produce — never
    /// a silent skip.
    pub too_far_behind: bool,
}

fn turn_fingerprint(turn: &ConvTurn) -> String {
    fresh::snapshot_hash(&render_turn_text(turn))
}

fn turn_anchor(turn: &ConvTurn) -> Option<TranscriptAnchor> {
    turn.at.clone().map(|at| TranscriptAnchor {
        at,
        fingerprint: turn_fingerprint(turn),
    })
}

/// Turns with actual rendered content, matching [`parse_turns`]'s own
/// filter exactly: a turn with no items (a prompt that just landed, with
/// no reply yet) is never "the last turn" of a default window, and never
/// an anchor candidate — anchoring on it would both hide the real last
/// reply behind it (nothing says the reply is being skipped) and, since it
/// renders to nothing, produce a cursor a later read can never usefully
/// grow past.
fn renderable(turns: &[ConvTurn]) -> Vec<&ConvTurn> {
    turns.iter().filter(|t| !t.items.is_empty()).collect()
}

/// The last `count` turns of an already-[`renderable`] list (never fewer
/// than 1) — used both for a first read (`anchor: None`) and as the
/// fallback when a stored anchor cannot be located.
fn default_window<'a>(turns: &[&'a ConvTurn], count: usize) -> Vec<&'a ConvTurn> {
    let count = count.max(1);
    let start = turns.len().saturating_sub(count);
    turns[start..].to_vec()
}

/// One oldest-first page of already-positioned turns (see
/// [`render_page`]).
struct TranscriptPage {
    rendered: Vec<String>,
    more: bool,
    /// The last served turn that HAS an `at` (see [`turn_anchor`]) — an
    /// unanchorable turn never replaces it, so a trailing `at: None` turn
    /// leaves the anchor on the turn before it (re-served next time, never
    /// skipped).
    anchor: Option<TranscriptAnchor>,
    /// `rendered.len()` at the moment `anchor` last moved: truncating
    /// `rendered` to this cuts the page back to its last anchorable turn.
    rendered_at_anchor: usize,
}

/// Serve `pending` OLDEST FIRST, keeping whole turns until `max_chars`
/// would be exceeded (`more: true` when turns remain). A single turn
/// bigger than the whole budget is served alone, truncated from the front
/// with its own visible marker, and still passed. See
/// [`fetch_transcript_after`].
fn render_page(pending: &[&ConvTurn], max_chars: usize) -> TranscriptPage {
    let mut page = TranscriptPage {
        rendered: Vec::new(),
        more: false,
        anchor: None,
        rendered_at_anchor: 0,
    };
    let mut used = 0usize;
    fn advance(page: &mut TranscriptPage, turn: &ConvTurn) {
        if let Some(a) = turn_anchor(turn) {
            page.anchor = Some(a);
            page.rendered_at_anchor = page.rendered.len();
        }
    }
    for (idx, turn) in pending.iter().copied().enumerate() {
        let body = render_turn_text(turn);
        if body.is_empty() {
            // No renderable content (a prompt with no reply yet, say) — it
            // still counts as served: never re-offered on the next read.
            advance(&mut page, turn);
            continue;
        }
        let body_len = body.chars().count();
        if page.rendered.is_empty() && body_len > max_chars {
            // One turn alone is over budget: serve it truncated from the
            // front (the end of a reply is what a reader is waiting for),
            // with its own visible marker — and still advance past it,
            // rather than looping forever on the same oversized turn.
            let dropped = body_len - max_chars;
            let tail: String = body.chars().skip(dropped).collect();
            page.rendered.push(format!(
                "[session_transcript: {dropped} chars dropped from the start — raise max_chars to see more]\n{tail}"
            ));
            advance(&mut page, turn);
            page.more = idx + 1 < pending.len();
            break;
        }
        if !page.rendered.is_empty() && used + body_len > max_chars {
            page.more = true;
            break;
        }
        used += body_len;
        page.rendered.push(body);
        advance(&mut page, turn);
    }
    page
}

/// Fetch a `session_transcript fresh_for` page, positioned by `anchor`
/// rather than by counting turns.
///
/// `anchor: None` renders the same last-`args.turns`-[`renderable`]-turns
/// default [`fetch_transcript`] does (a first, `Full` read) and returns
/// the anchor of what it served, so the next read can position from
/// there.
///
/// `anchor: Some(a)` locates the turn `a` names, with more than one turn
/// possibly sharing `a.at` (several can open within the same millisecond —
/// see [`TranscriptAnchor`]'s doc), each tier searching in the direction
/// that cannot skip anything:
/// - an exact match — same `at` AND the same [`turn_fingerprint`] —
///   searched from the END so a duplicate `at` resolves to the MOST
///   RECENT match rather than an earlier coincidental one, is the turn
///   last served, unchanged; the turns strictly AFTER it are new.
/// - failing that, the EARLIEST turn sharing just `a.at` has DIFFERENT
///   content: it grew since it was served (an assistant entry, an
///   interrupt, a merged notification — anything that changes what it
///   renders as). Earliest, not latest: the exact tier already ruled out
///   every turn whose content is unchanged, so among the turns still
///   sharing `a.at` the FIRST is the one that grew — a later match (e.g. a
///   newly opened turn that happens to share the millisecond) would jump
///   past it and every same-`at` turn in between, silently skipping their
///   growth. It is re-served whole, along with anything after it, so
///   nothing served through the old, incomplete copy is lost.
/// - no turn in the window has that `at` at all —
///   [`TranscriptDelta::too_far_behind`] is set and the default window is
///   served instead (the caller answers a reset, never a guess).
///
/// Turns are served OLDEST FIRST, keeping whole turns until `max_chars`
/// would be exceeded (`more: true` when turns remain — advancing the
/// anchor only to the last turn actually placed in `text`, never past
/// content the caller has not seen). A single turn bigger than the whole
/// `max_chars` budget is served alone, truncated from the front with its
/// own visible marker (mirroring [`render_tail`]'s), and the anchor still
/// passes it: unavoidable, but never silent.
///
/// A turn with no `at` cannot be an anchor, so a page never ENDS on one
/// while `more` is true (that stored no new position, and the next call
/// re-served the same page forever): the page is cut back to its last
/// anchorable turn, and the cut turns open the next page. If the page
/// holds no anchorable turn at all, no cut can make progress, and the read
/// is answered as a visible `too_far_behind` reset (the default window,
/// `more: false`) instead.
///
/// Reads the same tail [`fetch_transcript`] would (`args.max_chars`
/// governs the byte budget via [`read_bytes_for`]) and parses it with
/// [`parse_conversation`] instead of [`parse_turns`], so `at` and the
/// rendered content survive into the search above. Errors as
/// [`fetch_transcript`].
pub async fn fetch_transcript_after(
    args: TranscriptArgs,
    anchor: Option<&TranscriptAnchor>,
    ssh: &Arc<SshClient>,
) -> Result<TranscriptDelta, IpcError> {
    let script = transcript_read_script(&args)?;
    let text = read_tail(&args, &script, ssh).await?;
    let turns = crate::agent_adapter::claude().parse_transcript(&text);
    let max_chars = args.max_chars.clamp(1, MAX_MAX_CHARS);
    let window = renderable(&turns);

    let mut too_far_behind = false;
    // Set whenever `pending` came from `default_window` rather than a
    // positioned search — a first read, or the `too_far_behind` fallback,
    // both of which behave like a fresh start. Used below: if the
    // renderable window turned out empty (nothing but a just-landed,
    // reply-less prompt), the anchor still needs to land SOMEWHERE, or the
    // next read has no position to search from at all and answers a
    // needless reset the moment turn_seq moves.
    let mut used_default_window = false;
    let pending: Vec<&ConvTurn> = match anchor {
        None => {
            used_default_window = true;
            default_window(&window, args.turns)
        }
        Some(a) => {
            let exact = turns.iter().enumerate().rev().find(|(_, t)| {
                t.at.as_deref() == Some(a.at.as_str()) && turn_fingerprint(t) == a.fingerprint
            });
            match exact {
                Some((i, _)) => turns[i + 1..].iter().collect(),
                None => {
                    // Earliest match, NOT latest: the exact tier above
                    // already searches from the end, so reaching here means
                    // no turn's CONTENT matches — the anchored turn grew.
                    // Among turns sharing its `at`, the anchored one is the
                    // EARLIEST such turn still unaccounted for (a later
                    // same-`at` turn, e.g. a newly opened one, would have
                    // its own distinct content and is not what grew). The
                    // latest match can jump PAST the grown turn and every
                    // same-`at` turn between it and the match, silently
                    // skipping their growth.
                    let grown = turns
                        .iter()
                        .enumerate()
                        .find(|(_, t)| t.at.as_deref() == Some(a.at.as_str()));
                    match grown {
                        Some((i, _)) => turns[i..].iter().collect(),
                        None => {
                            too_far_behind = true;
                            used_default_window = true;
                            default_window(&window, args.turns)
                        }
                    }
                }
            }
        }
    };

    let mut page = render_page(&pending, max_chars);
    if page.more && page.rendered.len() > page.rendered_at_anchor {
        // The page would end with `more: true` on a turn that has no `at`
        // — one the anchor cannot name. Storing no new anchor would make
        // the next call re-read from the OLD one and serve this same page
        // forever. So a page never ends there:
        if page.anchor.is_some() {
            // Cut it back to its last anchorable turn; the cut turns open
            // the next page instead (re-served, never skipped).
            page.rendered.truncate(page.rendered_at_anchor);
        } else {
            // Nothing in the page can be anchored, so no cut can make
            // progress. Answer it as a visible reset instead — the default
            // window, `more: false`, `too_far_behind` stated — which
            // terminates and says the turns in between were not served.
            too_far_behind = true;
            used_default_window = true;
            page = render_page(&default_window(&window, args.turns), max_chars);
        }
    }
    let TranscriptPage {
        rendered,
        more,
        anchor: mut served_anchor,
        ..
    } = page;
    if served_anchor.is_none() && used_default_window {
        // The renderable window was empty — a just-landed prompt with no
        // reply yet, nothing else in the tail. Anchor on the LAST PARSED
        // turn anyway (it renders to nothing, but it still HAS an `at`):
        // once it is answered, its fingerprint changes and the next read
        // finds it again through the grown tier (item 1's earliest-match
        // rule serves exactly this turn, whole, with its new content).
        // Leaving the anchor `None` here would give the FOLLOWING `After`
        // read nothing to position from — `anchor_missing_for_after` in
        // `orchestration.rs` — turning an ordinary "nothing new to render
        // yet" into a needless `too_far_behind` reset the moment turn_seq
        // next moves.
        served_anchor = turns.last().and_then(turn_anchor);
    }

    Ok(TranscriptDelta {
        text: rendered.join("\n\n---\n\n"),
        more,
        anchor: served_anchor,
        too_far_behind,
    })
}

/// Fetch a transcript as structured turns, trimmed to `args.turns` and
/// `args.max_chars` (callers pass [`CONV_TURNS`] / [`CONV_MAX_CHARS`]),
/// from a fixed [`CONV_READ_BYTES`] tail. Errors as [`tail_script`] /
/// [`read_tail`].
pub async fn fetch_conversation(
    args: TranscriptArgs,
    ssh: &Arc<SshClient>,
) -> Result<Conversation, IpcError> {
    fetch_conversation_as(args, crate::agent_adapter::claude(), ssh, &[]).await
}

/// The agent whose transcript a row's conversation is: the row's adapter,
/// Claude Code's for a row with none (a shell row has no conversation to
/// read, and reads as before).
fn row_adapter(row: &SessionRow) -> &'static dyn crate::agent_adapter::AgentAdapter {
    crate::agent_adapter::for_session(&row.kind, Some(&row.agent))
        .unwrap_or_else(crate::agent_adapter::claude)
}

/// [`fetch_conversation`] for a transcript `agent` wrote, with each turn's
/// author matched from `authors` ([`attach_prompt_authors`]) before the
/// window is trimmed.
async fn fetch_conversation_as(
    args: TranscriptArgs,
    agent: &dyn crate::agent_adapter::AgentAdapter,
    ssh: &Arc<SshClient>,
    authors: &[crate::store::PromptAuthorRow],
) -> Result<Conversation, IpcError> {
    let base = conv_read_bytes(args.turns);
    let window = args.turns.max(1);
    // Keyed by the caller's own narrow budget too (review w02-3): a phone
    // reading one turn and a desktop reading ten judge "still cut" on
    // different tails, and under one key each undid the other's hint.
    let key = (
        args.host_alias.clone(),
        args.claude_session_id.clone(),
        base,
    );
    // A turn that needed a wider read last time starts there (review
    // r5-04-2): the ladder is not climbed from the bottom on every poll.
    let mut budget = remembered_conv_read(&key).map_or(base, |b| b.max(base));
    let mut text = match read_tail_bytes(&args, budget, ssh).await {
        Ok(text) => text,
        // A remembered wide read that fails (a slow link, the wall clock)
        // forgets itself and falls back to the narrow one (review w02-2):
        // otherwise every poll failed until the hub restarted, where the
        // ladder below serves the cut tail.
        Err(e) if budget > base => {
            tracing::debug!(error = %e.message, budget, "[transcript] remembered wide read failed; reading the narrow tail");
            remember_conv_read(key.clone(), None);
            budget = base;
            read_tail_bytes(&args, base, ssh).await?
        }
        Err(e) => return Err(e),
    };
    let mut turns = agent.parse_transcript(&text);
    // A tail cut inside the window's opening turn (or inside one line) is
    // read again wider, so the turn comes back with its prompt and a fixed
    // `at` (reviews w10-1, w10-5).
    while let Some(wider) = wider_conv_read(budget, text.len(), &turns, window) {
        match read_tail_bytes(&args, wider, ssh).await {
            Ok(more) => {
                budget = wider;
                text = more;
                turns = agent.parse_transcript(&text);
            }
            // A wider read that failed (a slow link, the wall clock) does
            // not cost the caller the narrow one it already has.
            Err(e) => {
                tracing::debug!(error = %e.message, wider, "[transcript] wider read failed; serving the cut tail");
                break;
            }
        }
    }
    if budget > base {
        // Kept only while the narrow read would still come back cut: once
        // the long turn is over, the next poll reads the narrow tail again.
        let narrow = agent.parse_transcript(tail_of(&text, base));
        let still_cut =
            text.len() >= base && wider_conv_read(base, base, &narrow, window).is_some();
        remember_conv_read(key, still_cut.then_some(budget));
    }
    if !authors.is_empty() {
        attach_prompt_authors(&mut turns, authors);
    }
    // The Conversation tab may ask for a wider window than the MCP text
    // tool's cap; its own ceiling applies here.
    let mut conv = trim_conversation(
        turns,
        args.turns.max(1),
        args.max_chars.clamp(1, CONV_MAX_CHARS_CEILING),
    );
    // A tail that filled the byte budget started mid-file: older history
    // exists even when the parsed turns fit the window.
    conv.truncated |= text.len() >= budget;
    conv.context = agent.context_usage(&text).as_ref().map(ContextView::from);
    Ok(conv)
}

/// PURE: the wider tail to read after one of `budget` bytes gave `turns`,
/// or `None` when that read stands.
///
/// A tail that filled its budget started mid-file. When no turn of the
/// window (the last `window` parsed) has its prompt, the cut fell inside the
/// window's opening turn, or inside a single line larger than the budget (a
/// screenshot's tool result), which parses to nothing. Such a turn has no
/// prompt and takes its `at` from the first entry still in the tail, which
/// moves on every read: a phone that knows a turn by `(at, prompt)` appended
/// one more copy per poll (review w10-1), and the desktop's thread went
/// empty (review w10-5). The ladder is the default window's budget, then
/// [`MAX_READ_BYTES`]; a turn larger than that is served cut, as before.
fn wider_conv_read(budget: usize, read: usize, turns: &[ConvTurn], window: usize) -> Option<usize> {
    if read < budget || budget >= MAX_READ_BYTES {
        return None;
    }
    // Only the FIRST parsed turn of a tail can be cut, and a cut turn is a
    // bare reply: it opens with the assistant's text or a tool call. A whole
    // turn may have no prompt either (a slash command, a `!` bash line, a
    // task notification, a harness block, a compact boundary), and taking
    // those for a cut made every poll of an idle session re-read megabytes
    // (review r5-04-1). So: the window reaches the first turn, that turn is
    // a bare reply, and nothing in the window has a prompt.
    let bare_reply = |t: &ConvTurn| {
        t.prompt.is_none()
            && t.prompt_uuid.is_none()
            && matches!(
                t.items.first(),
                None | Some(
                    ConvItem::Text { .. } | ConvItem::Tool { .. } | ConvItem::Subagent { .. }
                )
            )
    };
    let prompted = turns
        .iter()
        .any(|t| t.prompt.is_some() || t.prompt_uuid.is_some());
    let cut = turns.len() <= window && !prompted && turns.first().is_none_or(bare_reply);
    cut.then_some(if budget < CONV_READ_BYTES {
        CONV_READ_BYTES
    } else {
        MAX_READ_BYTES
    })
}

/// The last `bytes` of `text`, from a character boundary.
fn tail_of(text: &str, bytes: usize) -> &str {
    let mut from = text.len().saturating_sub(bytes);
    while !text.is_char_boundary(from) {
        from += 1;
    }
    &text[from..]
}

/// The wider budget each conversation (host, session id) last needed for a
/// window whose narrow read is the third field, in memory only: a hint,
/// wrong at worst for one read.
type ConvReadKey = (String, String, usize);
type ConvReads = Mutex<std::collections::HashMap<ConvReadKey, usize>>;
static CONV_READS: std::sync::LazyLock<ConvReads> = std::sync::LazyLock::new(Default::default);

/// Conversations remembered at most; past it the hints are dropped.
const CONV_READS_MAX: usize = 512;

fn remembered_conv_read(key: &ConvReadKey) -> Option<usize> {
    CONV_READS.lock().ok()?.get(key).copied()
}

fn remember_conv_read(key: ConvReadKey, budget: Option<usize>) {
    let Ok(mut reads) = CONV_READS.lock() else {
        return;
    };
    match budget {
        Some(b) => {
            if reads.len() >= CONV_READS_MAX && !reads.contains_key(&key) {
                reads.clear();
            }
            reads.insert(key, b);
        }
        None => {
            reads.remove(&key);
        }
    }
}

#[cfg(test)]
tokio::task_local! {
    /// A test's private `$HOME` for the scripts [`run_shell`] runs. A local
    /// read otherwise searches the developer's real `~/.claude/projects`
    /// (gigabytes on a busy machine), which on a loaded box outlasts
    /// [`READ_WALL_CLOCK`] and turns `E_NO_TRANSCRIPT` into `E_TIMEOUT`.
    /// Task-local rather than `std::env::set_var`, which would race every
    /// other test in the process that reads `HOME`.
    static TEST_HOME: std::path::PathBuf;
}

/// Run a bash script on `host_alias` (local or via ssh), bounded by
/// [`READ_WALL_CLOCK`].
async fn run_shell(
    ssh: &Arc<SshClient>,
    host_alias: &str,
    script: &str,
) -> Result<std::process::Output, IpcError> {
    #[cfg(test)]
    let pinned = TEST_HOME
        .try_with(|h| {
            format!(
                "HOME={}; export HOME\n{script}",
                quote(&h.to_string_lossy())
            )
        })
        .ok();
    #[cfg(test)]
    let script = pinned.as_deref().unwrap_or(script);
    crate::ssh::run_shell_bounded(
        ssh.as_ref(),
        host_alias,
        script,
        std::time::Duration::from_secs(10),
        READ_WALL_CLOCK,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::StartSource;

    /// Every `kind` tag [`ConvItem`] puts on the wire.
    ///
    /// The `match` is the point: it is exhaustive, so a new variant does not
    /// compile until someone edits this function, and editing it means reading
    /// the test below.
    fn kind_tag(item: &ConvItem) -> &'static str {
        match item {
            ConvItem::Text { .. } => "text",
            ConvItem::Tool { .. } => "tool",
            ConvItem::Subagent { .. } => "subagent",
            ConvItem::Compact { .. } => "compact",
            ConvItem::Command { .. } => "command",
            ConvItem::Notification { .. } => "notification",
            ConvItem::Bash { .. } => "bash",
            ConvItem::Harness { .. } => "harness",
            ConvItem::Interrupt { .. } => "interrupt",
        }
    }

    /// **A phone has its own copy of this enum. Adding a variant here is not
    /// the whole change.**
    ///
    /// `session_conversation` is one of the five tools a paired client token
    /// may call, and `fleet-mobile` decodes these items in
    /// `shared/src/commonMain/kotlin/dev/claudefleet/mobile/model/Conversation.kt`.
    /// It falls back to an `Unsupported` placeholder for a tag it does not
    /// know, deliberately, so that an older phone against a newer hub degrades
    /// instead of throwing.
    ///
    /// The cost of that kindness is that drift is **silent in both
    /// directions**. When `notification` landed here (`74c82b3`, "parse task
    /// notifications instead of printing their XML") it improved the desktop
    /// and made the phone worse: those notifications had been arriving as
    /// `text` items holding raw XML — ugly, and readable — and afterwards
    /// arrived tagged, so the phone drew "(unsupported item: notification)".
    /// Content that had been visible stopped being visible. Nothing failed.
    /// Both repositories' suites stayed green, because each side was
    /// internally consistent on its own.
    ///
    /// So this list is a handoff note with a compiler behind it. If you are
    /// here because [`kind_tag`] stopped compiling, the other half of the
    /// change is in `fleet-mobile`: add the variant to `ConvItem`, to
    /// `ConvItemSerializer`, to the renderer's `when` in `SessionScreen.kt`,
    /// and to `ConvItemTest.every_kind_the_hub_emits_today_is_modelled`.
    #[test]
    fn the_wire_kinds_a_phone_must_also_understand() {
        let every = [
            ConvItem::Text {
                text: String::new(),
            },
            ConvItem::Tool {
                summary: String::new(),
                error: false,
                id: None,
                name: String::new(),
                target: None,
                at: None,
                ended_at: None,
                done: true,
            },
            ConvItem::Compact {
                trigger: None,
                pre_tokens: None,
                summary: None,
            },
            ConvItem::Command {
                name: String::new(),
                args: None,
                output: None,
            },
            ConvItem::Bash {
                command: String::new(),
                stdout: None,
                stderr: None,
            },
            ConvItem::Harness {
                tag: String::new(),
                body: String::new(),
            },
            ConvItem::Interrupt { during_tool: false },
        ];

        let mut tags: Vec<&str> = every.iter().map(kind_tag).collect();
        // The two with long field lists are checked through `kind_tag` alone
        // rather than constructed here; what matters is the tag set, and
        // `kind_tag`'s own exhaustiveness is what makes that complete.
        tags.push("subagent");
        tags.push("notification");
        tags.sort_unstable();

        assert_eq!(
            tags,
            [
                "bash",
                "command",
                "compact",
                "harness",
                "interrupt",
                "notification",
                "subagent",
                "text",
                "tool",
            ],
            "the set of wire kinds changed; fleet-mobile decodes these too — see this test's docs"
        );
    }

    /// And the tags are what `serde` actually writes, not what we believe.
    ///
    /// `kind_tag` above is a second statement of the same fact, and two
    /// statements of one fact disagree eventually. This is the one that asks
    /// the serializer.
    #[test]
    fn the_tag_a_variant_serializes_with_is_the_one_named_here() {
        for item in [
            ConvItem::Text { text: "x".into() },
            ConvItem::Compact {
                trigger: None,
                pre_tokens: None,
                summary: None,
            },
            ConvItem::Interrupt { during_tool: true },
        ] {
            let json = serde_json::to_value(&item).expect("ConvItem serializes");
            assert_eq!(
                json.get("kind").and_then(|k| k.as_str()),
                Some(kind_tag(&item)),
                "serde's tag and kind_tag disagree for {json:?}"
            );
        }
    }

    #[test]
    fn project_dir_encoding_matches_claude_code() {
        // Observed on a live install (see module docs).
        assert_eq!(
            encode_project_dir(
                "/mnt/sda4/projects/github.com/martin-janci/claude-fleet/.worktrees/jhkljh"
            ),
            "-mnt-sda4-projects-github-com-martin-janci-claude-fleet--worktrees-jhkljh"
        );
        assert_eq!(encode_project_dir("/home/u"), "-home-u");
        assert_eq!(encode_project_dir("/home/u/a_b c"), "-home-u-a-b-c");
        // Review w49-1, as Claude Code 2.1.42's JS gives them: one `-` per
        // UTF-16 code unit.
        assert_eq!(
            encode_project_dir("/home/martin/Projekty/účtovníctvo"),
            "-home-martin-Projekty---tovn-ctvo"
        );
        assert_eq!(encode_project_dir("/tmp/a😀b"), "-tmp-a--b");
    }

    /// Review w49-1: the hosts' fragment gives the same name as the Rust
    /// rule under the C locale (what a Mac's `bash -lc` from a hub often
    /// has) and under UTF-8.
    #[cfg(unix)]
    #[test]
    fn the_host_encoding_is_locale_free_and_matches_the_rust_one() {
        for path in [
            "/home/martin/Projekty/účtovníctvo",
            "/tmp/a😀b",
            "/x/y-z_w.v",
            "/ü/日本",
        ] {
            for locale in ["C", "C.UTF-8"] {
                let out = crate::proc::std_command("sh")
                    .args(["-c", &format!("printf '%s' \"$1\" | {ENC_SH}"), "sh", path])
                    .env("LC_ALL", locale)
                    .env("LANG", locale)
                    .output()
                    .unwrap();
                assert!(
                    out.status.success(),
                    "{}",
                    String::from_utf8_lossy(&out.stderr)
                );
                assert_eq!(
                    String::from_utf8_lossy(&out.stdout),
                    encode_project_dir(path),
                    "{path} under {locale}"
                );
            }
        }
    }

    #[test]
    fn read_bytes_scales_with_the_char_budget_within_bounds() {
        assert_eq!(read_bytes_for(1), MIN_READ_BYTES);
        assert_eq!(read_bytes_for(8_000), 8_000 * 64);
        assert_eq!(read_bytes_for(64_000), 64_000 * 64);
        assert_eq!(read_bytes_for(usize::MAX), MAX_READ_BYTES);
    }

    #[test]
    fn read_script_quotes_every_interpolated_value() {
        let s = read_script(
            Some("dev-x'; rm -rf /"),
            Some("/h/.claude/projects/it's/abc.jsonl"),
            Some("/home/u/it's"),
            "abc",
            1024,
        );
        assert!(s.contains("tmux -u display-message -p -t '=dev-x'\\''; rm -rf /:'"));
        assert!(
            s.contains("sp='/h/.claude/projects/it'\\''s/abc.jsonl'"),
            "{s}"
        );
        assert!(s.contains("cwd='/home/u/it'\\''s'"), "{s}");
        assert!(s.contains("id='abc'"));
        assert!(s.contains("tail -c 1024"));
        assert!(s.contains("pwd -P"), "fallback dir is resolved physically");
        assert!(
            s.contains(ENC_SH),
            "remote encoding mirrors encode_project_dir"
        );
        // No tmux lookup when the pane name is absent: the `-n ''` test fails.
        let bg = read_script(None, None, Some("/x"), "abc", 1);
        assert!(bg.contains("if [ -n '' ]; then"));
    }

    /// Run [`read_script`] with a private `$HOME` (the script only touches
    /// `$HOME/.claude/projects`), exactly as the host would.
    #[cfg(unix)]
    fn run_script(home: &std::path::Path, script: &str) -> std::process::Output {
        std::process::Command::new("bash")
            .arg("-c")
            .arg(script)
            .env("HOME", home)
            .output()
            .unwrap()
    }

    const SID: &str = "550e8400-e29b-41d4-a716-446655440000";

    #[cfg(unix)]
    fn write_transcript(dir: &std::path::Path, text: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(format!("{SID}.jsonl")), text).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_fallback_dir_resolves_to_the_physical_transcript_dir() {
        // Claude records a session started under `link/proj` (link → real)
        // by its PHYSICAL cwd. A decoy under the logical encoding proves the
        // script resolved the symlink instead of encoding the path verbatim.
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let real = root.join("real");
        std::fs::create_dir_all(real.join("proj")).unwrap();
        let link = root.join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let home = root.join("home");
        let projects = home.join(".claude/projects");
        let phys = real.join("proj");
        let logical = link.join("proj");
        write_transcript(
            &projects.join(encode_project_dir(&phys.to_string_lossy())),
            "PHYSICAL",
        );
        write_transcript(
            &projects.join(encode_project_dir(&logical.to_string_lossy())),
            "LOGICAL-DECOY",
        );
        let script = read_script(None, None, Some(&logical.to_string_lossy()), SID, 1000);
        let out = run_script(&home, &script);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "PHYSICAL");
    }

    #[cfg(unix)]
    #[test]
    fn stored_transcript_path_is_preferred_over_any_derived_path() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let home = root.join("home");
        let cwd = root.join("proj");
        std::fs::create_dir_all(&cwd).unwrap();
        write_transcript(
            &home
                .join(".claude/projects")
                .join(encode_project_dir(&cwd.to_string_lossy())),
            "DERIVED",
        );
        let stored_dir = root.join("elsewhere/.claude/projects/xyz");
        write_transcript(&stored_dir, "STORED");
        let stored = stored_dir.join(format!("{SID}.jsonl"));
        let script = read_script(
            None,
            Some(&stored.to_string_lossy()),
            Some(&cwd.to_string_lossy()),
            SID,
            1000,
        );
        assert_eq!(
            String::from_utf8_lossy(&run_script(&home, &script).stdout),
            "STORED"
        );
        // A stale stored path (file gone) falls back to the derived one.
        std::fs::remove_file(&stored).unwrap();
        let script = read_script(
            None,
            Some(&stored.to_string_lossy()),
            Some(&cwd.to_string_lossy()),
            SID,
            1000,
        );
        assert_eq!(
            String::from_utf8_lossy(&run_script(&home, &script).stdout),
            "DERIVED"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unknown_cwd_or_truncated_dir_name_is_found_by_session_id() {
        // Claude truncates encoded names over 200 chars with a hash suffix;
        // neither that nor a dead pane stops the id-based lookup.
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        write_transcript(
            &home
                .join(".claude/projects")
                .join(format!("{}-3f9a1c", "-x".repeat(100))),
            "BY-ID",
        );
        let out = run_script(&home, &read_script(None, None, None, SID, 1000));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "BY-ID");
        let empty = tmp.path().join("empty-home");
        let out = run_script(&empty, &read_script(None, None, None, SID, 1000));
        assert_eq!(out.status.code(), Some(4));
        assert!(String::from_utf8_lossy(&out.stderr).contains(NO_TRANSCRIPT));
    }

    #[cfg(unix)]
    #[test]
    fn a_login_profiles_own_projects_dir_is_searched() {
        // 2026-12-13: the operator on apollo ran with
        // CLAUDE_CONFIG_DIR=~/.claude-profiles/tech_chuck, whose `projects`
        // is a real directory (not the link to ~/.claude/projects); with no
        // stored path the Conversation tab answered E_NO_TRANSCRIPT forever.
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let cwd = tmp.path().join("operator");
        std::fs::create_dir_all(&cwd).unwrap();
        let phys = std::fs::canonicalize(&cwd).unwrap();
        let profile = home.join(".claude-profiles/tech_chuck/projects");
        write_transcript(
            &profile.join(encode_project_dir(&phys.to_string_lossy())),
            "PROFILE",
        );
        // By the cwd …
        let out = run_script(
            &home,
            &read_script(None, None, Some(&cwd.to_string_lossy()), SID, 1000),
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "PROFILE");
        // … and by the session id alone.
        let out = run_script(&home, &read_script(None, None, None, SID, 1000));
        assert_eq!(String::from_utf8_lossy(&out.stdout), "PROFILE");
    }

    fn line(v: serde_json::Value) -> String {
        v.to_string()
    }

    #[test]
    fn parse_turns_splits_on_human_prompts_and_summarises_tool_use() {
        let jsonl = [
            line(serde_json::json!({"type":"user","message":{"role":"user","content":"first"}})),
            line(serde_json::json!({"type":"assistant","message":{"content":[
                {"type":"thinking","thinking":"secret"},
                {"type":"text","text":"Let me look."},
                {"type":"tool_use","name":"Bash","input":{"command":"ls -la","description":"list"}}
            ]}})),
            line(serde_json::json!({"type":"user","message":{"content":[
                {"type":"tool_result","tool_use_id":"x","content":"a\nb"}]}})),
            line(serde_json::json!({"type":"assistant","message":{"content":[
                {"type":"text","text":"Two files."}]}})),
            line(serde_json::json!({"type":"user","message":{"role":"user","content":"second"}})),
            line(
                serde_json::json!({"type":"assistant","isSidechain":true,"message":{"content":[
                {"type":"text","text":"subagent noise"}]}}),
            ),
            line(serde_json::json!({"type":"assistant","message":{"content":[
                {"type":"text","text":"Done: all good."}]}})),
        ]
        .join("\n");
        let turns = parse_turns(&jsonl);
        assert_eq!(turns.len(), 2);
        assert_eq!(
            turns[0],
            "Let me look.\n[tool_use] Bash(command=ls -la)\nTwo files."
        );
        assert_eq!(turns[1], "Done: all good.");
        assert!(!jsonl.is_empty());
        // Thinking blocks and sidechain entries never leak.
        assert!(!turns
            .iter()
            .any(|t| t.contains("secret") || t.contains("subagent")));
    }

    #[test]
    fn parse_turns_tolerates_a_truncated_leading_line_and_garbage() {
        let jsonl = format!(
            "\"content\":[{{\"type\":\"text\",\"text\":\"cut\"}}]}}}}\nnot json\n{}\n{}",
            line(serde_json::json!({"type":"user","message":{"content":"q"}})),
            line(
                serde_json::json!({"type":"assistant","message":{"content":[{"type":"text","text":"a"}]}})
            ),
        );
        assert_eq!(parse_turns(&jsonl), vec!["a".to_string()]);
        assert!(parse_turns("").is_empty());
    }

    #[test]
    fn render_tail_keeps_the_last_turns_and_trims_from_the_front() {
        let turns = vec!["one".to_string(), "two".to_string(), "three".to_string()];
        assert_eq!(render_tail(&turns, 1, 100), "three");
        assert_eq!(render_tail(&turns, 2, 100), "two\n\n---\n\nthree");
        assert_eq!(
            render_tail(&turns, 0, 100),
            "three",
            "count is floored at 1"
        );
        assert_eq!(
            render_tail(&turns, 10, 100),
            "one\n\n---\n\ntwo\n\n---\n\nthree"
        );
        let cut = render_tail(&turns, 1, 3);
        assert!(cut.starts_with("[session_transcript: 2 chars dropped"));
        assert!(cut.ends_with("\nree"));
        assert_eq!(render_tail(&[], 1, 10), "");
    }

    #[test]
    fn tool_use_summary_is_one_line_and_capped() {
        let b = serde_json::json!({"type":"tool_use","name":"Edit","input":{"file_path":"/a/b.rs","old_string":"x\ny"}});
        assert_eq!(summarize_tool_use(&b), "[tool_use] Edit(file_path=/a/b.rs)");
        let long = serde_json::json!({"type":"tool_use","name":"Bash","input":{"command":"x".repeat(500)}});
        let s = summarize_tool_use(&long);
        assert!(s.chars().count() <= TOOL_SUMMARY_CHARS + 2);
        assert!(!s.contains('\n'));
        let none = serde_json::json!({"type":"tool_use","name":"Skill","input":{"other":1}});
        assert_eq!(summarize_tool_use(&none), "[tool_use] Skill({\"other\":1})");
    }

    #[test]
    fn conv_read_bytes_scales_with_the_window_and_caps() {
        assert_eq!(conv_read_bytes(CONV_TURNS), CONV_READ_BYTES);
        assert_eq!(conv_read_bytes(20), CONV_READ_BYTES * 2);
        assert_eq!(conv_read_bytes(CONV_MAX_TURNS), MAX_READ_BYTES);
    }

    /// A caught-up `since_turn` caller asks for one turn. It used to cost a
    /// megabyte of `tail -c` over SSH to render it; the floor is now a
    /// measured 256 KB (see [`MIN_CONV_READ_BYTES`]), and the default window
    /// is untouched.
    #[test]
    fn a_narrow_window_reads_a_measured_floor_not_a_megabyte() {
        assert_eq!(conv_read_bytes(1), MIN_CONV_READ_BYTES);
        assert_eq!(conv_read_bytes(2), MIN_CONV_READ_BYTES);
        assert_eq!(
            conv_read_bytes(0),
            MIN_CONV_READ_BYTES,
            "no window is one turn"
        );
        // Both are compile-time facts about the constants, so they are checked
        // at compile time: the floor is smaller than the default budget (the
        // whole point), and above the worst one- and two-turn tail measured
        // across 263 real transcripts (159 KB and 171 KB), with headroom.
        const _: () = assert!(MIN_CONV_READ_BYTES < CONV_READ_BYTES);
        const _: () = assert!(MIN_CONV_READ_BYTES > 200 * 1024);
        // And the window everybody else asks for did not move.
        assert_eq!(conv_read_bytes(CONV_TURNS), CONV_READ_BYTES);
    }

    /// A caller that says where it got to asks for what it is missing, not
    /// for the default ten turns. The "+1" is the turn that is running now:
    /// it has not moved `turn_seq` yet and it is the one being waited for.
    #[test]
    fn conv_turns_for_narrows_the_window_to_what_the_caller_is_missing() {
        assert_eq!(
            conv_turns_for(None, Some(20), 20),
            Some(1),
            "caught up: the live turn only"
        );
        assert_eq!(
            conv_turns_for(None, Some(17), 20),
            Some(4),
            "three completed since, plus the live one"
        );
        assert_eq!(
            conv_turns_for(None, None, 20),
            None,
            "no cursor: the caller gets the default window"
        );
    }

    /// An explicit `turns` is the caller naming a window; `since_turn` is the
    /// caller naming a position. The window wins.
    #[test]
    fn an_explicit_turns_beats_a_cursor() {
        assert_eq!(conv_turns_for(Some(50), Some(19), 20), Some(50));
    }

    /// A cursor ahead of the row — a compaction, a `/clear`, a resumed
    /// conversation, a stale client — must not produce an empty window. The
    /// honest answer to "I am ahead of you" is the default picture.
    #[test]
    fn a_cursor_out_of_range_falls_back_to_the_default_window() {
        assert_eq!(conv_turns_for(None, Some(99), 20), None, "ahead of the row");
        assert_eq!(conv_turns_for(None, Some(-1), 20), None, "nonsense");
        assert_eq!(
            conv_turns_for(None, Some(0), 0),
            Some(1),
            "a session with no completed turn yet"
        );
    }

    /// Zero is askable. A caller that draws no timeline — the phone's
    /// `Conversation` model has `turns` and `truncated`, and nothing else —
    /// used to be handed one event anyway and parse it on every poll.
    #[test]
    fn conv_events_limit_allows_none_and_still_caps_the_top() {
        assert_eq!(conv_events_limit(Some(0)), 0, "none is a real answer");
        assert_eq!(conv_events_limit(None), CONV_EVENTS_LIMIT_MCP);
        assert_eq!(
            conv_events_limit(Some(-5)),
            0,
            "below zero is none, not one"
        );
        assert_eq!(
            conv_events_limit(Some(9_999)),
            CONV_EVENTS_LIMIT_UI,
            "the ceiling is unchanged"
        );
    }

    #[test]
    fn conv_limits_default_clamp_and_scale() {
        assert_eq!(conv_limits(None), (CONV_TURNS, CONV_MAX_CHARS));
        assert_eq!(conv_limits(Some(0)), (1, CONV_MAX_CHARS));
        assert_eq!(conv_limits(Some(20)), (20, CONV_MAX_CHARS * 2));
        assert_eq!(
            conv_limits(Some(10_000)),
            (CONV_MAX_TURNS, CONV_MAX_CHARS_CEILING)
        );
    }

    #[test]
    fn parse_conversation_records_when_the_reply_last_advanced() {
        let jsonl = [
            line(serde_json::json!({"type":"user","timestamp":"2026-09-13T10:00:00Z","message":{"content":"go"}})),
            line(serde_json::json!({"type":"assistant","timestamp":"2026-09-13T10:00:05Z","message":{"content":[{"type":"text","text":"a"}]}})),
            line(serde_json::json!({"type":"assistant","timestamp":"2026-09-13T10:02:19Z","message":{"content":[{"type":"text","text":"b"}]}})),
            line(serde_json::json!({"type":"user","timestamp":"2026-09-13T10:03:00Z","message":{"content":"again"}})),
        ]
        .join("\n");
        let turns = parse_conversation(&jsonl);
        assert_eq!(turns[0].at.as_deref(), Some("2026-09-13T10:00:00Z"));
        assert_eq!(turns[0].ended_at.as_deref(), Some("2026-09-13T10:02:19Z"));
        // a prompt with no reply yet has no end
        assert_eq!(turns[1].ended_at, None);
    }

    #[test]
    fn parse_conversation_flags_a_tool_whose_result_was_an_error() {
        let jsonl = [
            line(serde_json::json!({"type":"user","message":{"content":"go"}})),
            line(serde_json::json!({"type":"assistant","message":{"content":[
                {"type":"tool_use","id":"t1","name":"Bash","input":{"command":"cargo test"}},
                {"type":"tool_use","id":"t2","name":"Read","input":{"file_path":"a.rs"}}]}})),
            line(serde_json::json!({"type":"user","message":{"content":[
                {"type":"tool_result","tool_use_id":"t1","is_error":true,"content":"exit 101"},
                {"type":"tool_result","tool_use_id":"t2","content":"ok"}]}})),
            line(serde_json::json!({"type":"assistant","message":{"content":[{"type":"text","text":"One failed."}]}})),
        ]
        .join("\n");
        let turns = parse_conversation(&jsonl);
        assert_eq!(turns.len(), 1);
        assert_eq!(
            turns[0].items,
            vec![
                ConvItem::Tool {
                    summary: "Bash(command=cargo test)".into(),
                    error: true,
                    id: Some("t1".into()),
                    name: "Bash".into(),
                    target: Some("cargo test".into()),
                    at: None,
                    ended_at: None,
                    done: true,
                },
                ConvItem::Tool {
                    summary: "Read(file_path=a.rs)".into(),
                    error: false,
                    id: Some("t2".into()),
                    name: "Read".into(),
                    target: Some("a.rs".into()),
                    at: None,
                    ended_at: None,
                    done: true,
                },
                ConvItem::Text {
                    text: "One failed.".into()
                },
            ]
        );
        // the plain-text projection (MCP) is unchanged by the flag
        assert_eq!(
            parse_turns(&jsonl),
            vec![
                "[tool_use] Bash(command=cargo test)\n[tool_use] Read(file_path=a.rs)\nOne failed."
                    .to_string()
            ]
        );
    }

    #[test]
    fn parse_conversation_keeps_prompts_text_and_tool_lines() {
        let jsonl = [
            line(serde_json::json!({"type":"user","timestamp":"2026-09-13T10:00:00Z","message":{"role":"user","content":"first"}})),
            line(serde_json::json!({"type":"assistant","message":{"content":[
                {"type":"thinking","thinking":"secret"},
                {"type":"text","text":"Let me look."},
                {"type":"tool_use","name":"Bash","input":{"command":"ls -la"}}]}})),
            line(serde_json::json!({"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"x","content":"a"}]}})),
            line(serde_json::json!({"type":"user","message":{"content":[{"type":"text","text":"second"},{"type":"text","text":"part"}]}})),
            line(serde_json::json!({"type":"assistant","isSidechain":true,"message":{"content":[{"type":"text","text":"noise"}]}})),
            line(serde_json::json!({"type":"assistant","message":{"content":[{"type":"text","text":"Done."}]}})),
        ].join("\n");
        let turns = parse_conversation(&jsonl);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].prompt.as_deref(), Some("first"));
        assert_eq!(turns[0].at.as_deref(), Some("2026-09-13T10:00:00Z"));
        assert_eq!(
            turns[0].items,
            vec![
                ConvItem::Text {
                    text: "Let me look.".into()
                },
                ConvItem::Tool {
                    summary: "Bash(command=ls -la)".into(),
                    error: false,
                    id: None,
                    name: "Bash".into(),
                    target: Some("ls -la".into()),
                    at: None,
                    ended_at: None,
                    done: false,
                },
            ]
        );
        assert_eq!(turns[1].prompt.as_deref(), Some("second\npart"));
        assert_eq!(
            turns[1].items,
            vec![ConvItem::Text {
                text: "Done.".into()
            }]
        );
    }

    #[test]
    fn a_prompt_without_reply_is_kept_in_conversation_but_not_in_turns() {
        let jsonl = line(serde_json::json!({"type":"user","message":{"content":"waiting"}}));
        assert_eq!(parse_conversation(&jsonl).len(), 1);
        assert!(parse_turns(&jsonl).is_empty());
    }

    fn jl(lines: &[serde_json::Value]) -> String {
        lines
            .iter()
            .map(|v| v.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }
    fn user(content: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"type":"user","timestamp":"2026-09-18T10:00:00Z","message":{"content":content}})
    }
    fn asst(text: &str) -> serde_json::Value {
        serde_json::json!({"type":"assistant","timestamp":"2026-09-18T10:00:05Z",
            "message":{"content":[{"type":"text","text":text}]}})
    }
    fn tool_use(ts: &str, id: &str, name: &str, input: serde_json::Value) -> serde_json::Value {
        serde_json::json!({"type":"assistant","timestamp":ts,
            "message":{"content":[{"type":"tool_use","id":id,"name":name,"input":input}]}})
    }
    fn tool_result(ts: &str, id: &str, content: serde_json::Value, err: bool) -> serde_json::Value {
        serde_json::json!({"type":"user","timestamp":ts,
            "message":{"content":[{"type":"tool_result","tool_use_id":id,"content":content,"is_error":err}]}})
    }
    /// The exact shape a background `Agent` reports in with.
    fn task_notification(ts: &str, body: &str) -> serde_json::Value {
        serde_json::json!({"type":"user","timestamp":ts,
            "message":{"content":body}})
    }

    #[test]
    fn a_task_notification_becomes_its_own_item_not_a_prompt() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            asst("on it"),
            task_notification(
                "2026-09-18T10:01:00Z",
                "<task-notification>\n\
                 <task-id>a623962a33b4c9765</task-id>\n\
                 <tool-use-id>toolu_1</tool-use-id>\n\
                 <output-file>/private/tmp/x/tasks/a6.output</output-file>\n\
                 <status>completed</status>\n\
                 <summary>Agent \"Posúdiť stratégiu testov\" finished</summary>\n\
                 <note>A task-notification fires each time this agent stops.</note>\n\
                 <result>Mám naštudované všetky zdroje.</result>\n\
                 </task-notification>",
            ),
        ]));
        assert_eq!(t.len(), 2, "the notification opens a turn of its own");
        assert_eq!(t[1].prompt, None, "it is never a prompt");
        assert_eq!(
            t[1].items,
            vec![ConvItem::Notification {
                task_id: Some("a623962a33b4c9765".into()),
                tool_use_id: Some("toolu_1".into()),
                status: Some("completed".into()),
                summary: Some("Agent \"Posúdiť stratégiu testov\" finished".into()),
                result: Some("Mám naštudované všetky zdroje.".into()),
                output_file: Some("/private/tmp/x/tasks/a6.output".into()),
                event: None,
                at: Some("2026-09-18T10:01:00Z".into()),
            }]
        );
    }

    #[test]
    fn a_monitor_event_without_a_tool_use_id_still_parses() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            task_notification(
                "2026-09-18T10:01:00Z",
                "<task-notification>\n\
                 <task-id>buzo0s189</task-id>\n\
                 <summary>Monitor event: \"PR #165 CI checks\"</summary>\n\
                 <event>frontend (ubuntu-24.04): pass</event>\n\
                 </task-notification>",
            ),
        ]));
        let ConvItem::Notification {
            tool_use_id,
            status,
            event,
            ..
        } = &t[1].items[0]
        else {
            panic!("expected a notification, got {:?}", t[1].items[0]);
        };
        assert_eq!(*tool_use_id, None);
        assert_eq!(*status, None, "a mid-stream event reports no completion");
        assert_eq!(event.as_deref(), Some("frontend (ubuntu-24.04): pass"));
    }

    #[test]
    fn a_prompt_that_merely_quotes_the_tag_stays_a_prompt() {
        let text =
            "why did this fire?\n<task-notification>\n<task-id>x</task-id>\n</task-notification>";
        let t = parse_conversation(&jl(&[user(serde_json::json!(text))]));
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].prompt.as_deref(), Some(text));
        assert!(t[0].items.is_empty());
    }

    #[test]
    fn consecutive_notifications_share_one_prompt_less_turn() {
        let note = |id: &str| {
            task_notification(
                "2026-09-18T10:01:00Z",
                &format!(
                    "<task-notification>\n<task-id>{id}</task-id>\n\
                     <status>completed</status>\n<summary>Agent {id} finished</summary>\n\
                     </task-notification>"
                ),
            )
        };
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            asst("dispatched three"),
            note("a1"),
            note("a2"),
            note("a3"),
        ]));
        assert_eq!(
            t.len(),
            2,
            "three arrivals with no reply between them = one turn"
        );
        assert_eq!(t[1].items.len(), 3);
    }

    #[test]
    fn a_notification_after_a_reply_opens_a_fresh_turn() {
        let note = task_notification(
            "2026-09-18T10:01:00Z",
            "<task-notification>\n<task-id>a1</task-id>\n<status>completed</status>\n\
             <summary>Agent a1 finished</summary>\n</task-notification>",
        );
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            note.clone(),
            asst("thanks, agent"),
            note,
        ]));
        assert_eq!(
            t.len(),
            3,
            "a reply between two notifications separates them"
        );
    }

    #[test]
    fn a_notification_result_is_capped_on_a_char_boundary() {
        let long = "é".repeat(NOTIFICATION_RESULT_MAX_CHARS + 500);
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            task_notification(
                "2026-09-18T10:01:00Z",
                &format!(
                    "<task-notification>\n<task-id>a1</task-id>\n<status>completed</status>\n\
                     <summary>done</summary>\n<result>{long}</result>\n</task-notification>"
                ),
            ),
        ]));
        let ConvItem::Notification { result, .. } = &t[1].items[0] else {
            panic!("expected a notification");
        };
        let got = result.as_deref().unwrap();
        assert_eq!(
            got.chars().count(),
            NOTIFICATION_RESULT_MAX_CHARS + 1,
            "capped plus the ellipsis"
        );
        assert!(got.ends_with('…'));
    }

    #[test]
    fn notification_result_cap_is_the_compaction_budget_not_the_subagent_one() {
        assert_eq!(NOTIFICATION_RESULT_MAX_CHARS, 20_000);
        assert_eq!(SUBAGENT_RESULT_MAX_CHARS, 1_500);
    }

    #[test]
    fn a_backgrounded_agents_launch_ack_is_not_its_report() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            tool_use(
                "2026-09-18T10:00:01Z",
                "toolu_1",
                "Agent",
                serde_json::json!({"description":"Posúdiť stratégiu testov","subagent_type":"general-purpose","prompt":"p"}),
            ),
            tool_result(
                "2026-09-18T10:00:02Z",
                "toolu_1",
                serde_json::json!("Async agent launched successfully. (This tool result is internal metadata.)\nagentId: a623962a33b4c9765"),
                false,
            ),
        ]));
        let ConvItem::Subagent { result, done, .. } = &t[0].items[0] else {
            panic!("expected a subagent, got {:?}", t[0].items[0]);
        };
        assert_eq!(*result, None, "the ack is metadata, not a report");
        assert!(!*done, "the agent is still running until it notifies");
    }

    /// The script a `Workflow` call is handed, in the shape the tool's own
    /// contract requires: `meta` first, a pure literal.
    fn workflow_script() -> String {
        [
            "export const meta = {",
            "  name: 'review-changes',",
            "  description: 'Review changed files across dimensions, verify each finding',",
            "  phases: [{ title: 'Review' }, { title: 'Verify' }],",
            "}",
            "const DIMENSIONS = [{ key: 'bugs', description: 'not the workflow's own' }]",
            "return { confirmed: DIMENSIONS }",
        ]
        .join("\n")
    }

    #[test]
    fn a_workflow_is_a_block_of_its_own_not_a_folded_tool_line() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("relaunch T8d then T9")),
            tool_use(
                "2026-09-18T10:00:01Z",
                "toolu_1",
                "Workflow",
                serde_json::json!({"script": workflow_script()}),
            ),
        ]));
        let ConvItem::Subagent {
            name,
            agent_type,
            description,
            done,
            ..
        } = &t[0].items[0]
        else {
            panic!("expected a block, got {:?}", t[0].items[0]);
        };
        assert_eq!(name, "Workflow");
        assert_eq!(*agent_type, None, "a workflow is not a subagent type");
        assert_eq!(
            description.as_deref(),
            Some("Review changed files across dimensions, verify each finding")
        );
        assert!(!*done, "no result yet");
    }

    #[test]
    fn a_workflows_result_is_always_only_its_launch() {
        // Unlike `Agent`, there is no foreground form to tell apart: the tool
        // returns a run id immediately and the report arrives in a
        // notification. So the block stays open with no ack text to read.
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            tool_use(
                "2026-09-18T10:00:01Z",
                "toolu_1",
                "Workflow",
                serde_json::json!({"script": workflow_script()}),
            ),
            tool_result(
                "2026-09-18T10:00:02Z",
                "toolu_1",
                serde_json::json!("Workflow started. runId: wf_abc123"),
                false,
            ),
            task_notification(
                "2026-09-18T18:00:19Z",
                "<task-notification>\n<task-id>wf_abc123</task-id>\n\
                 <tool-use-id>toolu_1</tool-use-id>\n<status>completed</status>\n\
                 <summary>Workflow finished</summary>\n\
                 <result>{\"confirmed\":[]}</result>\n</task-notification>",
            ),
        ]));
        let ConvItem::Subagent {
            result,
            done,
            ended_at,
            ..
        } = &t[0].items[0]
        else {
            panic!("expected a block");
        };
        assert_eq!(
            result.as_deref(),
            Some("{\"confirmed\":[]}"),
            "the notification's report, never the run id the launch returned"
        );
        assert!(*done);
        assert_eq!(ended_at.as_deref(), Some("2026-09-18T18:00:19Z"));
    }

    #[test]
    fn a_workflow_that_fails_to_start_closes_its_block_there() {
        // A failed result is the call's own end — nothing will notify — so
        // the launch-ack rule must not leave it reading as running forever.
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            tool_use(
                "2026-09-18T10:00:01Z",
                "toolu_1",
                "Workflow",
                serde_json::json!({"script": "const meta = 1"}),
            ),
            tool_result(
                "2026-09-18T10:00:02Z",
                "toolu_1",
                serde_json::json!("script must begin with `export const meta`"),
                true,
            ),
        ]));
        let ConvItem::Subagent {
            result,
            done,
            error,
            description,
            ..
        } = &t[0].items[0]
        else {
            panic!("expected a block");
        };
        assert!(*done);
        assert!(*error);
        assert_eq!(
            result.as_deref(),
            Some("script must begin with `export const meta`")
        );
        assert_eq!(
            *description, None,
            "no meta literal, no name, no path: the block is headed by the tool alone"
        );
    }

    #[test]
    fn a_workflow_is_labelled_by_its_own_meta_block() {
        let label = |v: serde_json::Value| block_description("Workflow", Some(&v));
        assert_eq!(
            label(serde_json::json!({"script": workflow_script()})).as_deref(),
            Some("Review changed files across dimensions, verify each finding"),
            "meta.description, and not a `description` inside the script's body"
        );
        assert_eq!(
            label(serde_json::json!({"script":
                "export const meta = { name: 'nightly-sweep' }\nreturn 1"}))
            .as_deref(),
            Some("nightly-sweep"),
            "meta.name when the literal carries no description"
        );
        assert_eq!(
            label(serde_json::json!({"description":"what the caller said","script": workflow_script()}))
                .as_deref(),
            Some("what the caller said"),
            "an explicit description is the caller's own words and wins"
        );
        assert_eq!(
            label(serde_json::json!({"name":"saved-workflow"})).as_deref(),
            Some("saved-workflow"),
            "a predefined workflow names itself"
        );
        assert_eq!(
            label(serde_json::json!({"scriptPath":"/tmp/x/wf.mjs"})).as_deref(),
            Some("/tmp/x/wf.mjs")
        );
        assert_eq!(label(serde_json::json!({"args": [1, 2]})), None);
        // A `Task` / `Agent` call keeps reading only `description`: nothing
        // else in its input is a label (its `prompt` is the whole brief).
        assert_eq!(
            block_description(
                "Agent",
                Some(&serde_json::json!({"prompt":"do the thing","name":"x"}))
            ),
            None
        );
    }

    #[test]
    fn a_workflow_label_is_one_line_and_capped_on_a_char_boundary() {
        let long = "é".repeat(TOOL_TARGET_MAX_CHARS + 50);
        let got = block_description(
            "Workflow",
            Some(&serde_json::json!({"script":
                format!("export const meta = {{\n  description: '{long}',\n}}")})),
        )
        .unwrap();
        assert_eq!(got.chars().count(), TOOL_TARGET_MAX_CHARS + 1);
        assert!(got.ends_with('…'));
        // A multi-byte window cut must not panic either (the window is 1 200
        // bytes into a script of nothing but multi-byte chars).
        let wide = format!(
            "export const meta = {{ name: 'ok' }}\n// {}",
            "ú".repeat(2_000)
        );
        assert_eq!(
            block_description("Workflow", Some(&serde_json::json!({"script": wide}))).as_deref(),
            Some("ok")
        );
    }

    #[test]
    fn a_notification_fills_in_the_agent_block_it_names() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            tool_use(
                "2026-09-18T10:00:01Z",
                "toolu_1",
                "Agent",
                serde_json::json!({"description":"Posúdiť stratégiu testov","subagent_type":"general-purpose","prompt":"p"}),
            ),
            tool_result(
                "2026-09-18T10:00:02Z",
                "toolu_1",
                serde_json::json!("Async agent launched successfully.\nagentId: a6"),
                false,
            ),
            task_notification(
                "2026-09-18T10:12:00Z",
                "<task-notification>\n<task-id>a6</task-id>\n<tool-use-id>toolu_1</tool-use-id>\n\
                 <status>completed</status>\n<summary>Agent finished</summary>\n\
                 <result># Posudok\n\nVšetko overené.</result>\n</task-notification>",
            ),
        ]));
        let ConvItem::Subagent {
            result,
            done,
            error,
            ended_at,
            ..
        } = &t[0].items[0]
        else {
            panic!("expected a subagent");
        };
        assert_eq!(result.as_deref(), Some("# Posudok\n\nVšetko overené."));
        assert!(*done);
        assert!(!*error);
        assert_eq!(ended_at.as_deref(), Some("2026-09-18T10:12:00Z"));
    }

    #[test]
    fn a_failed_notification_flags_the_block_it_names() {
        for status in ["failed", "killed", "stopped"] {
            let t = parse_conversation(&jl(&[
                user(serde_json::json!("go")),
                tool_use(
                    "2026-09-18T10:00:01Z",
                    "toolu_1",
                    "Agent",
                    serde_json::json!({"description":"d","subagent_type":"general-purpose","prompt":"p"}),
                ),
                task_notification(
                    "2026-09-18T10:12:00Z",
                    &format!(
                        "<task-notification>\n<tool-use-id>toolu_1</tool-use-id>\n\
                         <status>{status}</status>\n<summary>s</summary>\n</task-notification>"
                    ),
                ),
            ]));
            let ConvItem::Subagent { error, done, .. } = &t[0].items[0] else {
                panic!("expected a subagent");
            };
            assert!(*error, "{status} is not a success");
            assert!(*done, "{status} closes the call");
        }
    }

    #[test]
    fn a_notification_closes_a_background_bash_without_rewriting_its_summary() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            tool_use(
                "2026-09-18T10:00:01Z",
                "toolu_9",
                "Bash",
                serde_json::json!({"command":"gh run watch","description":"Watch Docker build CI"}),
            ),
            task_notification(
                "2026-09-18T10:05:00Z",
                "<task-notification>\n<task-id>bk9</task-id>\n<tool-use-id>toolu_9</tool-use-id>\n\
                 <status>completed</status>\n\
                 <summary>Background command \"Watch Docker build CI\" completed (exit code 0)</summary>\n\
                 </task-notification>",
            ),
        ]));
        let ConvItem::Tool {
            summary,
            done,
            error,
            ended_at,
            ..
        } = &t[0].items[0]
        else {
            panic!("expected a tool line");
        };
        assert!(
            summary.contains("gh run watch"),
            "the command stays the line's text"
        );
        assert!(*done);
        assert!(!*error);
        assert_eq!(ended_at.as_deref(), Some("2026-09-18T10:05:00Z"));
    }

    #[test]
    fn a_mid_stream_event_closes_nothing() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            tool_use(
                "2026-09-18T10:00:01Z",
                "toolu_5",
                "Monitor",
                serde_json::json!({"description":"PR #165 CI checks"}),
            ),
            task_notification(
                "2026-09-18T10:02:00Z",
                "<task-notification>\n<task-id>bu1</task-id>\n<tool-use-id>toolu_5</tool-use-id>\n\
                 <summary>Monitor event</summary>\n<event>frontend: pass</event>\n</task-notification>",
            ),
        ]));
        let ConvItem::Tool { done, .. } = &t[0].items[0] else {
            panic!("expected a tool line");
        };
        assert!(
            !*done,
            "an event with no status is progress, not completion"
        );
    }

    #[test]
    fn an_unmatched_notification_is_left_standing_alone() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            task_notification(
                "2026-09-18T10:12:00Z",
                "<task-notification>\n<tool-use-id>toolu_gone</tool-use-id>\n\
                 <status>completed</status>\n<summary>s</summary>\n</task-notification>",
            ),
        ]));
        assert!(matches!(t[1].items[0], ConvItem::Notification { .. }));
    }

    #[test]
    fn the_last_notification_wins_when_an_agent_is_resumed() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            tool_use(
                "2026-09-18T10:00:01Z",
                "toolu_1",
                "Agent",
                serde_json::json!({"description":"d","subagent_type":"general-purpose","prompt":"p"}),
            ),
            task_notification(
                "2026-09-18T10:05:00Z",
                "<task-notification>\n<tool-use-id>toolu_1</tool-use-id>\n<status>completed</status>\n\
                 <summary>s</summary>\n<result>first pass</result>\n</task-notification>",
            ),
            asst("keep going"),
            task_notification(
                "2026-09-18T10:20:00Z",
                "<task-notification>\n<tool-use-id>toolu_1</tool-use-id>\n<status>completed</status>\n\
                 <summary>s</summary>\n<result>second pass</result>\n</task-notification>",
            ),
        ]));
        let ConvItem::Subagent {
            result, ended_at, ..
        } = &t[0].items[0]
        else {
            panic!("expected a subagent");
        };
        assert_eq!(result.as_deref(), Some("second pass"));
        assert_eq!(ended_at.as_deref(), Some("2026-09-18T10:20:00Z"));
    }

    #[test]
    fn a_resumed_agent_that_recovers_is_no_longer_marked_failed() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            tool_use(
                "2026-09-18T10:00:01Z",
                "toolu_1",
                "Agent",
                serde_json::json!({"description":"d","subagent_type":"general-purpose","prompt":"p"}),
            ),
            task_notification(
                "2026-09-18T10:05:00Z",
                "<task-notification>\n<tool-use-id>toolu_1</tool-use-id>\n<status>failed</status>\n\
                 <summary>s</summary>\n<result>boom</result>\n</task-notification>",
            ),
            asst("retrying"),
            task_notification(
                "2026-09-18T10:20:00Z",
                "<task-notification>\n<tool-use-id>toolu_1</tool-use-id>\n<status>completed</status>\n\
                 <summary>s</summary>\n<result>fixed it</result>\n</task-notification>",
            ),
        ]));
        let ConvItem::Subagent { result, error, .. } = &t[0].items[0] else {
            panic!("expected a subagent, got {:?}", t[0].items[0]);
        };
        assert_eq!(result.as_deref(), Some("fixed it"));
        assert!(
            !*error,
            "the newest report said completed, so the block is not a failure"
        );
    }

    #[test]
    fn a_resumed_agent_that_then_fails_is_marked_failed() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            tool_use(
                "2026-09-18T10:00:01Z",
                "toolu_1",
                "Agent",
                serde_json::json!({"description":"d","subagent_type":"general-purpose","prompt":"p"}),
            ),
            task_notification(
                "2026-09-18T10:05:00Z",
                "<task-notification>\n<tool-use-id>toolu_1</tool-use-id>\n<status>completed</status>\n\
                 <summary>s</summary>\n<result>first pass</result>\n</task-notification>",
            ),
            asst("carry on"),
            task_notification(
                "2026-09-18T10:20:00Z",
                "<task-notification>\n<tool-use-id>toolu_1</tool-use-id>\n<status>failed</status>\n\
                 <summary>s</summary>\n<result>it broke</result>\n</task-notification>",
            ),
        ]));
        let ConvItem::Subagent { result, error, .. } = &t[0].items[0] else {
            panic!("expected a subagent, got {:?}", t[0].items[0]);
        };
        assert_eq!(result.as_deref(), Some("it broke"));
        assert!(*error, "the newest report said failed");
    }

    #[test]
    fn coalesced_notifications_each_close_their_own_call_at_their_own_time() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            tool_use(
                "2026-09-18T10:00:01Z",
                "toolu_1",
                "Agent",
                serde_json::json!({"description":"first","subagent_type":"general-purpose","prompt":"p"}),
            ),
            tool_use(
                "2026-09-18T10:00:02Z",
                "toolu_2",
                "Agent",
                serde_json::json!({"description":"second","subagent_type":"general-purpose","prompt":"p"}),
            ),
            task_notification(
                "2026-09-18T10:10:00Z",
                "<task-notification>\n<tool-use-id>toolu_1</tool-use-id>\n<status>completed</status>\n\
                 <summary>first finished</summary>\n</task-notification>",
            ),
            task_notification(
                "2026-09-18T10:25:00Z",
                "<task-notification>\n<tool-use-id>toolu_2</tool-use-id>\n<status>completed</status>\n\
                 <summary>second finished</summary>\n</task-notification>",
            ),
        ]));
        // Both notifications share one coalesced turn.
        assert_eq!(t[1].items.len(), 2, "the two notifications coalesce");
        let ends: Vec<Option<&str>> = t[0]
            .items
            .iter()
            .map(|i| match i {
                ConvItem::Subagent { ended_at, .. } => ended_at.as_deref(),
                _ => None,
            })
            .collect();
        assert_eq!(
            ends,
            vec![Some("2026-09-18T10:10:00Z"), Some("2026-09-18T10:25:00Z")],
            "each block takes its own notification's time, not the turn's"
        );
    }

    /// A `Tool` item with only `summary`/`error` set, for synthetic
    /// (non-parsed) test turns that don't exercise the new fields.
    fn tool_item(summary: &str, error: bool) -> ConvItem {
        ConvItem::Tool {
            summary: summary.into(),
            error,
            id: None,
            name: String::new(),
            target: None,
            at: None,
            ended_at: None,
            done: false,
        }
    }

    #[test]
    fn a_tool_item_carries_id_name_target_times_and_done() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            tool_use(
                "2026-09-18T09:00:20.100Z",
                "toolu_1",
                "Bash",
                serde_json::json!({"command":"cargo test -p fleet-core\nsecond line"}),
            ),
            tool_result(
                "2026-09-18T09:00:41.900Z",
                "toolu_1",
                serde_json::json!("ok"),
                false,
            ),
            tool_use(
                "2026-09-18T09:00:42Z",
                "toolu_2",
                "Edit",
                serde_json::json!({"file_path":"/w/src/a.rs","old_string":"a","new_string":"b"}),
            ),
        ]));
        match &t[0].items[0] {
            ConvItem::Tool {
                id,
                name,
                target,
                at,
                ended_at,
                done,
                error,
                ..
            } => {
                assert_eq!(id.as_deref(), Some("toolu_1"));
                assert_eq!(name, "Bash");
                assert_eq!(target.as_deref(), Some("cargo test -p fleet-core"));
                assert_eq!(at.as_deref(), Some("2026-09-18T09:00:20.100Z"));
                assert_eq!(ended_at.as_deref(), Some("2026-09-18T09:00:41.900Z"));
                assert!(*done && !*error);
            }
            other => panic!("{other:?}"),
        }
        match &t[0].items[1] {
            ConvItem::Tool {
                target,
                done,
                ended_at,
                ..
            } => {
                assert_eq!(target.as_deref(), Some("/w/src/a.rs"));
                assert!(!*done);
                assert_eq!(*ended_at, None);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn task_and_agent_calls_become_subagent_items_with_their_final_text() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            tool_use(
                "2026-09-18T09:00:00Z",
                "toolu_3",
                "Task",
                serde_json::json!({"description":"Map the store","prompt":"p","subagent_type":"Explore"}),
            ),
            tool_result(
                "2026-09-18T09:02:00Z",
                "toolu_3",
                serde_json::json!([{"type":"text","text":"Final report: all good"}]),
                false,
            ),
            tool_use(
                "2026-09-18T09:03:00Z",
                "toolu_4",
                "Agent",
                serde_json::json!({"description":"Second"}),
            ),
        ]));
        assert_eq!(
            t[0].items[0],
            ConvItem::Subagent {
                id: Some("toolu_3".into()),
                name: "Task".into(),
                agent_type: Some("Explore".into()),
                description: Some("Map the store".into()),
                result: Some("Final report: all good".into()),
                error: false,
                at: Some("2026-09-18T09:00:00Z".into()),
                ended_at: Some("2026-09-18T09:02:00Z".into()),
                done: true,
            }
        );
        assert!(matches!(
            &t[0].items[1],
            ConvItem::Subagent {
                done: false,
                agent_type: None,
                ..
            }
        ));
    }

    #[test]
    fn a_subagent_result_is_capped_at_1500_chars_in_the_poll_payload() {
        let long = "é".repeat(SUBAGENT_RESULT_MAX_CHARS + 500);
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            tool_use(
                "2026-09-18T09:00:00Z",
                "toolu_9",
                "Task",
                serde_json::json!({"description":"Long"}),
            ),
            tool_result(
                "2026-09-18T09:01:00Z",
                "toolu_9",
                serde_json::json!([{"type":"text","text": long}]),
                false,
            ),
        ]));
        assert_eq!(SUBAGENT_RESULT_MAX_CHARS, 1_500);
        let ConvItem::Subagent {
            result: Some(r), ..
        } = &t[0].items[0]
        else {
            panic!("{:?}", t[0].items[0]);
        };
        assert_eq!(r.chars().count(), 1_501);
        assert!(r.ends_with('…'));
        assert!(r.starts_with(&"é".repeat(1_500)));
    }

    #[test]
    fn a_debug_device_call_names_its_action_and_device() {
        let t = |v: serde_json::Value| tool_target("mcp__claude-fleet__debug_devices", Some(&v));
        assert_eq!(
            t(serde_json::json!({"action": "screenshot", "device": "bench pixel"})).as_deref(),
            Some("screenshot · bench pixel")
        );
        assert_eq!(
            t(serde_json::json!({"action": "claim", "device": "#3", "queue": true})).as_deref(),
            Some("wait in line · #3")
        );
        assert_eq!(
            t(serde_json::json!({"action": "boot", "host": "mac", "name": "iPhone 17"})).as_deref(),
            Some("boot · mac/iPhone 17")
        );
        assert_eq!(
            t(serde_json::json!({"action": "list"})).as_deref(),
            Some("list")
        );
        assert_eq!(t(serde_json::json!({"device": "x"})), None);
    }

    #[test]
    fn tool_target_prefers_what_the_tool_touched() {
        let j = |v: serde_json::Value| Some(v);
        assert_eq!(
            tool_target(
                "Read",
                j(serde_json::json!({"file_path":"/a/b.rs"})).as_ref()
            )
            .as_deref(),
            Some("/a/b.rs")
        );
        assert_eq!(
            tool_target(
                "Grep",
                j(serde_json::json!({"pattern":"fn x","path":"src"})).as_ref()
            )
            .as_deref(),
            Some("fn x")
        );
        assert_eq!(
            tool_target(
                "WebFetch",
                j(serde_json::json!({"url":"https://x.y"})).as_ref()
            )
            .as_deref(),
            Some("https://x.y")
        );
        assert_eq!(
            tool_target("Bash", j(serde_json::json!({"command":"a\nb"})).as_ref()).as_deref(),
            Some("a")
        );
        assert_eq!(
            tool_target("TodoWrite", j(serde_json::json!({"todos":[]})).as_ref()),
            None
        );
        // A SendMessage names its addressee, not the message it carries.
        assert_eq!(
            tool_target(
                "SendMessage",
                j(serde_json::json!({"to":"implementer","message":"## Task 8\n- fix it"})).as_ref()
            )
            .as_deref(),
            Some("implementer")
        );
        // `to` is read for SendMessage only.
        assert_eq!(
            tool_target("send_email", j(serde_json::json!({"to":"a@b.c"})).as_ref()),
            None
        );
        let long = "x".repeat(300);
        assert_eq!(
            tool_target("Bash", j(serde_json::json!({"command": long})).as_ref())
                .unwrap()
                .chars()
                .count(),
            121
        );
    }

    #[test]
    fn the_mcp_text_rendering_of_tools_is_unchanged() {
        let turns = parse_turns(&jl(&[
            user(serde_json::json!("go")),
            tool_use(
                "2026-09-18T09:00:00Z",
                "toolu_1",
                "Bash",
                serde_json::json!({"command":"ls"}),
            ),
        ]));
        assert!(turns.join("\n").contains("[tool_use] Bash(command=ls)"));
    }

    #[test]
    fn subagent_calls_render_like_the_old_tool_summary_in_plain_text() {
        // parse_turns pins the plain-text (MCP) projection: a Subagent
        // renders the same "Name(description=…)" shape tool_summary used
        // to produce for Task/Agent before they were split out.
        let turns = parse_turns(&jl(&[
            user(serde_json::json!("go")),
            tool_use(
                "2026-09-18T09:00:00Z",
                "toolu_5",
                "Task",
                serde_json::json!({"description":"Map the store","prompt":"p","subagent_type":"Explore"}),
            ),
        ]));
        assert!(turns
            .join("\n")
            .contains("[tool_use] Task(description=Map the store)"));
    }

    #[test]
    fn a_compaction_is_its_own_item_with_its_summary_not_a_prompt() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("first")),
            asst("done"),
            serde_json::json!({"type":"system","subtype":"compact_boundary","timestamp":"2026-09-18T10:01:00Z",
                "compactMetadata":{"trigger":"auto","preTokens":180000}}),
            serde_json::json!({"type":"user","isCompactSummary":true,"timestamp":"2026-09-18T10:01:00Z",
                "message":{"content":"This session is being continued… Summary: A"}}),
            user(serde_json::json!("next")),
        ]));
        assert_eq!(t.len(), 3);
        assert_eq!(t[1].prompt, None);
        assert_eq!(
            t[1].items,
            vec![ConvItem::Compact {
                trigger: Some("auto".into()),
                pre_tokens: Some(180_000),
                summary: Some("This session is being continued… Summary: A".into()),
            }]
        );
        assert_eq!(t[2].prompt.as_deref(), Some("next"));
    }

    #[test]
    fn a_slash_command_opens_a_turn_and_collects_its_output() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("<command-name>/model</command-name>\n  <command-message>model</command-message>\n  <command-args>opus</command-args>")),
            user(serde_json::json!("<local-command-stdout>Set model to opus</local-command-stdout>")),
        ]));
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].prompt, None);
        assert_eq!(
            t[0].items,
            vec![ConvItem::Command {
                name: "/model".into(),
                args: Some("opus".into()),
                output: Some("Set model to opus".into()),
            }]
        );
    }

    #[test]
    fn a_command_without_args_has_none() {
        let t = parse_conversation(&jl(&[user(serde_json::json!(
            "<command-name>/clear</command-name>\n<command-message>clear</command-message>\n<command-args></command-args>"
        ))]));
        assert_eq!(
            t[0].items,
            vec![ConvItem::Command {
                name: "/clear".into(),
                args: None,
                output: None
            }]
        );
    }

    #[test]
    fn a_command_message_first_shape_still_parses() {
        let t = parse_conversation(&jl(&[user(serde_json::json!(
            "<command-message>clear</command-message>\n<command-name>/clear</command-name>"
        ))]));
        assert_eq!(
            t[0].items,
            vec![ConvItem::Command {
                name: "/clear".into(),
                args: None,
                output: None
            }]
        );
    }

    #[test]
    fn a_prompt_with_an_embedded_command_tag_stays_a_prompt() {
        let text = "why did this happen?\n<command-name>/model</command-name>";
        let t = parse_conversation(&jl(&[user(serde_json::json!(text)), asst("because")]));
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].prompt.as_deref(), Some(text));
        assert_eq!(
            t[0].items,
            vec![ConvItem::Text {
                text: "because".into()
            }]
        );
    }

    #[test]
    fn a_stdout_looking_prompt_without_an_open_command_stays_a_prompt() {
        let text = "<local-command-stdout>pasted</local-command-stdout> what is this?";
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("first")),
            asst("ok"),
            user(serde_json::json!(text)),
        ]));
        assert_eq!(t.len(), 2);
        assert_eq!(t[1].prompt.as_deref(), Some(text));
    }

    #[test]
    fn embedded_stdout_mid_prompt_is_not_command_output() {
        let text = "look: <local-command-stdout>x</local-command-stdout>";
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("<command-name>/model</command-name>")),
            user(serde_json::json!(text)),
        ]));
        assert_eq!(t.len(), 2);
        assert_eq!(
            t[0].items,
            vec![ConvItem::Command {
                name: "/model".into(),
                args: None,
                output: None
            }]
        );
        assert_eq!(t[1].prompt.as_deref(), Some(text));
    }

    #[test]
    fn meta_entries_are_skipped() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("real prompt")),
            serde_json::json!({"type":"user","isMeta":true,"message":{"content":[{"type":"text","text":"Base directory for this skill: x"}]}}),
            asst("ok"),
        ]));
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].prompt.as_deref(), Some("real prompt"));
        assert_eq!(t[0].items, vec![ConvItem::Text { text: "ok".into() }]);
    }

    #[test]
    fn an_interrupt_is_an_item_of_the_current_turn() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            asst("working"),
            user(
                serde_json::json!([{"type":"text","text":"[Request interrupted by user for tool use]"}]),
            ),
            user(serde_json::json!([{"type":"text","text":"[Request interrupted by user]"}])),
        ]));
        assert_eq!(t.len(), 1);
        assert_eq!(
            t[0].items,
            vec![
                ConvItem::Text {
                    text: "working".into()
                },
                ConvItem::Interrupt { during_tool: true },
                ConvItem::Interrupt { during_tool: false },
            ]
        );
    }

    #[test]
    fn plain_text_rendering_names_the_new_items() {
        let turns = parse_turns(&jl(&[
            user(serde_json::json!(
                "<command-name>/model</command-name><command-args>opus</command-args>"
            )),
            asst("switched"),
            serde_json::json!({"type":"system","subtype":"compact_boundary","compactMetadata":{"trigger":"manual","preTokens":5}}),
        ]));
        let all = turns.join("\n");
        assert!(all.contains("[command] /model opus"));
        assert!(all.contains("[compacted] manual"));
    }

    #[test]
    fn trim_conversation_drops_oldest_first() {
        let t = |p: &str, n: usize| ConvTurn {
            prompt: Some(p.into()),
            at: None,
            ended_at: None,
            reminders: Vec::new(),
            prompt_uuid: None,
            prompt_partial: false,
            author: None,
            items: vec![ConvItem::Text {
                text: "x".repeat(n),
            }],
        };
        let c = trim_conversation(vec![t("a", 10), t("b", 10), t("c", 10)], 2, 1_000);
        assert_eq!(c.turns.len(), 2);
        assert!(c.truncated);
        assert_eq!(c.turns[0].prompt.as_deref(), Some("b"));
        let c = trim_conversation(vec![t("a", 50), t("b", 50)], 10, 60);
        assert!(c.truncated);
        assert_eq!(c.turns.last().unwrap().prompt.as_deref(), Some("b"));
        let c = trim_conversation(vec![t("a", 5)], 10, 1_000);
        assert!(!c.truncated);
    }

    #[test]
    fn leading_assistant_entries_form_a_prompt_less_turn_stamped_by_the_first_entry() {
        // The JSONL tail can start mid-turn: the opening prompt was cut off.
        let jsonl = [
            line(serde_json::json!({"type":"assistant","timestamp":"2026-09-13T09:00:00Z","message":{"content":[{"type":"text","text":"tail"}]}})),
            line(serde_json::json!({"type":"assistant","timestamp":"2026-09-13T09:00:05Z","message":{"content":[{"type":"text","text":"more"}]}})),
            line(serde_json::json!({"type":"user","message":{"content":"next"}})),
            line(serde_json::json!({"type":"assistant","message":{"content":[{"type":"text","text":"ok"}]}})),
        ]
        .join("\n");
        let turns = parse_conversation(&jsonl);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].prompt, None);
        assert_eq!(turns[0].at.as_deref(), Some("2026-09-13T09:00:00Z"));
        assert_eq!(turns[1].at, None, "no timestamp on the prompt entry");
        // A prompt-less turn with no items never appears.
        assert!(parse_conversation("").is_empty());
    }

    #[test]
    fn conversation_serializes_to_the_frontend_shape() {
        let c = Conversation {
            turns: vec![ConvTurn {
                prompt: None,
                at: Some("2026-09-13T10:00:00Z".into()),
                ended_at: None,
                reminders: Vec::new(),
                prompt_uuid: None,
                prompt_partial: false,
                author: None,
                items: vec![
                    ConvItem::Text { text: "hi".into() },
                    tool_item("Bash(command=ls)", false),
                ],
            }],
            truncated: false,
            context: None,
            events: Vec::new(),
        };
        assert_eq!(
            serde_json::to_value(&c).unwrap(),
            serde_json::json!({"turns":[{"prompt":null,"at":"2026-09-13T10:00:00Z","ended_at":null,"reminders":[],"prompt_uuid":null,"prompt_partial":false,"items":[
                {"kind":"text","text":"hi"},
                {"kind":"tool","summary":"Bash(command=ls)","error":false,"id":null,"name":"","target":null,"at":null,"ended_at":null,"done":false}]}],
                "truncated":false,"context":null,"events":[]})
        );
    }

    #[test]
    fn conversation_context_view_rounds_pct() {
        let u = crate::service::context::ContextUsage {
            tokens: 50_000,
            window: 200_000,
            model: None,
        };
        let v = ContextView::from(&u);
        assert_eq!((v.pct, v.stale), (25.0, false));
    }

    #[test]
    fn trim_conversation_counts_prompts_and_keeps_the_newest_item() {
        let turn = ConvTurn {
            prompt: Some("p".repeat(10)),
            at: None,
            ended_at: None,
            reminders: Vec::new(),
            prompt_uuid: None,
            prompt_partial: false,
            author: None,
            items: vec![
                ConvItem::Text {
                    text: "a".repeat(10),
                },
                tool_item(&"b".repeat(10), false),
            ],
        };
        // 30 chars total; a 25 budget drops the oldest item only.
        let c = trim_conversation(vec![turn.clone()], 10, 25);
        assert!(c.truncated);
        assert_eq!(c.turns.len(), 1);
        assert_eq!(c.turns[0].prompt.as_deref(), Some("pppppppppp"));
        assert_eq!(c.turns[0].items, vec![tool_item(&"b".repeat(10), false)]);
        // Exactly at budget: nothing dropped.
        assert!(!trim_conversation(vec![turn], 10, 30).truncated);
    }

    #[test]
    fn capped_tool_line_matches_the_pre_split_rendering_exactly() {
        // Before the Name(input) / prefix split the whole prefixed line was
        // cut at TOOL_SUMMARY_CHARS chars and "…)" appended.
        let long = serde_json::json!({"type":"tool_use","name":"Bash","input":{"command":"é".repeat(500)}});
        let full = format!("[tool_use] Bash(command={})", "é".repeat(500));
        let old = full.chars().take(TOOL_SUMMARY_CHARS).collect::<String>() + "…)";
        assert_eq!(summarize_tool_use(&long), old);
        // At exactly the cap nothing is cut.
        let fits = "[tool_use] Bash(command=)".chars().count();
        let exact = serde_json::json!({"type":"tool_use","name":"Bash","input":{"command":"y".repeat(TOOL_SUMMARY_CHARS - fits)}});
        assert!(!summarize_tool_use(&exact).contains('…'));
        assert_eq!(
            summarize_tool_use(&exact).chars().count(),
            TOOL_SUMMARY_CHARS
        );
    }

    #[test]
    fn a_single_oversized_newest_item_is_cut_from_the_front() {
        let turn = ConvTurn {
            prompt: Some("q".into()),
            at: None,
            ended_at: None,
            reminders: Vec::new(),
            prompt_uuid: None,
            prompt_partial: false,
            author: None,
            items: vec![ConvItem::Text {
                text: format!("{}END", "x".repeat(100)),
            }],
        };
        let c = trim_conversation(vec![turn], 10, 21);
        assert!(c.truncated);
        assert_eq!(c.turns.len(), 1);
        assert_eq!(c.turns[0].prompt.as_deref(), Some("q"));
        let ConvItem::Text { text } = &c.turns[0].items[0] else {
            panic!("text item expected");
        };
        assert_eq!(text.chars().count(), 20);
        assert!(text.ends_with("END"), "{text}");
    }

    #[test]
    fn a_huge_prompt_still_keeps_its_reply() {
        let older = ConvTurn {
            prompt: Some("old".into()),
            at: None,
            ended_at: None,
            reminders: Vec::new(),
            prompt_uuid: None,
            prompt_partial: false,
            author: None,
            items: vec![ConvItem::Text {
                text: "earlier".into(),
            }],
        };
        let turn = ConvTurn {
            prompt: Some(format!("HEAD{}", "p".repeat(70_000))),
            at: None,
            ended_at: None,
            reminders: Vec::new(),
            prompt_uuid: None,
            prompt_partial: false,
            author: None,
            items: vec![
                tool_item("Bash(command=ls)", false),
                ConvItem::Text {
                    text: "the reply!".into(),
                },
            ],
        };
        let c = trim_conversation(vec![older, turn], 10, CONV_MAX_CHARS);
        assert!(c.truncated);
        assert_eq!(c.turns.len(), 1);
        let last = &c.turns[0];
        assert_eq!(
            last.items,
            vec![ConvItem::Text {
                text: "the reply!".into()
            }],
            "the newest reply survives whole"
        );
        let prompt = last.prompt.as_deref().unwrap();
        assert!(prompt.starts_with("HEAD"), "the prompt keeps its head");
        assert_eq!(prompt.chars().count() + 10, CONV_MAX_CHARS);

        // Both oversized: the reply gets half the budget (its end), the
        // prompt the rest (its head); nothing is blanked.
        let both = ConvTurn {
            prompt: Some(format!("HEAD{}", "p".repeat(100))),
            at: None,
            ended_at: None,
            reminders: Vec::new(),
            prompt_uuid: None,
            prompt_partial: false,
            author: None,
            items: vec![ConvItem::Text {
                text: format!("{}END", "x".repeat(100)),
            }],
        };
        let c = trim_conversation(vec![both], 10, 40);
        assert!(c.truncated);
        let ConvItem::Text { text } = &c.turns[0].items[0] else {
            panic!("text item expected");
        };
        assert_eq!(text.chars().count(), 20);
        assert!(text.ends_with("END"));
        assert_eq!(c.turns[0].prompt.as_deref(), Some("HEADpppppppppppppppp"));

        // Even a one-char budget leaves a non-empty reply.
        let tiny = ConvTurn {
            prompt: Some("long prompt".into()),
            at: None,
            ended_at: None,
            reminders: Vec::new(),
            prompt_uuid: None,
            prompt_partial: false,
            author: None,
            items: vec![ConvItem::Text { text: "abc".into() }],
        };
        let c = trim_conversation(vec![tiny], 10, 1);
        assert_eq!(c.turns[0].items, vec![ConvItem::Text { text: "c".into() }]);
        assert_eq!(c.turns[0].prompt, None);
    }

    const RA_UUID: &str = "550e8400-e29b-41d4-a716-446655440001";

    #[test]
    fn resolve_args_uses_the_pane_only_for_rows_that_have_one() {
        let store = std::sync::Mutex::new(crate::store::Store::open_in_memory().unwrap());
        let (tmux_id, bg_id) = {
            let s = store.lock().unwrap();
            s.upsert_host("local").unwrap();
            let tmux_id = s
                .upsert_session("dev-x", "local", None, None, 1, 1, "running", None)
                .unwrap();
            s.set_claude_session_id(tmux_id, SID).unwrap();
            s.set_transcript_path_by_claude_id(SID, "/h/.claude/projects/p/x.jsonl")
                .unwrap();
            let bg_id = s
                .upsert_bg_session(
                    "local",
                    &format!("bg:{RA_UUID}"),
                    None,
                    RA_UUID,
                    None,
                    1,
                    "external",
                    1,
                )
                .unwrap();
            (tmux_id, bg_id)
        };
        let row = |id| {
            store
                .lock()
                .unwrap()
                .get_session_by_id(id)
                .unwrap()
                .unwrap()
        };

        let a = resolve_args(&store, &row(tmux_id), 3, 500).unwrap();
        assert_eq!(a.host_alias, "local");
        assert_eq!(a.tmux_name.as_deref(), Some("dev-x"));
        assert_eq!(
            a.transcript_path.as_deref(),
            Some("/h/.claude/projects/p/x.jsonl")
        );
        assert_eq!(a.claude_session_id, SID);
        assert_eq!((a.turns, a.max_chars), (3, 500));

        let a = resolve_args(&store, &row(bg_id), 1, 1).unwrap();
        assert_eq!(a.tmux_name, None);
        assert_eq!(a.claude_session_id, RA_UUID);

        // The kind decides, not only the sentinel prefix.
        let mut odd = row(tmux_id);
        odd.kind = "external".into();
        assert_eq!(resolve_args(&store, &odd, 1, 1).unwrap().tmux_name, None);

        let mut no_id = row(tmux_id);
        no_id.claude_session_id = None;
        assert_eq!(
            resolve_args(&store, &no_id, 1, 1).unwrap_err().code,
            "E_INVALID_STATE"
        );
    }

    const CONV_A: &str = "550e8400-e29b-41d4-a716-4466554400aa";
    const CONV_B: &str = "550e8400-e29b-41d4-a716-4466554400bb";

    /// A row whose current conversation is A, with an earlier B; each has
    /// a transcript in `dir` whose last reply used `a_tokens` / `b_tokens`.
    fn two_conversations(
        dir: &std::path::Path,
        a_tokens: i64,
        b_tokens: i64,
    ) -> (std::sync::Mutex<Store>, SessionRow, String, String) {
        let write = |id: &str, tokens: i64| {
            let p = dir.join(format!("{id}.jsonl"));
            let line = serde_json::json!({"type":"assistant","message":{
                "model":"claude-opus-5","usage":{"input_tokens": tokens}}});
            std::fs::write(&p, format!("{line}\n")).unwrap();
            p.to_string_lossy().into_owned()
        };
        let (pa, pb) = (write(CONV_A, a_tokens), write(CONV_B, b_tokens));
        let store = std::sync::Mutex::new(Store::open_in_memory().unwrap());
        let row = {
            let s = store.lock().unwrap();
            s.upsert_host("local").unwrap();
            let id = s
                .upsert_session(
                    "no-such-pane-t7",
                    "local",
                    None,
                    None,
                    1,
                    1,
                    "running",
                    None,
                )
                .unwrap();
            s.rebind_conversation(id, CONV_B, StartSource::Startup, Some(&pb), None)
                .unwrap();
            s.rebind_conversation(id, CONV_A, StartSource::Clear, Some(&pa), None)
                .unwrap();
            s.get_session_by_id(id).unwrap().unwrap()
        };
        (store, row, pa, pb)
    }

    #[test]
    fn resolve_args_for_an_earlier_conversation_uses_its_path() {
        let dir = tempfile::tempdir().unwrap();
        let (store, row, pa, pb) = two_conversations(dir.path(), 1, 2);
        let a = resolve_args_for(&store, &row, CONV_B, 3, 500).unwrap();
        assert_eq!(a.claude_session_id, CONV_B);
        assert_eq!(a.transcript_path.as_deref(), Some(pb.as_str()));
        assert_eq!((a.turns, a.max_chars), (3, 500));
        // The current id is the plain resolve.
        let a = resolve_args_for(&store, &row, CONV_A, 3, 500).unwrap();
        assert_eq!(a.transcript_path.as_deref(), Some(pa.as_str()));
        // Not one of the row's conversations / not an id at all.
        let unknown = "550e8400-e29b-41d4-a716-4466554400cc";
        assert_eq!(
            resolve_args_for(&store, &row, unknown, 3, 500)
                .unwrap_err()
                .code,
            "E_INVALID"
        );
        assert_eq!(
            resolve_args_for(&store, &row, "../x", 3, 500)
                .unwrap_err()
                .code,
            "E_INVALID"
        );
    }

    #[test]
    fn resolve_args_for_an_earlier_conversation_needs_no_current_id() {
        let dir = tempfile::tempdir().unwrap();
        let (store, mut row, _, pb) = two_conversations(dir.path(), 1, 2);
        row.claude_session_id = None;
        let a = resolve_args_for(&store, &row, CONV_B, 3, 500).unwrap();
        assert_eq!(a.claude_session_id, CONV_B);
        assert_eq!(a.transcript_path.as_deref(), Some(pb.as_str()));
    }

    #[test]
    fn resolve_args_for_finds_a_conversation_older_than_the_newest_500() {
        let dir = tempfile::tempdir().unwrap();
        let (store, row, _, pb) = two_conversations(dir.path(), 1, 2);
        {
            let s = store.lock().unwrap();
            // 500 conversations newer than B (A is already one of them).
            for i in 0..500i64 {
                s.conn_ref()
                    .execute(
                        "INSERT INTO conversations (session_id, claude_session_id, \
                             started_at, start_source, ended_at) \
                         VALUES (?1, ?2, ?3, 'clear', ?3)",
                        rusqlite::params![
                            row.id,
                            format!("550e8400-e29b-41d4-a716-{i:012}"),
                            4_000_000_000i64 + i
                        ],
                    )
                    .unwrap();
            }
            assert!(!s
                .list_conversations(row.id, 500)
                .unwrap()
                .iter()
                .any(|c| c.claude_session_id == CONV_B));
        }
        let a = resolve_args_for(&store, &row, CONV_B, 3, 500).unwrap();
        assert_eq!(a.transcript_path.as_deref(), Some(pb.as_str()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fetch_for_row_writes_the_context_back_only_for_the_current_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let (store, row, _, _) = two_conversations(dir.path(), 1_000, 2_000);
        let ssh = Arc::new(SshClient::new());
        let ctx = |store: &std::sync::Mutex<Store>| {
            let s = store.lock().unwrap();
            s.get_session_by_id(row.id)
                .unwrap()
                .unwrap()
                .context
                .context_tokens
        };
        let before = ctx(&store);
        let conv = fetch_conversation_for_row(
            &store,
            &ssh,
            &row,
            Some(CONV_B),
            10,
            8_000,
            CONV_EVENTS_LIMIT_UI,
        )
        .await
        .unwrap();
        assert_eq!(conv.context.as_ref().map(|c| c.tokens), Some(2_000));
        assert_eq!(ctx(&store), before, "an earlier conversation is read-only");
        let conv =
            fetch_conversation_for_row(&store, &ssh, &row, None, 10, 8_000, CONV_EVENTS_LIMIT_UI)
                .await
                .unwrap();
        assert_eq!(conv.context.as_ref().map(|c| c.tokens), Some(1_000));
        assert_eq!(ctx(&store), Some(1_000));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fetch_for_row_attaches_only_the_requested_conversations_events() {
        let dir = tempfile::tempdir().unwrap();
        let (store, row, _, _) = two_conversations(dir.path(), 1_000, 2_000);
        {
            let s = store.lock().unwrap();
            s.insert_session_event_for(row.id, Some(CONV_A), "prompt_sent", Some("a1"))
                .unwrap();
            s.insert_session_event_for(row.id, Some(CONV_B), "prompt_sent", Some("b1"))
                .unwrap();
            s.insert_session_event_for(row.id, Some(CONV_A), "turn_ended", Some("a2"))
                .unwrap();
        }
        let ssh = Arc::new(SshClient::new());
        let conv = fetch_conversation_for_row(
            &store,
            &ssh,
            &row,
            Some(CONV_B),
            10,
            8_000,
            CONV_EVENTS_LIMIT_UI,
        )
        .await
        .unwrap();
        assert_eq!(
            conv.events
                .iter()
                .map(|e| e.detail.clone())
                .collect::<Vec<_>>(),
            vec![Some("b1".to_string())]
        );
        let conv = fetch_conversation_for_row(
            &store,
            &ssh,
            &row,
            Some(CONV_A),
            10,
            8_000,
            CONV_EVENTS_LIMIT_UI,
        )
        .await
        .unwrap();
        assert_eq!(
            conv.events
                .iter()
                .map(|e| e.detail.clone())
                .collect::<Vec<_>>(),
            vec![Some("a1".to_string()), Some("a2".to_string())],
            "oldest first, only this conversation's events"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fetch_for_row_caps_events_at_the_limit_keeping_the_newest() {
        let dir = tempfile::tempdir().unwrap();
        let (store, row, _, _) = two_conversations(dir.path(), 1_000, 2_000);
        {
            let s = store.lock().unwrap();
            for d in ["a1", "a2", "a3"] {
                s.insert_session_event_for(row.id, Some(CONV_A), "prompt_sent", Some(d))
                    .unwrap();
            }
        }
        let ssh = Arc::new(SshClient::new());
        let conv = fetch_conversation_for_row(&store, &ssh, &row, Some(CONV_A), 10, 8_000, 2)
            .await
            .unwrap();
        assert_eq!(
            conv.events
                .iter()
                .map(|e| e.detail.clone())
                .collect::<Vec<_>>(),
            vec![Some("a2".to_string()), Some("a3".to_string())]
        );
    }

    fn tail_args(max_chars: usize) -> TranscriptArgs {
        TranscriptArgs {
            host_alias: "mefistos".into(),
            tmux_name: None,
            transcript_path: None,
            cwd: Some("/w".into()),
            claude_session_id: "00000000-0000-0000-0000-00000000beef".into(),
            turns: CONV_TURNS,
            max_chars,
        }
    }

    #[test]
    fn the_default_window_reads_one_mib_whatever_the_char_budget() {
        // The Conversation panel polls every 5 s; a 4 MB tail per poll over
        // ssh is too heavy, so the read is derived from the TURN window and
        // not from the character budget — a 100-char budget over ten turns
        // still has to read the ten turns.
        assert_eq!(CONV_READ_BYTES, 1_048_576);
        for budget in [CONV_MAX_CHARS, 100] {
            let script = conversation_read_script(&tail_args(budget)).unwrap();
            assert!(script.contains("tail -c 1048576 "), "{script}");
        }
        // A narrow window is where it does move: see
        // `a_narrow_window_reads_a_measured_floor_not_a_megabyte`.
        let mut narrow = tail_args(CONV_MAX_CHARS);
        narrow.turns = 1;
        let script = conversation_read_script(&narrow).unwrap();
        assert!(
            script.contains(&format!("tail -c {MIN_CONV_READ_BYTES} ")),
            "{script}"
        );
    }

    #[test]
    fn session_transcript_keeps_its_char_derived_read_budget() {
        let script = transcript_read_script(&tail_args(CONV_MAX_CHARS)).unwrap();
        let expected = format!("tail -c {} ", read_bytes_for(CONV_MAX_CHARS));
        assert!(script.contains(&expected), "{script}");
        assert_eq!(read_bytes_for(CONV_MAX_CHARS), 4_096_000);
    }

    #[test]
    fn read_scripts_validate_their_inputs() {
        let mut bad = tail_args(100);
        bad.claude_session_id = "../../etc".into();
        assert_eq!(
            conversation_read_script(&bad).unwrap_err().code,
            "E_INVALID"
        );
        assert_eq!(transcript_read_script(&bad).unwrap_err().code, "E_INVALID");
    }

    /// Reviews w10-1 / w10-5: a full tail whose window holds no prompted
    /// turn is read again wider; anything else stands.
    #[test]
    fn a_tail_cut_inside_the_windows_turn_is_read_again_wider() {
        let headless = parse_conversation(
            r#"{"type":"assistant","timestamp":"2026-01-01T00:00:05Z","message":{"content":[{"type":"text","text":"still going"}]}}"#,
        );
        assert_eq!(headless.len(), 1);
        assert!(headless[0].prompt.is_none());
        let small = MIN_CONV_READ_BYTES;
        // A caught-up phone's one-turn read: the live turn outgrew the tail.
        assert_eq!(
            wider_conv_read(small, small, &headless, 1),
            Some(CONV_READ_BYTES)
        );
        // One line larger than the budget parses to nothing.
        assert_eq!(
            wider_conv_read(CONV_READ_BYTES, CONV_READ_BYTES, &[], CONV_TURNS),
            Some(MAX_READ_BYTES)
        );
        // The whole file was read, or there is nothing wider to read.
        assert_eq!(wider_conv_read(small, small - 1, &headless, 1), None);
        assert_eq!(
            wider_conv_read(MAX_READ_BYTES, MAX_READ_BYTES, &headless, 1),
            None
        );
        // A prompted turn in the window: the read stands, cut or not.
        let prompted = parse_conversation(concat!(
            r#"{"type":"user","timestamp":"2026-01-01T00:00:00Z","message":{"content":"fix it"}}"#,
            "\n",
            r#"{"type":"assistant","timestamp":"2026-01-01T00:00:05Z","message":{"content":[{"type":"text","text":"done"}]}}"#,
        ));
        assert!(prompted.last().unwrap().prompt.is_some());
        assert_eq!(wider_conv_read(small, small, &prompted, 1), None);
        // An older cut turn above a prompted one needs nothing.
        let mut both = headless.clone();
        both.extend(prompted.clone());
        assert_eq!(wider_conv_read(small, small, &both, 1), None);
        // Review r5-04-1: a WHOLE turn with no prompt (a task notification,
        // a slash command) is not a cut one, alone or after a cut turn.
        let notified = parse_conversation(concat!(
            r#"{"type":"user","timestamp":"2026-01-01T00:01:00Z","message":{"content":"<task-notification><task-id>t1</task-id><status>completed</status><summary>done</summary></task-notification>"}}"#,
            "\n",
            r#"{"type":"assistant","timestamp":"2026-01-01T00:01:05Z","message":{"content":[{"type":"text","text":"noted"}]}}"#,
        ));
        assert_eq!(notified.len(), 1, "{notified:?}");
        assert!(notified[0].prompt.is_none());
        assert_eq!(wider_conv_read(small, small, &notified, 1), None);
        let mut after_cut = headless.clone();
        after_cut.extend(notified);
        assert_eq!(wider_conv_read(small, small, &after_cut, 1), None);
    }

    /// Review r5-04-2: a wider budget is remembered per conversation and
    /// forgotten again; `tail_of` never splits a character.
    #[test]
    fn a_wider_read_is_remembered_per_conversation() {
        let key = ("h-r5".to_string(), "sid-r5".to_string(), 1usize << 18);
        assert_eq!(remembered_conv_read(&key), None);
        remember_conv_read(key.clone(), Some(CONV_READ_BYTES));
        assert_eq!(remembered_conv_read(&key), Some(CONV_READ_BYTES));
        // Review w02-3: another window of the same conversation has its own
        // hint, and forgetting one leaves the other.
        let other = (key.0.clone(), key.1.clone(), CONV_READ_BYTES);
        assert_eq!(remembered_conv_read(&other), None);
        remember_conv_read(other.clone(), Some(MAX_READ_BYTES));
        remember_conv_read(other.clone(), None);
        assert_eq!(remembered_conv_read(&key), Some(CONV_READ_BYTES));
        remember_conv_read(key.clone(), None);
        assert_eq!(remembered_conv_read(&key), None);
        assert_eq!(tail_of("aé", 1), "");
        assert_eq!(tail_of("aéb", 2), "b");
        assert_eq!(tail_of("ab", 9), "ab");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fetch_conversation_maps_a_missing_local_transcript_to_e_no_transcript() {
        let ssh = Arc::new(SshClient::new());
        let dir = tempfile::tempdir().unwrap();
        // An empty `$HOME`, not the developer's own (see `TEST_HOME`).
        let home = tempfile::tempdir().unwrap();
        let err = TEST_HOME
            .scope(
                home.path().to_path_buf(),
                fetch_conversation(
                    TranscriptArgs {
                        host_alias: "local".into(),
                        tmux_name: None,
                        transcript_path: None,
                        cwd: Some(dir.path().to_string_lossy().into_owned()),
                        claude_session_id: "00000000-0000-0000-0000-00000000beef".into(),
                        turns: CONV_TURNS,
                        max_chars: CONV_MAX_CHARS,
                    },
                    &ssh,
                ),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, "E_NO_TRANSCRIPT");
    }

    #[tokio::test]
    async fn fetch_rejects_an_invalid_session_id() {
        let ssh = Arc::new(SshClient::new());
        let err = fetch_transcript(
            TranscriptArgs {
                host_alias: "local".into(),
                tmux_name: None,
                transcript_path: None,
                cwd: Some("/tmp".into()),
                claude_session_id: "../../etc".into(),
                turns: 1,
                max_chars: 100,
            },
            &ssh,
        )
        .await
        .unwrap_err();
        assert!(err.code.starts_with("E_"), "{}", err.code);
        assert_ne!(err.code, "E_NO_TRANSCRIPT");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fetch_maps_a_missing_local_transcript_to_e_no_transcript() {
        let ssh = Arc::new(SshClient::new());
        let dir = tempfile::tempdir().unwrap();
        // An empty `$HOME`, not the developer's own (see `TEST_HOME`).
        let home = tempfile::tempdir().unwrap();
        let err = TEST_HOME
            .scope(
                home.path().to_path_buf(),
                fetch_transcript(
                    TranscriptArgs {
                        host_alias: "local".into(),
                        tmux_name: None,
                        transcript_path: None,
                        cwd: Some(dir.path().to_string_lossy().into_owned()),
                        claude_session_id: "00000000-0000-0000-0000-00000000dead".into(),
                        turns: 1,
                        max_chars: 100,
                    },
                    &ssh,
                ),
            )
            .await
            .unwrap_err();
        assert_eq!(err.code, "E_NO_TRANSCRIPT");
    }

    #[test]
    fn tool_use_id_validation() {
        assert!(crate::validate::tool_use_id("toolu_01AbC-9").is_ok());
        for bad in ["", "a b", "x;rm", &"a".repeat(101), "toolu_$x"] {
            assert!(crate::validate::tool_use_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn detail_of_an_edit_with_its_result() {
        let lines = jl(&[
            tool_use(
                "t",
                "toolu_2",
                "Edit",
                serde_json::json!({"file_path":"/w/a.rs","old_string":"let a = 1;","new_string":"let a = 2;"}),
            ),
            tool_result(
                "t",
                "toolu_2",
                serde_json::json!("The file /w/a.rs has been updated."),
                false,
            ),
        ]);
        let d = parse_tool_detail(&lines, "toolu_2").unwrap();
        assert_eq!(d.name, "Edit");
        assert_eq!(
            d.edit,
            Some(EditDetail {
                file_path: "/w/a.rs".into(),
                old: "let a = 1;".into(),
                new: "let a = 2;".into()
            })
        );
        assert_eq!(
            d.result.as_deref(),
            Some("The file /w/a.rs has been updated.")
        );
        assert!(!d.is_error);
        assert_eq!(d.command, None);
    }

    #[test]
    fn detail_of_a_failed_bash_and_of_a_pending_call() {
        let lines = jl(&[
            tool_use(
                "t",
                "toolu_1",
                "Bash",
                serde_json::json!({"command":"cargo test"}),
            ),
            tool_result(
                "t",
                "toolu_1",
                serde_json::json!([{"type":"text","text":"error: 2 failed"}]),
                true,
            ),
            tool_use(
                "t",
                "toolu_9",
                "Read",
                serde_json::json!({"file_path":"/x"}),
            ),
        ]);
        let d = parse_tool_detail(&lines, "toolu_1").unwrap();
        assert_eq!(d.command.as_deref(), Some("cargo test"));
        assert_eq!(d.result.as_deref(), Some("error: 2 failed"));
        assert!(d.is_error);
        let p = parse_tool_detail(&lines, "toolu_9").unwrap();
        assert_eq!(p.result, None);
        assert!(p.input.contains("\"file_path\""));
        assert_eq!(parse_tool_detail(&lines, "toolu_missing"), None);
    }

    #[test]
    fn detail_text_is_capped() {
        let big = "y".repeat(20_000);
        let lines = jl(&[
            tool_use(
                "t",
                "toolu_5",
                "Bash",
                serde_json::json!({"command": big.clone()}),
            ),
            tool_result("t", "toolu_5", serde_json::json!(big), false),
        ]);
        let d = parse_tool_detail(&lines, "toolu_5").unwrap();
        assert_eq!(d.command.unwrap().chars().count(), 8_001);
        assert_eq!(d.result.unwrap().chars().count(), 8_001);
        assert!(d.input.chars().count() <= 8_001);
    }

    #[test]
    fn a_results_images_ride_along_within_their_caps() {
        let img = |data: &str| {
            serde_json::json!({"type": "image",
                "source": {"type": "base64", "media_type": "image/png", "data": data}})
        };
        let big = "A".repeat(TOOL_DETAIL_IMAGE_BYTES + 1);
        let lines = jl(&[
            tool_use(
                "t",
                "toolu_6",
                "mcp__claude-fleet__debug_devices",
                serde_json::json!({"action": "screenshot", "device": "pixel"}),
            ),
            tool_result(
                "t",
                "toolu_6",
                serde_json::json!([
                    {"type": "text", "text": "Pixel on mac: 3 bytes"},
                    img("iVBO"),
                    {"type": "image", "mimeType": "image/jpeg", "data": "/9j/"},
                    img("third"),
                    img(&big),
                ]),
                false,
            ),
        ]);
        let d = parse_tool_detail(&lines, "toolu_6").unwrap();
        assert_eq!(d.result.as_deref(), Some("Pixel on mac: 3 bytes"));
        assert_eq!(
            d.images,
            vec![
                ToolImage {
                    mime: "image/png".into(),
                    data: "iVBO".into()
                },
                ToolImage {
                    mime: "image/jpeg".into(),
                    data: "/9j/".into()
                },
            ]
        );
        assert_eq!(d.images_omitted, 2);
        // A detail without images serialises as before.
        let plain = parse_tool_detail(
            &jl(&[
                tool_use("t", "toolu_7", "Bash", serde_json::json!({"command": "ls"})),
                tool_result("t", "toolu_7", serde_json::json!("ok"), false),
            ]),
            "toolu_7",
        )
        .unwrap();
        let v = serde_json::to_value(&plain).unwrap();
        assert!(v.get("images").is_none() && v.get("images_omitted").is_none());
    }

    #[test]
    fn detail_of_multiedit_and_write() {
        let lines = jl(&[
            tool_use(
                "t",
                "toolu_m",
                "MultiEdit",
                serde_json::json!({"file_path":"/w/b.rs","edits":[
                {"old_string":"a","new_string":"b"},{"old_string":"c","new_string":"d"}]}),
            ),
            tool_use(
                "t",
                "toolu_w",
                "Write",
                serde_json::json!({"file_path":"/w/c.rs","content":"fn main() {}"}),
            ),
        ]);
        let m = parse_tool_detail(&lines, "toolu_m").unwrap();
        assert_eq!(
            m.edit,
            Some(EditDetail {
                file_path: "/w/b.rs".into(),
                old: "a\n…\nc".into(),
                new: "b\n…\nd".into()
            })
        );
        let w = parse_tool_detail(&lines, "toolu_w").unwrap();
        assert_eq!(
            w.edit,
            Some(EditDetail {
                file_path: "/w/c.rs".into(),
                old: "".into(),
                new: "fn main() {}".into()
            })
        );
        assert_eq!(w.command, None);
    }

    #[test]
    fn detail_ignores_a_truncated_line_and_other_ids_that_share_a_prefix() {
        // `grep -F toolu_1` also matches `toolu_12`, and `head -c` may cut
        // the last line mid-JSON.
        let lines = format!(
            "{}\n{}\n{{\"type\":\"user\",\"mess",
            tool_use(
                "t",
                "toolu_12",
                "Bash",
                serde_json::json!({"command":"other"})
            ),
            tool_use(
                "t",
                "toolu_1",
                "Bash",
                serde_json::json!({"command":"mine"})
            ),
        );
        let d = parse_tool_detail(&lines, "toolu_1").unwrap();
        assert_eq!(d.command.as_deref(), Some("mine"));
        assert_eq!(d.result, None);
    }

    #[test]
    fn the_tool_lines_script_quotes_the_id_and_greps_fixed_strings() {
        let s = tool_lines_script(
            None,
            Some("/h/.claude/projects/x/a.jsonl"),
            None,
            "aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            "toolu_1",
            262_144,
        );
        assert!(s.contains("grep -F -- 'toolu_1'"));
        assert!(s.contains("head -c 262144"));
    }

    #[cfg(unix)]
    #[test]
    fn the_tool_lines_script_prints_matching_lines_and_succeeds_on_no_match() {
        let home = tempfile::tempdir().unwrap();
        let proj = home.path().join(".claude/projects/-x");
        let text = jl(&[
            tool_use("t", "toolu_a", "Bash", serde_json::json!({"command":"ls"})),
            asst("unrelated"),
        ]);
        write_transcript(&proj, &text);
        let hit = run_script(
            home.path(),
            &tool_lines_script(None, None, None, SID, "toolu_a", 1024),
        );
        assert!(hit.status.success());
        let out = String::from_utf8_lossy(&hit.stdout);
        assert!(
            out.contains("toolu_a") && !out.contains("unrelated"),
            "{out}"
        );
        let miss = run_script(
            home.path(),
            &tool_lines_script(None, None, None, SID, "toolu_zz", 1024),
        );
        assert!(miss.status.success(), "a missing id is not a shell failure");
        assert!(miss.stdout.is_empty());
    }

    // ─── Harness XML in a user entry (system-reminder / pasted_content /
    //     bash mode / unknown blocks) ──────────────────────────────────────

    const WORKTREE_REMINDER: &str = "<system-reminder>\n\
         You are operating in a git worktree.\n\
         Worktree path: /Users/x/p/.claude/worktrees/w\n\
         </system-reminder>";

    #[test]
    fn a_system_reminder_is_stripped_from_the_prompt_and_carried_beside_it() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!(format!(
                "{WORKTREE_REMINDER}\n\nUI nereflektuje"
            ))),
            asst("ok"),
        ]));
        assert_eq!(t.len(), 1);
        assert_eq!(
            t[0].prompt.as_deref(),
            Some("UI nereflektuje"),
            "the reminder never shows up as prompt text"
        );
        assert_eq!(t[0].reminders.len(), 1, "it is carried for the chip");
        assert!(t[0].reminders[0].starts_with("You are operating in a git worktree."));
        assert!(
            !t[0].reminders[0].contains("<system-reminder>"),
            "the chip carries the body, not the tag"
        );
    }

    #[test]
    fn a_reminder_only_entry_opens_no_turn_and_rides_the_next_prompt() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!(WORKTREE_REMINDER)),
            user(serde_json::json!("go")),
            asst("ok"),
        ]));
        assert_eq!(t.len(), 1, "the reminder alone is not a turn");
        assert_eq!(t[0].prompt.as_deref(), Some("go"));
        assert_eq!(t[0].reminders.len(), 1);
    }

    #[test]
    fn a_trailing_reminder_only_entry_rides_the_turn_it_follows() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!("go")),
            asst("ok"),
            user(serde_json::json!(WORKTREE_REMINDER)),
        ]));
        assert_eq!(t.len(), 1);
        assert_eq!(
            t[0].reminders.len(),
            1,
            "no turn left to open, so it lands here"
        );
    }

    #[test]
    fn several_reminders_in_one_entry_are_all_carried() {
        let t = parse_conversation(&jl(&[
            user(serde_json::json!(format!(
                "{WORKTREE_REMINDER}\nhello\n<system-reminder>second</system-reminder>"
            ))),
            asst("ok"),
        ]));
        assert_eq!(t[0].prompt.as_deref(), Some("hello"));
        assert_eq!(t[0].reminders.len(), 2);
        assert_eq!(t[0].reminders[1], "second");
    }

    #[test]
    fn pasted_content_is_unwrapped_even_with_the_broken_close_tag() {
        // Claude Code emits `</pasted_content id="8f92">` — not a well-formed
        // close tag, so a naive `tag_text` misses it.
        let t = parse_conversation(&jl(&[
            user(serde_json::json!(
                "UI nereflektuje \n\n<pasted_content id=\"8f92\">\naasd\n</pasted_content id=\"8f92\"> \
                 funkcionalita nie je dokoncena"
            )),
            asst("ok"),
        ]));
        let p = t[0].prompt.clone().unwrap();
        assert!(!p.contains("pasted_content"), "no wrapper survives: {p}");
        assert!(p.contains("aasd"), "the pasted text itself is kept: {p}");
        assert!(p.starts_with("UI nereflektuje"), "{p}");
        assert!(p.ends_with("funkcionalita nie je dokoncena"), "{p}");
    }

    #[test]
    fn bash_mode_becomes_a_bash_item_not_a_prompt() {
        let t = parse_conversation(&jl(&[user(serde_json::json!(
            "<bash-input>git pull --ff-only</bash-input>\
             <bash-stdout>Already up to date.</bash-stdout><bash-stderr></bash-stderr>"
        ))]));
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].prompt, None, "a `!` line is never a prompt");
        assert_eq!(
            t[0].items,
            vec![ConvItem::Bash {
                command: "git pull --ff-only".into(),
                stdout: Some("Already up to date.".into()),
                stderr: None,
            }]
        );
    }

    #[test]
    fn an_unknown_harness_block_is_a_neutral_item_not_raw_xml() {
        let t = parse_conversation(&jl(&[user(serde_json::json!(
            "<ci-monitor-event>\nPR #12 checks failed\n</ci-monitor-event>"
        ))]));
        assert_eq!(t.len(), 1);
        assert_eq!(t[0].prompt, None);
        assert_eq!(
            t[0].items,
            vec![ConvItem::Harness {
                tag: "ci-monitor-event".into(),
                body: "PR #12 checks failed".into(),
            }]
        );
    }

    /// The two readers of a user turn agree: a harness-shaped tag that is
    /// not on the shared list is the person's (the hook would store it as
    /// the first prompt, so the view shows it as one), and an entry of
    /// listed blocks only is never a prompt, even when it is not one lone
    /// block — a stray command output pair with no command open.
    #[test]
    fn the_transcript_and_the_hook_agree_on_what_a_prompt_is() {
        for text in [
            "<my-widget>x</my-widget> renders blank",
            "<my-widget>x</my-widget>",
        ] {
            let t = parse_conversation(&jl(&[user(serde_json::json!(text)), asst("ok")]));
            assert_eq!(t[0].prompt.as_deref(), Some(text));
            assert!(!crate::service::prompt_origin::is_harness(text));
        }
        let stray = "<local-command-stdout>Set model to opus</local-command-stdout>\
                     <local-command-stderr></local-command-stderr>";
        let t = parse_conversation(&jl(&[user(serde_json::json!(stray)), asst("ok")]));
        assert_eq!(t[0].prompt, None, "{:?}", t[0]);
        assert_eq!(
            t[0].items[0],
            ConvItem::Harness {
                tag: "local-command-stdout".into(),
                body: "Set model to opus".into(),
            }
        );
        assert!(crate::service::prompt_origin::is_harness(stray));
        let ide = "<ide_selection>lines 3-9 of pay.rs</ide_selection>";
        let t = parse_conversation(&jl(&[user(serde_json::json!(ide))]));
        assert_eq!(t[0].prompt, None);
        assert!(crate::service::prompt_origin::is_harness(ide));
    }

    /// The accepting case, which the two tests this replaces never reached:
    /// both of their inputs were rejected on other grounds (one does not start
    /// with a tag, the other's tag has no hyphen), so they passed whatever
    /// [`lone_block`] did with a tag it *accepts*.
    #[test]
    fn a_snake_case_tag_the_harness_never_emits_stays_a_prompt() {
        // `<my_config>` was folded into a Harness item — prompt dropped, body
        // cut at COMMAND_OUTPUT_MAX_CHARS — purely because the tag held an
        // underscore. A pasted config fragment is the human's words.
        let text = "<my_config>\nkey = value\n</my_config>";
        let t = parse_conversation(&jl(&[user(serde_json::json!(text)), asst("ok")]));
        assert_eq!(
            t[0].prompt.as_deref(),
            Some(text),
            "a pasted fragment is a prompt"
        );
        assert!(
            !t[0]
                .items
                .iter()
                .any(|i| matches!(i, ConvItem::Harness { .. })),
            "and it is not folded away: {:?}",
            t[0].items
        );
        // The shapes the replaced tests covered, kept as one line each.
        for text in [
            "<div class=\"row\">hi</div>",
            "see <ci-monitor-event>x</ci-monitor-event> — why?",
        ] {
            let t = parse_conversation(&jl(&[user(serde_json::json!(text)), asst("ok")]));
            assert_eq!(t[0].prompt.as_deref(), Some(text));
        }
    }

    #[test]
    fn a_tagged_element_with_attributes_is_a_prompt_and_never_leaks_its_attribute() {
        // `open_len` took the FIRST `>`, which for `<a-b title="x>y">` sits
        // inside the attribute: `y">` leaked into the folded body. A harness
        // block carries no attributes at all, so this stays a prompt.
        let text = "<a-b title=\"x>y\">body</a-b>";
        let t = parse_conversation(&jl(&[user(serde_json::json!(text)), asst("ok")]));
        assert_eq!(
            t[0].prompt.as_deref(),
            Some(text),
            "attributes mean it is not a harness block"
        );
        assert!(
            !format!("{:?}", t[0].items).contains("y\">"),
            "no attribute text leaks into an item: {:?}",
            t[0].items
        );
    }

    // ─── Round-20 F5 / F6 / F14 ────────────────────────────────────────────

    #[test]
    fn a_reminder_is_capped_like_every_other_carried_text() {
        let long = "x".repeat(REMINDER_MAX_CHARS * 3);
        let t = parse_conversation(&jl(&[
            user(serde_json::json!(format!(
                "<system-reminder>{long}</system-reminder>\n\nhello"
            ))),
            asst("ok"),
        ]));
        assert_eq!(t[0].prompt.as_deref(), Some("hello"));
        assert_eq!(
            t[0].reminders[0].chars().count(),
            REMINDER_MAX_CHARS + 1,
            "cut to the cap, plus the ellipsis"
        );
        assert!(t[0].reminders[0].ends_with('…'));
    }

    #[test]
    fn trim_conversation_counts_reminders_so_truncated_tells_the_truth() {
        let kept_chars = |c: &Conversation| -> usize {
            c.turns
                .iter()
                .map(|t| {
                    prompt_chars(t)
                        + t.items.iter().map(item_chars).sum::<usize>()
                        + t.reminders.iter().map(|r| r.chars().count()).sum::<usize>()
                })
                .sum()
        };
        let turn = |p: &str| ConvTurn {
            prompt: Some(p.into()),
            at: None,
            ended_at: None,
            items: vec![ConvItem::Text {
                text: "i".repeat(10),
            }],
            reminders: vec!["r".repeat(500)],
            prompt_uuid: None,
            prompt_partial: false,
            author: None,
        };
        // Two turns, ~1 022 chars of which 1 000 are reminders: a 100 budget
        // has to see them.
        let c = trim_conversation(vec![turn("a"), turn("b")], 10, 100);
        assert!(c.truncated);
        assert!(
            kept_chars(&c) <= 100,
            "reminders ride the budget too; kept {}",
            kept_chars(&c)
        );
        // And the lone-turn path: the turn cannot be dropped, so the budget
        // is only honest if the reminder goes.
        let c = trim_conversation(vec![turn("a")], 10, 100);
        assert!(
            c.truncated,
            "a turn still carrying its reminder is truncated"
        );
        assert!(
            kept_chars(&c) <= 100,
            "kept {} of a 100 budget",
            kept_chars(&c)
        );
    }

    #[test]
    fn a_reminder_quoted_inside_a_prompt_is_left_where_the_human_put_it() {
        // A pasted transcript excerpt. The harness staples reminders onto the
        // edges of an entry; one in the middle of a sentence is quoted text,
        // and excising it rewrites what the human wrote.
        let text = "why did this fire? <system-reminder>Plan mode is active</system-reminder> \
                    — I never asked for it";
        let t = parse_conversation(&jl(&[user(serde_json::json!(text)), asst("ok")]));
        assert_eq!(
            t[0].prompt.as_deref(),
            Some(text),
            "the quoted block stays in the sentence"
        );
        assert!(t[0].reminders.is_empty(), "and is not lifted into the chip");
    }

    #[test]
    fn an_unknown_item_kind_degrades_to_one_line_instead_of_failing_the_parse() {
        // A newer hub sends a `ConvItem` variant this build has never heard
        // of. The whole Conversation must still parse — see the module docs
        // on ConvItem and the fleet-mobile note above.
        let wire = serde_json::json!({
            "turns": [{
                "prompt": "hi", "at": null, "ended_at": null, "reminders": [],
                "items": [
                    {"kind": "text", "text": "before"},
                    {"kind": "quantum_thing", "payload": {"a": 1}},
                    {"kind": "text", "text": "after"},
                ],
            }],
            "truncated": false, "context": null, "events": [],
        });
        let c: Conversation = serde_json::from_value(wire)
            .expect("an unknown item kind must not fail the whole conversation");
        assert_eq!(c.turns[0].items.len(), 3, "the items either side survive");
        let ConvItem::Harness { tag, body } = &c.turns[0].items[1] else {
            panic!(
                "the unknown item is not a placeholder: {:?}",
                c.turns[0].items[1]
            );
        };
        assert!(tag.contains("quantum_thing"), "the tag names it: {tag}");
        assert!(body.contains("quantum_thing"), "so does the body: {body}");
    }

    #[test]
    fn a_prompted_turn_carries_the_uuid_of_its_prompt_entry() {
        let jsonl = concat!(
            r#"{"type":"user","uuid":"aaaaaaaa-0000-0000-0000-000000000001","sessionId":"s","timestamp":"2026-09-26T09:00:00Z","message":{"role":"user","content":"first"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"bbbbbbbb-0000-0000-0000-000000000001","sessionId":"s","timestamp":"2026-09-26T09:00:01Z","message":{"role":"assistant","content":[{"type":"text","text":"ok"}]}}"#,
            "\n",
            r#"{"type":"user","uuid":"aaaaaaaa-0000-0000-0000-000000000002","sessionId":"s","timestamp":"2026-09-26T09:01:00Z","message":{"role":"user","content":"second"}}"#,
            "\n",
        );
        let turns = parse_conversation(jsonl);
        assert_eq!(turns.len(), 2, "two prompts open two turns");
        assert_eq!(
            turns[0].prompt_uuid.as_deref(),
            Some("aaaaaaaa-0000-0000-0000-000000000001"),
            "the anchor is the uuid of the entry that OPENED the turn, not of its reply"
        );
        assert_eq!(
            turns[1].prompt_uuid.as_deref(),
            Some("aaaaaaaa-0000-0000-0000-000000000002")
        );
    }

    #[test]
    fn a_turn_with_no_prompt_has_no_anchor() {
        // A compact boundary opens a turn with `prompt: None`. There is no prompt
        // to rewind to, so there must be no anchor either — the clients key Rewind
        // and Retry off exactly this being `None`.
        let jsonl = concat!(
            r#"{"type":"system","subtype":"compact_boundary","uuid":"cccccccc-0000-0000-0000-000000000001","sessionId":"s","timestamp":"2026-09-26T09:00:00Z","compactMetadata":{"trigger":"auto","preTokens":1000}}"#,
            "\n",
        );
        let turns = parse_conversation(jsonl);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].prompt_uuid, None);
    }

    #[test]
    fn a_prompt_entry_with_no_uuid_field_leaves_the_anchor_none() {
        // Defensive: the field is `Option` precisely so a transcript shape without
        // it degrades to "no anchor" instead of panicking or inventing one.
        let jsonl = concat!(
            r#"{"type":"user","sessionId":"s","timestamp":"2026-09-26T09:00:00Z","message":{"role":"user","content":"hi"}}"#,
            "\n",
        );
        let turns = parse_conversation(jsonl);
        assert_eq!(turns.len(), 1);
        assert_eq!(turns[0].prompt_uuid, None);
    }

    #[test]
    fn an_older_hub_sending_no_prompt_uuid_still_deserialises() {
        let wire = r#"{"prompt":"hi","at":null,"ended_at":null,"items":[],"reminders":[]}"#;
        let turn: ConvTurn = serde_json::from_str(wire).expect("must decode without prompt_uuid");
        assert_eq!(turn.prompt_uuid, None);
        assert!(
            !turn.prompt_partial,
            "an older hub sends no prompt_partial; it decodes as the old behaviour"
        );
    }

    /// Retry re-sends `prompt` as "the same prompt": a prompt that carried an
    /// image kept only its text, so re-sending it would send something else.
    #[test]
    fn a_prompt_with_an_image_block_is_marked_partial() {
        let jsonl = concat!(
            r#"{"type":"user","uuid":"aaaaaaaa-0000-0000-0000-000000000001","sessionId":"s","timestamp":"2026-09-26T09:00:00Z","message":{"role":"user","content":[{"type":"text","text":"what is this?"},{"type":"image","source":{"type":"base64","media_type":"image/png","data":"AAAA"}}]}}"#,
            "\n",
            r#"{"type":"user","uuid":"aaaaaaaa-0000-0000-0000-000000000002","sessionId":"s","timestamp":"2026-09-26T09:01:00Z","message":{"role":"user","content":[{"type":"text","text":"plain"}]}}"#,
            "\n",
        );
        let turns = parse_conversation(jsonl);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].prompt.as_deref(), Some("what is this?"));
        assert!(turns[0].prompt_partial, "the image is not in `prompt`");
        assert!(
            !turns[1].prompt_partial,
            "a text-only block list is the whole prompt"
        );
    }

    /// The other way `prompt` stops being the whole prompt: a lone turn over
    /// budget has its prompt's tail cut off by `fit_last_turn`.
    #[test]
    fn a_prompt_cut_to_fit_the_budget_is_marked_partial() {
        let turn = ConvTurn {
            prompt: Some("p".repeat(500)),
            at: None,
            ended_at: None,
            items: vec![ConvItem::Text {
                text: "r".repeat(500),
            }],
            reminders: Vec::new(),
            prompt_uuid: Some("aaaaaaaa-0000-0000-0000-000000000001".into()),
            prompt_partial: false,
            author: None,
        };
        let c = trim_conversation(vec![turn.clone()], 10, 600);
        assert!(c.truncated);
        assert!(c.turns[0].prompt.as_deref().unwrap().len() < 500);
        assert!(c.turns[0].prompt_partial, "a cut prompt is not the prompt");
        let whole = trim_conversation(vec![turn], 10, 10_000);
        assert!(!whole.turns[0].prompt_partial, "an uncut prompt is");
    }
}

#[cfg(test)]
mod prompt_author_tests {
    use super::*;
    use crate::store::PromptAuthorRow;

    fn turn(at: &str, prompt: &str) -> ConvTurn {
        serde_json::from_value(serde_json::json!({ "prompt": prompt, "at": at, "items": [] }))
            .unwrap()
    }

    fn row(at: i64, head: &str, author: &str, person: Option<i64>) -> PromptAuthorRow {
        PromptAuthorRow {
            at,
            head: crate::store::prompt_head(head),
            author: author.into(),
            author_person_id: person,
        }
    }

    #[test]
    fn each_turn_takes_a_matching_row_once() {
        // 2026-11-09T12:00:00Z
        let t0 = 1_794_225_600;
        let mut turns = vec![
            turn("2026-11-09T12:00:30Z", "fix the test\r\nplease"),
            turn("2026-11-09T12:10:00Z", "fix the test please"),
            turn("2026-11-09T12:20:00Z", "typed in the terminal"),
            turn("2026-11-09T12:30:00Z", "sent long ago"),
        ];
        turns.push(ConvTurn {
            prompt_partial: true,
            ..turn("2026-11-09T12:40:00Z", "cut head")
        });
        let rows = vec![
            row(t0 - 8 * 86_400, "sent long ago", "Old", None),
            row(t0, "fix the test please", "Ada · phone", Some(2)),
            row(t0 + 590, "fix the test please", "Bo · desktop", Some(3)),
            row(t0 + 2390, "cut head", "Ada", None),
        ];
        attach_prompt_authors(&mut turns, &rows);
        let names: Vec<_> = turns
            .iter()
            .map(|t| t.author.as_ref().map(|a| a.name.as_str()))
            .collect();
        // The first turn cannot take Bo's row: it was written after it.
        assert_eq!(
            names,
            vec![Some("Ada · phone"), Some("Bo · desktop"), None, None, None]
        );
        assert_eq!(turns[0].author.as_ref().unwrap().person_id, Some(2));
        let wire = serde_json::to_value(&turns[2]).unwrap();
        assert!(wire.get("author").is_none(), "{wire}");
    }

    /// Review finding 3: a row is the author of the prompt whose head it IS,
    /// written since the previous prompt turn; the oldest such row goes
    /// first. An unused row is never handed to a later prompt.
    #[test]
    fn a_row_matches_its_own_head_since_the_previous_prompt_oldest_first() {
        // 2026-11-09T12:00:00Z
        let t0 = 1_794_225_600;
        let mut turns = vec![
            // Ada's "no" never landed in this window; the owner types a
            // prompt that merely starts with it.
            turn("2026-11-09T12:00:00Z", "now run the tests"),
            // A row from before the previous prompt turn, same head: stale.
            turn("2026-11-09T12:10:00Z", "again"),
            // Two people send the same text within the skew: oldest first.
            turn("2026-11-09T12:20:00Z", "ship it"),
            turn("2026-11-09T12:20:30Z", "ship it"),
        ];
        let rows = vec![
            row(t0 - 60, "no", "Ada · phone", Some(2)),
            row(t0 - 300, "again", "Ada · phone", Some(2)),
            row(t0 + 1190, "ship it", "Ada · phone", Some(2)),
            row(t0 + 1200, "ship it", "Bo · desktop", Some(3)),
        ];
        attach_prompt_authors(&mut turns, &rows);
        let names: Vec<_> = turns
            .iter()
            .map(|t| t.author.as_ref().map(|a| a.name.as_str()))
            .collect();
        assert_eq!(
            names,
            vec![None, None, Some("Ada · phone"), Some("Bo · desktop")]
        );
    }

    /// Review finding 7: the desktop's own read stamps "You" for its owner.
    #[test]
    fn stamp_mine_marks_only_the_readers_turns() {
        let t0 = 1_794_225_600;
        let mut turns = vec![
            turn("2026-11-09T12:00:00Z", "a"),
            turn("2026-11-09T12:10:00Z", "b"),
        ];
        let rows = vec![
            row(t0, "a", "Ada · phone", Some(2)),
            row(t0 + 600, "b", "Bo", Some(3)),
        ];
        attach_prompt_authors(&mut turns, &rows);
        let mut conv = trim_conversation(turns, 10, 10_000);
        stamp_mine(&mut conv, Some(2));
        let mine: Vec<_> = conv
            .turns
            .iter()
            .map(|t| t.author.as_ref().unwrap().mine)
            .collect();
        assert_eq!(mine, vec![true, false]);
        stamp_mine(&mut conv, None);
        assert!(conv.turns.iter().all(|t| !t.author.as_ref().unwrap().mine));
    }
}

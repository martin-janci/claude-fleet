//! Per-session token usage and estimated cost (Wave 5 G1, PROD-7).
//!
//! Source: every assistant line of Claude Code's JSONL transcript carries
//! `message.model` and `message.usage` with `input_tokens`, `output_tokens`,
//! `cache_creation_input_tokens` (split by TTL in
//! `cache_creation.ephemeral_5m_input_tokens` / `ephemeral_1h_input_tokens`)
//! and `cache_read_input_tokens` (verified on live installs). Claude writes
//! ONE LINE PER CONTENT BLOCK, each repeating the message's `id`; newer
//! versions stream those lines with GROWING usage (on this box 1,216 of
//! 8,543 repeated lines grew `output_tokens`, none shrank), so a repeated id
//! adds only the growth over what was already counted for it.
//!
//! Collection is incremental: each session row keeps `usage_offset_bytes`,
//! the transcript file name the offset refers to, and the id + counted usage
//! of the last message. Once per `usage.interval_secs` the reconcile tick
//! spawns ONE pass (single-flight, off the tick) that runs one batched script
//! per reachable host over its live sessions; for each file it reads only
//! the bytes past the offset (`tail -c +N | head -c M`), extracts the
//! counters with a jq-free awk, and prints per-model sums plus the number of
//! bytes of COMPLETE lines consumed (a half-written last line is left for
//! the next pass). Each file reads at most [`MAX_CHUNK_BYTES`] and a host's
//! batch at most [`HOST_BUDGET_BYTES`], stalest cursor first, so a backlog
//! converges over several passes inside the ssh wall clock. A file that
//! shrank restarts from 0 and replaces the totals; a different file (e.g.
//! after `/clear`) restarts from 0 and keeps accumulating. Only numbers and
//! model ids leave the host — never transcript content.
//!
//! Cost is an ESTIMATE: tokens priced with [`BUILTIN_PRICES`] (overridable
//! per model through the `usage.prices_json` setting) when each delta lands.

use crate::ipc_error::lock;
use crate::ipc_error::{codes, IpcError};
use crate::service::settings;
use crate::shell::quote;
use crate::ssh::{SshClient, SshExec};
use crate::store::{DayDelta, SessionRow, Store, UsageCursor, UsageDelta, UsageTotals};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Upper bound on the bytes one pass reads from one transcript.
pub const MAX_CHUNK_BYTES: i64 = 8 * 1024 * 1024;

/// Upper bound on the bytes one host's batch reads in one pass, across all
/// of its sessions. Sessions past it are skipped this pass (their cursor is
/// untouched); the store hands out cursors stalest first, so every session
/// gets its turn and a large backlog converges.
pub const HOST_BUDGET_BYTES: i64 = 32 * 1024 * 1024;

/// ssh `ConnectTimeout`; the whole batch is bounded by the client's wall
/// clock (`SshClient::default_wall_clock`, 30 s for this value).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Wall clock for the local (`host == "local"`) batch.
const LOCAL_WALL_CLOCK: Duration = Duration::from_secs(30);

/// Days `usage_report` covers when `since_secs` is omitted.
pub const DEFAULT_REPORT_DAYS: i64 = 30;

/// Days of per-day totals `fleet_health` reports.
pub const HEALTH_DAYS: i64 = 7;

/// Cap on the session rows one `usage_report` returns (highest cost first).
const MAX_REPORT_SESSIONS: usize = 200;

pub const SECS_PER_DAY: i64 = 86_400;

/// Wording every usage surface carries: the numbers are estimates.
pub const ESTIMATE_NOTE: &str = "Estimated: token counts summed from the Claude Code \
transcript, priced with claude-fleet's built-in per-model table (override with the \
usage.prices_json setting). Not a bill.";

/// USD per million tokens.
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    /// 1-hour-TTL cache write (2x input), the TTL Claude Code uses.
    pub cache_write: f64,
    pub cache_read: f64,
    /// 5-minute-TTL cache write; `None` = 1.25x `input`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_5m: Option<f64>,
}

impl Price {
    pub fn cache_write_5m_rate(&self) -> f64 {
        self.cache_write_5m.unwrap_or(self.input * 1.25)
    }
}

const fn price(input: f64, output: f64, cache_write: f64, cache_read: f64) -> Price {
    Price {
        input,
        output,
        cache_write,
        cache_read,
        cache_write_5m: None,
    }
}

/// Built-in price table: first-party Anthropic API list prices, USD per
/// million tokens, as of 2026-09. A key matches when it is a substring of the
/// lower-cased model id; the LONGEST matching key wins, so `fable-5-1` beats
/// `fable`, `sonnet-5` beats `sonnet` and `opus-4-1` beats `opus`.
///
/// - `cache_write` is the 1-hour-TTL write rate (2x input); the 5-minute
///   rate is 1.25x input. Transcripts report both
///   (`cache_creation.ephemeral_5m/1h_input_tokens`) and each is priced at
///   its own rate.
/// - `cache_read` is 0.1x input, except Claude Fable 5.1 ($0.25).
/// - `opus` is the current $5 / $25 tier (Opus 4.5 and later); Opus 4 /
///   4.1 and Claude 3 Opus were $15 / $75 and have their own rows. Bedrock /
///   Vertex pricing differs. Override any row with `usage.prices_json`, e.g.
///   `{"sonnet-4-5":{"input":3,"output":15,"cache_write":6,"cache_read":0.3}}`.
pub const BUILTIN_PRICES: &[(&str, Price)] = &[
    ("fable-5-1", price(10.0, 50.0, 20.0, 0.25)),
    ("fable", price(10.0, 50.0, 20.0, 1.0)),
    ("mythos", price(10.0, 50.0, 20.0, 1.0)),
    ("opus", price(5.0, 25.0, 10.0, 0.5)),
    ("opus-4-1", price(15.0, 75.0, 30.0, 1.5)),
    ("opus-4-2025", price(15.0, 75.0, 30.0, 1.5)),
    ("3-opus", price(15.0, 75.0, 30.0, 1.5)),
    ("sonnet-5", price(2.0, 10.0, 4.0, 0.2)),
    ("sonnet", price(3.0, 15.0, 6.0, 0.3)),
    ("haiku", price(1.0, 5.0, 2.0, 0.1)),
];

/// Most keys a `usage.prices_json` override may hold.
pub const MAX_PRICE_KEYS: usize = 64;
/// Sanity cap on one price (USD per million tokens).
pub const MAX_PRICE_PER_MTOK: f64 = 10_000.0;

/// Parse + validate a `usage.prices_json` value: a JSON object of
/// model-id fragment → `{input, output, cache_write, cache_read,
/// cache_write_5m?}` (USD per million tokens). Keys are lower-cased.
/// `E_INVALID` on any bad shape.
pub fn parse_price_overrides(raw: &str) -> Result<BTreeMap<String, Price>, IpcError> {
    let bad = |msg: String| {
        IpcError::new(
            codes::E_INVALID,
            format!("{}: {msg}", settings::USAGE_PRICES_JSON),
        )
    };
    let map: BTreeMap<String, Price> = serde_json::from_str(raw.trim()).map_err(|_| {
        bad("must be a JSON object of model-name fragment to \
             {\"input\",\"output\",\"cache_write\",\"cache_read\"[,\"cache_write_5m\"]} \
             USD per million tokens"
            .into())
    })?;
    if map.len() > MAX_PRICE_KEYS {
        return Err(bad(format!("at most {MAX_PRICE_KEYS} models")));
    }
    let mut out = BTreeMap::new();
    for (k, p) in map {
        let key = k.trim().to_ascii_lowercase();
        if key.is_empty()
            || key.len() > 64
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_'))
        {
            return Err(bad(format!("invalid model key {k:?}")));
        }
        for v in [p.input, p.output, p.cache_write, p.cache_read]
            .into_iter()
            .chain(p.cache_write_5m)
        {
            if !v.is_finite() || !(0.0..=MAX_PRICE_PER_MTOK).contains(&v) {
                return Err(bad(format!(
                    "prices for {key} must be between 0 and {MAX_PRICE_PER_MTOK}"
                )));
            }
        }
        out.insert(key, p);
    }
    Ok(out)
}

/// The effective `usage.prices_json` overrides (empty when unset/malformed).
pub fn price_overrides(s: &Store) -> BTreeMap<String, Price> {
    parse_price_overrides(&settings::get_string(s, settings::USAGE_PRICES_JSON)).unwrap_or_default()
}

/// Price for a model id: the longest key (override or built-in) contained in
/// the lower-cased id; an override wins a tie. `None` for an unknown model
/// (its tokens are still counted, at zero cost — the UI says "unpriced").
pub fn price_for(model: &str, overrides: &BTreeMap<String, Price>) -> Option<Price> {
    let m = model.to_ascii_lowercase();
    let mut best: Option<(usize, Price)> = None;
    let candidates = overrides
        .iter()
        .map(|(k, p)| (k.as_str(), *p))
        .chain(BUILTIN_PRICES.iter().map(|(k, p)| (*k, *p)));
    for (key, p) in candidates {
        if m.contains(key) && best.is_none_or(|(len, _)| key.len() > len) {
            best = Some((key.len(), p));
        }
    }
    best.map(|(_, p)| p)
}

/// Estimated cost of `t` in micro-USD (tokens × USD-per-million-tokens is
/// exactly micro-USD). `cache_write_5m_tokens` of the cache writes are
/// priced at the 5-minute rate, the rest at the 1-hour rate.
pub fn cost_micros(t: &UsageTotals, cache_write_5m_tokens: i64, p: Price) -> i64 {
    let w = t.cache_write_tokens.max(0);
    let w5 = cache_write_5m_tokens.clamp(0, w);
    let c = t.input_tokens as f64 * p.input
        + t.output_tokens as f64 * p.output
        + (w - w5) as f64 * p.cache_write
        + w5 as f64 * p.cache_write_5m_rate()
        + t.cache_read_tokens as f64 * p.cache_read;
    c.round() as i64
}

// ── the batched host script ──

/// Usage extraction over one transcript chunk (stdin). POSIX awk only (gawk,
/// mawk, BSD awk, busybox), run under `LC_ALL=C` so `length` counts bytes.
///
/// A line is processed one record late so the LAST line can be checked for
/// completeness: it counts only if its bytes plus a newline fit in `chunk`
/// (a line still being written has no newline yet). `used` is the byte count
/// of the complete lines — the caller's offset advance.
///
/// Per counted line: skip unless it holds `"usage":{`; take the first
/// `"id":"msg_…"` and `"model":"…"` (message fields precede the content);
/// skip a line without a message id (a `user` line whose `toolUseResult`
/// carries a subagent's own `usage` — verified on a live transcript) and
/// `<synthetic>` entries; cut the LAST `"usage":{` object, read the 5-minute
/// cache-write split from it, strip its nested objects, and read the four
/// counters. The line's UTC day is the entry's OWN `"timestamp":"YYYY-MM-DD`
/// (`top_day`): a `tool_use` input inside `message`, or any other nested
/// object, can carry a `timestamp` key of its own, before or after the
/// entry's. One match is taken as is (the common case, no scan); with more,
/// the one at brace depth 1 wins, found by a string- and escape-aware scan
/// (the last match if none is — Claude Code writes the entry's own after
/// `message`). A new
/// message id adds its counters; a repeat of the last id
/// (its next content block) adds only what grew. `last`/`lu` carry that id
/// and its counted usage (`in,out,cw,cr,cw5m`) across passes. Escaped JSON
/// inside a string never contains an unescaped `"usage":{`. Must not contain
/// a single quote: it is embedded in `'…'`.
const AWK: &str = r##"BEGIN {
  split(lu, a, ",")
  ci = a[1] + 0; co = a[2] + 0; cw = a[3] + 0; cr = a[4] + 0; c5 = a[5] + 0
}
function num(u, k,   i, r) {
  i = index(u, "\"" k "\":")
  if (i == 0) return 0
  r = substr(u, i + length(k) + 3)
  if (match(r, /^[0-9]+/)) return substr(r, 1, RLENGTH) + 0
  return 0
}
function pos(x) { return x > 0 ? x : 0 }
function top_day(s,   r, d, cnt, n, i, c, depth, instr, esc, v) {
  d = ""; cnt = 0; r = s
  while (match(r, /"timestamp":"[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]/)) { cnt++; d = substr(r, RSTART + 13, 10); r = substr(r, RSTART + RLENGTH) }
  if (cnt < 2) return d
  n = length(s); depth = 0; instr = 0; esc = 0
  for (i = 1; i <= n; i++) {
    c = substr(s, i, 1)
    if (instr) {
      if (esc) esc = 0
      else if (c == "\\") esc = 1
      else if (c == "\"") instr = 0
      continue
    }
    if (c == "{" || c == "[") { depth++; continue }
    if (c == "}" || c == "]") { depth--; continue }
    if (c != "\"") continue
    if (depth == 1 && substr(s, i, 13) == "\"timestamp\":\"") {
      v = substr(s, i + 13, 10)
      if (v ~ /^[0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9]$/) return v
    }
    instr = 1
  }
  return d
}
function take(line,   i, u, raw, id, m, g, vi, vo, vw, vr, v5, di, dq, dw, dr, d5, d, key) {
  if (index(line, "\"usage\":{") == 0) return
  id = ""
  if (match(line, /"id":"msg_[A-Za-z0-9_-]+"/)) id = substr(line, RSTART + 6, RLENGTH - 7)
  if (id == "") return
  m = ""
  if (match(line, /"model":"[^"]*"/)) m = substr(line, RSTART + 9, RLENGTH - 10)
  if (m == "<synthetic>") return
  u = line
  while ((i = index(u, "\"usage\":{")) > 0) u = substr(u, i + 9)
  u = substr(u, 1, 16384)
  raw = u
  g = 1
  while (g > 0) g = gsub(/[{][^{}]*[}]/, "", u)
  i = index(u, "}")
  if (i > 0) u = substr(u, 1, i - 1)
  vi = num(u, "input_tokens")
  vo = num(u, "output_tokens")
  vw = num(u, "cache_creation_input_tokens")
  vr = num(u, "cache_read_input_tokens")
  v5 = num(raw, "ephemeral_5m_input_tokens")
  if (v5 > vw) v5 = vw
  if (id == last) {
    di = pos(vi - ci); dq = pos(vo - co); dw = pos(vw - cw); dr = pos(vr - cr); d5 = pos(v5 - c5)
  } else {
    di = vi; dq = vo; dw = vw; dr = vr; d5 = v5
    ci = 0; co = 0; cw = 0; cr = 0; c5 = 0
    last = id
  }
  if (vi > ci) ci = vi
  if (vo > co) co = vo
  if (vw > cw) cw = vw
  if (vr > cr) cr = vr
  if (v5 > c5) c5 = v5
  lastm = m
  if (di + dq + dw + dr + d5 == 0) return
  if (!(m in seen)) { seen[m] = 1; order[++nm] = m }
  ti[m] += di
  to[m] += dq
  tw[m] += dw
  tr[m] += dr
  t5[m] += d5
  d = top_day(line)
  if (d == "") d = "?"
  key = m SUBSEP d
  if (!(key in dseen)) { dseen[key] = 1; dorder[++nd] = key; dm[key] = m; dd[key] = d }
  xi[key] += di
  xo[key] += dq
  xw[key] += dw
  xr[key] += dr
  x5[key] += d5
}
{ if (have) { used += length(prev) + 1; take(prev) } prev = $0; have = 1 }
END {
  if (have && used + length(prev) + 1 <= chunk + 0) { used += length(prev) + 1; take(prev) }
  for (k = 1; k <= nm; k++) { m = order[k]; printf "U\t%s\t%s\t%.0f\t%.0f\t%.0f\t%.0f\t%.0f\n", sid, m, ti[m], to[m], tw[m], tr[m], t5[m] }
  for (j = 1; j <= nd; j++) { key = dorder[j]; printf "D\t%s\t%s\t%s\t%.0f\t%.0f\t%.0f\t%.0f\t%.0f\n", sid, dm[key], dd[key], xi[key], xo[key], xw[key], xr[key], x5[key] }
  printf "E\t%s\t%.0f\t%s\t%s\t%.0f,%.0f,%.0f,%.0f,%.0f\n", sid, used + 0, last, lastm, ci, co, cw, cr, c5
}"##;

/// Shell function run once per session:
/// `one <session id> <stored path> <claude id> <offset> <source> <last id> <last usage>`.
///
/// Skips the session (no output) once the host's `budget` is spent.
/// Otherwise locates the file (the hook-reported path, else
/// `~/.claude/projects/*/<claude id>.jsonl` — ids are unique UUIDs), picks
/// the read mode, charges the chunk to `budget`, and prints:
/// - `M\t<sid>` — no transcript;
/// - `F\t<sid>\t<cont|new|shrink>\t<start offset>\t<chunk bytes>\t<file name>\t<file size>`
///   then zero or more
///   `U\t<sid>\t<model>\t<in>\t<out>\t<cache write>\t<cache read>\t<cache write 5m>`
///   and `E\t<sid>\t<bytes consumed>\t<last msg id>\t<last model>\t<last usage>`.
const ONE_FN: &str = r#"one() {
  sid=$1; f=$2; cid=$3; off=$4; src=$5; last=$6; lu=$7
  if [ "$budget" -le 0 ]; then return 0; fi
  if [ -z "$f" ] || [ ! -f "$f" ]; then
    f=''
    if [ -n "$cid" ]; then
      for c in "$HOME"/.claude/projects/*/"$cid".jsonl "$HOME"/.claude-profiles/*/projects/*/"$cid".jsonl; do
        if [ -f "$c" ]; then f=$c; break; fi
      done
    fi
  fi
  if [ -z "$f" ]; then printf 'M\t%s\n' "$sid"; return 0; fi
  size=$(wc -c < "$f" 2>/dev/null | tr -d ' ')
  case "$size" in ''|*[!0-9]*) printf 'M\t%s\n' "$sid"; return 0;; esac
  base=${f##*/}
  mode=cont
  if [ "$base" != "$src" ]; then mode=new; off=0; last=''; lu=''
  elif [ "$size" -lt "$off" ]; then mode=shrink; off=0; last=''; lu=''
  fi
  n=$((size - off))
  if [ "$n" -gt "$cap" ]; then n=$cap; fi
  if [ "$n" -gt "$budget" ]; then n=$budget; fi
  if [ "$n" -gt 0 ]; then budget=$((budget - n)); fi
  printf 'F\t%s\t%s\t%s\t%s\t%s\t%s\n' "$sid" "$mode" "$off" "$n" "$base" "$size"
  if [ "$n" -le 0 ]; then printf 'E\t%s\t0\t%s\t\t%s\n' "$sid" "$last" "$lu"; return 0; fi
  tail -c +$((off + 1)) "$f" 2>/dev/null | head -c "$n" | awk -v sid="$sid" -v chunk="$n" -v last="$last" -v lu="$lu" '"#;

/// The batch script for one host: every value is shell-quoted. `cap` bounds
/// one file's chunk, `budget` the whole batch.
pub fn batch_script(cursors: &[UsageCursor], cap: i64, budget: i64) -> String {
    let mut s = String::with_capacity(4096 + cursors.len() * 256);
    s.push_str("set +e\nexport LC_ALL=C\n");
    s.push_str(&format!("cap={}\n", quote(&cap.max(1).to_string())));
    s.push_str(&format!("budget={}\n", quote(&budget.max(1).to_string())));
    s.push_str(ONE_FN);
    s.push_str(AWK);
    s.push_str("'\n}\n");
    for c in cursors {
        s.push_str(&format!(
            "one {} {} {} {} {} {} {}\n",
            quote(&c.session_id.to_string()),
            quote(c.transcript_path.as_deref().unwrap_or("")),
            quote(c.claude_session_id.as_deref().unwrap_or("")),
            quote(&c.offset_bytes.max(0).to_string()),
            quote(c.source.as_deref().unwrap_or("")),
            quote(c.last_msg_id.as_deref().unwrap_or("")),
            quote(c.last_msg_usage.as_deref().unwrap_or("")),
        ));
    }
    s
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadMode {
    /// Same file, read from the stored offset.
    Cont,
    /// A file other than the stored source (or the first read): from 0,
    /// totals keep accumulating.
    New,
    /// Same file but smaller than the offset (rewritten): from 0, the
    /// totals are REPLACED by what this pass counts.
    Shrink,
}

/// One model's token sums in a [`FileRead`] (cost not yet applied).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelUsage {
    pub model: Option<String>,
    pub totals: UsageTotals,
    /// Of `totals.cache_write_tokens`, the 5-minute-TTL writes.
    pub cache_write_5m_tokens: i64,
}

/// One (model, UTC day) slice of a file's read — the `D` lines.
#[derive(Debug, Clone, PartialEq)]
pub struct DayModelUsage {
    /// `YYYY-MM-DD` from the line's `timestamp`; `None` when the line had none.
    pub day: Option<String>,
    pub model: Option<String>,
    pub totals: UsageTotals,
    pub cache_write_5m_tokens: i64,
}

/// One file's result from the batch script.
#[derive(Debug, Clone, PartialEq)]
pub struct FileRead {
    pub mode: ReadMode,
    pub start: i64,
    pub chunk: i64,
    pub source: String,
    /// The file's size when the script looked; `None` from a reader that
    /// did not print it.
    pub size: Option<i64>,
    pub by_model: Vec<ModelUsage>,
    /// `by_model`, split by the transcript line's UTC day (the `D` lines).
    /// Empty from a reader without them.
    pub by_day: Vec<DayModelUsage>,
    pub consumed: i64,
    pub last_msg_id: Option<String>,
    pub last_model: Option<String>,
    /// What was counted for `last_msg_id` (`in,out,cw,cr,cw5m`).
    pub last_msg_usage: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FileOutcome {
    Missing,
    Read(FileRead),
}

/// A model id as printed by awk: kept when short and printable.
fn clean_model(raw: &str) -> Option<String> {
    let m = raw.trim();
    (!m.is_empty() && m.len() <= 128 && !m.chars().any(char::is_control)).then(|| m.to_string())
}

/// A message id / file name token: `[A-Za-z0-9._-]`, at most 128 bytes.
fn clean_token(raw: &str) -> Option<String> {
    let t = raw.trim();
    (!t.is_empty()
        && t.len() <= 128
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-')))
    .then(|| t.to_string())
}

/// A last-message usage state: exactly five non-negative integers joined by
/// commas.
fn clean_usage_state(raw: &str) -> Option<String> {
    let t = raw.trim();
    let parts: Vec<&str> = t.split(',').collect();
    (t.len() <= 128
        && parts.len() == 5
        && parts
            .iter()
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())))
    .then(|| t.to_string())
}

fn count(raw: &str) -> Option<i64> {
    raw.trim().parse::<i64>().ok().map(|n| n.max(0))
}

/// Parse the batch script's stdout. A file whose `E` line never arrived (the
/// script was cut off) is dropped, so its offset is not advanced; a session
/// skipped for budget prints nothing and is absent.
pub fn parse_batch_output(stdout: &str) -> BTreeMap<i64, FileOutcome> {
    let mut out = BTreeMap::new();
    let mut pending: BTreeMap<i64, FileRead> = BTreeMap::new();
    for line in stdout.lines() {
        let f: Vec<&str> = line.split('\t').collect();
        let Some(sid) = f.get(1).and_then(|s| s.trim().parse::<i64>().ok()) else {
            continue;
        };
        match f.as_slice() {
            ["M", _] => {
                out.insert(sid, FileOutcome::Missing);
            }
            ["F", _, mode, start, chunk, source, rest @ ..] if rest.len() <= 1 => {
                let mode = match *mode {
                    "cont" => ReadMode::Cont,
                    "new" => ReadMode::New,
                    "shrink" => ReadMode::Shrink,
                    _ => continue,
                };
                let (Some(start), Some(chunk), Some(source)) =
                    (count(start), count(chunk), clean_token(source))
                else {
                    continue;
                };
                pending.insert(
                    sid,
                    FileRead {
                        mode,
                        start,
                        chunk,
                        source,
                        size: rest.first().and_then(|s| count(s)),
                        by_model: Vec::new(),
                        by_day: Vec::new(),
                        consumed: 0,
                        last_msg_id: None,
                        last_model: None,
                        last_msg_usage: None,
                    },
                );
            }
            ["U", _, model, i, o, w, r, w5] => {
                if let Some(read) = pending.get_mut(&sid) {
                    read.by_model.push(ModelUsage {
                        model: clean_model(model),
                        totals: UsageTotals {
                            input_tokens: count(i).unwrap_or(0),
                            output_tokens: count(o).unwrap_or(0),
                            cache_write_tokens: count(w).unwrap_or(0),
                            cache_read_tokens: count(r).unwrap_or(0),
                            cost_micros: 0,
                        },
                        cache_write_5m_tokens: count(w5).unwrap_or(0),
                    });
                }
            }
            ["D", _, model, day, i, o, w, r, w5] => {
                if let Some(read) = pending.get_mut(&sid) {
                    read.by_day.push(DayModelUsage {
                        day: (*day != "?").then(|| day.trim().to_string()),
                        model: clean_model(model),
                        totals: UsageTotals {
                            input_tokens: count(i).unwrap_or(0),
                            output_tokens: count(o).unwrap_or(0),
                            cache_write_tokens: count(w).unwrap_or(0),
                            cache_read_tokens: count(r).unwrap_or(0),
                            cost_micros: 0,
                        },
                        cache_write_5m_tokens: count(w5).unwrap_or(0),
                    });
                }
            }
            ["E", _, used, last, last_model, last_usage] => {
                if let Some(mut read) = pending.remove(&sid) {
                    read.consumed = count(used).unwrap_or(0);
                    read.last_msg_id = clean_token(last);
                    read.last_model = clean_model(last_model);
                    read.last_msg_usage = read
                        .last_msg_id
                        .as_ref()
                        .and_then(|_| clean_usage_state(last_usage));
                    out.insert(sid, FileOutcome::Read(read));
                }
            }
            _ => {}
        }
    }
    out
}

/// What decides whether a read's earlier days are backfill (perf-logs §6a).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BackfillRule {
    /// The cursor's stored mark ([`UsageCursor::backfill_until`]): a `cont`
    /// read that starts below it is still the history a read from byte 0
    /// found — the later chunks of a transcript larger than one pass's cap.
    pub until: i64,
    /// Yesterday's lines are live until `now` is this far past midnight UTC:
    /// a session that started before midnight and is first collected just
    /// after it spent that money on the day it says, not in history.
    pub grace_secs: i64,
}

impl BackfillRule {
    /// Grace for a collection interval: two intervals (a pass that ran late
    /// plus the one after it), at most a day.
    pub fn grace_for_interval(interval_secs: u64) -> i64 {
        (interval_secs.min(SECS_PER_DAY as u64) as i64 * 2).min(SECS_PER_DAY)
    }

    /// Whether a fresh read's slice of UTC day `day` is backfill at `now`:
    /// any day before yesterday; yesterday once `now` is past the grace.
    fn is_history(&self, day: i64, now: i64) -> bool {
        let today = now.div_euclid(SECS_PER_DAY);
        day < today - 1 || (day == today - 1 && now - today * SECS_PER_DAY >= self.grace_secs)
    }
}

/// Turn one file's read into the store update: price each model's tokens,
/// and advance the offset by the complete lines consumed. A single line
/// longer than the whole `cap` would pin the offset forever, so a chunk that
/// reached the cap with nothing consumed skips the chunk instead.
pub fn plan_delta(
    read: &FileRead,
    overrides: &BTreeMap<String, Price>,
    cap: i64,
    now: i64,
    rule: BackfillRule,
) -> UsageDelta {
    let mut totals = UsageTotals::default();
    for mu in &read.by_model {
        let mut t = mu.totals;
        t.cost_micros = mu
            .model
            .as_deref()
            .and_then(|m| price_for(m, overrides))
            .map(|p| cost_micros(&t, mu.cache_write_5m_tokens, p))
            .unwrap_or(0);
        totals.add(&t);
    }
    let consumed = read.consumed.clamp(0, read.chunk.max(0));
    let advance = if consumed == 0 && cap > 0 && read.chunk >= cap {
        read.chunk
    } else {
        consumed
    };
    // Per-day slices, priced like `totals`. A read that started at byte 0 of
    // a transcript that already existed (`new` / `shrink`), or a `cont` read
    // still below the size that read saw (the next chunks of a transcript
    // larger than `cap`), books the days before the collection day as
    // backfill: history a takeover read, not that day's spend. Yesterday is
    // live within the grace after midnight ([`BackfillRule`]). Any other
    // `cont` read is live whatever day the line carries; a line with no
    // timestamp books to today.
    let today = now.div_euclid(SECS_PER_DAY);
    let from_zero = read.mode != ReadMode::Cont;
    let fresh = from_zero || read.start < rule.until;
    let mut by_day: BTreeMap<(i64, bool, Option<String>), UsageTotals> = BTreeMap::new();
    for dm in &read.by_day {
        let mut t = dm.totals;
        t.cost_micros = dm
            .model
            .as_deref()
            .and_then(|m| price_for(m, overrides))
            .map(|p| cost_micros(&t, dm.cache_write_5m_tokens, p))
            .unwrap_or(0);
        let day = dm.day.as_deref().and_then(day_number).unwrap_or(today);
        let backfill = fresh && rule.is_history(day, now);
        by_day
            .entry((day, backfill, dm.model.clone()))
            .or_default()
            .add(&t);
    }
    let by_day = by_day
        .into_iter()
        .map(|((day, backfill, model), totals)| DayDelta {
            day,
            totals,
            backfill,
            model,
        })
        .collect();
    UsageDelta {
        reset: read.mode == ReadMode::Shrink,
        totals,
        model: read.last_model.clone(),
        offset: read.start + advance,
        source: read.source.clone(),
        last_msg_id: read.last_msg_id.clone(),
        last_msg_usage: read.last_msg_usage.clone(),
        now,
        by_day,
        // A read from byte 0 marks the file's size at that moment: every
        // chunk below it is history. `chunk` bounds it for a reader that
        // did not print the size.
        backfill_until: from_zero.then(|| read.size.unwrap_or(read.start + read.chunk).max(0)),
    }
}

/// Drop values that must never reach the script: an invalid claude id (no
/// cursor), a stored path that does not name `<claude id>.jsonl` under
/// `.claude/projects/` (lookup falls back to the id), malformed tokens.
fn sanitize_cursor(mut c: UsageCursor) -> Option<UsageCursor> {
    let id = c
        .claude_session_id
        .take()
        .filter(|id| crate::validate::claude_session_id(id).is_ok())?;
    c.transcript_path = c
        .transcript_path
        .take()
        .filter(|p| crate::service::hooks::valid_transcript_path(p, &id));
    c.source = c.source.as_deref().and_then(clean_token);
    c.last_msg_id = c.last_msg_id.as_deref().and_then(clean_token);
    c.last_msg_usage = c
        .last_msg_id
        .as_ref()
        .and(c.last_msg_usage.as_deref())
        .and_then(clean_usage_state);
    c.claude_session_id = Some(id);
    Some(c)
}

async fn run_script(
    exec: &dyn SshExec,
    host: &str,
    script: &str,
) -> Result<std::process::Output, IpcError> {
    if host == "local" {
        crate::service::hub::ensure_local_allowed(host)?;
        let child = crate::proc::command("bash")
            .arg("-c")
            .arg(script)
            .kill_on_drop(true)
            .output();
        tokio::time::timeout(LOCAL_WALL_CLOCK, child)
            .await
            .map_err(|_| IpcError::new(codes::E_SSH_TIMEOUT, "usage collection timed out"))?
            .map_err(|e| IpcError::new(codes::E_SHELL, format!("spawn bash: {e}")))
    } else {
        exec.run(host, &["bash", "-lc", &quote(script)], CONNECT_TIMEOUT)
            .await
    }
}

/// Collect one host: one batched script over its live sessions that have a
/// Claude session id, bounded by [`MAX_CHUNK_BYTES`] per file and
/// [`HOST_BUDGET_BYTES`] per batch. Returns the number of sessions whose
/// totals changed.
pub async fn collect_host(
    store: &Mutex<Store>,
    exec: &dyn SshExec,
    host: &str,
    overrides: &BTreeMap<String, Price>,
    now: i64,
) -> Result<usize, IpcError> {
    crate::validate::host_alias(host)?;
    let (cursors, interval_secs) = {
        let s = lock(store)?;
        (
            s.list_usage_cursors(host)?,
            settings::get_secs(&s, settings::USAGE_INTERVAL_SECS),
        )
    };
    let cursors: Vec<UsageCursor> = cursors.into_iter().filter_map(sanitize_cursor).collect();
    if cursors.is_empty() {
        return Ok(0);
    }
    let script = batch_script(&cursors, MAX_CHUNK_BYTES, HOST_BUDGET_BYTES);
    let out = run_script(exec, host, &script).await?;
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !out.status.success() && stdout.trim().is_empty() {
        return Err(IpcError::new(
            codes::E_SHELL,
            format!(
                "usage collection on {host} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        ));
    }
    let results = parse_batch_output(&stdout);
    let grace_secs = BackfillRule::grace_for_interval(interval_secs);
    let s = lock(store)?;
    // One transaction for the whole host: every session's pass commits
    // together instead of one autocommit per session, and a no-op pass
    // (`apply_usage_in_tx` skipping a session whose offset did not move)
    // writes nothing at all.
    s.atomically(|s| {
        let mut changed = 0;
        for c in &cursors {
            if let Some(FileOutcome::Read(read)) = results.get(&c.session_id) {
                let rule = BackfillRule {
                    until: c.backfill_until,
                    grace_secs,
                };
                let delta = plan_delta(read, overrides, MAX_CHUNK_BYTES, now, rule);
                if s.apply_usage_in_tx(c.session_id, host, &delta)? {
                    changed += 1;
                }
            }
        }
        Ok(changed)
    })
}

/// The hosts a collection pass visits, from `(alias, reachable)` rows:
/// every reachable host, plus `local` whatever its probe says — unless this
/// process is a hub with `hub.local_host` off, where `local` is skipped.
fn collection_hosts(
    hosts: impl IntoIterator<Item = (String, bool)>,
    local_enabled: bool,
) -> Vec<String> {
    hosts
        .into_iter()
        .filter(|(alias, reachable)| {
            if alias == "local" {
                local_enabled
            } else {
                *reachable
            }
        })
        .map(|(alias, _)| alias)
        .collect()
}

/// One pass over every reachable host (and `local`), sequentially: each
/// host is one bounded ssh call. Failures are logged and skipped.
pub async fn collect_all(store: &Mutex<Store>, exec: &dyn SshExec, now: i64) -> usize {
    collect_pass(store, exec, now).await.0
}

/// PURE: how a pass went for the loop's health: failed when it visited
/// hosts and every one of them failed, since then no spend moved and every
/// cap that reads it (the daily limit, mission, routine and org budgets)
/// stands still. Some hosts failing is only logged.
pub fn pass_outcome(tried: usize, failed: &[String]) -> Result<(), String> {
    if tried == 0 || failed.len() < tried {
        return Ok(());
    }
    Err(format!(
        "usage could not be read on any host ({}); spend limits and budgets are not moving",
        failed.join("; ")
    ))
}

/// [`collect_all`], with how the pass went ([`pass_outcome`]).
async fn collect_pass(
    store: &Mutex<Store>,
    exec: &dyn SshExec,
    now: i64,
) -> (usize, Result<(), String>) {
    let (hosts, overrides) = match store.lock() {
        Ok(s) => (
            collection_hosts(
                // `active_hosts` is the one hidden/local rule (hub-ops F6);
                // `collection_hosts` keeps the reachability test.
                crate::service::hosts::active_hosts(
                    s.list_hosts().unwrap_or_default(),
                    crate::service::hub::local_host_enabled(),
                )
                .into_iter()
                .map(|h| (h.alias, h.reachable)),
                crate::service::hub::local_host_enabled(),
            ),
            price_overrides(&s),
        ),
        Err(_) => return (0, Err("the store could not be read".into())),
    };
    let mut changed = 0;
    let tried = hosts.len();
    let mut failed = Vec::new();
    for host in hosts {
        match collect_host(store, exec, &host, &overrides, now).await {
            Ok(n) => changed += n,
            Err(e) => {
                tracing::warn!(
                    host = %host,
                    code = %e.code,
                    error = %e.message,
                    "usage collection failed (retried next interval)"
                );
                failed.push(format!("{host}: {}", e.code));
            }
        }
    }
    (changed, pass_outcome(tried, &failed))
}

/// Whether a collection pass is due. Pure (the caller supplies the time
/// since the last pass).
pub fn due(enabled: bool, interval_secs: u64, since_last: Option<Duration>) -> bool {
    enabled && interval_secs > 0 && since_last.is_none_or(|e| e.as_secs() >= interval_secs)
}

/// Single-flight guard: at most one collection pass runs at a time.
static RUNNING: AtomicBool = AtomicBool::new(false);

/// Held while a pass runs; clears [`RUNNING`] on drop (also on panic).
struct Flight;

impl Drop for Flight {
    fn drop(&mut self) {
        RUNNING.store(false, Ordering::SeqCst);
    }
}

fn begin_flight() -> Option<Flight> {
    RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .ok()
        .map(|_| Flight)
}

/// Reconcile-tick hook: spawn [`maybe_collect`] as its own task so a slow
/// or wedged host never stalls the tick (playbooks, gc, task sweep). Must be
/// called from inside the tokio runtime.
pub fn spawn_collect(store: &Arc<Mutex<Store>>, ssh: &Arc<SshClient>) {
    let (store, ssh) = (Arc::clone(store), Arc::clone(ssh));
    crate::service::loops::kick("usage", None, async move {
        if let Some(n) = maybe_collect(&store, &ssh).await {
            if n > 0 {
                tracing::debug!("usage: updated {n} session(s)");
            }
        }
    });
}

/// Run [`collect_all`] when no pass is in flight, `usage.enabled` is on and
/// `usage.interval_secs` have elapsed since the last pass. `None` when
/// skipped.
pub async fn maybe_collect(store: &Arc<Mutex<Store>>, ssh: &Arc<SshClient>) -> Option<usize> {
    static LAST: std::sync::LazyLock<Mutex<Option<std::time::Instant>>> =
        std::sync::LazyLock::new(|| Mutex::new(None));
    let _flight = begin_flight()?;
    let (enabled, interval) = {
        let s = store.lock().ok()?;
        (
            settings::get_bool(&s, settings::USAGE_ENABLED),
            settings::get_secs(&s, settings::USAGE_INTERVAL_SECS),
        )
    };
    {
        let mut last = LAST.lock().ok()?;
        if !due(enabled, interval, last.map(|t| t.elapsed())) {
            return None;
        }
        *last = Some(std::time::Instant::now());
    }
    let next = Some(std::time::Duration::from_secs(interval));
    let exec: &dyn SshExec = ssh.as_ref();
    let (n, outcome) = collect_pass(store, exec, now_unix()).await;
    crate::service::loops::report("usage", outcome, next);
    Some(n)
}

/// Before a restart that switches a session's login: read `host`'s usage
/// once more while the row still names the old account, so what was spent
/// since the last pass is booked to the account that spent it, not to the
/// one switched to (w22-9). Best effort and bounded: skipped when usage is
/// off, and a failure only leaves the old behaviour. A pass already in
/// flight is waited for, within the same budget (two readers of one cursor
/// would count a slice twice): returning at once let the 300 s pass reach
/// this host after the relaunch and book the old account's last turn to
/// the new one (review w20-4).
pub async fn collect_before_switch(store: &Mutex<Store>, exec: &dyn SshExec, host: &str) {
    let overrides = match store.lock() {
        Ok(s) if settings::get_bool(&s, settings::USAGE_ENABLED) => price_overrides(&s),
        _ => return,
    };
    // One deadline for the wait and the read: the restart waits at most
    // SWITCH_READ_BUDGET in all (review w50-5).
    let deadline = tokio::time::Instant::now() + SWITCH_READ_BUDGET;
    let Some(_flight) = wait_for(begin_flight, deadline, FLIGHT_POLL).await else {
        tracing::debug!(host = %host, "usage read before a switch skipped: a pass is still running");
        return;
    };
    let read = collect_host(store, exec, host, &overrides, now_unix());
    match tokio::time::timeout_at(deadline, read).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            tracing::debug!(host = %host, code = %e.code, "usage read before a switch failed")
        }
        Err(_) => tracing::debug!(host = %host, "usage read before a switch timed out"),
    }
}

/// How often [`collect_before_switch`] looks whether the pass in flight is
/// done.
const FLIGHT_POLL: Duration = Duration::from_millis(250);

/// `take()` as soon as it answers, asked every `poll` until `deadline`.
async fn wait_for<T>(
    take: impl Fn() -> Option<T>,
    deadline: tokio::time::Instant,
    poll: Duration,
) -> Option<T> {
    loop {
        if let Some(t) = take() {
            return Some(t);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(poll).await;
    }
}

/// How long a restart waits for [`collect_before_switch`] in all: for a
/// pass in flight to end and its own read, under one deadline.
const SWITCH_READ_BUDGET: Duration = Duration::from_secs(15);

use crate::store::now_unix;

// ── roll-ups ──

/// `YYYY-MM-DD` of a UTC day number (unix secs / 86400).
pub fn day_string(day: i64) -> String {
    // Howard Hinnant's civil_from_days.
    let z = day + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// UTC day number of a `YYYY-MM-DD` (the inverse of [`day_string`]);
/// `None` for anything else. Howard Hinnant's days_from_civil.
pub fn day_number(ymd: &str) -> Option<i64> {
    let mut it = ymd.split('-');
    let y: i64 = it.next()?.parse().ok()?;
    let m: i64 = it.next()?.parse().ok()?;
    let d: i64 = it.next()?.parse().ok()?;
    if it.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

/// Totals for one UTC day.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DayUsage {
    pub day: String,
    #[serde(flatten)]
    pub totals: UsageTotals,
    /// Cost of history a fresh cursor booked to this day (`backfill = 1`
    /// rows) — not in `totals`.
    #[serde(default)]
    pub backfill_cost_micros: i64,
}

/// Usage per host over the given session rows; hosts with nothing counted
/// are omitted.
pub fn per_host_totals(sessions: &[SessionRow]) -> BTreeMap<String, UsageTotals> {
    let mut by: BTreeMap<String, UsageTotals> = BTreeMap::new();
    for s in sessions {
        let t = s.usage.totals();
        if !t.is_zero() {
            by.entry(s.host_alias.clone()).or_default().add(&t);
        }
    }
    by
}

/// Per-day totals from `usage_daily` since `since_day` (inclusive), summed
/// over hosts (or one host), oldest first.
pub fn daily_totals(
    s: &Store,
    since_day: i64,
    host: Option<&str>,
) -> Result<Vec<DayUsage>, IpcError> {
    daily_totals_where(s, since_day, host, &|_| true)
}

/// [`daily_totals`] over only the hosts `keep` accepts.
fn daily_totals_where(
    s: &Store,
    since_day: i64,
    host: Option<&str>,
    keep: &dyn Fn(&str) -> bool,
) -> Result<Vec<DayUsage>, IpcError> {
    let mut by: BTreeMap<i64, (UsageTotals, i64)> = BTreeMap::new();
    for (day, h, backfill, t) in s.usage_daily_since(since_day, host)? {
        if !keep(&h) {
            continue;
        }
        let e = by.entry(day).or_default();
        if backfill {
            e.1 += t.cost_micros;
        } else {
            e.0.add(&t);
        }
    }
    Ok(by
        .into_iter()
        .map(|(day, (totals, backfill_cost_micros))| DayUsage {
            day: day_string(day),
            totals,
            backfill_cost_micros,
        })
        .collect())
}

/// The last `days` UTC days (today included) for `fleet_health`, all hosts
/// or one; empty on a read error.
pub fn recent_days(s: &Store, now: i64, days: i64, host: Option<&str>) -> Vec<DayUsage> {
    let today = now.div_euclid(SECS_PER_DAY);
    daily_totals(s, today - (days - 1).max(0), host).unwrap_or_default()
}

/// [`recent_days`] summed over only the hosts `keep` accepts: an org-bound
/// client's `fleet_health` (work graph M14), whose daily totals must not
/// count another org's hosts.
pub fn recent_days_on(
    s: &Store,
    now: i64,
    days: i64,
    keep: &dyn Fn(&str) -> bool,
) -> Vec<DayUsage> {
    let today = now.div_euclid(SECS_PER_DAY);
    daily_totals_where(s, today - (days - 1).max(0), None, keep).unwrap_or_default()
}

/// One session's usage in a [`UsageReport`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SessionUsage {
    pub session_id: i64,
    pub host_alias: String,
    pub tmux_name: String,
    pub friendly_name: Option<String>,
    pub model: Option<String>,
    #[serde(flatten)]
    pub totals: UsageTotals,
    pub updated_at: Option<i64>,
}

/// What `UsageReport::by_host_population` says: the session rows that still
/// exist, each over its whole lifetime — ghosts included, GC'd sessions gone.
pub const POPULATION_LIVE_ROWS: &str = "live_rows";
/// What `UsageReport::by_day_population` says: the durable daily roll-up,
/// killed sessions included.
pub const POPULATION_DURABLE: &str = "durable";

/// `usage_report` result.
#[derive(Debug, serde::Serialize)]
pub struct UsageReport {
    pub note: &'static str,
    /// What `total` and `by_host` count: the session rows that still exist,
    /// each over its whole lifetime — ghosts included, GC'd sessions gone.
    pub by_host_population: &'static str,
    /// What `by_day` counts: the durable daily roll-up, killed sessions
    /// included; `backfill_cost_micros` is history a first read booked.
    pub by_day_population: &'static str,
    pub host_alias: Option<String>,
    /// Unix secs the window starts at (`None` = every session, and the last
    /// [`DEFAULT_REPORT_DAYS`] days of per-day totals).
    pub since: Option<i64>,
    /// Sum over the live session rows in `sessions` (before the row cap),
    /// each over its whole lifetime.
    pub total: UsageTotals,
    /// Same as `total`, per host.
    pub by_host: BTreeMap<String, UsageTotals>,
    /// From the durable `usage_daily` roll-up (killed sessions included),
    /// scoped to the window.
    pub by_day: Vec<DayUsage>,
    /// Highest estimated cost first, at most 200 rows.
    pub sessions: Vec<SessionUsage>,
    pub sessions_truncated: bool,
}

/// Build the `usage_report`: sessions with counted usage (on `host`, and
/// whose usage changed at or after `now - since_secs`), plus per-day totals
/// over the same window. Costs are estimates in micro-USD.
pub fn report(
    s: &Store,
    host: Option<&str>,
    since_secs: Option<u64>,
    now: i64,
) -> Result<UsageReport, IpcError> {
    report_on(
        s,
        host,
        since_secs,
        now,
        &crate::service::view_scope::ViewScope::internal(),
    )
}

/// [`report`] over only what `view` sees: the sessions it may list and the
/// daily roll-up of the hosts in its orgs (an org-bound client, work graph
/// M14 — the same fence as `fleet_health`'s [`health::HealthView::Org`]).
///
/// Multi-user M1 (T7): the whole [`ViewScope`], not only its org half.
/// `SessionUsage` is `{ session_id, host_alias, tmux_name, friendly_name,
/// model, totals }` — spec §4.3 content for every row with any spend — and
/// the org half is `OrgScope::All` for the master and for every paired client
/// bound to no org alike, so this report used to hand a second person's phone
/// the name and per-session spend of every private session in the fleet.
///
/// [`health::HealthView::Org`]: crate::service::health::HealthView::Org
/// [`ViewScope`]: crate::service::view_scope::ViewScope
pub fn report_on(
    s: &Store,
    host: Option<&str>,
    since_secs: Option<u64>,
    now: i64,
    view: &crate::service::view_scope::ViewScope,
) -> Result<UsageReport, IpcError> {
    let scope = &view.org;
    // This is the org boundary, not a privacy fence: which HOSTS' daily roll-up this caller
    // reads. The per-session rows below take `view.sees_session_row` as well, which is the
    // person half.
    //
    // **Open, and recorded as an owner decision** (multi-user M1, T9d; the
    // table row is in `scope_guard_tests::OPEN_QUESTIONS`). For a person's
    // own device `is_all()` is true, so `visible` is `None`, `sees_host` is
    // true for every host, and `by_day` below is the WHOLE fleet's per-host
    // daily spend — an aggregate over other people's private sessions. The
    // per-session `sessions` / `by_host` halves are person-fenced; this one
    // is not. Spec §4.3's positive list gives an out-of-scope caller "a
    // count" for an `unclaimed` row and "nothing at all" for somebody else's
    // private one, and says nothing about a cost aggregate — so this is the
    // owner's call, not a settled violation. The person branch of the same
    // roll-up already exists if the answer is "fence it":
    // `health::HealthView::Person`'s `person_usage_by_day`.
    let visible: Option<std::collections::BTreeSet<String>> = (!scope.is_all()).then(|| {
        crate::service::health::hosts_in_scope(s, scope)
            .into_iter()
            .map(|h| h.alias)
            .collect()
    });
    let sees_host = |h: &str| visible.as_ref().is_none_or(|v| v.contains(h));
    let since = since_secs.map(|n| now - n.min(settings::MAX_SECS) as i64);
    let rows: Vec<SessionRow> = s
        .list_all_sessions()?
        .into_iter()
        .filter(|r| host.is_none_or(|h| r.host_alias == h))
        // Org half; `view.sees_session_row` on the next line is the person
        // half.
        .filter(|r| scope.sees_row_org_only(r))
        // And whose row it is (multi-user M1, T7).
        .filter(|r| view.sees_session_row(r).is_visible())
        .filter(|r| !r.usage.totals().is_zero())
        .filter(|r| since.is_none_or(|t| r.usage.usage_updated_at.is_some_and(|u| u >= t)))
        .collect();
    let by_host = per_host_totals(&rows);
    let mut total = UsageTotals::default();
    for t in by_host.values() {
        total.add(t);
    }
    let mut sessions: Vec<SessionUsage> = rows
        .into_iter()
        .map(|r| SessionUsage {
            session_id: r.id,
            totals: r.usage.totals(),
            model: r.usage.usage_model,
            updated_at: r.usage.usage_updated_at,
            host_alias: r.host_alias,
            tmux_name: r.tmux_name,
            friendly_name: r.friendly_name,
        })
        .collect();
    sessions.sort_by(|a, b| {
        b.totals
            .cost_micros
            .cmp(&a.totals.cost_micros)
            .then(a.session_id.cmp(&b.session_id))
    });
    let sessions_truncated = sessions.len() > MAX_REPORT_SESSIONS;
    sessions.truncate(MAX_REPORT_SESSIONS);
    let since_day = since
        .unwrap_or(now - (DEFAULT_REPORT_DAYS - 1) * SECS_PER_DAY)
        .div_euclid(SECS_PER_DAY);
    Ok(UsageReport {
        note: ESTIMATE_NOTE,
        by_host_population: POPULATION_LIVE_ROWS,
        by_day_population: POPULATION_DURABLE,
        host_alias: host.map(str::to_string),
        since,
        total,
        by_host,
        by_day: daily_totals_where(s, since_day, host, &sees_host)?,
        sessions,
        sessions_truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ssh_fake::{FakeSsh, Match, Reply};
    use std::path::Path;
    #[cfg(unix)]
    use std::path::PathBuf;

    const SID: &str = "550e8400-e29b-41d4-a716-446655440000";

    #[test]
    fn collection_hosts_skip_local_only_when_a_hub_disabled_it() {
        let rows = || {
            vec![
                ("local".to_string(), false),
                ("devbox".to_string(), true),
                ("down".to_string(), false),
            ]
        };
        assert_eq!(
            collection_hosts(rows(), true),
            vec!["local".to_string(), "devbox".to_string()],
            "the desktop always collects local"
        );
        assert_eq!(
            collection_hosts(rows(), false),
            vec!["devbox".to_string()],
            "a hub without a local host skips it"
        );
        // Even a copied `local` row still marked reachable is skipped.
        assert_eq!(
            collection_hosts(vec![("local".to_string(), true)], false),
            Vec::<String>::new()
        );
        // A hidden reachable row never reaches `collection_hosts`: the
        // caller feeds it through `active_hosts` (hub-ops F6).
        let mut hidden = crate::store::Store::open_in_memory()
            .unwrap()
            .list_hosts()
            .unwrap();
        assert!(hidden.is_empty());
        hidden.push({
            let s = crate::store::Store::open_in_memory().unwrap();
            s.insert_host("parked", Some("parked")).unwrap();
            s.update_host_probe("parked", true, None, None, 1).unwrap();
            s.set_host_hidden("parked", true).unwrap();
            s.get_host_row("parked").unwrap().unwrap()
        });
        let fed = crate::service::hosts::active_hosts(hidden, true)
            .into_iter()
            .map(|h| (h.alias, h.reachable));
        assert_eq!(collection_hosts(fed, true), Vec::<String>::new());
    }

    fn tokens(i: i64, o: i64, w: i64, r: i64) -> UsageTotals {
        UsageTotals {
            input_tokens: i,
            output_tokens: o,
            cache_write_tokens: w,
            cache_read_tokens: r,
            cost_micros: 0,
        }
    }

    // ── price table ──

    #[test]
    fn price_table_matches_families_and_prefers_the_longest_key() {
        let none = BTreeMap::new();
        assert_eq!(price_for("claude-opus-5", &none).unwrap().input, 5.0);
        assert_eq!(price_for("claude-opus-4-8", &none).unwrap().output, 25.0);
        assert_eq!(
            price_for("claude-opus-4-5-20251101", &none).unwrap().input,
            5.0
        );
        assert_eq!(price_for("claude-sonnet-5", &none).unwrap().input, 2.0);
        assert_eq!(price_for("claude-sonnet-4-6", &none).unwrap().input, 3.0);
        assert_eq!(price_for("claude-haiku-4-5", &none).unwrap().output, 5.0);
        assert_eq!(price_for("claude-fable-5", &none).unwrap().cache_read, 1.0);
        assert_eq!(
            price_for("claude-fable-5-1", &none).unwrap().cache_read,
            0.25
        );
        assert_eq!(price_for("CLAUDE-OPUS-5", &none).unwrap().input, 5.0);
        assert_eq!(price_for("gpt-5", &none), None);
        assert_eq!(price_for("", &none), None);
    }

    #[test]
    fn legacy_opus_models_are_priced_at_15_75() {
        let none = BTreeMap::new();
        for model in [
            "claude-opus-4-1",
            "claude-opus-4-1-20250805",
            "claude-opus-4-20250514",
            "claude-3-opus-20240229",
        ] {
            let p = price_for(model, &none).unwrap();
            assert_eq!((p.input, p.output), (15.0, 75.0), "{model}");
            assert_eq!(p.cache_write, 30.0, "{model} 1h write");
            assert_eq!(p.cache_write_5m_rate(), 18.75, "{model} 5m write");
            assert_eq!(p.cache_read, 1.5, "{model}");
        }
    }

    #[test]
    fn overrides_win_ties_and_add_models() {
        let o = parse_price_overrides(
            r#"{"Opus":{"input":1,"output":2,"cache_write":3,"cache_read":4},
                "opus-4-1":{"input":15,"output":75,"cache_write":30,"cache_read":1.5,"cache_write_5m":20},
                "local-llm":{"input":0,"output":0,"cache_write":0,"cache_read":0}}"#,
        )
        .unwrap();
        assert_eq!(price_for("claude-opus-5", &o).unwrap().input, 1.0);
        assert_eq!(
            price_for("claude-opus-4-1", &o)
                .unwrap()
                .cache_write_5m_rate(),
            20.0
        );
        assert_eq!(price_for("local-llm-7b", &o).unwrap().output, 0.0);
        // A built-in with a longer key still beats a shorter override.
        let o = parse_price_overrides(
            r#"{"fable":{"input":1,"output":1,"cache_write":1,"cache_read":1}}"#,
        )
        .unwrap();
        assert_eq!(price_for("claude-fable-5-1", &o).unwrap().input, 10.0);
    }

    #[test]
    fn cost_is_tokens_times_price_per_million_in_micros() {
        let p = price_for("claude-opus-5", &BTreeMap::new()).unwrap();
        assert_eq!(cost_micros(&tokens(1_000_000, 0, 0, 0), 0, p), 5_000_000);
        assert_eq!(cost_micros(&tokens(0, 1_000, 0, 0), 0, p), 25_000);
        assert_eq!(
            cost_micros(&tokens(0, 0, 1_000, 10_000), 0, p),
            10_000 + 5_000
        );
        assert_eq!(cost_micros(&tokens(1, 0, 0, 0), 0, p), 5);
        // 600 1-hour writes at $10 and 400 5-minute writes at $6.25.
        assert_eq!(cost_micros(&tokens(0, 0, 1_000, 0), 400, p), 6_000 + 2_500);
        // A 5-minute count above the total is clamped to it.
        assert_eq!(cost_micros(&tokens(0, 0, 100, 0), 500, p), 625);
    }

    #[test]
    fn price_overrides_validate_shape_keys_and_ranges() {
        assert!(parse_price_overrides("{}").unwrap().is_empty());
        for bad in [
            "",
            "[]",
            r#"{"opus":1}"#,
            r#"{"opus":{"input":1,"output":1,"cache_write":1}}"#,
            r#"{"opus":{"input":1,"output":1,"cache_write":1,"cache_read":1,"x":1}}"#,
            r#"{"opus":{"input":-1,"output":1,"cache_write":1,"cache_read":1}}"#,
            r#"{"opus":{"input":1e9,"output":1,"cache_write":1,"cache_read":1}}"#,
            r#"{"opus":{"input":1,"output":1,"cache_write":1,"cache_read":1,"cache_write_5m":-2}}"#,
            r#"{"op us":{"input":1,"output":1,"cache_write":1,"cache_read":1}}"#,
            r#"{"":{"input":1,"output":1,"cache_write":1,"cache_read":1}}"#,
        ] {
            assert_eq!(
                parse_price_overrides(bad).unwrap_err().code,
                "E_INVALID",
                "{bad}"
            );
        }
    }

    // ── script + awk extraction (run with a private $HOME) ──

    /// One assistant block line shaped like a live transcript, with `w5` of
    /// the `w` cache writes on the 5-minute TTL (and a decoy
    /// `ephemeral_5m_input_tokens` inside `iterations`).
    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    fn line_with(
        id: &str,
        model: &str,
        ts: &str,
        i: i64,
        o: i64,
        w: i64,
        w5: i64,
        r: i64,
        block: &str,
    ) -> String {
        let w1h = w - w5;
        format!(
            r#"{{"parentUuid":"p","isSidechain":false,"type":"assistant","message":{{"model":"{model}","id":"{id}","type":"message","role":"assistant","content":[{{"type":"text","text":"{block}"}}],"stop_reason":null,"usage":{{"input_tokens":{i},"cache_creation_input_tokens":{w},"cache_read_input_tokens":{r},"output_tokens":{o},"output_tokens_details":{{"thinking_tokens":3}},"server_tool_use":{{"web_search_requests":0,"web_fetch_requests":0}},"service_tier":"standard","cache_creation":{{"ephemeral_1h_input_tokens":{w1h},"ephemeral_5m_input_tokens":{w5}}},"inference_geo":"not_available","iterations":[{{"input_tokens":999,"output_tokens":999,"cache_read_input_tokens":999,"cache_creation":{{"ephemeral_5m_input_tokens":999}}}}]}}}},"requestId":"req_1","timestamp":"{ts}","type":"assistant","uuid":"u"}}"#
        )
    }

    #[cfg(unix)]
    fn assistant(id: &str, model: &str, i: i64, o: i64, w: i64, r: i64, block: &str) -> String {
        line_with(id, model, "2026-01-01T00:00:00.000Z", i, o, w, 0, r, block)
    }

    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    fn assistant_at(
        id: &str,
        model: &str,
        ts: &str,
        i: i64,
        o: i64,
        w: i64,
        r: i64,
        block: &str,
    ) -> String {
        line_with(id, model, ts, i, o, w, 0, r, block)
    }

    #[cfg(unix)]
    fn user_line() -> String {
        // A tool result quoting a transcript: the escaped `\"usage\":{` inside
        // a JSON string must not be counted.
        r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"{\"message\":{\"usage\":{\"input_tokens\":777}}}"}]},"uuid":"v"}"#
            .to_string()
    }

    #[cfg(unix)]
    struct Fixture {
        _tmp: tempfile::TempDir,
        home: PathBuf,
        file: PathBuf,
    }

    #[cfg(unix)]
    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let dir = home.join(".claude/projects/-srv-proj");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(format!("{SID}.jsonl"));
        Fixture {
            _tmp: tmp,
            home,
            file,
        }
    }

    #[cfg(unix)]
    fn append(path: &Path, text: &str) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        f.write_all(text.as_bytes()).unwrap();
    }

    fn cursor(
        path: Option<&Path>,
        offset: i64,
        source: Option<&str>,
        last: Option<&str>,
    ) -> UsageCursor {
        UsageCursor {
            session_id: 7,
            transcript_path: path.map(|p| p.to_string_lossy().into_owned()),
            claude_session_id: Some(SID.into()),
            offset_bytes: offset,
            source: source.map(str::to_string),
            last_msg_id: last.map(str::to_string),
            last_msg_usage: None,
            backfill_until: 0,
        }
    }

    #[cfg(unix)]
    fn run_batch(
        home: &Path,
        cursors: &[UsageCursor],
        cap: i64,
        budget: i64,
    ) -> BTreeMap<i64, FileOutcome> {
        let out = std::process::Command::new("bash")
            .arg("-c")
            .arg(batch_script(cursors, cap, budget))
            .env("HOME", home)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        parse_batch_output(&String::from_utf8_lossy(&out.stdout))
    }

    #[cfg(unix)]
    fn run(home: &Path, c: &UsageCursor, cap: i64) -> FileOutcome {
        run_batch(home, std::slice::from_ref(c), cap, HOST_BUDGET_BYTES)
            .remove(&c.session_id)
            .expect("a result for the session")
    }

    #[cfg(unix)]
    fn read(o: FileOutcome) -> FileRead {
        match o {
            FileOutcome::Read(r) => r,
            FileOutcome::Missing => panic!("transcript not found"),
        }
    }

    #[cfg(unix)]
    fn model_totals(r: &FileRead, model: &str) -> UsageTotals {
        r.by_model
            .iter()
            .find(|mu| mu.model.as_deref() == Some(model))
            .map(|mu| mu.totals)
            .unwrap_or_default()
    }

    /// The cursor the store would hold after applying `r`.
    #[cfg(unix)]
    fn advance(c: &UsageCursor, r: &FileRead, cap: i64) -> UsageCursor {
        let d = plan_delta(r, &BTreeMap::new(), cap, 0, BackfillRule::default());
        UsageCursor {
            offset_bytes: d.offset,
            source: Some(d.source),
            last_msg_id: d.last_msg_id,
            last_msg_usage: d.last_msg_usage,
            backfill_until: d.backfill_until.unwrap_or(c.backfill_until),
            ..c.clone()
        }
    }

    #[cfg(unix)]
    #[test]
    fn awk_sums_usage_dedupes_blocks_and_leaves_a_truncated_last_line() {
        let fx = fixture();
        let complete = [
            r#"{"type":"user","message":{"role":"user","content":"hi"},"uuid":"a"}"#.to_string(),
            assistant("msg_01A", "claude-opus-5", 10, 20, 1000, 500, "thinking"),
            // Same message, next content block: identical usage, not recounted.
            assistant("msg_01A", "claude-opus-5", 10, 20, 1000, 500, "text"),
            user_line(),
            assistant("msg_01B", "claude-sonnet-5", 1, 5, 0, 2000, "x"),
            r#"{"type":"assistant","message":{"model":"<synthetic>","id":"msg_syn","usage":{"input_tokens":50,"output_tokens":50}}}"#.to_string(),
            r#"{"type":"summary","summary":"no usage here"}"#.to_string(),
            // A subagent result: real JSON usage, but no message id.
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t","content":"done"}]},"toolUseResult":{"status":"completed","usage":{"input_tokens":5000,"output_tokens":6000}}}"#.to_string(),
        ];
        let head: String = complete.iter().map(|l| format!("{l}\n")).collect();
        let partial = r#"{"type":"assistant","message":{"model":"claude-opus-5","id":"msg_01C","usage":{"input_tokens":4000"#;
        append(&fx.file, &head);
        append(&fx.file, partial);

        let c0 = cursor(Some(&fx.file), 0, None, None);
        let r = read(run(&fx.home, &c0, MAX_CHUNK_BYTES));
        assert_eq!(r.mode, ReadMode::New);
        assert_eq!(r.start, 0);
        assert_eq!(r.source, format!("{SID}.jsonl"));
        assert_eq!(r.chunk as usize, head.len() + partial.len());
        assert_eq!(
            r.consumed as usize,
            head.len(),
            "the half-written line waits"
        );
        assert_eq!(model_totals(&r, "claude-opus-5"), tokens(10, 20, 1000, 500));
        assert_eq!(model_totals(&r, "claude-sonnet-5"), tokens(1, 5, 0, 2000));
        assert_eq!(r.by_model.len(), 2, "synthetic entries are skipped");
        assert_eq!(r.last_msg_id.as_deref(), Some("msg_01B"));
        assert_eq!(r.last_model.as_deref(), Some("claude-sonnet-5"));
        assert_eq!(r.last_msg_usage.as_deref(), Some("1,5,0,2000,0"));

        // The line completes, a duplicate block and a new message follow:
        // only the new bytes are read and msg_01C counts once.
        append(&fx.file, ",\"output_tokens\":1}}}\n");
        let c1 = advance(&c0, &r, MAX_CHUNK_BYTES);
        append(
            &fx.file,
            &format!(
                "{}\n",
                assistant("msg_01C", "claude-opus-5", 4000, 1, 0, 0, "dup")
            ),
        );
        append(
            &fx.file,
            &format!(
                "{}\n",
                assistant("msg_01D", "claude-opus-5", 2, 3, 0, 0, "d")
            ),
        );
        let r = read(run(&fx.home, &c1, MAX_CHUNK_BYTES));
        assert_eq!(r.mode, ReadMode::Cont);
        assert_eq!(r.start as usize, head.len());
        assert_eq!(model_totals(&r, "claude-opus-5"), tokens(4002, 4, 0, 0));
        assert_eq!(r.last_msg_id.as_deref(), Some("msg_01D"));
        let size = std::fs::metadata(&fx.file).unwrap().len() as i64;
        assert_eq!(r.start + r.consumed, size);

        // A block of msg_01D written after the pass with the same usage adds
        // nothing.
        let c2 = advance(&c1, &r, MAX_CHUNK_BYTES);
        append(
            &fx.file,
            &format!(
                "{}\n",
                assistant("msg_01D", "claude-opus-5", 2, 3, 0, 0, "d2")
            ),
        );
        let r = read(run(&fx.home, &c2, MAX_CHUNK_BYTES));
        assert!(r.by_model.is_empty(), "{:?}", r.by_model);
        assert_eq!(r.last_msg_id.as_deref(), Some("msg_01D"));
        let c3 = advance(&c2, &r, MAX_CHUNK_BYTES);
        assert_eq!(
            c3.offset_bytes,
            std::fs::metadata(&fx.file).unwrap().len() as i64
        );

        // Nothing new: an empty chunk keeps the cursor.
        let r = read(run(&fx.home, &c3, MAX_CHUNK_BYTES));
        assert_eq!((r.chunk, r.consumed), (0, 0));
        assert_eq!(
            advance(&c3, &r, MAX_CHUNK_BYTES).offset_bytes,
            c3.offset_bytes
        );
    }

    #[cfg(unix)]
    #[test]
    fn growing_usage_across_block_lines_adds_only_the_growth() {
        let fx = fixture();
        // Within one pass: the message's blocks stream 5 → 20 output tokens.
        append(
            &fx.file,
            &format!(
                "{}\n",
                assistant("msg_G", "claude-opus-5", 3, 5, 100, 50, "a")
            ),
        );
        append(
            &fx.file,
            &format!(
                "{}\n",
                assistant("msg_G", "claude-opus-5", 3, 20, 100, 50, "b")
            ),
        );
        let c0 = cursor(Some(&fx.file), 0, None, None);
        let r = read(run(&fx.home, &c0, MAX_CHUNK_BYTES));
        assert_eq!(model_totals(&r, "claude-opus-5"), tokens(3, 20, 100, 50));
        assert_eq!(r.last_msg_usage.as_deref(), Some("3,20,100,50,0"));

        // Across passes: the next block, written later, grew to 32.
        let c1 = advance(&c0, &r, MAX_CHUNK_BYTES);
        append(
            &fx.file,
            &format!(
                "{}\n",
                assistant("msg_G", "claude-opus-5", 3, 32, 100, 50, "c")
            ),
        );
        let r = read(run(&fx.home, &c1, MAX_CHUNK_BYTES));
        assert_eq!(model_totals(&r, "claude-opus-5"), tokens(0, 12, 0, 0));
        assert_eq!(r.last_msg_usage.as_deref(), Some("3,32,100,50,0"));
    }

    #[cfg(unix)]
    #[test]
    fn five_minute_cache_writes_are_split_out_and_priced_at_their_rate() {
        let fx = fixture();
        append(
            &fx.file,
            &format!(
                "{}\n",
                line_with(
                    "msg_S",
                    "claude-opus-5",
                    "2026-01-01T00:00:00.000Z",
                    0,
                    0,
                    1_000,
                    400,
                    0,
                    "s"
                )
            ),
        );
        let r = read(run(
            &fx.home,
            &cursor(Some(&fx.file), 0, None, None),
            MAX_CHUNK_BYTES,
        ));
        assert_eq!(
            r.by_model[0].cache_write_5m_tokens, 400,
            "the top-level split, not the one inside iterations"
        );
        let d = plan_delta(
            &r,
            &BTreeMap::new(),
            MAX_CHUNK_BYTES,
            0,
            BackfillRule::default(),
        );
        assert_eq!(d.totals.cache_write_tokens, 1_000);
        assert_eq!(d.totals.cost_micros, 600 * 10 + 400 * 25 / 4);
    }

    #[cfg(unix)]
    #[test]
    fn a_shrunk_file_restarts_from_zero_and_a_new_file_from_zero_too() {
        let fx = fixture();
        append(
            &fx.file,
            &format!("{}\n", assistant("msg_1", "claude-opus-5", 7, 7, 0, 0, "a")),
        );
        let source = format!("{SID}.jsonl");
        // Stored offset beyond the (rewritten) file: shrink → from 0.
        let c = cursor(Some(&fx.file), 1_000_000, Some(&source), Some("msg_1"));
        let r = read(run(&fx.home, &c, MAX_CHUNK_BYTES));
        assert_eq!(r.mode, ReadMode::Shrink);
        assert_eq!(r.start, 0);
        assert_eq!(
            model_totals(&r, "claude-opus-5"),
            tokens(7, 7, 0, 0),
            "last id reset too"
        );
        assert!(
            plan_delta(
                &r,
                &BTreeMap::new(),
                MAX_CHUNK_BYTES,
                0,
                BackfillRule::default()
            )
            .reset
        );
        // The offset refers to another file (e.g. after /clear): new → from 0.
        let c = cursor(Some(&fx.file), 3, Some("other.jsonl"), Some("msg_1"));
        let r = read(run(&fx.home, &c, MAX_CHUNK_BYTES));
        assert_eq!(r.mode, ReadMode::New);
        assert_eq!(model_totals(&r, "claude-opus-5"), tokens(7, 7, 0, 0));
        assert!(
            !plan_delta(
                &r,
                &BTreeMap::new(),
                MAX_CHUNK_BYTES,
                0,
                BackfillRule::default()
            )
            .reset
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_found_by_session_id_when_no_path_is_stored() {
        let fx = fixture();
        append(
            &fx.file,
            &format!(
                "{}\n",
                assistant("msg_1", "claude-haiku-4-5", 1, 2, 3, 4, "a")
            ),
        );
        let r = read(run(&fx.home, &cursor(None, 0, None, None), MAX_CHUNK_BYTES));
        assert_eq!(model_totals(&r, "claude-haiku-4-5"), tokens(1, 2, 3, 4));
        // A stale stored path falls back to the id lookup as well.
        let gone = fx
            .home
            .join(".claude/projects/gone")
            .join(format!("{SID}.jsonl"));
        let r = read(run(
            &fx.home,
            &cursor(Some(&gone), 0, None, None),
            MAX_CHUNK_BYTES,
        ));
        assert_eq!(model_totals(&r, "claude-haiku-4-5"), tokens(1, 2, 3, 4));
        let empty = fx.home.join("nobody");
        assert_eq!(
            run(&empty, &cursor(None, 0, None, None), MAX_CHUNK_BYTES),
            FileOutcome::Missing
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_capped_chunk_reads_in_steps_and_a_giant_line_is_skipped() {
        let fx = fixture();
        let a = format!("{}\n", assistant("msg_1", "claude-opus-5", 1, 0, 0, 0, "a"));
        let b = format!("{}\n", assistant("msg_2", "claude-opus-5", 2, 0, 0, 0, "b"));
        append(&fx.file, &a);
        append(&fx.file, &b);
        let cap = (a.len() + 10) as i64;
        let c0 = cursor(Some(&fx.file), 0, None, None);
        let r = read(run(&fx.home, &c0, cap));
        assert_eq!(r.chunk, cap);
        assert_eq!(r.consumed as usize, a.len());
        assert_eq!(model_totals(&r, "claude-opus-5").input_tokens, 1);
        let c1 = advance(&c0, &r, cap);
        let r = read(run(&fx.home, &c1, cap));
        assert_eq!(model_totals(&r, "claude-opus-5").input_tokens, 2);
        // One line longer than the cap: nothing consumable, the chunk is skipped.
        let giant = read(run(&fx.home, &c0, 16));
        assert_eq!(giant.consumed, 0);
        assert_eq!(advance(&c0, &giant, 16).offset_bytes, 16);
    }

    #[cfg(unix)]
    #[test]
    fn a_backlog_larger_than_the_host_budget_converges_over_passes() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let dir = home.join(".claude/projects/-p");
        std::fs::create_dir_all(&dir).unwrap();
        let lines_per_file = 20;
        let mut cursors = Vec::new();
        let mut sizes = Vec::new();
        let mut line_len = 0;
        for f in 0..3i64 {
            let path = dir.join(format!("f{f}.jsonl"));
            for n in 0..lines_per_file {
                let l = format!(
                    "{}\n",
                    assistant(&format!("msg_{f}_{n:03}"), "claude-opus-5", 1, 0, 0, 0, "x")
                );
                line_len = l.len() as i64;
                append(&path, &l);
            }
            sizes.push(std::fs::metadata(&path).unwrap().len() as i64);
            cursors.push(UsageCursor {
                session_id: f,
                ..cursor(Some(&path), 0, None, None)
            });
        }
        // Room for a little over three lines per pass, across all files.
        let budget = line_len * 3 + 7;
        let mut counted = [0i64; 3];
        let mut passes = 0;
        while cursors.iter().zip(&sizes).any(|(c, s)| c.offset_bytes < *s) {
            passes += 1;
            assert!(passes <= 100, "no convergence: {cursors:?}");
            let results = run_batch(&home, &cursors, MAX_CHUNK_BYTES, budget);
            let mut read_this_pass = 0;
            let mut progressed = false;
            for c in cursors.iter_mut() {
                if let Some(FileOutcome::Read(r)) = results.get(&c.session_id) {
                    read_this_pass += r.chunk;
                    counted[c.session_id as usize] += model_totals(r, "claude-opus-5").input_tokens;
                    let next = advance(c, r, MAX_CHUNK_BYTES);
                    progressed |= next.offset_bytes > c.offset_bytes;
                    *c = next;
                }
            }
            assert!(
                read_this_pass <= budget,
                "pass {passes} read {read_this_pass}"
            );
            assert!(progressed, "pass {passes} made no progress");
        }
        assert!(
            passes >= 20,
            "the budget bounded each pass ({passes} passes)"
        );
        assert_eq!(counted, [lines_per_file as i64; 3]);
    }

    #[test]
    fn batch_script_quotes_every_value_and_embeds_quote_free_awk() {
        assert!(!AWK.contains('\''));
        let c = UsageCursor {
            session_id: 3,
            transcript_path: Some("/h/.claude/projects/it's/x.jsonl".into()),
            claude_session_id: Some(SID.into()),
            offset_bytes: 42,
            source: Some("x.jsonl".into()),
            last_msg_id: Some("msg_1".into()),
            last_msg_usage: Some("1,2,3,4,0".into()),
            backfill_until: 0,
        };
        let s = batch_script(&[c], 1024, 4096);
        assert!(s.contains("cap='1024'"));
        assert!(s.contains("budget='4096'"));
        assert!(
            s.contains(&format!(
                "one '3' '/h/.claude/projects/it'\\''s/x.jsonl' '{SID}' '42' 'x.jsonl' 'msg_1' '1,2,3,4,0'"
            )),
            "{s}"
        );
        assert!(s.contains("tail -c +$((off + 1))"));
        assert!(s.contains("LC_ALL=C"));
    }

    #[test]
    fn parse_drops_cut_off_files_and_garbage() {
        let out = "junk\nM\t1\nF\t2\tcont\t10\t5\ta.jsonl\nU\t2\tclaude-opus-5\t1\t2\t3\t4\t0\n\
                   F\t3\tnew\t0\t9\tb.jsonl\nU\t3\t\t5\t0\t0\t0\t0\nE\t3\t9\tmsg_x\t\t5,0,0,0,0\n\
                   F\t4\tweird\t0\t0\tc\nF\t5\tcont\t0\t1\td.jsonl\nE\t5\t1\t\t\tnot,a,state\n";
        let all = parse_batch_output(out);
        assert_eq!(all.get(&1), Some(&FileOutcome::Missing));
        assert!(!all.contains_key(&2), "no E line: the pass was cut off");
        assert!(!all.contains_key(&4));
        let FileOutcome::Read(r) = &all[&3] else {
            panic!()
        };
        assert_eq!(r.by_model.len(), 1);
        assert_eq!(r.by_model[0].model, None);
        assert_eq!(r.by_model[0].totals, tokens(5, 0, 0, 0));
        assert_eq!(r.last_model, None);
        assert_eq!(r.last_msg_usage.as_deref(), Some("5,0,0,0,0"));
        // Unknown model: tokens counted, zero cost.
        let d = plan_delta(
            r,
            &BTreeMap::new(),
            MAX_CHUNK_BYTES,
            9,
            BackfillRule::default(),
        );
        assert_eq!(d.totals, tokens(5, 0, 0, 0));
        assert_eq!(d.offset, 9);
        let FileOutcome::Read(r) = &all[&5] else {
            panic!()
        };
        assert_eq!(
            (r.last_msg_id.as_deref(), r.last_msg_usage.as_deref()),
            (None, None)
        );
    }

    #[test]
    fn plan_delta_prices_each_model_and_advances_by_consumed_bytes() {
        let r = FileRead {
            mode: ReadMode::Cont,
            start: 100,
            chunk: 50,
            source: "a.jsonl".into(),
            size: None,
            by_model: vec![
                ModelUsage {
                    model: Some("claude-opus-5".into()),
                    totals: tokens(1_000_000, 0, 0, 0),
                    cache_write_5m_tokens: 0,
                },
                ModelUsage {
                    model: Some("claude-haiku-4-5".into()),
                    totals: tokens(0, 1_000_000, 0, 0),
                    cache_write_5m_tokens: 0,
                },
            ],
            by_day: Vec::new(),
            consumed: 40,
            last_msg_id: Some("msg_9".into()),
            last_model: Some("claude-haiku-4-5".into()),
            last_msg_usage: Some("0,1,0,0,0".into()),
        };
        let d = plan_delta(
            &r,
            &BTreeMap::new(),
            MAX_CHUNK_BYTES,
            77,
            BackfillRule::default(),
        );
        assert_eq!(d.totals.input_tokens, 1_000_000);
        assert_eq!(d.totals.output_tokens, 1_000_000);
        assert_eq!(d.totals.cost_micros, 5_000_000 + 5_000_000);
        assert_eq!(d.offset, 140);
        assert!(!d.reset);
        assert_eq!(d.model.as_deref(), Some("claude-haiku-4-5"));
        assert_eq!(d.last_msg_usage.as_deref(), Some("0,1,0,0,0"));
        assert_eq!(d.now, 77);
        // consumed is clamped to the chunk.
        let d = plan_delta(
            &FileRead { consumed: 500, ..r },
            &BTreeMap::new(),
            MAX_CHUNK_BYTES,
            0,
            BackfillRule::default(),
        );
        assert_eq!(d.offset, 150);
    }

    #[test]
    fn sanitize_drops_bad_ids_and_foreign_paths() {
        let mut c = cursor(None, 0, Some("a b"), Some("msg;rm"));
        c.transcript_path = Some("/etc/passwd".into());
        c.last_msg_usage = Some("1,2,3,4,0".into());
        let c = sanitize_cursor(c).unwrap();
        assert_eq!(c.transcript_path, None);
        assert_eq!(c.source, None);
        assert_eq!(c.last_msg_id, None);
        assert_eq!(c.last_msg_usage, None, "no id, no carried usage");
        let good = format!("/h/.claude/projects/x/{SID}.jsonl");
        let mut c = cursor(Some(Path::new(&good)), 0, None, Some("msg_1"));
        c.last_msg_usage = Some("1,2,3,4,0; rm".into());
        let c = sanitize_cursor(c).unwrap();
        assert_eq!(c.transcript_path.as_deref(), Some(good.as_str()));
        assert_eq!(c.last_msg_usage, None);
        let mut bad = cursor(None, 0, None, None);
        bad.claude_session_id = Some("../x".into());
        assert!(sanitize_cursor(bad).is_none());
    }

    #[test]
    fn due_respects_enabled_interval_and_elapsed() {
        assert!(due(true, 300, None));
        assert!(!due(false, 300, None));
        assert!(!due(true, 0, None));
        assert!(!due(true, 300, Some(Duration::from_secs(299))));
        assert!(due(true, 300, Some(Duration::from_secs(300))));
    }

    /// Review w20-4: a switch waits for the usage pass in flight instead
    /// of skipping its read, and gives up once the budget is spent.
    #[tokio::test(start_paused = true)]
    async fn a_switch_waits_for_the_pass_in_flight_within_its_budget() {
        let busy = Arc::new(AtomicBool::new(true));
        let take = {
            let busy = Arc::clone(&busy);
            move || (!busy.load(Ordering::SeqCst)).then_some(())
        };
        let poll = Duration::from_millis(250);
        let release = {
            let busy = Arc::clone(&busy);
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(2)).await;
                busy.store(false, Ordering::SeqCst);
            })
        };
        let started = tokio::time::Instant::now();
        assert_eq!(
            wait_for(&take, started + Duration::from_secs(15), poll).await,
            Some(())
        );
        assert!(started.elapsed() >= Duration::from_secs(2));
        release.await.unwrap();
        busy.store(true, Ordering::SeqCst);
        let now = tokio::time::Instant::now();
        assert_eq!(
            wait_for(&take, now + Duration::from_secs(1), poll).await,
            None
        );
    }

    /// The tests that take the process-wide [`RUNNING`] flag, one at a time.
    static FLIGHT_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Review w50-5: `collect_before_switch` itself waits for a pass in
    /// flight and then reads, rather than skipping; and with the pass never
    /// ending it gives up within one budget in all.
    #[tokio::test(start_paused = true)]
    async fn a_switch_reads_once_the_pass_in_flight_ends() {
        let _serial = FLIGHT_TESTS.lock().await;
        // A session with a transcript: a cursor to read.
        let (store, _, _) = store_with_session("mac");
        store
            .lock()
            .unwrap()
            .set_setting(settings::USAGE_ENABLED, "true")
            .unwrap();
        let fake = crate::ssh_fake::FakeSsh::new();
        let flight = begin_flight().expect("no pass running");
        let release = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            drop(flight);
        });
        collect_before_switch(&store, &fake, "mac").await;
        release.await.unwrap();
        assert!(!fake.calls().is_empty(), "the switch read the host");

        let fake = crate::ssh_fake::FakeSsh::new();
        let held = begin_flight().expect("released");
        let started = tokio::time::Instant::now();
        collect_before_switch(&store, &fake, "mac").await;
        assert!(started.elapsed() <= SWITCH_READ_BUDGET + FLIGHT_POLL);
        assert!(fake.calls().is_empty(), "nothing read while the pass runs");
        drop(held);
    }

    #[test]
    fn only_one_collection_pass_is_in_flight() {
        let _serial = FLIGHT_TESTS.blocking_lock();
        let first = begin_flight().expect("no pass running");
        assert!(begin_flight().is_none(), "a second pass is refused");
        drop(first);
        assert!(begin_flight().is_some(), "released on drop");
    }

    #[test]
    fn day_string_is_the_utc_calendar_date() {
        assert_eq!(day_string(0), "1970-01-01");
        assert_eq!(day_string(20_342), "2025-09-11");
        assert_eq!(day_string(20_707), "2026-09-11");
        assert_eq!(day_string(11_016), "2000-02-29");
        assert_eq!(day_string(-1), "1969-12-31");
    }

    // ── collection against a FakeSsh host + the store ──

    fn store_with_session(host: &str) -> (Mutex<Store>, i64, String) {
        let s = Store::open_in_memory().unwrap();
        s.upsert_host(host).unwrap();
        let id = s
            .upsert_session("dev-a", host, None, None, 1, 1, "running", None)
            .unwrap();
        s.set_claude_session_id(id, SID).unwrap();
        let path = format!("/home/u/.claude/projects/-srv-it's/{SID}.jsonl");
        s.set_transcript_path_by_claude_id(SID, &path).unwrap();
        (Mutex::new(s), id, path)
    }

    #[tokio::test]
    async fn collect_host_runs_one_quoted_batch_and_accumulates() {
        let (store, id, path) = store_with_session("vps");
        let fake = FakeSsh::new();
        let src = format!("{SID}.jsonl");
        fake.on(
            Match::script_contains("tail -c +"),
            Reply::ok(&format!(
                "F\t{id}\tnew\t0\t500\t{src}\nU\t{id}\tclaude-opus-5\t1000000\t10\t0\t0\t0\nE\t{id}\t480\tmsg_a\tclaude-opus-5\t1000000,10,0,0,0\n"
            )),
        );
        let n = collect_host(&store, &fake, "vps", &BTreeMap::new(), 1_000)
            .await
            .unwrap();
        assert_eq!(n, 1);
        let calls = fake.calls_for("vps");
        assert_eq!(calls.len(), 1, "one ssh call per host");
        let script = calls[0].script().expect("bash -lc script");
        assert!(script.contains(&crate::shell::quote(&path)), "{script}");
        assert!(
            script.contains("'0' '' '' ''"),
            "first pass: offset 0, no source"
        );
        assert!(script.contains(&format!("budget='{HOST_BUDGET_BYTES}'")));
        {
            let s = store.lock().unwrap();
            let row = s.get_session_by_id(id).unwrap().unwrap();
            assert_eq!(row.usage.usage_input_tokens, 1_000_000);
            assert_eq!(row.usage.usage_output_tokens, 10);
            assert_eq!(row.usage.usage_cost_micros, 5_000_000 + 250);
            assert_eq!(row.usage.usage_model.as_deref(), Some("claude-opus-5"));
            assert_eq!(row.usage.usage_updated_at, Some(1_000));
            let c = &s.list_usage_cursors("vps").unwrap()[0];
            assert_eq!(c.offset_bytes, 480);
            assert_eq!(c.source.as_deref(), Some(src.as_str()));
            assert_eq!(c.last_msg_id.as_deref(), Some("msg_a"));
            assert_eq!(c.last_msg_usage.as_deref(), Some("1000000,10,0,0,0"));
        }

        // Next pass continues from the stored cursor and adds.
        fake.clear_calls();
        fake.on(
            Match::script_contains("tail -c +"),
            Reply::ok(&format!(
                "F\t{id}\tcont\t480\t20\t{src}\nU\t{id}\tclaude-opus-5\t0\t4\t0\t0\t0\nE\t{id}\t20\tmsg_b\tclaude-opus-5\t0,4,0,0,0\n"
            )),
        );
        collect_host(&store, &fake, "vps", &BTreeMap::new(), 2_000)
            .await
            .unwrap();
        let script = fake.calls_for("vps")[0].script().unwrap();
        assert!(
            script.contains(&format!("'480' '{src}' 'msg_a' '1000000,10,0,0,0'")),
            "{script}"
        );
        {
            let s = store.lock().unwrap();
            let row = s.get_session_by_id(id).unwrap().unwrap();
            assert_eq!(row.usage.usage_output_tokens, 14);
            assert_eq!(s.list_usage_cursors("vps").unwrap()[0].offset_bytes, 500);
        }

        // A shrunk file replaces the totals.
        fake.on(
            Match::script_contains("tail -c +"),
            Reply::ok(&format!(
                "F\t{id}\tshrink\t0\t30\t{src}\nU\t{id}\tclaude-opus-5\t3\t0\t0\t0\t0\nE\t{id}\t30\tmsg_c\tclaude-opus-5\t3,0,0,0,0\n"
            )),
        );
        collect_host(&store, &fake, "vps", &BTreeMap::new(), 3_000)
            .await
            .unwrap();
        let s = store.lock().unwrap();
        let row = s.get_session_by_id(id).unwrap().unwrap();
        assert_eq!(row.usage.usage_input_tokens, 3);
        assert_eq!(row.usage.usage_output_tokens, 0);
        assert_eq!(row.usage.usage_cost_micros, 15);
    }

    #[tokio::test]
    async fn collect_host_skips_hosts_without_claude_sessions_and_reports_failures() {
        let store = Mutex::new(Store::open_in_memory().unwrap());
        store.lock().unwrap().upsert_host("vps").unwrap();
        let fake = FakeSsh::new();
        assert_eq!(
            collect_host(&store, &fake, "vps", &BTreeMap::new(), 0)
                .await
                .unwrap(),
            0
        );
        assert!(fake.calls().is_empty(), "no session, no ssh");

        let (store, _, _) = store_with_session("vps");
        fake.unreachable("vps");
        let err = collect_host(&store, &fake, "vps", &BTreeMap::new(), 0)
            .await
            .unwrap_err();
        assert!(err.code.starts_with("E_"), "{}", err.code);
    }

    // ── Task 5: one transaction per host, no-op passes write nothing ──

    #[tokio::test]
    async fn a_pass_with_no_new_bytes_writes_no_row() {
        let (store, id, _path) = store_with_session("vps");
        let fake = FakeSsh::new();
        let src = format!("{SID}.jsonl");
        // First pass: establishes a cursor and some totals.
        fake.on(
            Match::script_contains("tail -c +"),
            Reply::ok(&format!(
                "F\t{id}\tnew\t0\t500\t{src}\nU\t{id}\tclaude-opus-5\t10\t1\t0\t0\t0\nE\t{id}\t480\tmsg_a\tclaude-opus-5\t10,1,0,0,0\n"
            )),
        );
        assert_eq!(
            collect_host(&store, &fake, "vps", &BTreeMap::new(), 1_000)
                .await
                .unwrap(),
            1
        );

        // Second pass: nothing past the offset — chunk 0, nothing consumed,
        // no message reported (mirrors a real awk run that found no new
        // complete line).
        fake.on(
            Match::script_contains("tail -c +"),
            Reply::ok(&format!("F\t{id}\tcont\t480\t0\t{src}\nE\t{id}\t0\t\t\t\n")),
        );
        let before = {
            let s = store.lock().unwrap();
            (
                s.conn_for_test().total_changes(),
                s.get_session_by_id(id).unwrap().unwrap(),
            )
        };
        let n = collect_host(&store, &fake, "vps", &BTreeMap::new(), 2_000)
            .await
            .unwrap();
        let after = {
            let s = store.lock().unwrap();
            (
                s.conn_for_test().total_changes(),
                s.get_session_by_id(id).unwrap().unwrap(),
            )
        };
        assert_eq!(n, 0, "no session's totals grew");
        assert_eq!(
            before.0, after.0,
            "a no-growth pass writes nothing at all (no UPDATE, no usage_daily row)"
        );
        assert!(
            before.1.eq_ignoring_row_version(&after.1),
            "the row itself is untouched: {:?} -> {:?}",
            before.1,
            after.1
        );
    }

    #[tokio::test]
    async fn growth_for_2_of_3_sessions_updates_exactly_those_2_rows() {
        let s = Store::open_in_memory().unwrap();
        s.upsert_host("vps").unwrap();
        let sid = |i: i64| format!("550e8400-e29b-41d4-a716-44665544000{i}");
        let mut ids = Vec::new();
        for i in 0..3 {
            let id = s
                .upsert_session(
                    &format!("dev-{i}"),
                    "vps",
                    None,
                    None,
                    1,
                    1,
                    "running",
                    None,
                )
                .unwrap();
            s.set_claude_session_id(id, &sid(i)).unwrap();
            ids.push(id);
        }
        let store = Mutex::new(s);
        let fake = FakeSsh::new();
        // Sessions 0 and 1 grow; session 2 reports no new bytes.
        let script = format!(
            "F\t{a}\tnew\t0\t100\t{sa}.jsonl\nU\t{a}\tclaude-opus-5\t5\t1\t0\t0\t0\nE\t{a}\t80\tmsg_0\tclaude-opus-5\t5,1,0,0,0\n\
             F\t{b}\tnew\t0\t100\t{sb}.jsonl\nU\t{b}\tclaude-opus-5\t7\t2\t0\t0\t0\nE\t{b}\t90\tmsg_1\tclaude-opus-5\t7,2,0,0,0\n\
             F\t{c}\tnew\t0\t0\t{sc}.jsonl\nE\t{c}\t0\t\t\t\n",
            a = ids[0],
            b = ids[1],
            c = ids[2],
            sa = sid(0),
            sb = sid(1),
            sc = sid(2),
        );
        fake.on(Match::script_contains("tail -c +"), Reply::ok(&script));
        // Count every UPDATE of a sessions row, whatever it sets: since
        // migration 063 a same-value UPDATE no longer moves `row_version`,
        // so that cannot prove a row was never written.
        store
            .lock()
            .unwrap()
            .conn_for_test()
            .execute_batch(
                "CREATE TEMP TABLE session_writes (id INTEGER);
                 CREATE TEMP TRIGGER count_session_writes AFTER UPDATE ON main.sessions
                 BEGIN INSERT INTO session_writes VALUES (NEW.id); END;",
            )
            .unwrap();
        let changed = collect_host(&store, &fake, "vps", &BTreeMap::new(), 5_000)
            .await
            .unwrap();
        assert_eq!(changed, 2, "exactly 2 of 3 sessions' totals grew");
        let s = store.lock().unwrap();
        let row0 = s.get_session_by_id(ids[0]).unwrap().unwrap();
        let row1 = s.get_session_by_id(ids[1]).unwrap().unwrap();
        let row2 = s.get_session_by_id(ids[2]).unwrap().unwrap();
        assert_eq!(row0.usage.usage_input_tokens, 5);
        assert_eq!(row1.usage.usage_input_tokens, 7);
        assert_eq!(row0.usage.usage_updated_at, Some(5_000));
        assert_eq!(row1.usage.usage_updated_at, Some(5_000));
        assert_eq!(row2.usage.usage_input_tokens, 0);
        assert_eq!(row2.usage.usage_updated_at, None, "session 2 never wrote");
        assert_eq!(s.list_usage_cursors("vps").unwrap().len(), 3);
        // Exactly 2 rows updated means the third is never written at all —
        // not even a no-op UPDATE that sets the same values back.
        let row2_writes: i64 = s
            .conn_for_test()
            .query_row(
                "SELECT COUNT(*) FROM temp.session_writes WHERE id = ?1",
                [ids[2]],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            row2_writes, 0,
            "session 2's row must not be written at all, not even a no-op UPDATE"
        );
    }

    /// One real pass over `local`: the store hands out the cursors and the
    /// real script reads the real files.
    #[cfg(unix)]
    async fn collect_local(store: &Mutex<Store>, now: i64) -> usize {
        let fake = FakeSsh::new();
        collect_host(store, &fake, "local", &BTreeMap::new(), now)
            .await
            .unwrap()
    }

    #[cfg(unix)]
    fn usage_of(store: &Mutex<Store>, id: i64) -> crate::store::SessionUsage {
        store
            .lock()
            .unwrap()
            .get_session_by_id(id)
            .unwrap()
            .unwrap()
            .usage
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_inherited_cursor_counts_only_lines_appended_after_a_move() {
        // move_session keeps the Claude id and copies a whole-line prefix of
        // the source transcript to the target; the target's cursor starts
        // where the source's stood, so the copied history is not recounted.
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let src_file = root
            .join("a/.claude/projects/-p")
            .join(format!("{SID}.jsonl"));
        let dst_file = root
            .join("b/.claude/projects/-p")
            .join(format!("{SID}.jsonl"));
        std::fs::create_dir_all(src_file.parent().unwrap()).unwrap();
        std::fs::create_dir_all(dst_file.parent().unwrap()).unwrap();
        append(
            &src_file,
            &format!(
                "{}\n{}\n",
                assistant("msg_1", "claude-opus-5", 100, 10, 0, 0, "a"),
                assistant("msg_2", "claude-opus-5", 200, 20, 0, 0, "b")
            ),
        );

        let s = Store::open_in_memory().unwrap();
        s.upsert_host("local").unwrap();
        let source = s
            .upsert_session("src", "local", None, None, 1, 1, "running", None)
            .unwrap();
        s.set_claude_session_id(source, SID).unwrap();
        s.set_transcript_path_by_claude_id(SID, &src_file.to_string_lossy())
            .unwrap();
        let store = Mutex::new(s);
        collect_local(&store, 10).await;
        assert_eq!(usage_of(&store, source).usage_input_tokens, 300);

        // The move: copy the prefix, create the target with the same Claude
        // id, inherit the cursor, carry the lifetime totals, kill the source.
        std::fs::copy(&src_file, &dst_file).unwrap();
        let copied = std::fs::metadata(&dst_file).unwrap().len() as i64;
        let target = {
            let s = store.lock().unwrap();
            let target = s
                .upsert_session("dst", "local", None, None, 1, 1, "running", None)
                .unwrap();
            s.set_claude_session_id(target, SID).unwrap();
            assert!(s.inherit_usage_cursor(target, source, copied).unwrap());
            s.carry_usage_totals(target, source).unwrap();
            s.delete_session(source).unwrap();
            s.set_transcript_path_by_claude_id(SID, &dst_file.to_string_lossy())
                .unwrap();
            target
        };
        collect_local(&store, 20).await;
        assert_eq!(
            usage_of(&store, target).usage_input_tokens,
            300,
            "carried totals only; the copied history is not recounted"
        );

        // A line appended after the move counts.
        append(
            &dst_file,
            &format!("{}\n", assistant("msg_3", "claude-opus-5", 7, 1, 0, 0, "c")),
        );
        collect_local(&store, 30).await;
        let u = usage_of(&store, target);
        assert_eq!(u.usage_input_tokens, 307);
        assert_eq!(u.usage_output_tokens, 31);
        // The daily roll-up saw each token once.
        let days = store
            .lock()
            .unwrap()
            .usage_daily_since(0, Some("local"))
            .unwrap();
        let daily_in: i64 = days.iter().map(|(_, _, _, t)| t.input_tokens).sum();
        assert_eq!(daily_in, 307);
    }

    #[test]
    fn report_filters_by_host_and_window_and_sorts_by_cost() {
        let s = Store::open_in_memory().unwrap();
        let mut ids = Vec::new();
        for (name, host) in [("a", "alpha"), ("b", "beta"), ("c", "alpha")] {
            s.upsert_host(host).unwrap();
            ids.push(
                s.upsert_session(name, host, None, None, 1, 1, "running", None)
                    .unwrap(),
            );
        }
        let now = 20_707 * SECS_PER_DAY + 3_600;
        let apply = |id: i64, host: &str, cost: i64, at: i64| {
            s.apply_usage(
                id,
                host,
                &UsageDelta {
                    reset: false,
                    totals: UsageTotals {
                        input_tokens: 10,
                        cost_micros: cost,
                        ..Default::default()
                    },
                    model: Some("claude-opus-5".into()),
                    offset: 1,
                    source: "x.jsonl".into(),
                    last_msg_id: None,
                    last_msg_usage: None,
                    now: at,
                    by_day: Vec::new(),
                    backfill_until: None,
                },
            )
            .unwrap();
        };
        apply(ids[0], "alpha", 100, now - 10);
        apply(ids[1], "beta", 300, now - 2 * SECS_PER_DAY);
        apply(ids[2], "alpha", 200, now - 20);

        let all = report(&s, None, None, now).unwrap();
        assert_eq!(all.note, ESTIMATE_NOTE);
        assert_eq!(
            all.sessions
                .iter()
                .map(|r| r.session_id)
                .collect::<Vec<_>>(),
            vec![ids[1], ids[2], ids[0]]
        );
        assert_eq!(all.total.cost_micros, 600);
        assert_eq!(all.by_host["alpha"].cost_micros, 300);
        assert_eq!(all.by_day.len(), 2);
        assert_eq!(all.by_day[1].day, "2026-09-11");
        assert_eq!(all.by_day[1].totals.cost_micros, 300);

        let alpha = report(&s, Some("alpha"), None, now).unwrap();
        assert_eq!(alpha.sessions.len(), 2);
        assert!(!alpha.by_host.contains_key("beta"));
        assert_eq!(alpha.by_day.len(), 1);

        let recent = report(&s, None, Some(3_600), now).unwrap();
        assert_eq!(recent.sessions.len(), 2, "beta's usage is two days old");
        assert_eq!(recent.by_day.len(), 1);
        assert_eq!(recent.since, Some(now - 3_600));

        assert_eq!(recent_days(&s, now, HEALTH_DAYS, None).len(), 2);
        assert_eq!(recent_days(&s, now, HEALTH_DAYS, Some("beta")).len(), 1);
    }

    /// perf-logs §6a: the reader summed a chunk into one bucket, so a first
    /// read booked a transcript's whole history on the collection day.
    #[cfg(unix)]
    #[test]
    fn awk_splits_usage_by_the_lines_utc_day() {
        let fx = fixture();
        let head = format!(
            "{}\n{}\n{}\n",
            assistant_at(
                "msg_1",
                "claude-opus-5",
                "2026-09-18T23:59:59.000Z",
                10,
                1,
                0,
                0,
                "a"
            ),
            assistant_at(
                "msg_2",
                "claude-opus-5",
                "2026-09-19T00:00:01.000Z",
                20,
                2,
                0,
                0,
                "b"
            ),
            assistant_at(
                "msg_3",
                "claude-sonnet-5",
                "2026-09-19T08:00:00.000Z",
                5,
                5,
                0,
                0,
                "c"
            ),
        );
        append(&fx.file, &head);
        let r = read(run(
            &fx.home,
            &cursor(Some(&fx.file), 0, None, None),
            MAX_CHUNK_BYTES,
        ));
        let by_day: Vec<(String, String, i64)> = r
            .by_day
            .iter()
            .map(|d| {
                (
                    d.day.clone().unwrap(),
                    d.model.clone().unwrap(),
                    d.totals.input_tokens,
                )
            })
            .collect();
        assert_eq!(
            by_day,
            vec![
                ("2026-09-18".into(), "claude-opus-5".into(), 10),
                ("2026-09-19".into(), "claude-opus-5".into(), 20),
                ("2026-09-19".into(), "claude-sonnet-5".into(), 5),
            ]
        );
        assert_eq!(
            model_totals(&r, "claude-opus-5"),
            tokens(30, 3, 0, 0),
            "the per-model totals are unchanged"
        );
    }

    /// perf-logs §6b: `by_host` (live session rows over their lifetime) and
    /// `by_day` (the durable roll-up) are different populations; the report
    /// says which is which instead of presenting them as one.
    #[test]
    fn the_report_names_what_each_population_counts() {
        let s = Store::open_in_memory().unwrap();
        let v = serde_json::to_value(report(&s, None, None, 1_000_000).unwrap()).unwrap();
        assert_eq!(v["by_host_population"], "live_rows");
        assert_eq!(v["by_day_population"], "durable");
    }

    #[test]
    fn day_number_inverts_day_string() {
        for n in [0, 19_000, 20_714, 20_716, 25_000] {
            assert_eq!(day_number(&day_string(n)), Some(n), "day {n}");
        }
        assert_eq!(day_number("2026-09-18"), Some(20_714));
        assert_eq!(day_number("?"), None);
        assert_eq!(day_number("2026-13-01"), None);
    }

    #[test]
    fn plan_delta_attributes_by_transcript_day_and_flags_history_on_a_fresh_cursor() {
        let opus = |day: &str, i: i64| DayModelUsage {
            day: Some(day.into()),
            model: Some("claude-opus-5".into()),
            totals: tokens(i, 0, 0, 0),
            cache_write_5m_tokens: 0,
        };
        let read = FileRead {
            mode: ReadMode::New,
            start: 0,
            chunk: 100,
            source: "x.jsonl".into(),
            size: None,
            by_model: vec![ModelUsage {
                model: Some("claude-opus-5".into()),
                totals: tokens(3, 0, 0, 0),
                cache_write_5m_tokens: 0,
            }],
            by_day: vec![opus("2026-09-18", 2), opus("2026-09-21", 1)],
            consumed: 100,
            last_msg_id: None,
            last_model: None,
            last_msg_usage: None,
        };
        let now = day_number("2026-09-21").unwrap() * SECS_PER_DAY + 3_600;
        let d = plan_delta(
            &read,
            &BTreeMap::new(),
            MAX_CHUNK_BYTES,
            now,
            BackfillRule::default(),
        );
        assert_eq!(
            d.by_day
                .iter()
                .map(|x| (x.day, x.backfill, x.totals.input_tokens, x.totals.cost_micros))
                .collect::<Vec<_>>(),
            vec![
                (day_number("2026-09-18").unwrap(), true, 2, 10),
                (day_number("2026-09-21").unwrap(), false, 1, 5),
            ],
            "history before the collection day on a fresh cursor is backfill; today's slice is live"
        );
        let mut cont = read.clone();
        cont.mode = ReadMode::Cont;
        cont.start = 50;
        let d = plan_delta(
            &cont,
            &BTreeMap::new(),
            MAX_CHUNK_BYTES,
            now,
            BackfillRule::default(),
        );
        assert!(
            d.by_day.iter().all(|x| !x.backfill),
            "a continuing cursor is live usage whatever day the line carries"
        );
        let mut undated = read.clone();
        undated.by_day[0].day = None;
        let d = plan_delta(
            &undated,
            &BTreeMap::new(),
            MAX_CHUNK_BYTES,
            now,
            BackfillRule::default(),
        );
        assert_eq!(
            d.by_day[0].day,
            now.div_euclid(SECS_PER_DAY),
            "a line without a timestamp books to today"
        );
    }

    /// A first read of a transcript larger than one pass's cap takes several
    /// passes; only the first is a `new` read. The size that read saw is
    /// kept as the cursor's backfill mark, so every later chunk below it is
    /// history too, and only bytes written after it are live.
    #[cfg(unix)]
    #[test]
    fn a_multi_chunk_first_read_books_every_chunk_as_backfill() {
        let fx = fixture();
        let old: String = (0..6)
            .map(|n| {
                assistant_at(
                    &format!("msg_{n}"),
                    "claude-opus-5",
                    "2026-09-10T12:00:00.000Z",
                    10,
                    1,
                    0,
                    0,
                    "x",
                ) + "\n"
            })
            .collect();
        append(&fx.file, &old);
        let size = old.len() as i64;
        // Two lines and a bit per pass: the history takes three passes.
        let cap = (old.lines().next().unwrap().len() as i64 + 1) * 2 + 10;
        let now = day_number("2026-09-20").unwrap() * SECS_PER_DAY + 3_600;
        let mut c = cursor(Some(&fx.file), 0, None, None);
        let (mut passes, mut counted) = (0, 0);
        while c.offset_bytes < size {
            let r = read(run(&fx.home, &c, cap));
            let rule = BackfillRule {
                until: c.backfill_until,
                grace_secs: 600,
            };
            let d = plan_delta(&r, &BTreeMap::new(), cap, now, rule);
            assert!(
                d.by_day.iter().all(|x| x.backfill),
                "pass {passes} ({:?}) booked history as live: {:?}",
                r.mode,
                d.by_day
            );
            counted += d.by_day.iter().map(|x| x.totals.input_tokens).sum::<i64>();
            c = advance(&c, &r, cap);
            passes += 1;
            assert_eq!(c.backfill_until, size, "the mark is the first read's size");
        }
        assert!(passes >= 3, "the fixture needs several chunks ({passes})");
        assert_eq!(counted, 60);
        // Spend written after the first read is live, even an old-dated line.
        append(
            &fx.file,
            &(assistant_at(
                "msg_new",
                "claude-opus-5",
                "2026-09-18T12:00:00.000Z",
                4,
                1,
                0,
                0,
                "y",
            ) + "\n"),
        );
        let r = read(run(&fx.home, &c, cap));
        assert_eq!(r.mode, ReadMode::Cont);
        let rule = BackfillRule {
            until: c.backfill_until,
            grace_secs: 600,
        };
        let d = plan_delta(&r, &BTreeMap::new(), cap, now, rule);
        assert_eq!(d.backfill_until, None, "a cont read keeps the mark");
        assert_eq!(d.by_day.len(), 1);
        assert!(!d.by_day[0].backfill, "past the mark is live");
    }

    /// Midnight UTC: a session that started before midnight and is first
    /// collected just after it spent yesterday's money on yesterday, live.
    /// Only past the grace does a fresh read's yesterday become history.
    #[test]
    fn yesterday_is_live_within_the_grace_after_midnight() {
        assert_eq!(BackfillRule::grace_for_interval(300), 600);
        assert_eq!(BackfillRule::grace_for_interval(0), 0);
        assert_eq!(
            BackfillRule::grace_for_interval(u64::MAX),
            SECS_PER_DAY,
            "at most a day"
        );
        let today = day_number("2026-09-21").unwrap();
        let slice = |day: i64| DayModelUsage {
            day: Some(day_string(day)),
            model: Some("claude-opus-5".into()),
            totals: tokens(1, 0, 0, 0),
            cache_write_5m_tokens: 0,
        };
        let read = FileRead {
            mode: ReadMode::New,
            start: 0,
            chunk: 100,
            source: "x.jsonl".into(),
            size: Some(100),
            by_model: Vec::new(),
            by_day: vec![slice(today - 2), slice(today - 1), slice(today)],
            consumed: 100,
            last_msg_id: None,
            last_model: None,
            last_msg_usage: None,
        };
        let rule = BackfillRule {
            until: 0,
            grace_secs: 600,
        };
        let flags = |now: i64| -> Vec<(i64, bool)> {
            plan_delta(&read, &BTreeMap::new(), MAX_CHUNK_BYTES, now, rule)
                .by_day
                .iter()
                .map(|x| (x.day, x.backfill))
                .collect()
        };
        let midnight = today * SECS_PER_DAY;
        assert_eq!(
            flags(midnight + 300),
            vec![(today - 2, true), (today - 1, false), (today, false)],
            "five minutes past midnight: yesterday is still live"
        );
        assert_eq!(
            flags(midnight + 3_600),
            vec![(today - 2, true), (today - 1, true), (today, false)],
            "an hour past midnight: yesterday is history"
        );
    }

    /// perf-logs §6a: the day is the entry's own `timestamp`, which Claude
    /// Code writes after `message`; a `tool_use` input inside `message` can
    /// carry a `timestamp` key of its own and must not win.
    #[cfg(unix)]
    #[test]
    fn awk_takes_the_entrys_own_timestamp_not_a_nested_one() {
        let fx = fixture();
        let line = assistant_at(
            "msg_1",
            "claude-opus-5",
            "2026-09-19T08:00:00.000Z",
            10,
            1,
            0,
            0,
            "a",
        )
        .replace(
            r#"{"type":"text","text":"a"}"#,
            r#"{"type":"tool_use","id":"toolu_1","name":"Write","input":{"timestamp":"2020-01-01T00:00:00Z","n":1}}"#,
        );
        assert!(line.find("2020-01-01") < line.find("2026-09-19"));
        append(&fx.file, &(line + "\n"));
        let r = read(run(
            &fx.home,
            &cursor(Some(&fx.file), 0, None, None),
            MAX_CHUNK_BYTES,
        ));
        assert_eq!(r.by_day.len(), 1);
        assert_eq!(r.by_day[0].day.as_deref(), Some("2026-09-19"));
        assert_eq!(r.by_day[0].totals.input_tokens, 10);
    }

    /// The entry's own `timestamp` wins over a nested one AFTER it too
    /// (a later top-level object carrying its own key), and over one on
    /// each side at once: the day is the depth-1 key, not the last match.
    #[cfg(unix)]
    #[test]
    fn awk_takes_the_entrys_own_timestamp_before_a_nested_one() {
        let fx = fixture();
        let line = assistant_at(
            "msg_1",
            "claude-opus-5",
            "2026-09-19T08:00:00.000Z",
            10,
            1,
            0,
            0,
            "a",
        )
        .replace(
            r#"{"type":"text","text":"a"}"#,
            r#"{"type":"tool_use","id":"toolu_1","name":"Write","input":{"timestamp":"2020-01-01T00:00:00Z","s":"x\"}{\\"}}"#,
        );
        let line = format!(
            r#"{},"toolUseResult":{{"timestamp":"2021-02-02T00:00:00Z"}}}}"#,
            line.strip_suffix('}').unwrap()
        );
        assert!(line.find("2026-09-19") < line.find("2021-02-02"));
        assert!(line.find("2020-01-01") < line.find("2026-09-19"));
        serde_json::from_str::<serde_json::Value>(&line).expect("the fixture is JSON");
        append(&fx.file, &(line + "\n"));
        let r = read(run(
            &fx.home,
            &cursor(Some(&fx.file), 0, None, None),
            MAX_CHUNK_BYTES,
        ));
        assert_eq!(r.by_day.len(), 1);
        assert_eq!(r.by_day[0].day.as_deref(), Some("2026-09-19"));
        assert_eq!(r.by_day[0].totals.input_tokens, 10);
    }

    /// perf-logs §5: a failed collection was DEBUG, invisible with the
    /// default filter. One WARN per host per pass names the host and code.
    #[tokio::test]
    async fn a_failed_collection_is_a_warn_line_naming_the_host() {
        let (store, _id, _path) = store_with_session("vps");
        // `upsert_host` leaves a host unreachable, and `collect_all` only
        // visits reachable ones (`collection_hosts`).
        store
            .lock()
            .unwrap()
            .update_host_probe("vps", true, None, None, 1)
            .unwrap();
        let fake = FakeSsh::new();
        fake.on(
            Match::script_contains("tail -c +"),
            Reply::fail(1, "ssh: connect to host vps port 22: Connection refused"),
        );
        let log = crate::logging::capture::start();
        assert_eq!(collect_all(&store, &fake, 1_000).await, 0);
        let text = log.text();
        assert!(text.contains("WARN"), "{text}");
        assert!(
            text.contains("usage collection failed") && text.contains("host=vps"),
            "{text}"
        );
        assert!(text.contains("E_SHELL"), "{text}");
        // Every host it visited failed: the pass is a failure for health.
        let (_, outcome) = collect_pass(&store, &fake, 1_000).await;
        let why = outcome.unwrap_err();
        assert!(why.contains("vps: E_SHELL"), "{why}");
    }

    /// Review R5: a pass whose every host failed moved no spend, so it
    /// reports a failure; some hosts failing, or none visited, does not.
    #[test]
    fn a_pass_fails_only_when_every_host_it_visited_failed() {
        assert_eq!(pass_outcome(0, &[]), Ok(()));
        assert_eq!(pass_outcome(2, &["a: E_SSH".into()]), Ok(()));
        let why = pass_outcome(2, &["a: E_SSH".into(), "b: E_SHELL".into()]).unwrap_err();
        assert!(why.contains("a: E_SSH; b: E_SHELL"), "{why}");
        assert!(why.contains("not moving"), "{why}");
    }
}

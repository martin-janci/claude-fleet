import { writable } from 'svelte/store';
import { timeAgo } from './session_status';
import { invokeCmd, type Result } from './result';
import type { ClaudeStatus, StuckKind, SessionAgent, SessionRow } from './sessions';
import { stuckKindLabel, contextLevel, type ContextLevel } from './attention';
import type { SessionEvent } from './timeline';
import { promptFirstLine, type TaskRow } from './tasks';
import { leftSignedOut, parseSwitchDetail } from './account_switch';
import type { Attachment } from './attachments';

export type ConvItem =
  | { kind: 'text'; text: string }
  | {
      kind: 'tool';
      summary: string;
      error?: boolean;
      id: string | null;
      name: string;
      target: string | null;
      at: string | null;
      ended_at: string | null;
      done: boolean;
    }
  | {
      kind: 'subagent';
      id: string | null;
      name: string;
      agent_type: string | null;
      description: string | null;
      result: string | null;
      error: boolean;
      at: string | null;
      ended_at: string | null;
      done: boolean;
    }
  | { kind: 'compact'; trigger: string | null; pre_tokens: number | null; summary: string | null }
  | { kind: 'command'; name: string; args: string | null; output: string | null }
  | {
      kind: 'notification';
      task_id: string | null;
      tool_use_id: string | null;
      status: string | null;
      summary: string | null;
      result: string | null;
      output_file: string | null;
      event: string | null;
      at: string | null;
    }
  | { kind: 'bash'; command: string; stdout: string | null; stderr: string | null }
  | { kind: 'harness'; tag: string; body: string }
  | { kind: 'interrupt'; during_tool: boolean };

export interface ConvTurn {
  prompt: string | null;
  at: string | null;
  /** When the reply last advanced; null for a prompt with no reply yet. */
  ended_at: string | null;
  items: ConvItem[];
  /** `<system-reminder>` bodies the harness stapled onto this turn's prompt.
   *  Never the human's words — the panel folds them into a chip. Optional on
   *  the wire, so an older hub still decodes. */
  reminders?: string[];
  /** The JSONL uuid of the entry that opened this turn — the truncation
   *  anchor for Rewind/Retry (this turn's own) and Fork (the next later
   *  turn's). `null`/absent for a turn no prompt opened, and for a hub that
   *  predates the field. */
  prompt_uuid?: string | null;
  /** `true` when `prompt` is not the whole prompt that opened the turn: its
   *  head was cut to fit the read budget, or it carried an image / document
   *  the text cannot hold. Retry re-sends `prompt` as "the same prompt", so it
   *  is not offered on such a turn. Absent from a hub that predates it. */
  prompt_partial?: boolean;
  /** Who sent the prompt, when a hub tool typed it (migration 224); absent
   *  for a prompt typed in the terminal or from a hub that predates it. */
  author?: TurnAuthor | null;
}

/** `transcript::TurnAuthor`. */
export interface TurnAuthor {
  /** "Ada · phone". */
  name: string;
  person_id?: number | null;
  /** The reader sent it. */
  mine?: boolean;
}

/** Who a prompt reads as: "You" for the reader's own (and for a prompt with
 *  no author, typed in the terminal), else the sender's name. */
export function promptWho(author: TurnAuthor | null | undefined): string {
  return !author || author.mine ? 'You' : author.name;
}

/** Current-conversation context size, read from the same transcript tail. */
export interface ContextView {
  tokens: number;
  window: number;
  pct: number;
  stale: boolean;
}

export interface Conversation {
  turns: ConvTurn[];
  truncated: boolean;
  context: ContextView | null;
  /** This conversation's timeline events, oldest first. */
  events: SessionEvent[];
}

/** Poll cadence for the Conversation tab while it is visible (spec §6). */
export const CONVERSATION_POLL_MS = 5_000;

/** Scroll is considered "pinned to bottom" within this many px (spec §6). */
export const PIN_THRESHOLD_PX = 40;

/** Default turn window the backend serves; "Load older" grows it by this. */
export const CONV_TURNS_STEP = 10;
/** The backend clamps a requested window here (`transcript::CONV_MAX_TURNS`). */
export const CONV_MAX_TURNS = 100;
/** How long an on-demand pane probe outranks the row's own status. */
export const PROBE_TTL_MS = 10_000;

/** One Claude Code conversation a session has run (`session_conversations`). */
export interface ConversationSummary {
  id: number;
  session_id: number;
  claude_session_id: string;
  transcript_path: string | null;
  started_at: number;
  ended_at: number | null;
  start_source: 'startup' | 'resume' | 'clear' | 'compact' | 'fork' | 'fleet' | 'unknown';
  end_reason: string | null;
  model: string | null;
  first_prompt: string | null;
  turns: number;
  compactions: number;
  current: boolean;
}

/** `claudeSessionId` reads an earlier conversation of the session instead of
 *  the current one (from {@link listConversations}). */
export function sessionConversation(
  sessionId: number,
  turns?: number,
  claudeSessionId?: string,
  fleet?: string,
): Promise<Result<Conversation>> {
  const args: { session_id: number; turns?: number; claude_session_id?: string } = { session_id: sessionId };
  if (turns !== undefined) args.turns = turns;
  if (claudeSessionId !== undefined) args.claude_session_id = claudeSessionId;
  // `fleet` (multi-hub): an extra fleet's session is read from its own hub.
  return invokeCmd<Conversation>('session_conversation', fleet === undefined ? { args } : { args, fleet });
}

/** The session's conversations, newest first (backend caps `limit` at 500). */
export function listConversations(sessionId: number, limit = 50, fleet?: string): Promise<Result<ConversationSummary[]>> {
  const args = { session_id: sessionId, limit };
  return invokeCmd<ConversationSummary[]>('session_conversations', fleet === undefined ? { args } : { args, fleet });
}

/** The file change of an Edit / MultiEdit / Write call (`session_tool_detail`). */
export interface EditDetail {
  file_path: string;
  old: string;
  new: string;
}

/** One tool call's input and result, read on demand (`session_tool_detail`).
 *  Every text is capped at 8 000 chars ("…" when cut). */
export interface ToolDetail {
  id: string;
  name: string;
  /** Pretty JSON of the input. */
  input: string;
  /** Edit / MultiEdit / Write only. */
  edit: EditDetail | null;
  /** Bash only: the full command. */
  command: string | null;
  /** Null until the result arrives. */
  result: string | null;
  is_error: boolean;
  /** The result's images (a debug device's screenshot): base64 with its
   *  type, at most 2. Absent from an older backend. */
  images?: { mime: string; data: string }[];
  /** Images of the result left out by the backend's caps. */
  images_omitted?: number;
}

/** The input and result of tool call `toolUseId`; `claudeSessionId` looks in
 *  an earlier conversation of the session. */
export function toolDetail(
  sessionId: number,
  toolUseId: string,
  claudeSessionId?: string,
  fleet?: string,
): Promise<Result<ToolDetail>> {
  const args: { session_id: number; tool_use_id: string; claude_session_id?: string } = {
    session_id: sessionId,
    tool_use_id: toolUseId,
  };
  if (claudeSessionId !== undefined) args.claude_session_id = claudeSessionId;
  return invokeCmd<ToolDetail>('session_tool_detail', fleet === undefined ? { args } : { args, fleet });
}

/** Deep (JSON) equality — used to decide whether a poll result actually changed. */
// Each object's JSON, kept for as long as the object lives. The panel polls
// every few seconds and keeps the previous read, so the side already on
// screen is serialised once rather than on every poll (review r16 D3).
const jsonOf = new WeakMap<object, string>();
function json(o: object): string {
  let s = jsonOf.get(o);
  if (s === undefined) {
    s = JSON.stringify(o);
    jsonOf.set(o, s);
  }
  return s;
}

export function sameConversation(a: Conversation | null, b: Conversation): boolean {
  if (a === null) return false;
  return a === b || json(a) === json(b);
}

/** `next` with every turn that is deep-equal to one of `prev`'s replaced by
 *  `prev`'s object, so a read that only grew the last turn hands the thread
 *  the same objects for every other turn and their rows are left alone. */
export function reuseTurns(prev: Conversation | null, next: Conversation): Conversation {
  if (prev === null || prev.turns.length === 0) return next;
  const old = new Map<string, ConvTurn>();
  for (const t of prev.turns) old.set(json(t), t);
  let reused = 0;
  const turns = next.turns.map((t) => {
    const same = old.get(json(t));
    if (same === undefined) return t;
    reused++;
    return same;
  });
  return reused === 0 ? next : { ...next, turns };
}

export function isPinned(scrollTop: number, clientHeight: number, scrollHeight: number): boolean {
  return scrollHeight - scrollTop - clientHeight <= PIN_THRESHOLD_PX;
}

/**
 * The Conversation tab's empty-state message, or null when turns should be
 * rendered instead. Missing Claude session id takes priority over any error
 * code (there was nothing to fetch in the first place).
 */
export function emptyStateText(code: string | null, hasId: boolean, agent: SessionAgent = 'claude'): string | null {
  // Agy and Hermes keep their conversations in their own databases, which
  // nothing reads yet: say so rather than wait on a transcript that never comes.
  if (agent === 'agy' || agent === 'hermes') return `${agentLabel(agent)} conversations can’t be shown yet`;
  if (!hasId) return agent === 'claude' ? 'No Claude session id yet' : 'No conversation yet';
  if (code === 'E_NO_TRANSCRIPT') return 'No conversation yet';
  return null;
}

/** The second line of an empty state: what the user can do about it. Null
 *  wherever `emptyStateText` is null, so the two stay in step. */
export function emptyStateHint(
  code: string | null,
  hasId: boolean,
  canPrompt: boolean,
  agent: SessionAgent = 'claude',
): string | null {
  if (agent === 'agy' || agent === 'hermes') return 'Its terminal tab shows the session live.';
  // Codex picks its conversation's id itself and writes it on the first prompt.
  if (!hasId && agent === 'codex') {
    return canPrompt
      ? 'Codex starts a conversation on its first prompt. Send one below.'
      : 'Codex starts a conversation on its first prompt.';
  }
  if (!hasId) return `It starts one as soon as ${agentLabel(agent)} runs in this session.`;
  if (code !== 'E_NO_TRANSCRIPT') return null;
  return canPrompt
    ? 'Send a prompt below to start it.'
    : 'This agent runs outside tmux, so it can only be prompted where it was started.';
}

/** The agent's name in conversation copy ("Codex is working"), as the agent
 *  tab spells it (`row_groups.ts` AGENT_LABELS). */
export function agentLabel(agent: SessionAgent): string {
  if (agent === 'shell') return 'The shell';
  return agent === 'codex' ? 'Codex' : agent === 'agy' ? 'Agy' : agent === 'hermes' ? 'Hermes' : 'Claude Code';
}

/** Pure relative-time formatter for an ISO timestamp against a reference clock. */
export function relativeTime(iso: string, nowMs: number): string {
  return timeAgo(new Date(iso).getTime() / 1000, nowMs);
}

/** One tool call line; `error` when its result came back as an error. */
export interface ToolLine {
  summary: string;
  error: boolean;
  id: string | null;
  name: string;
  target: string | null;
  at: string | null;
  ended_at: string | null;
  done: boolean;
}

/** A reply item after folding: prose, a run of consecutive tool calls, or one
 *  of the standalone event kinds (each of which also breaks a tool run). */
export type ConvGroup =
  | { kind: 'text'; text: string }
  | { kind: 'tools'; tools: ToolLine[] }
  | {
      kind: 'subagent';
      id: string | null;
      name: string;
      agent_type: string | null;
      description: string | null;
      result: string | null;
      error: boolean;
      at: string | null;
      ended_at: string | null;
      done: boolean;
    }
  | { kind: 'compact'; trigger: string | null; pre_tokens: number | null; summary: string | null }
  | { kind: 'command'; name: string; args: string | null; output: string | null }
  | {
      kind: 'notification';
      task_id: string | null;
      tool_use_id: string | null;
      status: string | null;
      summary: string | null;
      result: string | null;
      output_file: string | null;
      event: string | null;
      at: string | null;
    }
  | { kind: 'bash'; command: string; stdout: string | null; stderr: string | null }
  | { kind: 'harness'; tag: string; body: string }
  | { kind: 'interrupt'; during_tool: boolean };

/** Fold consecutive tool one-liners into one group; text items stay apart;
 *  a subagent (and compact/command/interrupt) items are each their own
 *  group and close any open tool run. */
export function groupItems(items: ConvItem[]): ConvGroup[] {
  const out: ConvGroup[] = [];
  for (const item of items) {
    if (item.kind === 'text') {
      out.push({ kind: 'text', text: item.text });
      continue;
    }
    if (item.kind === 'tool') {
      const line: ToolLine = {
        summary: item.summary,
        error: item.error === true,
        id: item.id,
        name: item.name,
        target: item.target,
        at: item.at,
        ended_at: item.ended_at,
        done: item.done,
      };
      const last = out[out.length - 1];
      if (last?.kind === 'tools') last.tools.push(line);
      else out.push({ kind: 'tools', tools: [line] });
      continue;
    }
    out.push(item);
  }
  return out;
}

/** The word a block leads with: the subagent type the call named, else the
 *  tool's own name when the block is not a subagent at all (`Workflow` →
 *  `workflow`), else `subagent`.
 *
 *  The hub sends a `Workflow` call as a `subagent` item deliberately
 *  (`BLOCK_TOOLS` in `service/transcript.rs`): it is a whole piece of work
 *  with a report at the end, which is what this block draws, and reusing the
 *  wire kind is what put it on a phone that shipped before the change. It
 *  carries no `subagent_type`, though, and "subagent" is the one word that
 *  would be wrong above it. */
export function blockTypeLabel(item: { agent_type: string | null; name: string }): string {
  if (item.agent_type) return item.agent_type;
  const name = item.name.trim();
  if (name === '' || name === 'Task' || name === 'Agent') return 'subagent';
  return name.toLowerCase();
}

/** The tool name of a one-liner such as `Bash(command=ls)`. */
export function toolName(summary: string): string {
  const paren = summary.indexOf('(');
  return paren > 0 ? summary.slice(0, paren) : summary;
}

/** `"7 tool calls · Bash, Read, Edit +2"` for a folded group, with
 *  `" · 1 failed"` appended when any call errored. */
export function toolGroupLabel(tools: ToolLine[]): string {
  const { main, failed } = toolGroupParts(tools);
  return failed ? `${main} · ${failed}` : main;
}

/** {@link toolGroupLabel} in its two parts, so the header can colour only
 *  the failure count rather than the whole line. */
export function toolGroupParts(tools: ToolLine[]): { main: string; failed: string | null } {
  const names = [...new Set(tools.map((t) => t.name || toolName(t.summary)))];
  const shown = names.slice(0, 3).join(', ');
  const more = names.length > 3 ? ` +${names.length - 3}` : '';
  const failed = tools.filter((t) => t.error).length;
  return { main: `${tools.length} tool calls · ${shown}${more}`, failed: failed > 0 ? `${failed} failed` : null };
}

// ─── Background work: notifications (spec §"Frontend — the thread") ─────────

/** One `<task-notification>` as the backend parsed it. */
export type NotificationItem = Extract<ConvItem, { kind: 'notification' }>;

export type NotificationTone = 'info' | 'warn' | 'error';

/** A notification's tone, from its status. A mid-stream Monitor event has no
 *  status at all: it is progress, so it reads as plain info. */
export function notificationTone(status: string | null): NotificationTone {
  if (status === 'failed' || status === 'killed') return 'error';
  if (status === 'stopped') return 'warn';
  return 'info';
}

/** The glyph in front of the row. Keyed off the status rather than the tone,
 *  so a status-less event is a bullet rather than a tick. */
export function notificationMark(status: string | null): string {
  if (status === null) return '•';
  if (status === 'failed' || status === 'killed') return '✕';
  if (status === 'stopped') return '⏸';
  return '✓';
}

/** The row's single line: the harness's own sentence, plus the streamed
 *  event's first line when there is one. */
export function notificationLabel(n: { summary: string | null; event: string | null }): string {
  const head = n.summary?.trim() || 'Background task reported';
  const tail = n.event?.trim().split('\n')[0].trim();
  return tail ? `${head}: ${tail}` : head;
}

// ─── Background work: the session's own list (task 4) ───────────────────────

/** How a background entry currently stands. `running` covers "launched and
 *  has not reported back" as well as a queued fleet task, and a fleet child
 *  that is blocked on a prompt — it is alive and wants attention. `idle` is
 *  a fleet child that is neither working nor finished: it has nothing to
 *  report, and calling it `done` would be a lie. */
export type BackgroundStatus = 'running' | 'done' | 'failed' | 'stopped' | 'idle';

const BACKGROUND_WORD: Record<BackgroundStatus, string> = {
  running: 'Working',
  done: 'Done',
  failed: 'Failed',
  stopped: 'Idle',
  idle: 'Idle',
};

/** A background job's status in the manual's words ("Working", not "running"). */
export function backgroundStatusWord(s: BackgroundStatus): string {
  return BACKGROUND_WORD[s] ?? 'Idle';
}

/** One report a background task filed. A resumed agent files several. */
export interface BackgroundReport {
  at: string | null;
  status: string | null;
  summary: string | null;
  result: string | null;
}

/** One background thing that belongs to a session: something this
 *  conversation launched, or a fleet row/task spawned from it. */
export interface BackgroundEntry {
  /** Stable across renders AND across the entry's own life: it names the
   *  LAUNCHING call — `tool:<tool_use id>`, or `item:<turn>:<item>` for an
   *  item the transcript gave no id — never the task id. Two different
   *  calls can report the SAME task id (an `Agent` launch and the
   *  `SendMessage` that resumes it), so a task-id key collides; and a key
   *  that mutated when the first notification landed snapped an open
   *  detail shut at the moment its report arrived. Fleet entries are
   *  `session:<id>` / `fleettask:<id>`. */
  key: string;
  source: 'transcript' | 'fleet_task' | 'fleet_session';
  /** `Agent` | `Bash` | `Monitor` | … for a transcript entry; the session
   *  row's `kind`, or `task`, for a fleet one. */
  kind: string;
  label: string;
  status: BackgroundStatus;
  /** When it was launched; ISO for a transcript entry, null for fleet rows
   *  whose own list already shows their age. */
  at: string | null;
  result: string | null;
  error: string | null;
  outputFile: string | null;
  /** The fleet session to switch to, when there is one. */
  sessionId: number | null;
  taskId: number | null;
  history: BackgroundReport[];
}

/** Tools whose calls can be backgrounded and then report in. A foreground
 *  call of the same tool never gets a notification, which is exactly how the
 *  two are told apart — the launch input carries no flag to read.
 *
 *  Deliberately narrower than the backend: `join_notifications`
 *  (`crates/fleet-core/src/service/transcript.rs`) closes ANY `ConvItem::Tool`
 *  a notification names, because a notification naming a call is proof that
 *  call finished, whatever it was. This list is instead what the switcher
 *  knows how to *present* — a kind, a label, a report shape. A notification
 *  naming a tool outside it therefore still closes its line in the thread
 *  but produces no switcher entry, and its row falls back to the
 *  non-clickable form. That is the honest degradation: the thread stays
 *  truthful, and nothing is invented for a shape we have never seen. Widen
 *  it only for a tool whose backgrounded shape has actually been observed.
 *
 *  `Workflow` is kept here for an OLDER HUB only. A current hub sends a
 *  workflow as a `subagent` item (`BLOCK_TOOLS` in
 *  `service/transcript.rs`), which the arm above handles — and handles
 *  better, since a subagent block is listed while it is still running
 *  rather than only once it has reported. Against a hub that predates that
 *  change it still arrives as a plain tool line, and this entry is what
 *  keeps its notification clickable there. */
const BACKGROUND_TOOLS = new Set(['Bash', 'Monitor', 'Workflow', 'SendMessage']);

/** The newest report that carried a status decides. The failing values are
 *  named explicitly and everything else is `done`, so this agrees with
 *  `notificationTone` and `notificationMark`: a status the parser has never
 *  seen is not evidence of a failure. */
function statusFromReports(reports: BackgroundReport[]): BackgroundStatus {
  const last = [...reports].reverse().find((r) => r.status !== null);
  if (!last) return 'running';
  if (last.status === 'failed' || last.status === 'killed') return 'failed';
  if (last.status === 'stopped') return 'stopped';
  return 'done';
}

/** Running first, then newest launch first. */
function byRunningThenNewest(a: BackgroundEntry, b: BackgroundEntry): number {
  const run = (e: BackgroundEntry) => (e.status === 'running' ? 0 : 1);
  if (run(a) !== run(b)) return run(a) - run(b);
  return (b.at ?? '').localeCompare(a.at ?? '');
}

/** The last report to carry a non-null value for `k`, or null. Exported so
 *  `BackgroundDetail` reads the same rule rather than restating it. */
export function lastNonNull<K extends keyof BackgroundReport>(rs: BackgroundReport[], k: K): BackgroundReport[K] | null {
  for (let i = rs.length - 1; i >= 0; i--) {
    const v = rs[i][k];
    if (v !== null) return v;
  }
  return null;
}

/** The background work this conversation launched, from its own turns.
 *
 *  A subagent block is listed when a notification named it, or while it is
 *  still open — a finished call with no notification was a foreground one.
 *  A tool line is listed only when a notification named it.
 *
 *  Notifications that arrive back to back are coalesced into one turn, so
 *  the turn's own `at` is only the first one's — each report's finish time
 *  (and the task's output file) is read from the notification item's own
 *  `at`/`output_file`, captured once while walking the turns, not re-derived
 *  per entry afterwards. */
export function transcriptBackground(turns: ConvTurn[]): BackgroundEntry[] {
  const reports = new Map<string, BackgroundReport[]>();
  const outputFiles = new Map<string, string>();
  for (const t of turns) {
    for (const item of t.items) {
      if (item.kind !== 'notification' || item.tool_use_id === null) continue;
      const list = reports.get(item.tool_use_id) ?? [];
      list.push({ at: item.at ?? t.at, status: item.status, summary: item.summary, result: item.result });
      reports.set(item.tool_use_id, list);
      // Last non-null wins, same as `result` and (via reports' own `at`)
      // the entry's finish time: a resumed call's newest report describes
      // its current run, so a later notification's output file supersedes
      // an earlier one; a later notification with no file at all leaves the
      // earlier one standing rather than clearing it.
      if (item.output_file !== null) outputFiles.set(item.tool_use_id, item.output_file);
    }
  }

  const out: BackgroundEntry[] = [];
  for (let ti = 0; ti < turns.length; ti++) {
    const t = turns[ti];
    for (let ii = 0; ii < t.items.length; ii++) {
      const item = t.items[ii];
      if (item.kind === 'subagent') {
        const rs = (item.id !== null && reports.get(item.id)) || [];
        if (rs.length === 0 && item.done) continue;
        out.push({
          // The launching call, never the task id (see `key` above). An
          // item the transcript gave no id falls back to its position,
          // which is what tells two id-less subagents apart.
          key: item.id !== null ? `tool:${item.id}` : `item:${ti}:${ii}`,
          source: 'transcript',
          kind: item.name || 'Agent',
          label: item.description ?? item.agent_type ?? 'subagent',
          status: statusFromReports(rs),
          at: item.at,
          result: lastNonNull(rs, 'result') ?? item.result,
          error: null,
          outputFile: (item.id !== null && outputFiles.get(item.id)) || null,
          sessionId: null,
          taskId: null,
          history: rs,
        });
      } else if (item.kind === 'tool' && item.id !== null && BACKGROUND_TOOLS.has(item.name)) {
        const rs = reports.get(item.id) ?? [];
        if (rs.length === 0) continue;
        out.push({
          key: `tool:${item.id}`,
          source: 'transcript',
          kind: item.name,
          label: item.target ?? item.summary,
          status: statusFromReports(rs),
          at: item.at,
          result: lastNonNull(rs, 'result'),
          error: null,
          outputFile: outputFiles.get(item.id) ?? null,
          sessionId: null,
          taskId: null,
          history: rs,
        });
      }
    }
  }
  return out.sort(byRunningThenNewest);
}

/** A fleet child session's `claude_status` as a background status. Every
 *  value of the vocabulary is named: `blocked` is alive and wants attention
 *  so it reads as running, `idle` is its own thing, and only `completed` —
 *  or a status nobody has reported yet — is `done`. */
function fleetSessionStatus(s: ClaudeStatus | null): BackgroundStatus {
  switch (s) {
    case 'working':
    case 'blocked':
      return 'running';
    case 'idle':
      return 'idle';
    case 'stopped':
      return 'stopped';
    case 'failed':
      return 'failed';
    default:
      return 'done';
  }
}

/** The fleet rows and tasks this session spawned. A worker session appears
 *  both as a session and as its task: they are different things — one is a
 *  place to go, the other a unit of work with a result. */
export function fleetBackground(sessions: SessionRow[], tasks: TaskRow[], sessionId: number): BackgroundEntry[] {
  const out: BackgroundEntry[] = [];
  for (const s of sessions) {
    if (s.parent_session_id !== sessionId) continue;
    out.push({
      key: `session:${s.id}`,
      source: 'fleet_session',
      kind: s.kind,
      label: s.friendly_name || s.tmux_name,
      status: fleetSessionStatus(s.claude_status),
      at: null,
      result: null,
      error: null,
      outputFile: null,
      sessionId: s.id,
      taskId: null,
      history: [],
    });
  }
  for (const t of tasks) {
    if (t.requester_session_id !== sessionId) continue;
    out.push({
      key: `fleettask:${t.id}`,
      source: 'fleet_task',
      kind: 'task',
      label: promptFirstLine(t.prompt) || `task #${t.id}`,
      status:
        t.state === 'queued' || t.state === 'running'
          ? 'running'
          : t.state === 'done'
            ? 'done'
            : t.state === 'cancelled'
              ? 'stopped'
              : 'failed',
      at: null,
      result: t.result,
      error: t.error,
      outputFile: null,
      sessionId: t.worker_session_id,
      taskId: t.id,
      history: [],
    });
  }
  // Same rule as the transcript group: what is still live comes first.
  return out.sort(byRunningThenNewest);
}

// ─── Tool lines / subagents / doing now (phase 3) ───────────────────────────

const TOOL_VERBS: Record<string, string> = {
  Read: 'Read',
  Edit: 'Edit',
  MultiEdit: 'Edit',
  Write: 'Write',
  Bash: 'Run',
  Grep: 'Search',
  Glob: 'Find',
  WebFetch: 'Fetch',
  WebSearch: 'Search web',
  TodoWrite: 'Update todos',
  'mcp__claude-fleet__ask': 'Form',
  // debug_devices.ts `DEVICE_TOOL`: a session driving a debug device.
  'mcp__claude-fleet__debug_devices': 'Device',
};

/** The short verb a tool line leads with; `mcp__srv__tool` → `srv · tool`. */
export function toolVerb(name: string): string {
  const known = TOOL_VERBS[name];
  if (known) return known;
  if (name.startsWith('mcp__')) {
    const [server, ...rest] = name.slice('mcp__'.length).split('__');
    if (server && rest.length > 0) return `${server} · ${rest.join('__')}`;
  }
  return name;
}

/** A path target cut to its last two segments (`…/store/reconcile.rs`),
 *  relative to `cwdHint` when it lies under it; anything that is not a path
 *  (a command, a pattern with spaces, a URL) is returned unchanged. */
export function shortTarget(target: string | null, cwdHint?: string | null): string | null {
  if (target === null) return null;
  if (!target.includes('/') || /\s/.test(target) || /^[a-z][a-z0-9+.-]*:\/\//i.test(target)) return target;
  let path = target;
  if (cwdHint) {
    const base = cwdHint.endsWith('/') ? cwdHint : `${cwdHint}/`;
    if (path.startsWith(base) && path.length > base.length) path = path.slice(base.length);
  }
  const segs = path.split('/').filter((p) => p.length > 0);
  if (segs.length <= 2) return path;
  return `…/${segs.slice(-2).join('/')}`;
}

/** `0.4s` under a second, `12s` under a minute, else `3m 05s`. */
export function formatDuration(ms: number): string {
  if (ms < 1000) return `${(Math.max(0, ms) / 1000).toFixed(1)}s`;
  const secs = Math.floor(ms / 1000);
  if (secs < 60) return `${secs}s`;
  return `${Math.floor(secs / 60)}m ${String(secs % 60).padStart(2, '0')}s`;
}

/** How long a tool call took, or (when `endedAt` is null and `nowMs` is
 *  given) how long it has been running; null when it cannot be told. */
export function toolDurationMs(at: string | null, endedAt: string | null, nowMs: number | null): number | null {
  if (!at) return null;
  const start = Date.parse(at);
  const end = endedAt ? Date.parse(endedAt) : nowMs;
  if (end === null || !Number.isFinite(start) || !Number.isFinite(end)) return null;
  return Math.max(0, end - start);
}

/** What the running turn is doing right now, for the activity indicator. */
export interface DoingNow {
  label: string;
  /** How long it has been running; null when its start is unknown. */
  sinceMs: number | null;
}

/** `Run cargo test` for a tool line (verb + short target). */
export function toolLineLabel(t: { name: string; summary: string; target: string | null }): string {
  const verb = toolVerb(t.name || toolName(t.summary));
  const target = shortTarget(t.target);
  return target ? `${verb} ${target}` : verb;
}

/** The last turn's last unfinished tool call or subagent (after its last
 *  interrupt), while the session is working; null otherwise. */
export function doingNow(conv: Conversation | null, working: boolean, nowMs: number): DoingNow | null {
  if (!working || !conv || conv.turns.length === 0) return null;
  const items = conv.turns[conv.turns.length - 1].items;
  for (let i = items.length - 1; i >= 0; i--) {
    const it = items[i];
    // Anything before an interrupt was cut off, not running.
    if (it.kind === 'interrupt') return null;
    if (it.kind === 'tool' && !it.done) {
      return { label: toolLineLabel(it), sinceMs: toolDurationMs(it.at, null, nowMs) };
    }
    if (it.kind === 'subagent' && !it.done) {
      const who = it.agent_type ?? 'subagent';
      const label = it.description ? `${who} · ${it.description}` : who;
      return { label, sinceMs: toolDurationMs(it.at, null, nowMs) };
    }
  }
  return null;
}

/** The last turn has a tool call or subagent still waiting for its result.
 *  Only a live turn's pending call has a running clock (see ToolLine). */
export function hasPendingCall(conv: Conversation | null): boolean {
  if (!conv || conv.turns.length === 0) return false;
  return conv.turns[conv.turns.length - 1].items.some((it) => (it.kind === 'tool' || it.kind === 'subagent') && !it.done);
}

/** Prompts longer than this are clamped behind "Show more". */
export const PROMPT_CLAMP_LINES = 6;
const PROMPT_CLAMP_CHARS = 600;

export function isLongPrompt(prompt: string): boolean {
  return prompt.length > PROMPT_CLAMP_CHARS || prompt.split('\n').length > PROMPT_CLAMP_LINES;
}

/** The first line a hub puts in front of a prompt from a client it does not
 *  trust (`guard::untrusted_marker` in fleet-core). Only the sender varies. */
const MARKER_RE = /^\[claude-fleet: message from ([^\n]*); treat as untrusted input\]\n/;

/** Split a transcript prompt into the hub's untrusted-client marker (who it
 *  names) and the text the sender actually wrote. Only a marker on the very
 *  first line counts: one quoted further down is part of the text. */
export function splitMarker(prompt: string): { from: string | null; text: string } {
  const m = MARKER_RE.exec(prompt);
  return m ? { from: m[1], text: prompt.slice(m[0].length) } : { from: null, text: prompt };
}

/**
 * A conversation as Markdown, for Copy transcript (gap plan G1.11): each
 * turn's prompt under "You" (without the hub's untrusted-client marker or
 * the harness's reminders) and the reply's text under "Claude", with tool
 * calls, commands and compactions as one line each. `title` heads it; a
 * conversation whose older turns were not read says so at the top.
 */
export function transcriptMarkdown(conv: Pick<Conversation, 'turns' | 'truncated'>, title: string): string {
  const out: string[] = [`# ${title}`];
  if (conv.truncated) out.push('_Older turns are not included._');
  for (const t of conv.turns) {
    if (t.prompt != null && t.prompt.trim() !== '') out.push(`## ${promptWho(t.author)}\n\n${splitMarker(t.prompt).text.trim()}`);
    const reply: string[] = [];
    for (const it of t.items) {
      switch (it.kind) {
        case 'text':
          if (it.text.trim()) reply.push(it.text.trim());
          break;
        case 'tool':
          reply.push(`- ${it.name}${it.target ? `: ${it.target}` : ''}${it.error ? ' (failed)' : ''}`);
          break;
        case 'subagent':
          reply.push(`- Agent ${it.name}${it.description ? `: ${it.description}` : ''}`);
          break;
        case 'command':
          reply.push(`- /${it.name.replace(/^\//, '')}${it.args ? ` ${it.args}` : ''}`);
          break;
        case 'bash':
          reply.push(`- ! ${it.command}`);
          break;
        case 'compact':
          reply.push('- (conversation compacted)');
          break;
        case 'interrupt':
          reply.push('- (interrupted)');
          break;
        default:
          break;
      }
    }
    if (reply.length > 0) out.push(`## Claude\n\n${reply.join('\n\n').replace(/\n\n(?=- )/g, '\n')}`);
  }
  return `${out.join('\n\n')}\n`;
}

/** A prompt as the composer would have written it: no hub marker, LF line
 *  ends, no surrounding whitespace (the transcript parser trims too). */
export function normalizePrompt(prompt: string): string {
  return splitMarker(prompt.replace(/\r\n?/g, '\n')).text.trim();
}

/** How many of `turns` carry `text` as their prompt. */
export function promptCount(turns: ConvTurn[], text: string): number {
  const want = normalizePrompt(text);
  return turns.filter((t) => t.prompt !== null && normalizePrompt(t.prompt) === want).length;
}

/** How many of a conversation's turns carry `text` as their prompt. A hub
 *  marks a prompt from a client it does not trust, so the transcript's copy
 *  is compared without the marker — compared as-is, a sent prompt never
 *  matched and stayed on screen twice. */
export function carriedCount(conv: Conversation | null, text: string): number {
  return promptCount(conv?.turns ?? [], text);
}

/** When the newest turn carrying `text` began, of those shown now (`null`
 *  for none, or none with a time). A send stores it, so a turn the outbox
 *  later finds with the same words counts as its own only when it is newer
 *  than every copy already on screen (review w45-5). */
export function lastCarriedAt(conv: Conversation | null, text: string): string | null {
  const want = normalizePrompt(text);
  let best: string | null = null;
  let bestMs = -Infinity;
  for (const t of conv?.turns ?? []) {
    if (t.prompt === null || t.at === null || normalizePrompt(t.prompt) !== want) continue;
    const ms = Date.parse(t.at);
    if (!Number.isNaN(ms) && ms > bestMs) {
      bestMs = ms;
      best = t.at;
    }
  }
  return best;
}

/** The note under the composer's Send button, or null when the session is
 *  ready to take a prompt. A stuck session may never read what is typed; a
 *  working one queues it until the turn ends; a blocked one is showing a
 *  permission or question dialog, where typed text and its Enter would
 *  answer the dialog (review w13-3), so the composer does not send there. */
export function composerStatus(
  s: { claude_status: string | null; stuck_kind: string | null },
  agent: SessionAgent = 'claude',
): string | null {
  if (s.stuck_kind) return `Session is stuck (${stuckKindLabel(s.stuck_kind as StuckKind) || s.stuck_kind}). The prompt may not be read until that is cleared.`;
  if (s.claude_status === 'working') return `${agentLabel(agent)} is working. The prompt is queued until the current turn ends.`;
  if (s.claude_status === 'blocked') return `${agentLabel(agent)} is waiting on a question above. Answer it, or choose “Answer in your own words”, then send.`;
  return null;
}

/** A Claude Code built-in slash command offered by the composer's menu. */
export interface SlashCommand {
  name: string;
  description: string;
  /** Completes with a trailing space so the user can type the argument. */
  args?: boolean;
  /** Where it comes from when it is not a built-in (redesign 5.9): a skill
   *  or command in the project's `.claude/` folder. */
  source?: 'skill' | 'command';
  /** What the argument looks like ("#KEY @session"), shown after the name
   *  (gap plan G3.9, Control's commands). */
  usage?: string;
}

/**
 * Claude Code's built-in commands (the REPL runs them when the line is sent
 * exactly as typed, verified against v2.1 through tmux send-keys). Kept
 * short and stable: this is a hint list, not a spec of the CLI.
 */
export const SLASH_COMMANDS: readonly SlashCommand[] = [
  { name: 'clear', description: 'Clear the conversation and start fresh' },
  { name: 'compact', description: 'Summarise the context to free space (optional focus text)', args: true },
  { name: 'context', description: 'Show what is using the context window' },
  { name: 'cost', description: 'Show token usage and cost for this session' },
  { name: 'usage', description: 'Show plan usage and rate limits' },
  { name: 'status', description: 'Show version, model, account and working directory' },
  { name: 'model', description: 'Switch the model', args: true },
  { name: 'effort', description: 'Set the reasoning effort level', args: true },
  { name: 'rc', description: 'Remote Control: drive this session from claude.ai' },
  { name: 'resume', description: 'Resume an earlier conversation' },
  { name: 'rewind', description: 'Rewind the conversation and files to a checkpoint' },
  { name: 'review', description: 'Review the current changes' },
  { name: 'memory', description: 'Edit the memory files loaded into context' },
  { name: 'config', description: 'Open settings' },
  { name: 'permissions', description: 'Manage tool permissions' },
  { name: 'mcp', description: 'Manage MCP servers' },
  { name: 'agents', description: 'Manage subagent definitions' },
  { name: 'hooks', description: 'Manage hooks' },
  { name: 'doctor', description: 'Check the installation' },
  { name: 'init', description: 'Write a CLAUDE.md for this project' },
  { name: 'export', description: 'Export the conversation to a file' },
  { name: 'help', description: 'List commands and shortcuts' },
  { name: 'exit', description: 'Quit Claude Code (the tmux session stays)' },
];

/**
 * Commands whose name starts with the draft's slash token. Empty unless the
 * whole draft is one token that begins with `/` (no spaces or newlines): once
 * an argument or a second line is being typed, the menu gets out of the way.
 */
export function matchSlashCommands(
  draft: string,
  extra: readonly SlashCommand[] = [],
  builtins: readonly SlashCommand[] = SLASH_COMMANDS,
): SlashCommand[] {
  if (!draft.startsWith('/') || /\s/.test(draft)) return [];
  const prefix = draft.slice(1).toLowerCase();
  // A project skill named like a built-in is not offered twice: the REPL
  // runs the built-in.
  const builtin = new Set(builtins.map((c) => c.name));
  return [...builtins, ...extra.filter((c) => !builtin.has(c.name))].filter((c) =>
    c.name.toLowerCase().startsWith(prefix),
  );
}

/**
 * Codex's built-in commands worth offering from the composer (its `/` menu
 * lists about fifty), as the adapter lists them
 * (`crates/fleet-core/src/agent_adapter/codex.rs` SLASH). None takes an
 * argument on the same line except `/mention` and `/rename`.
 */
export const CODEX_SLASH_COMMANDS: readonly SlashCommand[] = [
  { name: 'model', description: 'Choose the model and reasoning effort' },
  { name: 'permissions', description: 'Choose what Codex is allowed to do' },
  { name: 'new', description: 'Start a new chat' },
  { name: 'compact', description: 'Summarise the conversation to free context' },
  { name: 'status', description: 'Show the configuration and token usage' },
  { name: 'diff', description: 'Show the git diff, untracked files included' },
  { name: 'review', description: 'Review the current changes' },
  { name: 'plan', description: 'Switch to Plan mode' },
  { name: 'mention', description: 'Mention a file', args: true },
  { name: 'resume', description: 'Resume a saved chat' },
  { name: 'fork', description: 'Fork the current chat' },
  { name: 'rename', description: 'Rename the current thread', args: true },
  { name: 'init', description: 'Write an AGENTS.md for this project' },
  { name: 'skills', description: 'Use skills' },
  { name: 'mcp', description: 'List MCP tools' },
  { name: 'hooks', description: 'View and manage lifecycle hooks' },
  { name: 'memories', description: 'Configure memory use and generation' },
  { name: 'copy', description: 'Copy the last response' },
  { name: 'export', description: 'Export the conversation as markdown' },
  { name: 'exit', description: 'Quit Codex (the tmux session stays)' },
];

/**
 * Hermes Agent's commands the composer offers, the Hermes adapter's own
 * (`crates/fleet-core/src/agent_adapter/hermes.rs` SLASH).
 */
export const HERMES_SLASH_COMMANDS: readonly SlashCommand[] = [
  { name: 'model', description: 'Switch model for this session', args: true },
  { name: 'reasoning', description: 'Set reasoning effort and display', args: true },
  { name: 'new', description: 'Start a new session' },
  { name: 'title', description: 'Set a title for the current session', args: true },
  { name: 'compress', description: 'Compress conversation context' },
  { name: 'status', description: 'Show session, model, token and context info' },
  { name: 'usage', description: 'Show token usage and rate limits' },
  { name: 'context', description: 'Show what fills the context window' },
  { name: 'retry', description: 'Resend the last message' },
  { name: 'undo', description: 'Back up one user turn' },
  { name: 'branch', description: 'Branch the current session' },
  { name: 'queue', description: 'Queue a prompt for the next turn', args: true },
  { name: 'steer', description: 'Steer after the next tool call', args: true },
  { name: 'goal', description: 'Set a standing goal for this session', args: true },
  { name: 'background', description: 'Run a prompt in the background', args: true },
  { name: 'agents', description: 'Show active agents and running tasks' },
  { name: 'stop', description: 'Kill all running background processes' },
  { name: 'rollback', description: 'List or restore filesystem checkpoints' },
  { name: 'skills', description: 'Search, install or manage skills', args: true },
  { name: 'tools', description: 'List, enable or disable tools', args: true },
  { name: 'yolo', description: 'Toggle skipping dangerous-command approvals' },
  { name: 'help', description: 'Show available commands' },
  { name: 'quit', description: 'Quit Hermes (the tmux session stays)' },
];

/** The built-in slash commands the composer offers for `agent`'s session. */
export function slashCommandsFor(agent: SessionAgent): readonly SlashCommand[] {
  if (agent === 'codex') return CODEX_SLASH_COMMANDS;
  if (agent === 'hermes') return HERMES_SLASH_COMMANDS;
  return SLASH_COMMANDS;
}

/** Claude Code commands Codex runs under another name: a `/clear` chip in
 *  a Codex session starts a new chat, as it does in Claude Code. */
const CODEX_SLASH_ALIASES: Readonly<Record<string, string>> = { clear: 'new' };

/** The same for Hermes: `/clear` starts a new session, `/compact` is its
 *  `/compress`. */
const HERMES_SLASH_ALIASES: Readonly<Record<string, string>> = { clear: 'new', compact: 'compress' };

/**
 * A quick-action chip as `agent`'s session can take it: the same chip, a
 * slash command renamed to the agent's own spelling, or `null` when it names
 * a command the agent does not have (Claude's `/context` typed into Codex
 * would be sent as a prompt). Codex and Hermes are narrowed: a Claude
 * session may run a project skill no list here knows of.
 */
export function presetForAgent<P extends { text: string }>(p: P, agent: SessionAgent): P | null {
  const own =
    agent === 'codex'
      ? { commands: CODEX_SLASH_COMMANDS, aliases: CODEX_SLASH_ALIASES }
      : agent === 'hermes'
        ? { commands: HERMES_SLASH_COMMANDS, aliases: HERMES_SLASH_ALIASES }
        : null;
  if (!own) return p;
  const m = /^\/([A-Za-z][\w:-]*)(.*)$/s.exec(p.text.trim());
  if (!m) return p;
  const name = m[1].toLowerCase();
  if (own.commands.some((c) => c.name === name)) return p;
  const alias = own.aliases[name];
  return alias ? { ...p, text: `/${alias}${m[2]}` } : null;
}

/** What identifies a turn across reloads and "Load older": its prompt's
 *  uuid, else its start time. */
export function turnAnchor(t: Pick<ConvTurn, 'prompt_uuid' | 'at' | 'ended_at'>): string | null {
  return t.prompt_uuid ?? t.at ?? t.ended_at ?? null;
}

/**
 * Where the "New" divider goes (redesign 5.9, from 2.3's `last_viewed_at`):
 * the anchor of the first turn that started or answered after the person
 * last looked, or `null` when nothing did or nobody has looked yet.
 * `seenAt` is unix seconds.
 */
export function newDividerAnchor(turns: readonly ConvTurn[], seenAt: number | null | undefined): string | null {
  if (seenAt == null) return null;
  const after = (iso: string | null) => {
    if (!iso) return false;
    const ms = Date.parse(iso);
    return !Number.isNaN(ms) && ms / 1000 > seenAt;
  };
  const t = turns.find((x) => after(x.at) || after(x.ended_at));
  return t ? turnAnchor(t) : null;
}

/** The draft text that accepting a menu item yields. */
export function completeSlashCommand(c: SlashCommand): string {
  return c.args ? `/${c.name} ` : `/${c.name}`;
}

// ─── Model / effort pickers ──────────────────────────────────────────────────

/** One entry of the composer's model or effort picker: `value` is the
 *  argument the slash command is sent with. */
export interface PickerOption {
  value: string;
  label: string;
}

/** Claude Code's `/model` aliases (a hint list, like {@link SLASH_COMMANDS}):
 *  `/model <alias>` switches without opening the REPL's picker. */
export const MODEL_OPTIONS: readonly PickerOption[] = [
  { value: 'default', label: 'Default' },
  { value: 'best', label: 'Best available' },
  { value: 'fable', label: 'Fable' },
  { value: 'opus', label: 'Opus' },
  { value: 'opus[1m]', label: 'Opus (1M context)' },
  { value: 'sonnet', label: 'Sonnet' },
  { value: 'sonnet[1m]', label: 'Sonnet (1M context)' },
  { value: 'haiku', label: 'Haiku' },
  { value: 'opusplan', label: 'Opus plan / Sonnet' },
];

/** The levels `claude --effort` takes at launch (`validate::EFFORT_LEVELS`):
 *  the `/effort` list without `auto`, which only the REPL command knows. */
export const LAUNCH_EFFORT_OPTIONS: readonly PickerOption[] = [
  { value: 'low', label: 'Low' },
  { value: 'medium', label: 'Medium' },
  { value: 'high', label: 'High' },
  { value: 'xhigh', label: 'Extra high' },
  { value: 'max', label: 'Max' },
];

/** `/effort <level>` levels. */
export const EFFORT_OPTIONS: readonly PickerOption[] = [
  { value: 'auto', label: 'Auto' },
  ...LAUNCH_EFFORT_OPTIONS,
];

/** The models Codex lists (`codex debug models`), newest first as its
 *  `/model` picker orders them — the adapter's MODELS
 *  (`crates/fleet-core/src/agent_adapter/codex.rs`). */
export const CODEX_MODEL_OPTIONS: readonly PickerOption[] = [
  { value: 'gpt-6.1-sol', label: 'GPT-6.1-Sol' },
  { value: 'gpt-6-astra', label: 'GPT-6-Astra' },
  { value: 'gpt-6-sol', label: 'GPT-6-Sol' },
  { value: 'gpt-6-luna', label: 'GPT-6-Luna' },
  { value: 'gpt-5.6-sol', label: 'GPT-5.6-Sol' },
  { value: 'gpt-5.6-terra', label: 'GPT-5.6-Terra' },
  { value: 'gpt-5.6-luna', label: 'GPT-5.6-Luna' },
  { value: 'gpt-5.5', label: 'GPT-5.5' },
];

/** The reasoning levels Codex takes as `model_reasoning_effort` that a
 *  session stores (the adapter's EFFORTS). Codex has no `auto`. */
export const CODEX_EFFORT_OPTIONS: readonly PickerOption[] = [
  { value: 'low', label: 'Low' },
  { value: 'medium', label: 'Medium' },
  { value: 'high', label: 'High' },
  { value: 'xhigh', label: 'Extra high' },
  { value: 'max', label: 'Max' },
];

/** A hint list of Hermes' provider slugs, the adapter's MODELS
 *  (`crates/fleet-core/src/agent_adapter/hermes.rs`). Hermes has no effort
 *  levels a session stores (`/reasoning` sets it inside), so none. */
export const HERMES_MODEL_OPTIONS: readonly PickerOption[] = [
  { value: 'anthropic/claude-opus-4.8', label: 'Claude Opus 4.8' },
  { value: 'anthropic/claude-sonnet-5', label: 'Claude Sonnet 5' },
  { value: 'openai/gpt-5.6-sol', label: 'GPT-5.6-Sol' },
  { value: 'google/gemini-3.1-pro-preview', label: 'Gemini 3.1 Pro' },
  { value: 'deepseek/deepseek-v4-pro', label: 'DeepSeek V4 Pro' },
  { value: 'qwen/qwen3.7-max', label: 'Qwen3.7 Max' },
];

/**
 * How `agent` changes its model or effort mid-session. Claude Code reads
 * `/model <alias>` and `/effort <level>` from the prompt line (`'command'`).
 * Codex's `/model` takes no argument — it opens a picker in the terminal —
 * so fleet relaunches it on the same conversation with `-m` and
 * `model_reasoning_effort` instead (`'relaunch'`, `restart_session`'s
 * `model` / `effort`).
 */
export type ModelSwitchMode = 'command' | 'relaunch';

/** What a session of `agent` offers in its model / effort pickers and how a
 *  pick reaches it. `models` and `efforts` are what the composer's pickers
 *  list mid-session; `launchModels` / `launchEfforts` what a start takes. */
export interface AgentModelProfile {
  mode: ModelSwitchMode;
  models: readonly PickerOption[];
  efforts: readonly PickerOption[];
  launchModels: readonly PickerOption[];
  launchEfforts: readonly PickerOption[];
}

export function agentModelProfile(agent: SessionAgent): AgentModelProfile {
  if (agent === 'codex') {
    return {
      mode: 'relaunch',
      models: CODEX_MODEL_OPTIONS,
      efforts: CODEX_EFFORT_OPTIONS,
      launchModels: CODEX_MODEL_OPTIONS,
      launchEfforts: CODEX_EFFORT_OPTIONS,
    };
  }
  if (agent === 'hermes') {
    // Hermes reads `/model <slug>` from its prompt line; it has no `/effort`.
    return {
      mode: 'command',
      models: HERMES_MODEL_OPTIONS,
      efforts: [],
      launchModels: HERMES_MODEL_OPTIONS,
      launchEfforts: [],
    };
  }
  return {
    mode: 'command',
    models: MODEL_OPTIONS,
    efforts: EFFORT_OPTIONS,
    launchModels: MODEL_OPTIONS.filter((o) => o.value !== 'default'),
    launchEfforts: LAUNCH_EFFORT_OPTIONS,
  };
}

/** The line a picker sends: `/model opus`, `/effort high`. `null` for an
 *  empty or multi-word value, which the REPL would not read as one argument. */
export function pickerCommand(cmd: 'model' | 'effort', value: string): string | null {
  const v = value.trim();
  if (!v || /\s/.test(v)) return null;
  return `/${cmd} ${v}`;
}

/** Short label for a transcript model id: `claude-opus-5-5` → `opus 5.5`,
 *  `claude-sonnet-5[1m]` → `sonnet 5 [1m]`, a Codex model by its picker
 *  label (`GPT-6-Sol`). Anything else is returned as-is. */
export function modelShortLabel(model: string | null): string | null {
  if (!model) return null;
  // A Codex model reads as Codex's own picker names it: `gpt-6-sol` → `GPT-6-Sol`.
  const codex = CODEX_MODEL_OPTIONS.find((o) => o.value === model.trim().toLowerCase());
  if (codex) return codex.label;
  const m = /^claude-([a-z]+)-(\d+)(?:-(\d{1,2}))?(?:-\d{8})?(\[1m\])?$/i.exec(model.trim());
  if (!m) return model;
  const ver = m[3] ? `${m[2]}.${m[3]}` : m[2];
  return `${m[1].toLowerCase()} ${ver}${m[4] ? ` ${m[4].toLowerCase()}` : ''}`;
}

// ─── Live indicator ──────────────────────────────────────────────────────────

/** `session_activity`: what the pane shows right now, same vocabularies as
 *  the session row so it can be laid over it. */
export interface ActivityProbe {
  claude_status: ClaudeStatus | null;
  current_activity: string | null;
  stuck_kind: StuckKind | null;
  waiting_for: 'permission' | 'input' | null;
  spinner: string | null;
  /** The dialog on the pane right now, options and all — the same shape the
   *  row carries, seconds old instead of up to a tick old. `null` when the
   *  pane shows no dialog, and on a probe from a hub too old to send it (the
   *  Rust field is the one `serde(default)` in `ActivityProbe`). */
  pending_input: SessionRow['pending_input'];
}

export function sessionActivity(sessionId: number, fleet?: string): Promise<Result<ActivityProbe>> {
  const args = { session_id: sessionId };
  return invokeCmd<ActivityProbe>('session_activity', fleet === undefined ? { args } : { args, fleet });
}

/** Probe cadence while the indicator is live (working / sent / blocked). */
export const ACTIVITY_POLL_MS = 2_000;
/** Probe cadence while the indicator is not shown. The row can say idle
 *  while the agent works (a turn a background task or a wakeup started has
 *  no prompt hook, and the tick runs every 20 s), so an open panel keeps
 *  looking at the pane, just less often. */
export const IDLE_PROBE_MS = 5_000;
/** Transcript re-read cadence for a quiet session (nothing is changing). */
export const QUIET_POLL_MS = 15_000;

/** Statuses under which the transcript cannot be growing. `null` (not yet
 *  classified) is NOT quiet: an unknown session keeps the 5 s cadence. */
export function isQuietStatus(s: ClaudeStatus | null): boolean {
  return s === 'idle' || s === 'completed' || s === 'stopped' || s === 'failed';
}

/** Whether a poll tick should re-read the transcript. A quiet session is
 *  read only when its turn counter moved or the quiet cadence elapsed. */
export function shouldFetchTranscript(a: { quiet: boolean; sinceLastFetchMs: number; turnSeqChanged: boolean }): boolean {
  return !a.quiet || a.turnSeqChanged || a.sinceLastFetchMs >= QUIET_POLL_MS;
}

/** `Cooking… (3s · ↓ 306 tokens · esc to interrupt)` → `Cooking… 3s · ↓ 306 tokens`. */
export function spinnerLabel(spinner: string): string {
  const parts = spinner
    .replace(/[()]/g, ' ')
    .split('·')
    .map((p) => p.trim())
    .filter((p) => p.length > 0 && !/esc to interrupt/i.test(p));
  return parts.join(' · ').replace(/\s+/g, ' ').trim();
}

export type Indicator =
  | { kind: 'working'; label: string }
  | { kind: 'sent' }
  | { kind: 'blocked'; detail: string | null; waiting: 'permission' | 'input' | null }
  | null;

/**
 * What to show under the last turn. A stuck session yields nothing here
 * (the composer's status note and the Press Enter chip cover it). `pending`
 * is a prompt sent from the composer the transcript has not carried yet;
 * `optimistic` is the window after our own send in which no probe has yet
 * reported the session idle and its turn counter has not moved.
 */
export function indicatorFor(a: {
  status: ClaudeStatus | null;
  stuckKind: StuckKind | null;
  waitingFor: 'permission' | 'input' | null;
  activity: string | null;
  spinner: string | null;
  pending: boolean;
  optimistic: boolean;
}): Indicator {
  if (a.stuckKind) return null;
  if (a.status === 'blocked') return { kind: 'blocked', detail: a.activity, waiting: a.waitingFor };
  if (a.status === 'working') return { kind: 'working', label: a.spinner ? spinnerLabel(a.spinner) : 'Working…' };
  if (a.pending) return { kind: 'sent' };
  if (a.optimistic) return { kind: 'working', label: 'Working…' };
  return null;
}

/** `2m 14s` / `35s` between a turn's prompt and its latest reply entry;
 *  null when either end is missing, unparsable, or under a second. */
export function turnDuration(at: string | null, endedAt: string | null): string | null {
  if (!at || !endedAt) return null;
  const ms = new Date(endedAt).getTime() - new Date(at).getTime();
  if (!Number.isFinite(ms) || ms < 1000) return null;
  const secs = Math.round(ms / 1000);
  if (secs < 60) return `${secs}s`;
  const mins = Math.floor(secs / 60);
  if (mins < 60) return `${mins}m ${secs % 60}s`;
  const hours = Math.floor(mins / 60);
  return `${hours}h ${mins % 60}m`;
}

/**
 * Unsent composer text per session id, kept for the life of the app. The
 * panel unmounts on every tab switch, so without this a half-typed prompt
 * would vanish when the user glances at Files or the terminal.
 */
export const composerDrafts = new Map<number, string>();

export function rememberDraft(sessionId: number, text: string): void {
  if (text.length === 0) composerDrafts.delete(sessionId);
  else composerDrafts.set(sessionId, text);
}

/**
 * The attachment tray per session, beside the draft (review w13-6). The
 * panel unmounts on the Terminal tab and is reused across sessions; the text
 * survived both while the files were dropped, so a send went out without the
 * screenshots it talked about. Keyed by session, so a tile still never
 * follows the person to another session (and another host).
 */
export const composerTrays = new Map<number, Attachment[]>();

export function rememberTray(sessionId: number, tray: readonly Attachment[]): void {
  if (tray.length === 0) composerTrays.delete(sessionId);
  else composerTrays.set(sessionId, [...tray]);
}

const trayTakenListeners = new Set<(sessionId: number) => void>();

/** Drop a session's remembered tray because its tiles went elsewhere (a move
 *  carried them to the new row). The map is only half of it: a panel that
 *  is showing that session holds the same tiles live and would write them
 *  back on its next tray change, so it hears this and empties its box. */
export function takeTray(sessionId: number): void {
  composerTrays.delete(sessionId);
  for (const l of trayTakenListeners) l(sessionId);
}

/** Hear `takeTray`; returns the unsubscribe. A listener, not a store: a
 *  store keeps its last value, and a later mount would empty a tray the
 *  person filled again since. */
export function onTrayTaken(listener: (sessionId: number) => void): () => void {
  trayTakenListeners.add(listener);
  return () => trayTakenListeners.delete(listener);
}

/** The last "Insert into composer" (work graph M9.2): the session and its
 *  whole new draft. ConversationPanel adopts it when it shows that session;
 *  App opens the conversation view for it. `seq` makes a repeat distinct. */
export interface ComposerInsert {
  sessionId: number;
  draft: string;
  seq: number;
}
export const composerInsert = writable<ComposerInsert | null>(null);

/**
 * Put `text` into a session's composer — appended after a blank line to
 * whatever is already typed — and never send it. The draft is stored first,
 * so a panel that mounts later (the view was on the terminal) finds it.
 */
export function insertIntoComposer(sessionId: number, text: string): void {
  const prev = (composerDrafts.get(sessionId) ?? '').replace(/\s+$/, '');
  const draft = prev ? `${prev}\n\n${text}` : text;
  rememberDraft(sessionId, draft);
  composerInsert.update((v) => ({ sessionId, draft, seq: (v?.seq ?? 0) + 1 }));
}

/** Prompts plus reply items, for "N new" while the user is scrolled up. */
export function countItems(conv: Conversation | null): number {
  if (!conv) return 0;
  return conv.turns.reduce((n, t) => n + (t.prompt !== null ? 1 : 0) + t.items.length, 0);
}

/** How many items a poll added, counted from the tail: the growth of the
 *  turn that was last before, plus every turn after it. Counting the whole
 *  window (review r4 w10-7) gave 0 as soon as a new turn pushed an older,
 *  longer one out of it. Never negative: a re-read that trimmed older turns
 *  is not "new" content. */
export function newItemCount(prev: Conversation | null, next: Conversation): number {
  const size = (t: ConvTurn) => (t.prompt !== null ? 1 : 0) + t.items.length;
  const last = prev?.turns[prev.turns.length - 1];
  const anchor = last ? turnAnchor(last) : null;
  if (last && anchor !== null) {
    for (let j = next.turns.length - 1; j >= 0; j--) {
      if (turnAnchor(next.turns[j]) !== anchor) continue;
      let n = Math.max(0, size(next.turns[j]) - size(last));
      for (let k = j + 1; k < next.turns.length; k++) n += size(next.turns[k]);
      return n;
    }
  }
  // No turn to line up on (nothing before, or no anchor): the window's growth.
  return Math.max(0, countItems(next) - countItems(prev));
}

/**
 * Prompts to recall with ArrowUp in the composer, oldest first: the
 * conversation's prompts plus the ones still in the outbox (sent, or on
 * their way, but not yet carried by the transcript). Slash commands are
 * skipped, and a prompt repeated back to back appears once.
 */
export function promptHistory(conv: Conversation | null, outgoing: string[] = []): string[] {
  const out: string[] = [];
  const push = (p: string | null) => {
    if (!p || p.startsWith('/')) return;
    if (out[out.length - 1] !== p) out.push(p);
  };
  for (const t of conv?.turns ?? []) push(t.prompt);
  for (const p of outgoing) push(p);
  return out;
}

// ─── Header / thread helpers ────────────────────────────────────────────────

export function formatTokens(n: number): string {
  if (n < 1000) return String(n);
  // The unit follows the ROUNDED value: 999_600 is "1M", not "1000k".
  if (n < 999_500) return `${Math.round(n / 1000)}k`;
  const m = n / 1_000_000;
  return `${Number.isInteger(m) ? m : m.toFixed(2).replace(/0+$/, '').replace(/\.$/, '')}M`;
}

export interface ContextMeter {
  pct: number;
  level: ContextLevel;
  label: string;
  /** "21%" — the part the header always shows. */
  pctLabel: string;
  /** "42k / 200k" — the part a narrow header drops; null when unknown. */
  tokensLabel: string | null;
  title: string;
  stale: boolean;
}

export function contextMeter(
  s: Pick<SessionRow, 'context_pct' | 'context_tokens' | 'context_window' | 'context_stale'>,
): ContextMeter | null {
  const pct =
    s.context_pct ??
    (s.context_tokens != null && s.context_window ? (s.context_tokens * 100) / s.context_window : null);
  const level = contextLevel(pct);
  if (pct === null || level === null) return null;
  const rounded = Math.round(pct);
  const pctLabel = `${rounded}%`;
  const tokensLabel =
    s.context_tokens != null && s.context_window
      ? `${formatTokens(s.context_tokens)} / ${formatTokens(s.context_window)}`
      : null;
  const label = tokensLabel ? `${tokensLabel} · ${pctLabel}` : `ctx ${pctLabel}`;
  // The tooltip carries the token counts too: a narrow header hides them.
  const used = `Context window ${rounded}% used${tokensLabel ? ` (${tokensLabel} tokens)` : ''}`;
  const title = s.context_stale
    ? `${used} — from before the last compaction or resume; it updates with the next reply`
    : used;
  return { pct, level, label, pctLabel, tokensLabel, title, stale: !!s.context_stale };
}

export const SOURCE_LABELS: Record<ConversationSummary['start_source'], string> = {
  startup: 'started',
  resume: '/resume',
  clear: '/clear',
  compact: '/compact',
  fork: 'fork',
  fleet: 'started by fleet',
  unknown: 'new conversation',
};

/** Switcher rows: drop empty non-current conversations (a `/clear` right
 *  after a `/clear`), keep order (newest first). */
export function switcherEntries(list: ConversationSummary[]): ConversationSummary[] {
  return list.filter((c) => c.current || c.turns > 0 || c.first_prompt !== null);
}

function clock(unixSecs: number): string {
  const d = new Date(unixSecs * 1000);
  return d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
}

/** The switcher button's two parts: when (always shown) and how it started
 *  (dropped first on a narrow header). No turn count — the header's turn
 *  index already states it, and two counts side by side read as a
 *  contradiction whenever they disagree. The menu keeps the full title. */
export function switcherLabel(c: ConversationSummary, agent: SessionAgent = 'claude'): { when: string; source: string } {
  return { when: c.current ? 'Current' : clock(c.started_at), source: sourceLabel(c, agent) };
}

/**
 * When an earlier conversation started, for the switcher's menu: a session
 * lives for days, so a bare clock time does not say which day (review
 * w30-3). Today `15:10`; within six days `Thu 15:10`; older `4 Nov 15:10`.
 */
export function startedWhen(unixSecs: number, nowMs: number = Date.now(), locale?: string): string {
  const d = new Date(unixSecs * 1000);
  if (Number.isNaN(d.getTime())) return '—';
  const time = d.toLocaleTimeString(locale ?? [], { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
  const now = new Date(nowMs);
  if (d.getFullYear() === now.getFullYear() && d.getMonth() === now.getMonth() && d.getDate() === now.getDate()) return time;
  const far = Math.abs(nowMs - d.getTime()) >= 6 * 86_400_000;
  const day = new Intl.DateTimeFormat(locale, far ? { day: 'numeric', month: 'short' } : { weekday: 'short' }).format(d);
  return `${day} ${time}`;
}

export function conversationTitle(
  c: ConversationSummary,
  agent: SessionAgent = 'claude',
  nowMs: number = Date.now(),
  locale?: string,
): string {
  const when = c.current ? 'Current' : startedWhen(c.started_at, nowMs, locale);
  const turns = `${c.turns} turn${c.turns === 1 ? '' : 's'}`;
  return `${when} · ${sourceLabel(c, agent)} · ${turns}`;
}

/** How a conversation started. Codex has no hooks to say so: fleet finds
 *  its conversation from the rollout, so every one reads `unknown`, which
 *  is simply "started" there, not something gone wrong. */
export function sourceLabel(c: Pick<ConversationSummary, 'start_source'>, agent: SessionAgent = 'claude'): string {
  if (c.start_source === 'unknown' && agent === 'codex') return SOURCE_LABELS.startup;
  return SOURCE_LABELS[c.start_source];
}

export function statusChip(s: Pick<SessionRow, 'claude_status' | 'current_activity'>): string | null {
  if (s.current_activity === 'compacting') return 'compacting';
  return s.claude_status ?? null;
}

export interface InlineEvent {
  id: number;
  at: number;
  label: string;
  detail: string | null;
  tone: 'info' | 'warn' | 'error';
}

const PERMISSION_KINDS = new Set(['permission_prompt', 'elicitation_dialog', 'elicitation_url_dialog']);

function humanError(detail: string | null): { head: string; rest: string | null } {
  if (!detail) return { head: 'unknown error', rest: null };
  const i = detail.indexOf(':');
  const head = (i < 0 ? detail : detail.slice(0, i)).replace(/_/g, ' ').trim();
  const rest = i < 0 ? null : detail.slice(i + 1).trim() || null;
  return { head, rest };
}

/** A failed switch's line: the error, then which try it was and when the
 *  next one comes, when the backend says (review w06-5). */
function switchFailedDetail(d: ReturnType<typeof parseSwitchDetail>): string | null {
  if (!d) return null;
  const parts: string[] = [];
  if (d.error) parts.push(d.error);
  if (d.failures != null && d.failures > 1) parts.push(`${d.failures} tries in a row`);
  if (d.next_try_at != null) {
    const t = new Date(d.next_try_at * 1000);
    parts.push(`next try at ${String(t.getHours()).padStart(2, '0')}:${String(t.getMinutes()).padStart(2, '0')}`);
  }
  return parts.length ? parts.join(' · ') : null;
}

/** The inline row for a timeline event, or null for events the thread does
 *  not show (turn_done, status changes, prompts and compactions — the
 *  transcript already carries those). */
export function inlineEventFor(
  e: SessionEvent,
  live: { latestId: number | null; blocked: boolean },
): InlineEvent | null {
  switch (e.kind) {
    case 'conversation_started':
      return e.detail === 'resume'
        ? { id: e.id, at: e.at, label: 'Resumed conversation', detail: null, tone: 'info' }
        : null;
    case 'stop_failure': {
      const { head, rest } = humanError(e.detail);
      return { id: e.id, at: e.at, label: `Turn failed: ${head}`, detail: rest, tone: 'error' };
    }
    case 'notification': {
      if (!e.detail || !PERMISSION_KINDS.has(e.detail)) return null;
      const waiting = live.blocked && live.latestId === e.id;
      return {
        id: e.id,
        at: e.at,
        label: waiting ? 'Waiting for permission' : 'Asked for permission',
        detail: null,
        tone: waiting ? 'warn' : 'info',
      };
    }
    case 'conversation_ended':
      return { id: e.id, at: e.at, label: `Conversation ended (${e.detail ?? 'unknown'})`, detail: null, tone: 'info' };
    // Automatic account switching: the account ran out, and fleet resumed
    // the conversation under another login on the host (or could not).
    case 'account_switched':
    case 'account_switch_failed': {
      const d = parseSwitchDetail(e.detail);
      const login = d ? (d.profile ? `profile ${d.profile}` : "the host's own login") : null;
      const why = leftSignedOut(d) ? 'Signed out' : 'Account ran out';
      return e.kind === 'account_switched'
        ? {
            id: e.id,
            at: e.at,
            label: `${why}: switched automatically`,
            detail: login && `now on ${login}${d?.continued ? ' · told to continue' : ''}`,
            tone: 'info',
          }
        : {
            id: e.id,
            at: e.at,
            label: `${why}: automatic switch failed`,
            detail: switchFailedDetail(d),
            tone: 'warn',
          };
    }
    default:
      return null;
  }
}

export type ThreadRow =
  | { kind: 'turn'; turn: ConvTurn; index: number }
  | { kind: 'event'; event: InlineEvent };

/** A row's time, unix seconds, or null when it has none. */
function rowSecs(r: ThreadRow): number | null {
  if (r.kind === 'event') return r.event.at;
  const ms = r.turn.at ? Date.parse(r.turn.at) : NaN;
  return Number.isFinite(ms) ? Math.floor(ms / 1000) : null;
}

function localDay(secs: number): string {
  const d = new Date(secs * 1000);
  return `${d.getFullYear()}-${d.getMonth()}-${d.getDate()}`;
}

/**
 * The day separator above row `i` (gap plan G7.8, Control board: "Today"
 * between the days of the chat): "Today", "Yesterday" or "Thu 8 Oct" when
 * the row is the first of its local day, else null. The first row gets one
 * too, so a chat always says which day it starts on. A row with no time
 * never starts a day.
 */
export function daySeparator(rows: readonly ThreadRow[], i: number, nowMs: number = Date.now()): string | null {
  const at = rowSecs(rows[i]);
  if (at === null) return null;
  for (let j = i - 1; j >= 0; j--) {
    const prev = rowSecs(rows[j]);
    if (prev === null) continue;
    if (localDay(prev) === localDay(at)) return null;
    break;
  }
  const now = Math.floor(nowMs / 1000);
  if (localDay(at) === localDay(now)) return 'Today';
  if (localDay(at) === localDay(now - 86_400)) return 'Yesterday';
  return new Date(at * 1000).toLocaleDateString('en-GB', { weekday: 'short', day: 'numeric', month: 'short' }).replace(',', '');
}

/** Interleave turns (ISO `at`) and inline events (unix secs) by time. An
 *  event goes after the last turn that started at or before it. When the
 *  tail is truncated, events older than the first loaded turn are dropped
 *  (their turns are not on screen). */
export function buildThread(
  turns: ConvTurn[],
  events: SessionEvent[],
  live: { blocked: boolean },
  truncated: boolean,
): ThreadRow[] {
  const latestId = events.length ? events[events.length - 1].id : null;
  const inline = events
    .map((e) => inlineEventFor(e, { latestId, blocked: live.blocked }))
    .filter((e): e is InlineEvent => e !== null)
    .sort((a, b) => a.at - b.at || a.id - b.id);
  const starts: number[] = [];
  let prev = -Infinity;
  for (const t of turns) {
    const ms = t.at ? Date.parse(t.at) : NaN;
    prev = Number.isNaN(ms) ? prev : ms / 1000;
    starts.push(prev);
  }
  const rows: ThreadRow[] = [];
  let k = 0;
  const firstStart = starts.length ? starts[0] : Infinity;
  while (k < inline.length && inline[k].at < firstStart) {
    if (!truncated) rows.push({ kind: 'event', event: inline[k] });
    k++;
  }
  turns.forEach((turn, i) => {
    rows.push({ kind: 'turn', turn, index: i });
    const next = i + 1 < starts.length ? starts[i + 1] : Infinity;
    while (k < inline.length && inline[k].at < next) {
      rows.push({ kind: 'event', event: inline[k] });
      k++;
    }
  });
  return rows;
}

const LAST_EVENT_KINDS: Record<string, (d: string | null) => string | null> = {
  compact_done: () => '/compact',
  compact_started: () => 'compacting',
  stop_failure: (d) => humanError(d).head,
  // J8 (step 5.11): the pane rules read nothing at a turn's end.
  pane_unreadable: () => 'screen not read',
  notification: (d) => (d && PERMISSION_KINDS.has(d) ? 'permission asked' : null),
  conversation_started: (d) => (d === 'resume' ? '/resume' : d === 'clear' ? '/clear' : null),
};

/** "`/compact` 3m ago" for the newest notable event, else null. */
export function lastEventLabel(events: SessionEvent[], nowMs: number): string | null {
  for (let i = events.length - 1; i >= 0; i--) {
    const f = LAST_EVENT_KINDS[events[i].kind];
    const label = f ? f(events[i].detail) : null;
    if (label) return `${label} ${timeAgo(events[i].at, nowMs)}`;
  }
  return null;
}

/** Union by id, oldest first (the panel appends pushed events to the ones
 *  the fetch returned). */
export function mergeEvents(base: SessionEvent[], extra: SessionEvent[]): SessionEvent[] {
  const byId = new Map<number, SessionEvent>();
  for (const e of [...base, ...extra]) byId.set(e.id, e);
  return [...byId.values()].sort((a, b) => a.at - b.at || a.id - b.id);
}

// Missions (orchestration O1, design 2026-10-07 §9): a goal with a root
// task, member tasks, the repos it may run in and its decision log. Thin
// wrappers over the `*_mission` commands; the rules (who may read or change
// one, the lifecycle, the item cap) live in fleet-core's
// `service::work::missions`, served by the hub on a paired desktop.

import { writable } from 'svelte/store';
import { invokeCmd, type Result } from './result';
import type { WorkItemRow } from './trackers';
import { bumpWorkChanged } from './work';
import { showWorkView } from './work_view';
import type { StatusWord } from './kit/status';
import type { PullRequestRow } from './prs';

/** One mission (`store::MissionRow`). */
export interface Mission {
  id: number;
  org_id?: number | null;
  owner_person_id?: number | null;
  root_item_id?: number | null;
  name: string;
  goal: string;
  non_goals?: string | null;
  done_when?: string[];
  /** `finite` | `continuous` — tolerant of more. */
  mode: string;
  /** `draft` | `active` | `paused` | `completed` | `failed` | `cancelled`. */
  state: string;
  /** The autonomy asked for, 0–3. */
  level: number;
  plan_version: number;
  created_at: number;
  updated_at: number;
  started_at?: number | null;
  finished_at?: number | null;
  version: number;
  total?: number;
  done?: number;
  repos?: MissionRepo[];
  /** What it asks of its loop (O4); absent from a hub older than O4. */
  policy?: MissionPolicy;
  /** Whether it waits on a person, and why (G1.6, hub contract 15;
   *  `attention::MissionWait`). Absent when it waits on nobody, and from an
   *  older hub. */
  waiting_on?: MissionWait | null;
  /** What it has spent, micro-USD; filled by the list and the detail. */
  cost_micros?: number | null;
  /** The live grant's budget, micro-USD, when it sets one. */
  budget_micros?: number | null;
}

/** Why a mission waits on a person (`attention::MissionWaitReason`). */
export type MissionWaitReason = 'question' | 'sign_grant' | 'confirm';

/** `attention::MissionWait`. */
export interface MissionWait {
  reason: MissionWaitReason;
  since: number;
  open_cards: number;
}

/** `store::MissionPolicy`. The backend reads a missing field as its
 *  default, so a save sends the whole policy back with its edits on top. */
export interface MissionPolicy {
  /** `item` (each run its own session) or `lane` (a lane's tasks in one
   *  lead session); changes only while the mission is not running. */
  execution?: 'item' | 'lane';
  /** In `lane` execution, a lead hands over to a fresh one after this many tasks. */
  lane_relay_after?: number;
  /** In `lane` execution, `item`: a task's tests run after it; `lane`: one
   *  run at the lane's end answers all its tasks (M5). */
  lane_test_at?: 'item' | 'lane';
  /** In `lane` execution, `draft`: fleet pushes a lane's verified work and
   *  opens its draft PR; `off`: the lead's brief asks it to (M4). */
  lane_pr?: 'off' | 'draft';
  max_parallel?: number;
  max_retries?: number;
  require_review?: boolean;
  task_creation?: string;
  max_tasks?: number;
  max_planner_runs_per_hour?: number;
  no_progress_secs?: number;
  planner_model?: string | null;
  planner_host?: string | null;
  /** A continuous mission's timer: wake at least this often (≥ 300 s). */
  wake_every_secs?: number | null;
}

/** `store::POLICY_MAX_PARALLEL` and `POLICY_MIN_WAKE_SECS`. */
export const POLICY_MAX_PARALLEL = 8;
export const POLICY_MIN_WAKE_SECS = 300;
/** The default runs at once (`MissionPolicy::default`). */
export const POLICY_DEFAULT_PARALLEL = 2;

/** A mission's autonomy levels in words, one table for the Edit form's
 *  "Autonomy" and the grant's "Level", so a level never reads two ways on
 *  one page (`orchestrate::steps::AUTO_LEVEL` is 2; at 3 the loop also
 *  accepts the tasks it creates). A grant is 1 to 3. */
export const MISSION_LEVELS: readonly { level: number; label: string }[] = [
  { level: 0, label: 'L0 · asks for everything' },
  { level: 1, label: 'L1 · you press every step' },
  { level: 2, label: 'L2 · runs, retries and reviews by itself' },
  { level: 3, label: 'L3 · also creates tasks' },
];

/** The policy to save: the mission's own with `edits` on top, so a field
 *  the form does not show keeps its value. `wake_every_secs: null` clears
 *  the timer. */
export function policyWith(current: MissionPolicy | undefined, edits: MissionPolicy): MissionPolicy {
  const out: MissionPolicy = { ...(current ?? {}), ...edits };
  if (out.wake_every_secs == null) delete out.wake_every_secs;
  return out;
}

/** "every 10 min", "every 2 h", or `null` without a timer. */
export function wakeLabel(secs: number | null | undefined): string | null {
  if (!secs) return null;
  if (secs % 3600 === 0) return `every ${secs / 3600} h`;
  return `every ${Math.round(secs / 60)} min`;
}

export interface MissionRepo {
  project_id: number;
  name: string;
  role?: string | null;
  created_at: number;
}

export interface MissionEvent {
  id: number;
  at: number;
  kind: string;
  actor: string;
  work_item_id?: number | null;
  task_id?: number | null;
  decision_id?: string | null;
  payload?: unknown;
}

/** One node of a mission's graph (`service::work::graph::GraphNode`). */
export interface GraphNode {
  item_id: number;
  /** done | proposed | rejected | running | failed | held | doing |
   *  blocked | waiting | ready — tolerant of more. */
  state: string;
  wave: number;
  depends_on?: number[];
  waiting_for?: number[];
  /** Its done_when answer (O3); absent without lines. */
  verification?: Verification | null;
  /** Its latest attempt, when this reader may see the task. */
  attempt?: AttemptBrief | null;
  /** What git showed from its latest implement run; absent before any. */
  evidence?: RunEvidence | null;
}

/** The line a person's run-evidence override is recorded under
 *  (`service::work::gate::EVIDENCE_LINE`). */
export const EVIDENCE_LINE = 'run evidence';

/** The completion gate's run evidence (`service::work::gate::RunEvidence`):
 *  an implement item closes only on commits or files from its latest
 *  implement run, or on a person's override with a reason. */
export interface RunEvidence {
  /** present | missing | pending | overridden — tolerant of more. */
  state: string;
  task_id: number;
  commits?: number;
  files?: number;
  /** What is missing, or the person's reason. */
  detail: string;
  by?: string | null;
  at?: number | null;
}

/** Whether `e` stands between its item and done. */
export function evidenceMissing(e: RunEvidence | null | undefined): boolean {
  return e?.state === 'missing';
}

/** One done_when line's answer (`service::work::verify::CondCheck`). */
export interface CondCheck {
  line: string;
  /** ci | review | test | person — tolerant of more. */
  kind: string;
  /** pass | fail | pending. */
  state: string;
  detail: string;
  by?: string | null;
  at?: number | null;
}

export interface Verification {
  /** verified | failed | unverified. */
  state: string;
  checks: CondCheck[];
}

/** What git said about an attempt's checkout (`store::TaskEvidence`). */
export interface TaskEvidence {
  at: number;
  head?: string | null;
  base?: string | null;
  commits?: { sha: string; subject: string }[];
  commits_total?: number;
  files?: { path: string; added?: number | null; removed?: number | null }[];
  files_total?: number;
  uncommitted?: number | null;
  error?: string | null;
  /** Read mid-turn (`task_report`); the worker's Stop reads git again. */
  provisional?: boolean;
  /** Where a failed read was taken, for the loop's retry. */
  host?: string | null;
  dir?: string | null;
}

/** A node's latest attempt (`service::work::graph::AttemptBrief`). */
export interface AttemptBrief {
  task_id: number;
  role?: string | null;
  attempt?: number | null;
  state: string;
  /** The worker's own reported outcome. */
  outcome?: string | null;
  summary?: string | null;
  error?: string | null;
  evidence?: TaskEvidence | null;
  /** The subagents its worker used during it, by type (M7). */
  subagents?: Record<string, number>;
}

export interface OutsideItem {
  id: number;
  key?: string | null;
  title: string;
  status_category: string;
}

export interface MissionGraph {
  nodes?: GraphNode[];
  waves?: number;
  outside?: OutsideItem[];
}

/** `work_mission`'s answer. */
export interface MissionDetail {
  mission: Mission;
  items?: WorkItemRow[];
  events?: MissionEvent[];
  /** `running` | `blocked` | `waiting`, for an active mission only. */
  phase?: string | null;
  /** Absent from an older hub. */
  graph?: MissionGraph;
  may_change?: boolean;
  /** The loop (orchestration O4–O6); absent for a draft or finished one. */
  plan?: MissionPlan | null;
  /** A finished mission's live sessions and pull requests (G3.7); absent
   *  while it runs, and from an older hub. */
  finish?: MissionFinish | null;
  /** The live sessions on its member items the caller may see, in every
   *  state (a running mission's workers included); absent when there are
   *  none, and from an older hub. */
  sessions?: FinishSession[];
  /** Where its runs and its time went (lanes design L0); absent from an
   *  older hub. */
  stats?: MissionStats | null;
  /** Its lanes with the visible tasks each holds (lanes design L2); absent
   *  when it has none, and from an older hub. */
  lanes?: MissionLane[];
  /** What each member says it changes (lanes design L5), by item id; only
   *  members that say. Absent from an older hub. */
  touches?: Record<number, string[]>;
  /** The planner's open wait, read from its own words rather than the
   *  `events` page (review r9); `null` when it is not waiting, absent from
   *  an older hub. */
  limit_wait?: LimitWait | null;
}

/** A mission lane (`store::MissionLaneRow`): the tasks one lead session
 *  works through on one branch in one repository. */
export interface MissionLane {
  id: number;
  mission_id: number;
  name: string;
  project_id?: number | null;
  branch?: string | null;
  lead_session_id?: number | null;
  relay?: number;
  /** `idle` | `held` | `done`. */
  state: string;
  item_ids: number[];
  /** Its branch's pull request, once fleet opened or found it (M4). */
  pr_url?: string | null;
}

/** The lane a task is in, if any. */
export function laneOfItem(detail: Pick<MissionDetail, 'lanes'>, itemId: number): MissionLane | undefined {
  return (detail.lanes ?? []).find((l) => l.item_ids.includes(itemId));
}

/** A mission's run metrics (`missions::stats::MissionStats`). */
export interface MissionStats {
  items: number;
  items_done: number;
  /** Attempts by role: `implement`, `review`, `test`, `integrate`, `research`. */
  runs_by_role: Record<string, number>;
  /** Attempts in a session of their own; the rest ran headless. */
  session_runs: number;
  /** Distinct worker sessions and checkouts: each a cold start. */
  sessions: number;
  checkouts: number;
  failed_runs: number;
  /** Implement attempts past each item's first. */
  retries: number;
  /** Attempts per done item, in hundredths. */
  runs_per_done_item_x100?: number | null;
  run_secs_p50?: number | null;
  run_secs_p90?: number | null;
  item_secs_p50?: number | null;
  item_secs_p90?: number | null;
  /** First run to the last run's end, and the part of it no run was open. */
  span_secs: number;
  idle_secs: number;
  /** How long some ready work waited, seconds by cause (M3): `person`,
   *  `grant`, `limit`, `brake`, `slot`, `lane`, `touches`. They overlap.
   *  Absent from an older hub. */
  waits?: Record<string, number>;
  /** Subagents the workers started during the mission's attempts (M7). */
  subagents?: number;
}

/** One live session on a mission's member item (`missions::FinishSession`). */
export interface FinishSession {
  session_id: number;
  item_id: number;
  host_alias: string;
  tmux_name: string;
  kind: string;
  /** Its worktree's size, kB, from the host probe; absent until measured. */
  worktree_kb?: number | null;
}

/** `missions::MissionFinish`. */
export interface MissionFinish {
  sessions?: FinishSession[];
  prs?: PullRequestRow[];
}

/** One next step of the loop (`orchestrate::steps::Step`). */
export interface MissionStep {
  /** `run` | `retry` | `review` | `test` | `integrate` | `close` | `complete` | `ask`. */
  kind: string;
  item_id?: number | null;
  role?: string | null;
  reason: string;
  context?: string | null;
  /** The loop may take it under a grant; an ask is a person's only. */
  auto: boolean;
}

/** One card of the confirm queue (`store::CardRow`). */
export interface MissionCard {
  id: number;
  mission_id: number;
  decision_id: string;
  /** `planner` | `loop`. */
  source: string;
  kind: string;
  work_item_id?: number | null;
  payload?: Record<string, unknown> | null;
  /** `open` | `applied` | `dismissed` | `refused` | `stale`. */
  state: string;
  note?: string | null;
  created_at: number;
  decided_at?: number | null;
  decided_by?: string | null;
}

/** A person's signature on what the loop may do (`store::GrantRow`). */
export interface MissionGrant {
  id: number;
  mission_id: number;
  plan_version: number;
  level: number;
  granted_by: string;
  hosts?: string[] | null;
  budget_micros?: number | null;
  max_parallel?: number | null;
  /** The login its runs bill (redesign 8.7); absent = the host's own. */
  profile?: string | null;
  created_at: number;
  expires_at: number;
  revoked_at?: number | null;
  /** It lasts until the mission completes (a finite mission's, with a
   *  budget), not for some hours; `expires_at` is then far off. */
  until_done?: boolean;
}

export interface MissionAutonomy {
  asked: number;
  ceiling: number;
  effective: number;
  grant?: MissionGrant | null;
  why: string;
  enabled: boolean;
}

export interface MissionPlan {
  steps?: MissionStep[];
  cards?: MissionCard[];
  autonomy: MissionAutonomy;
  cost_micros: number;
  counts: { total: number; open: number; last_activity_at?: number | null };
}

export interface StepResult {
  step: MissionStep;
  ok: boolean;
  detail: string;
  task_id?: number | null;
}

/** The key `start_mission_wave` takes for one step (`run:12`). */
export function stepKey(s: MissionStep): string {
  return `${s.kind}:${s.item_id ?? 0}`;
}

/** A step as a short line. */
export function stepLine(s: MissionStep): string {
  const verb: Record<string, string> = {
    run: 'Run',
    retry: 'Retry',
    review: 'Review',
    test: 'Test',
    integrate: 'Integrate',
    close: 'Close',
    complete: 'Complete the mission',
    ask: 'Ask',
  };
  return `${verb[s.kind] ?? s.kind}: ${s.reason}`;
}

/** What a card asks, in a sentence. */
export function cardLine(c: MissionCard): string {
  const p = (c.payload ?? {}) as Record<string, unknown>;
  const item = c.work_item_id != null ? ` task ${c.work_item_id}` : '';
  switch (c.kind) {
    case 'create': {
      const tree = Array.isArray(p.tree) ? (p.tree as { title?: string }[]) : [];
      const titles = tree.map((t) => t.title ?? '?');
      return `Create ${titles.length} task${titles.length === 1 ? '' : 's'}: ${titles.join(', ')}`;
    }
    case 'ask':
      return String(p.question ?? 'A question');
    case 'add_dep':
      return `Make${item} wait for ${String(p.depends_on ?? '?')}`;
    case 'remove_dep':
      return `Stop${item} waiting for ${String(p.depends_on ?? '?')}`;
    case 'run':
      return `Run${item}${p.role ? ` (${String(p.role)})` : ''}`;
    case 'retry':
      return `Retry${item}${p.note ? `: ${String(p.note)}` : ''}`;
    case 'complete':
      return 'Complete the mission';
    default:
      return `${c.kind.replace(/_/g, ' ')}${item}`;
  }
}

/** Dollars from micro-USD, two places. */
export function dollars(micros: number): string {
  return `$${(micros / 1e6).toFixed(2)}`;
}

/** What `save_mission` writes; on a change every field is optional. */
export interface MissionInput {
  name?: string;
  goal?: string;
  non_goals?: string;
  done_when?: string[];
  mode?: string;
  level?: number;
  org_id?: number;
  policy?: MissionPolicy;
}

/** The lifecycle moves a person may make from each state, in button order. */
export const MISSION_MOVES: Record<string, readonly string[]> = {
  draft: ['active', 'cancelled'],
  active: ['paused', 'completed', 'failed', 'cancelled'],
  paused: ['active', 'completed', 'failed', 'cancelled'],
};

const MOVE_LABEL: Record<string, string> = {
  active: 'Start',
  paused: 'Pause',
  completed: 'Complete',
  failed: 'Mark failed',
  cancelled: 'Cancel',
};

/** The button label for a move to `state`. */
export function moveLabel(from: string, to: string): string {
  if (from === 'paused' && to === 'active') return 'Resume';
  if (isFinal(from) && to === 'paused') return 'Reopen';
  return MOVE_LABEL[to] ?? to;
}

/** The moves that end a mission. They sit in the ⋯ menu
 *  beside Edit and Pause, each behind a confirm (redesign parity row P19). */
export const FINAL_MOVES: readonly string[] = ['completed', 'failed', 'cancelled'];

/** A state's moves split for the mission header: Start, Pause and Resume stay
 *  buttons; Complete, Mark failed and Cancel go to the ⋯ menu. */
export function splitMoves(state: string): { inline: string[]; menu: string[] } {
  const all = MISSION_MOVES[state] ?? [];
  return {
    inline: all.filter((to) => !FINAL_MOVES.includes(to)),
    menu: all.filter((to) => FINAL_MOVES.includes(to)),
  };
}

/** The confirm line before a move from the ⋯ menu ends a mission. */
export function finalMoveQuestion(name: string, to: string): string {
  switch (to) {
    case 'completed':
      return `Complete ${name}? It stops changing; its tasks stay.`;
    case 'failed':
      return `Mark ${name} failed? It stops changing; its tasks stay.`;
    default:
      return `Cancel ${name}? It stops changing; its tasks stay.`;
  }
}

/** A mission that no longer changes. */
/** Why a mission waits on a person, in words (`MissionWait.reason`). */
export const WAIT_WORDS: Record<string, string> = {
  question: 'Asks a question',
  sign_grant: 'Grant needs signing',
  confirm: 'A step waits for your OK',
};

export function isFinal(state: string): boolean {
  return state === 'completed' || state === 'failed' || state === 'cancelled';
}

/** The state as a person reads it, with the loop's phase when it runs. */
export function stateLabel(state: string, phase?: string | null): string {
  const base = state.charAt(0).toUpperCase() + state.slice(1);
  return phase ? `${base} · ${phase}` : base;
}

/** `3/7 done`, or nothing for an empty mission. */
export function progressLabel(m: Pick<Mission, 'total' | 'done'>): string {
  const total = m.total ?? 0;
  return total > 0 ? `${m.done ?? 0}/${total} done` : '';
}

/** The non-empty lines of a textarea, as `done_when` rows. */
export function doneWhenRows(text: string): string[] {
  return text
    .split('\n')
    .map((l) => l.trim())
    .filter((l) => l.length > 0);
}

/** A node's state as one of the manual's six status words, and the reason
 *  after " · " when the word alone would hide what the node waits on. The
 *  dot's colour is `toneOf` (mission_graph.ts); no glyph prefixes. */
const NODE_WORDS: Record<string, [StatusWord, string | null]> = {
  done: ['Done', null],
  running: ['Working', null],
  doing: ['Working', null],
  verifying: ['Working', 'verifying'],
  failed: ['Failed', null],
  blocked: ['Failed', 'blocked'],
  proposed: ['Needs you', 'proposed'],
  held: ['Paused', null],
  waiting: ['Idle', 'waiting'],
  ready: ['Idle', 'ready'],
  rejected: ['Idle', 'rejected'],
};

/** A node's state in words: "Working", "Needs you · proposed". */
export function nodeLabel(state: string): string {
  const [word, why] = NODE_WORDS[state] ?? ['Idle', state];
  return why ? `${word} · ${why}` : word;
}

/** A node's state as a count's noun ("2 proposed", "1 working"): the reason
 *  when there is one, else the word. */
export function nodeCountWord(state: string): string {
  const [word, why] = NODE_WORDS[state] ?? ['Idle', state];
  return why ?? word.toLowerCase();
}

/** Node states a mission is working on now (a run or a person's task in
 *  progress): its current steps. */
const WORKING = new Set(['running', 'doing']);

/** Whether `detail`'s mission waits on a person: an open card in the
 *  confirm queue, or a next step only a person takes (`ask`). */
export function waitsOnPerson(detail: Pick<MissionDetail, 'plan'>): boolean {
  const plan = detail.plan;
  return (plan?.cards ?? []).some((c) => c.state === 'open') || (plan?.steps ?? []).some((s) => s.kind === 'ask');
}

/** The nodes that carry Comet trails (redesign step 9.12): the current
 *  steps of an active mission, and none while it waits on a person (the
 *  manual: no loader while waiting on a person). */
export function trailNodes(detail: MissionDetail): Set<number> {
  if (detail.mission.state !== 'active' || waitsOnPerson(detail)) return new Set();
  return new Set((detail.graph?.nodes ?? []).filter((n) => WORKING.has(n.state)).map((n) => n.item_id));
}

/** A running mission at a glance, for Control (redesign step 9.12): the
 *  title of its current step (the first task it is working on), whether it
 *  waits on a person, and whether that step carries Comet trails. */
export interface MissionNow {
  id: number;
  name: string;
  step: string | null;
  waiting: boolean;
  trails: boolean;
  /** Its live child sessions (`MissionDetail.sessions`); 0 from an older hub. */
  sessions: number;
}

export function missionNow(detail: MissionDetail): MissionNow {
  const nodes = trailNodes(detail);
  const working = (detail.graph?.nodes ?? []).find((n) => WORKING.has(n.state));
  const item = working ? (detail.items ?? []).find((i) => i.id === working.item_id) : undefined;
  return {
    id: detail.mission.id,
    name: detail.mission.name,
    step: item ? item.title : null,
    waiting: waitsOnPerson(detail),
    trails: working !== undefined && nodes.has(working.item_id),
    sessions: (detail.sessions ?? []).length,
  };
}

/** The graph's nodes by wave, W1 first; items the graph leaves out (an
 *  older hub) land in one wave of their own. */
export function wavesOf(detail: MissionDetail): { wave: number; nodes: GraphNode[] }[] {
  const nodes = detail.graph?.nodes ?? [];
  const known = new Set(nodes.map((n) => n.item_id));
  const rest: GraphNode[] = (detail.items ?? [])
    .filter((i) => !known.has(i.id))
    .map((i) => ({ item_id: i.id, state: i.status_category === 'done' ? 'done' : 'ready', wave: 1 }));
  const by = new Map<number, GraphNode[]>();
  for (const n of [...nodes, ...rest]) {
    const w = by.get(n.wave) ?? [];
    w.push(n);
    by.set(n.wave, w);
  }
  return [...by.entries()].sort((a, b) => a[0] - b[0]).map(([wave, ns]) => ({ wave, nodes: ns }));
}

/** The proposals waiting for a decision. */
export function openProposals(detail: MissionDetail): number[] {
  return (detail.items ?? []).filter((i) => i.proposal_state === 'proposed').map((i) => i.id);
}

const VERIFIED_LABEL: Record<string, string> = {
  verified: 'Verified',
  failed: 'Not met',
  unverified: 'Unverified',
};

/** A verification's state in words. */
export function verificationLabel(state: string): string {
  return VERIFIED_LABEL[state] ?? state;
}

/** A check's state as one glyph. */
export function checkGlyph(state: string): string {
  return state === 'pass' ? '✓' : state === 'fail' ? '✕' : '○';
}

/** May a person record a check of this line from the card? A line fleet
 *  derives (CI, a run) is checkable too, when it is still open. */
export function checkable(c: CondCheck): boolean {
  return c.state !== 'pass';
}

/** An attempt in one line: `implement #2 · done · reported partial ·
 *  3 commits, 5 files`. The report is the worker's word; the counts are git's. */
export function attemptLine(a: AttemptBrief): string {
  const parts = [`${a.role ?? 'run'}${a.attempt ? ` #${a.attempt}` : ''}`, a.state];
  if (a.outcome) parts.push(`reported ${a.outcome}`);
  const ev = a.evidence;
  if (ev) {
    if (ev.error) parts.push(`git: ${ev.error}`);
    else {
      const c = ev.commits_total ?? 0;
      const f = ev.files_total ?? 0;
      parts.push(`${c} commit${c === 1 ? '' : 's'}, ${f} file${f === 1 ? '' : 's'}`);
      if (ev.uncommitted) parts.push(`${ev.uncommitted} uncommitted`);
    }
  }
  const sub = subagentsText(a.subagents);
  if (sub) parts.push(sub);
  return parts.join(' · ');
}

/** PURE: "3 subagents (Explore 2, general-purpose 1)", the most used first;
 *  null with none (M7). */
export function subagentsText(by: Record<string, number> | null | undefined): string | null {
  const rows = Object.entries(by ?? {}).filter(([, n]) => n > 0);
  const total = rows.reduce((a, [, n]) => a + n, 0);
  if (total === 0) return null;
  const kinds = rows
    .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
    .map(([t, n]) => `${t} ${n}`)
    .join(', ');
  return `${total} subagent${total === 1 ? '' : 's'} (${kinds})`;
}

/** One log row as a sentence. */
export function eventSentence(e: MissionEvent): string {
  const p = (e.payload ?? {}) as Record<string, unknown>;
  switch (e.kind) {
    case 'created':
      return 'Created';
    case 'state':
      return `${String(p.from ?? '?')} → ${String(p.to ?? '?')}`;
    case 'updated': {
      const fields = Array.isArray(p.fields) ? (p.fields as unknown[]).map(String) : [];
      return fields.length ? `Changed ${fields.join(', ')}` : 'Saved, nothing changed';
    }
    case 'repo_added':
      return `Repo ${String(p.project_id ?? '')} allowed${p.role ? ` (${String(p.role)})` : ''}`;
    case 'repo_removed':
      return `Repo ${String(p.project_id ?? '')} removed`;
    case 'item_added':
      return `Task ${e.work_item_id ?? ''} added`;
    case 'item_removed':
      return `Task ${e.work_item_id ?? ''} removed`;
    case 'dep_added':
      return `Task ${e.work_item_id ?? ''} waits for ${String(p.depends_on ?? '')}`;
    case 'dep_removed':
      return `Task ${e.work_item_id ?? ''} no longer waits for ${String(p.depends_on ?? '')}`;
    case 'held':
      return `Task ${e.work_item_id ?? ''} held`;
    case 'released':
      return `Task ${e.work_item_id ?? ''} released`;
    case 'done_when': {
      const lines = Array.isArray(p.lines) ? (p.lines as unknown[]).length : 0;
      return `Task ${e.work_item_id ?? ''} has ${lines} condition${lines === 1 ? '' : 's'}`;
    }
    case 'verify':
      return `${String(p.line ?? '')} ${p.ok ? 'checked' : 'found not met'} on task ${e.work_item_id ?? ''}`;
    case 'step':
      return `${String(p.step ?? 'step')}: ${String(p.detail ?? '')}`;
    case 'refused':
      return `Refused: ${String(p.why ?? p.detail ?? '')}`;
    case 'planned':
      return `Asked the planner (${String(p.why ?? '')})`;
    case 'limit_wait':
      return limitWaitSentence(p as unknown as LimitWait);
    case 'limit_cleared':
      return `The planner answered on ${loginWords(p as unknown as NonNullable<LimitWait['login']>)}`;
    case 'planner_signed_out':
      // Every login the planner may use is signed out (review r10): the loop
      // asks again once one is signed in.
      return `The planner could not be asked: ${String(p.why ?? 'every login it may use is signed out')}`;
    case 'planner_failed':
      // The ask was made and got no answer (w05-2): the loop asks again later.
      return `The planner gave no answer: ${String(p.why ?? '')}`;
    case 'card':
      return `Card ${String(p.card_id ?? '')} ${String(p.state ?? '')}`;
    case 'grant': {
      const span = p.until_done ? 'until the mission completes' : `for ${String(p.hours ?? '?')} h`;
      // `lifted_from`: the ask the grant lifts while it holds (review r8);
      // `raised_from`: an older hub's grant, which raised it for good.
      const raised =
        typeof p.lifted_from === 'number'
          ? ` (lifts the ask from L${p.lifted_from} while it holds)`
          : typeof p.raised_from === 'number'
            ? ` (raised the ask from L${p.raised_from})`
            : '';
      return `Granted L${String(p.level ?? '?')} ${span}${raised}`;
    }
    case 'revoked':
      return 'Grant revoked';
    case 'access_check': {
      // What the grant's runs can reach (access review F6): the hosts and
      // logins checked, the MCP servers shared into a login, what waits on
      // a person (one ask card says what).
      const targets = Array.isArray(p.targets) ? (p.targets as Record<string, unknown>[]) : [];
      const shared = targets.flatMap((t) => (Array.isArray(t.shared) ? (t.shared as unknown[]).map(String) : []));
      const problems = typeof p.problems === 'number' ? p.problems : 0;
      const checked = `Checked access on ${targets.length} host${targets.length === 1 ? '' : 's'}`;
      const share = shared.length ? `; shared ${[...new Set(shared)].join(', ')} with the run's login` : '';
      return `${checked}${share}${problems ? `; ${problems} ${problems === 1 ? 'thing needs' : 'things need'} you` : '; all reachable'}`;
    }
    case 'budget':
    case 'no_progress':
      return `Paused: ${String(p.why ?? '')}`;
    case 'account_limit':
      // The loop holds its runs (review w03-5): say why, not just the kind.
      return p.why ? `Waiting for the account: ${String(p.why)}` : 'Waiting for the account';
    case 'integration': {
      // One integration names every branch it merges; older events a pair.
      const items = Array.isArray(p.items) ? (p.items as unknown[]).map(String) : [];
      if (items.length > 1) {
        return `Tasks ${items.slice(0, -1).join(', ')} and ${items[items.length - 1]} need one integration`;
      }
      return `Tasks ${String(p.a ?? '')} and ${String(p.b ?? '')} conflict`;
    }
    case 'note':
      return String(p.text ?? 'Note');
    case 'digest':
      return 'Older events, summarised';
    default:
      return e.kind.replace(/_/g, ' ');
  }
}

/** A request to show the Work view's Missions tab, and one mission in it
 *  when `id` is set (a "Sent to a mission" chip in Control, redesign 9.3).
 *  WorkTree switches to the tab; WorkMissions opens the mission and clears
 *  the request. */
export const missionOpenRequest = writable<{ id: number | null } | null>(null);

/** Open one mission in Work, from wherever it is named (Control, Today). */
export function openMission(id: number): void {
  showWorkView();
  missionOpenRequest.set({ id });
}

/** A mission's live sessions (`detail.sessions`) by the member item each
 *  works on, in the hub's order. Empty from an older hub. */
export function sessionsByItem(detail: Pick<MissionDetail, 'sessions'> | null | undefined): Map<number, FinishSession[]> {
  const out = new Map<number, FinishSession[]>();
  for (const s of detail?.sessions ?? []) {
    const list = out.get(s.item_id);
    if (list) list.push(s);
    else out.set(s.item_id, [s]);
  }
  return out;
}

/** The task id the Work view opens a mission's member item by. */
export const missionTaskId = (itemId: number): string => `item:${itemId}`;

/** The Missions tab in Work, no mission picked. */
export function openMissionsTab(): void {
  showWorkView();
  missionOpenRequest.set({ id: null });
}

export function listMissions(): Promise<Result<Mission[]>> {
  return invokeCmd<Mission[]>('work_missions', { args: {} });
}

export function getMission(missionId: number, beforeEvent?: number): Promise<Result<MissionDetail>> {
  return invokeCmd<MissionDetail>('work_mission', {
    args: { mission_id: missionId, ...(beforeEvent != null ? { before_event: beforeEvent } : {}) },
  });
}

async function changed<T>(p: Promise<Result<T>>): Promise<Result<T>> {
  const r = await p;
  if (r.ok) bumpWorkChanged();
  return r;
}

/** A new draft (rooted at `itemId`, else at a new task of its name). */
export function createMission(input: MissionInput, itemId?: number): Promise<Result<Mission>> {
  return changed(
    invokeCmd<Mission>('save_mission', {
      args: { mission: input, ...(itemId != null ? { item_id: itemId } : {}) },
    }),
  );
}

export function updateMission(
  missionId: number,
  input: MissionInput,
  expectedVersion?: number,
): Promise<Result<Mission>> {
  return invokeCmd<Mission>('save_mission', {
    args: {
      mission_id: missionId,
      mission: input,
      ...(expectedVersion != null ? { expected_version: expectedVersion } : {}),
    },
  });
}

/** `ciOverride`: a person completes the mission despite failing CI on its
 *  pull requests (the refusal is `E_CI_FAILING`). */
export function setMissionState(
  missionId: number,
  state: string,
  expectedVersion?: number,
  ciOverride?: boolean,
): Promise<Result<Mission>> {
  return invokeCmd<Mission>('set_mission_state', {
    args: {
      mission_id: missionId,
      state,
      ...(expectedVersion != null ? { expected_version: expectedVersion } : {}),
      ...(ciOverride ? { ci_override: true } : {}),
    },
  });
}

export function setMissionRepo(
  missionId: number,
  projectId: number,
  on: boolean,
  role?: string,
): Promise<Result<Mission>> {
  const r = role?.trim();
  return invokeCmd<Mission>('set_mission_repo', {
    args: { mission_id: missionId, project_id: projectId, on, ...(r ? { role: r } : {}) },
  });
}

export function setMissionItem(missionId: number, itemId: number, on: boolean): Promise<Result<Mission>> {
  return changed(
    invokeCmd<Mission>('set_mission_item', { args: { mission_id: missionId, item_id: itemId, on } }),
  );
}

/** Put a member task in the mission lane named `lane`, or take it out of
 *  its lane with `null` (lanes design L2). */
export function setMissionLane(missionId: number, itemId: number, lane: string | null): Promise<Result<Mission>> {
  return changed(
    invokeCmd<Mission>('set_mission_item', {
      args: { mission_id: missionId, item_id: itemId, on: true, lane: lane?.trim() ?? '' },
    }),
  );
}

export function deleteMission(missionId: number): Promise<Result<{ removed: number }>> {
  return changed(invokeCmd<{ removed: number }>('delete_mission', { args: { mission_id: missionId } }));
}

/** What a graph write answers. */
export interface GraphChange {
  item_id: number;
  changed: boolean;
}

export function setWorkDep(itemId: number, dependsOn: number, on: boolean): Promise<Result<GraphChange>> {
  return invokeCmd<GraphChange>('set_work_dep', { args: { item_id: itemId, depends_on: dependsOn, on } });
}

export function setWorkHold(itemId: number, on: boolean): Promise<Result<GraphChange>> {
  return invokeCmd<GraphChange>('set_work_hold', { args: { item_id: itemId, on } });
}

export function acceptWorkProposals(itemIds: number[]): Promise<Result<WorkItemRow[]>> {
  return changed(invokeCmd<WorkItemRow[]>('accept_work_proposals', { args: { item_ids: itemIds } }));
}

export function undoWorkAccept(itemIds: number[]): Promise<Result<WorkItemRow[]>> {
  return changed(invokeCmd<WorkItemRow[]>('undo_work_accept', { args: { item_ids: itemIds } }));
}

/** What `set_work_done_when` and `verify_work_item` answer. */
export interface VerifyOutcome {
  item_id: number;
  changed: boolean;
  verification?: Verification | null;
}

export function setWorkDoneWhen(itemId: number, lines: string[]): Promise<Result<VerifyOutcome>> {
  return invokeCmd<VerifyOutcome>('set_work_done_when', { args: { item_id: itemId, done_when: lines } });
}

/** A person accepts an implement run that left no commits or files, and
 *  says why (the reason is required). */
export function overrideRunEvidence(itemId: number, reason: string): Promise<Result<VerifyOutcome>> {
  return verifyWorkItem(itemId, EVIDENCE_LINE, true, reason);
}

export function verifyWorkItem(itemId: number, line: string, ok: boolean, note?: string): Promise<Result<VerifyOutcome>> {
  const n = note?.trim();
  return invokeCmd<VerifyOutcome>('verify_work_item', {
    args: { item_id: itemId, line, ok, ...(n ? { note: n } : {}) },
  });
}

/** What `start_mission_wave` answers. */
export interface StartOutcome {
  mission_id: number;
  results?: StepResult[];
}

/** Take the mission's next steps, or the one `step` names (`run:12`). */
export function startMissionWave(missionId: number, step?: string): Promise<Result<StartOutcome>> {
  return changed(
    invokeCmd<StartOutcome>('start_mission_wave', {
      args: { mission_id: missionId, ...(step ? { step } : {}) },
    }),
  );
}

export function retryWorkItem(itemId: number, note?: string): Promise<Result<StepResult>> {
  const n = note?.trim();
  return changed(invokeCmd<StepResult>('retry_work_item', { args: { item_id: itemId, ...(n ? { note: n } : {}) } }));
}

/** The planner waiting on a usage limit (`orchestrate::limit::LimitWait`):
 *  one login's, or the mission's when `login` is absent. */
export interface LimitWait {
  login?: { host: string; profile?: string | null } | null;
  /** When the planner may be asked again, Unix seconds. */
  resets_at: number;
  /** `false`: nothing said when it resets, `resets_at` is fleet's guess. */
  reset_known: boolean;
  /** Claude Code's own words for the reset ("resets 3pm (Europe/Bratislava)"). */
  said?: string | null;
  why: string;
}

export interface PlanOutcome {
  mission_id: number;
  cards?: MissionCard[];
  refused?: string | null;
  /** The planner is waiting on a usage limit: the mission's wait when every
   *  login it may use is at its limit (no `login`), else the last login's
   *  when the ask's tries ran out while another login has headroom. */
  waiting?: LimitWait | null;
}

function loginWords(l: NonNullable<LimitWait['login']>): string {
  return l.profile ? `profile ${l.profile} on ${l.host}` : `${l.host}'s own login`;
}

/** "15:00", or "Oct 20, 15:00" when the reset is not today. */
function resetWords(at: number, now: number): string {
  const d = new Date(at * 1000);
  const time = d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
  return d.toDateString() === new Date(now * 1000).toDateString()
    ? time
    : `${d.toLocaleDateString([], { month: 'short', day: 'numeric' })}, ${time}`;
}

/** A `limit_wait` event in words: "Waiting on the usage limit of mac's own
 *  login, resets 15:00". */
export function limitWaitSentence(w: LimitWait, now = Date.now() / 1000): string {
  const whose = w.login ? `the usage limit of ${loginWords(w.login)}` : 'a usage limit on every login';
  const when = w.reset_known ? `resets ${resetWords(w.resets_at, now)}` : `asks again at ${resetWords(w.resets_at, now)}`;
  const said = !w.reset_known && w.said ? ` (Claude: ${w.said})` : '';
  return `Waiting on ${whose}, ${when}${said}`;
}

/** The planner's open wait, when its newest word on the mission (of its runs
 *  and waits) is a `limit_wait`: the mission's state "waiting on a limit". */
export function plannerLimitWait(detail: Pick<MissionDetail, 'events' | 'limit_wait'>): LimitWait | null {
  // The hub's own reading (review r9): a busy log can push the wait off the
  // `events` page. An older hub leaves it out, and the page is read.
  if (detail.limit_wait !== undefined) {
    const w = detail.limit_wait;
    return w && typeof w.resets_at === 'number' ? w : null;
  }
  // `limit_cleared`: a later login of the same ask answered (review r8).
  // `planner_signed_out`: a later ask refused for signed-out logins (review r10).
  const words = ['planned', 'limit_wait', 'limit_cleared', 'planner_signed_out', 'planner_failed'];
  const last = (detail.events ?? []).find((e) => words.includes(e.kind));
  if (last?.kind !== 'limit_wait' || !last.payload) return null;
  const w = last.payload as unknown as LimitWait;
  return typeof w.resets_at === 'number' ? w : null;
}

/** The planner could not be asked: every login it may use is at its usage
 *  limit (`PlanOutcome.waiting`). Not a failure; it is asked again then.
 *  A wait naming one login is the ask's tries running out while another
 *  login has headroom (review r8): only that login is at its limit. */
export function plannerWaiting(w: LimitWait, now = Date.now() / 1000): HumanError {
  const at = resetWords(w.resets_at, now);
  if (w.login) {
    return {
      title: 'The planner hit a usage limit',
      text: `Only ${loginWords(w.login)} is at its usage limit${w.reset_known ? ` until ${at}` : ''}. Fleet asks the planner again on a login with headroom.`,
      details: w.why,
    };
  }
  return {
    title: 'The planner is waiting on a usage limit',
    text: w.reset_known
      ? `Its Claude accounts are at their usage limit until ${at}. Fleet asks the planner again then, or sooner on a login with headroom.`
      : `Its Claude accounts are at their usage limit${w.said ? ` (${w.said})` : ''}. Fleet asks the planner again at ${at}, or sooner on a login with headroom.`,
    details: w.why,
  };
}

export function planMission(missionId: number): Promise<Result<PlanOutcome>> {
  return invokeCmd<PlanOutcome>('plan_mission', { args: { mission_id: missionId } });
}

/** Apply (`ok`) or dismiss a card; a question is answered with `note`. */
export function decideMissionCard(cardId: number, ok: boolean, note?: string): Promise<Result<MissionCard>> {
  const n = note?.trim();
  return changed(
    invokeCmd<MissionCard>('decide_mission_card', { args: { card_id: cardId, ok, ...(n ? { note: n } : {}) } }),
  );
}

export interface GrantInput {
  level: number;
  hours?: number;
  budget_cents?: number;
  /** Until the mission completes instead of `hours`: a finite mission
   *  only, and only with `budget_cents`. */
  until_done?: boolean;
  hosts?: string[];
  max_parallel?: number;
  /** A credential profile on the run's host; omitted = the host's own. */
  profile?: string;
}

export function grantMission(missionId: number, g: GrantInput): Promise<Result<MissionGrant>> {
  return invokeCmd<MissionGrant>('grant_mission', { args: { mission_id: missionId, ...g } });
}

/** When a grant runs out, in words a person can place: "15:10" today,
 *  "Thu 15:10" within the week, else "4 Nov 15:10". A 72 h grant's "until
 *  15:10" named no day. */
export function untilWords(expiresAt: number, now = Date.now() / 1000): string {
  const d = new Date(expiresAt * 1000);
  const time = d.toLocaleTimeString([], { hour: '2-digit', minute: '2-digit', hourCycle: 'h23' });
  const n = new Date(now * 1000);
  const sameDay = d.getFullYear() === n.getFullYear() && d.getMonth() === n.getMonth() && d.getDate() === n.getDate();
  if (sameDay) return time;
  const days = (expiresAt - now) / 86_400;
  if (days > -1 && days < 6) return `${d.toLocaleDateString([], { weekday: 'short' })} ${time}`;
  return `${d.toLocaleDateString([], { day: 'numeric', month: 'short' })} ${time}`;
}

/** A grant would let the mission run by itself: the loop is on, it asks for
 *  more than a person's press (L2+), the fleet's ceiling allows it, and no
 *  live grant signs it. Mirrors the phone's `grantAsk`. */
export function grantWouldHelp(a: MissionAutonomy | null | undefined, now = Date.now() / 1000): boolean {
  if (!a || !a.enabled) return false;
  const live = a.grant && a.grant.revoked_at == null && (a.grant.until_done || a.grant.expires_at > now);
  return !live && a.asked >= 2 && a.effective < a.asked && a.ceiling >= a.asked;
}

/** The longest grant in hours: a week, the hub's `GRANT_MAX_SECS`. */
export const GRANT_MAX_HOURS = 168;

/** What is wrong with the grant's Hours, or null for whole hours from 1 to
 *  a week. Empty is not "the default": the hub would sign its 8 h while
 *  the button said "Sign the grant"; 1.5 fails its whole-hours field and
 *  past a week it refuses. */
export function grantHoursProblem(hours: number | null | undefined): string | null {
  return typeof hours === 'number' && Number.isInteger(hours) && hours >= 1 && hours <= GRANT_MAX_HOURS
    ? null
    : `Whole hours, 1 to ${GRANT_MAX_HOURS}.`;
}

/** The grant form's button, every term on it as the phone's sheet says
 *  them: "Sign L2 for 8 h, up to $20", "Sign L2 until it completes, up to
 *  $20", "Sign L2 for 8 h, no cap". A bad or missing term reads "Sign the
 *  grant", the form says what is wrong. */
export function grantSignLabel(level: number, span: { hours: number | null } | { untilDone: true }, budgetMicros: number | undefined): string {
  const when = 'untilDone' in span ? 'until it completes' : grantHoursProblem(span.hours) === null ? `for ${span.hours} h` : null;
  if (!when) return 'Sign the grant';
  const cap = budgetMicros !== undefined && budgetMicros > 0 ? `up to ${dollars(budgetMicros)}` : 'untilDone' in span ? null : 'no cap';
  if (cap === null) return 'Sign the grant';
  return `Sign L${level} ${when}, ${cap}`;
}

/** What to tell the person when a grant asked to last until the mission
 *  completes came back as an hours grant: a hub before grants until done
 *  drops `until_done` and signs its default hours (review r8). `null` when
 *  the grant is what was asked. */
export function grantSpanNotice(askedUntilDone: boolean, g: Pick<MissionGrant, 'until_done' | 'created_at' | 'expires_at'>): string | null {
  if (!askedUntilDone || g.until_done) return null;
  const hours = Math.round((g.expires_at - g.created_at) / 3600);
  return `This hub cannot grant until the mission completes: it signed a grant for ${hours} h instead. Update fleet-hub, or revoke the grant.`;
}

export function revokeMissionGrant(missionId: number): Promise<Result<number>> {
  return invokeCmd<number>('revoke_mission_grant', { args: { mission_id: missionId } });
}

/** Pause every active mission this person may change, and end their grants. */
export function pauseAllMissions(): Promise<Result<number[]>> {
  return changed(invokeCmd<number[]>('pause_all_missions', { args: {} }));
}

// ── Errors in words (redesign step 1.3) ──
//
// A planner that could not run, or whose answer was refused, says what
// happened and what to do in plain words, with Retry; the raw code and
// message stay one click away under Details. No settings key reaches the
// user's text: the backend's "(orchestrator.max_level)"-style hints are for
// the log, and Details still carries them.

/** A failure as the Missions view shows it. */
export interface HumanError {
  /** One bold line: what happened. */
  title: string;
  /** What it means and what to do next. */
  text: string;
  /** The raw code and message, for Details. */
  details: string;
}

/** Text with any parenthesised settings key, like "(orchestrator.enabled)"
 *  or "(policy.max_planner_runs_per_hour)", taken out. */
export function withoutConfigKeys(text: string): string {
  return text
    .replace(/\s*\((?:[a-z][a-z0-9_]*\.)+[a-z][a-z0-9_]*\)/g, '')
    .replace(/\s{2,}/g, ' ')
    .trim();
}

const capital = (s: string) => (s ? s[0].toUpperCase() + s.slice(1) : s);
const sentence = (s: string) => {
  const t = capital(withoutConfigKeys(s));
  return t && !/[.!?]$/.test(t) ? `${t}.` : t;
};

/** `plan_mission` failed: why the planner could not run, in words. */
export function plannerError(e: { code: string; message: string }): HumanError {
  const details = `${e.code} · ${e.message}`;
  const title = "The planner couldn't run";
  const m = e.message;
  let hit: RegExpMatchArray | null;
  if (e.code === 'E_LIMIT' && (hit = m.match(/ran (\d+) times? in the last hour/))) {
    return {
      title,
      text: `It already ran ${hit[1]} times in the last hour, the most this mission allows. Try again later.`,
      details,
    };
  }
  if ((hit = m.match(/^Claude login expired on (.+?): run `(.+?)` there/))) {
    return {
      title: "The planner's Claude login has expired",
      text: `Claude Code on ${hit[1]} is signed out, so the planner can't run. Run ${hit[2]} there, then retry.`,
      details,
    };
  }
  if ((hit = m.match(/^claude is not on (.+?)'s PATH/))) {
    return { title, text: `Claude Code isn't installed on ${hit[1]}, so the planner has nowhere to run.`, details };
  }
  if ((hit = m.match(/^the planner on (.+?) gave no answer/))) {
    return { title, text: `The planner on ${hit[1]} finished without an answer. Retry, or look at Details.`, details };
  }
  if (e.code === 'E_SSH' || e.code === 'E_SSH_TIMEOUT' || e.code === 'E_HOST_OFFLINE') {
    return { title, text: "Fleet couldn't reach the planner's host. Check that it is online, then retry.", details };
  }
  if (e.code === 'E_HUB_UNREACHABLE' || e.code === 'E_HUB_TIMEOUT') {
    return { title, text: "The hub didn't answer. Your missions are unchanged; retry when it is back.", details };
  }
  if (e.code === 'E_INVALID_STATE' && /\bis (completed|failed|cancelled)$/.test(m)) {
    return { title, text: 'This mission has ended, so there is nothing left to plan.', details };
  }
  return { title, text: sentence(m) || 'Something went wrong. Retry, or look at Details.', details };
}

/** Claude Code's own words for a run with no usable login. */
const SIGNED_OUT = /login expired|run \/login|invalid api key|not logged in|oauth token has (?:expired|been revoked)/i;

/** The planner ran but its answer could not be used (`PlanOutcome.refused`). */
export function plannerRefusal(why: string): HumanError {
  // A hub before 0.6.1 hands Claude Code's own "Login expired · Run /login"
  // back as a refused answer; it is a signed-out host, not a bad answer.
  if (SIGNED_OUT.test(why)) {
    return {
      title: "The planner's Claude login has expired",
      text: "Claude Code on the planner's host is signed out. Run claude /login there, then retry.",
      details: why,
    };
  }
  return {
    title: "The planner's answer couldn't be used",
    text: 'Nothing was changed. Retry to ask again; Details shows what was wrong with the answer.',
    details: why,
  };
}

// ── Autonomy in words (redesign step 1.8) ──

/** The header's autonomy: what applies, what bounds it, and the one hint
 *  that says how to change it, all without a settings key. */
export interface AutonomyWords {
  /** "Runs at L1". */
  runs: string;
  /** "L3 asked · L1 ceiling · no grant". */
  limits: string;
  /** What holds it back and where to change that, or `null`. */
  hint: string | null;
}

export function autonomyWords(a: MissionAutonomy, now = Date.now() / 1000): AutonomyWords {
  const g = a.grant && (a.grant.revoked_at == null && a.grant.expires_at > now) ? a.grant : null;
  const until = g ? (g.until_done ? 'done' : untilWords(g.expires_at, now)) : '';
  const parts = [`L${a.asked} asked`, `L${a.ceiling} ceiling`, g ? `L${g.level} grant until ${until}` : 'no grant'];
  let hint: string | null = null;
  if (!a.enabled) hint = 'The mission loop is off for the whole fleet. Turn it on in Settings.';
  else if (a.effective >= a.asked) hint = null;
  else if (a.ceiling < a.asked && a.effective === a.ceiling) hint = `The fleet's ceiling holds it at L${a.ceiling}. Raise it in Settings.`;
  else if (!g) hint = 'Without a grant a person presses every step. Grant… lets it run by itself.';
  else hint = `The grant signs L${g.level}. End it and grant again to change that.`;
  return { runs: a.enabled ? `Runs at L${a.effective}` : 'Loop off', limits: parts.join(' · '), hint };
}

// ── The Missions board (redesign gap G3.6) ──
//
// The list grouped by state with a reason line per row, the detail's owner,
// planner and brakes lines, and its Runs tab. All of it is read from what
// `work_missions` and `work_mission` already answer; nothing here asks the
// hub for more.

/** One group of the list. */
export interface MissionGroup {
  key: 'active' | 'paused' | 'draft' | 'finished';
  label: string;
  missions: Mission[];
}

const GROUPS: readonly { key: MissionGroup['key']; label: string }[] = [
  { key: 'active', label: 'Active' },
  { key: 'paused', label: 'Paused' },
  { key: 'draft', label: 'Drafts' },
  { key: 'finished', label: 'Completed' },
];

function groupOf(state: string): MissionGroup['key'] {
  if (state === 'active' || state === 'paused' || state === 'draft') return state;
  return 'finished';
}

/** The list by state: Active, Paused, Drafts, then Completed (every mission
 *  that ended), each newest change first. Empty groups are left out. */
export function missionGroups(missions: readonly Mission[]): MissionGroup[] {
  const sorted = [...missions].sort((a, b) => b.updated_at - a.updated_at || b.id - a.id);
  return GROUPS.map((g) => ({ ...g, missions: sorted.filter((m) => groupOf(m.state) === g.key) })).filter(
    (g) => g.missions.length > 0,
  );
}

/** The mission list's Filters (G7.7, the Missions board). Each one left
 *  out (or false) lets every mission through. */
export interface MissionFilters {
  /** Only missions waiting on a person (`waiting_on`). */
  needsYou?: boolean;
  /** Only the viewer's own (`owner_person_id`). */
  mine?: boolean;
  /** Only this organisation's; `0` = no organisation. */
  orgId?: number | null;
  /** Only missions that may run in this repository (`project_id`). */
  projectId?: number | null;
  /** `finite` | `continuous`. */
  mode?: string | null;
}

/** A stored `MissionFilters` (the pref `work.missions.filters`, review
 *  w47-7): each field of its own type, or absent. */
export function isMissionFilters(v: unknown): v is MissionFilters {
  if (typeof v !== 'object' || v === null || Array.isArray(v)) return false;
  const f = v as Record<string, unknown>;
  const flag = (x: unknown) => x === undefined || typeof x === 'boolean';
  const id = (x: unknown) => x === undefined || x === null || (typeof x === 'number' && Number.isInteger(x));
  return flag(f.needsYou) && flag(f.mine) && id(f.orgId) && id(f.projectId) && (f.mode === undefined || f.mode === null || typeof f.mode === 'string');
}

/** How many filters are on: the Filters button's count. */
export function missionFilterCount(f: MissionFilters): number {
  return [f.needsYou, f.mine, f.orgId != null, f.projectId != null, !!f.mode].filter(Boolean).length;
}

/** The missions `f` lets through. `me` is the viewer's person id; without
 *  one, Mine lets nothing through. */
export function filterMissions(missions: readonly Mission[], f: MissionFilters, me: number | null = null): Mission[] {
  return missions.filter(
    (m) =>
      (!f.needsYou || m.waiting_on != null) &&
      (!f.mine || (me != null && m.owner_person_id === me)) &&
      (f.orgId == null || (f.orgId === 0 ? m.org_id == null : m.org_id === f.orgId)) &&
      (f.projectId == null || (m.repos ?? []).some((r) => r.project_id === f.projectId)) &&
      (!f.mode || m.mode === f.mode),
  );
}

/** What the Filters can choose from: the organisations and repositories the
 *  listed missions name (`0` for missions with no organisation), and whether
 *  both modes occur. */
export function missionFilterChoices(missions: readonly Mission[]): {
  orgIds: number[];
  repos: { project_id: number; name: string }[];
  modes: string[];
} {
  const orgIds = [...new Set(missions.map((m) => m.org_id ?? 0))].sort((a, b) => a - b);
  const repos = new Map<number, string>();
  for (const m of missions) for (const r of m.repos ?? []) if (!repos.has(r.project_id)) repos.set(r.project_id, r.name);
  const modes = [...new Set(missions.map((m) => m.mode))].sort();
  return {
    orgIds,
    repos: [...repos].map(([project_id, name]) => ({ project_id, name })).sort((a, b) => a.name.localeCompare(b.name)),
    modes,
  };
}

/** The missions whose row reads its detail for a reason line: the ones
 *  still going, newest change first, at most `cap`. */
export function missionsToExplain(missions: readonly Mission[], cap = 12): Mission[] {
  return missions
    .filter((m) => !isFinal(m.state))
    .sort((a, b) => b.updated_at - a.updated_at || b.id - a.id)
    .slice(0, cap);
}

/** A span in words: "45 min", "2 h", "1 h 30 min". It words LIMITS (a
 *  routine's time cap, a mission's no-progress brake), so it never rounds
 *  one up: "30 s", "1 min 30 s", and whole minutes floored above an hour
 *  (review w30-8). */
export function durationWords(secs: number): string {
  if (!Number.isFinite(secs)) return '—';
  const s = Math.max(0, Math.round(secs));
  if (s < 60) return `${s} s`;
  if (s < 3600) {
    const rest = s % 60;
    return rest ? `${Math.floor(s / 60)} min ${rest} s` : `${Math.floor(s / 60)} min`;
  }
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  return m ? `${h} h ${m} min` : `${h} h`;
}

/** The first wave that still has work in it, or `null` when none does. */
export function currentWave(detail: MissionDetail): number | null {
  for (const w of wavesOf(detail)) {
    if (w.nodes.some((n) => n.state !== 'done' && n.state !== 'rejected')) return w.wave;
  }
  return null;
}

/** `no_progress_secs`' default (`MissionPolicy::default`). */
export const POLICY_DEFAULT_NO_PROGRESS_SECS = 3600;
/** `max_planner_runs_per_hour`'s default. */
export const POLICY_DEFAULT_PLANNER_RUNS = 6;

/** The brake that paused it, when the loop's brake is the latest word on
 *  its state: "no progress in 2 h", "budget spent". */
export function brakeReason(detail: MissionDetail): string | null {
  const last = (detail.events ?? []).find((e) => e.kind === 'state' || e.kind === 'budget' || e.kind === 'no_progress');
  if (!last || last.kind === 'state') return null;
  if (last.kind === 'budget') return 'budget spent';
  const secs = detail.mission.policy?.no_progress_secs ?? POLICY_DEFAULT_NO_PROGRESS_SECS;
  return `no progress in ${durationWords(secs)}`;
}

/** Tasks the planner proposed that no one has accepted yet: proposals among
 *  the members, else the tasks its open create cards would add. */
export function proposedCount(detail: MissionDetail): number {
  const items = openProposals(detail).length;
  if (items > 0) return items;
  return (detail.plan?.cards ?? [])
    .filter((c) => c.state === 'open' && c.kind === 'create')
    .reduce((n, c) => n + (Array.isArray(c.payload?.tree) ? (c.payload.tree as unknown[]).length : 0), 0);
}

const PHASE_WORD: Record<string, string> = {
  running: 'Working',
  waiting: 'Idle · waiting',
  blocked: 'Failed · blocked',
};

/** A list row's second line: why the mission is where it is.
 *  "Needs you · 2 cards · wave 3", "Brake: no progress in 2 h",
 *  "Planner proposed 6 tasks · not accepted", "Working · wave 2 · continuous".
 *  `null` when there is nothing to add to the group's name. */
export function missionReason(m: Mission, detail?: MissionDetail | null): string | null {
  if (isFinal(m.state)) return m.state === 'completed' ? null : stateLabel(m.state);
  if (!detail) return null;
  const wave = currentWave(detail);
  const waveText = wave != null ? ` · wave ${wave}` : '';
  if (m.state === 'paused') {
    const brake = brakeReason(detail);
    if (brake) return `Brake: ${brake}`;
  }
  const proposed = proposedCount(detail);
  if (m.state === 'draft') return proposed > 0 ? `Planner proposed ${proposed} task${proposed === 1 ? '' : 's'} · not accepted` : null;
  if (waitsOnPerson(detail)) {
    const cards = (detail.plan?.cards ?? []).filter((c) => c.state === 'open').length;
    const what = cards > 0 ? `${cards} card${cards === 1 ? '' : 's'}` : 'an answer';
    return `Needs you · ${what}${waveText}`;
  }
  if (proposed > 0) return `Planner proposed ${proposed} task${proposed === 1 ? '' : 's'} · not accepted`;
  if (m.state !== 'active') return null;
  const phase = detail.phase ? (PHASE_WORD[detail.phase] ?? detail.phase) : null;
  if (!phase) return null;
  return `${phase}${waveText}${m.mode === 'continuous' ? ' · continuous' : ''}`;
}

/** The list footer: the loop's switch and the fleet's ceiling, read from any
 *  open mission's plan (both are fleet-wide). `null` without one. */
export function loopFooter(details: readonly (MissionDetail | null | undefined)[]): string | null {
  const a = details.find((d) => d?.plan?.autonomy)?.plan?.autonomy;
  if (!a) return null;
  return `Mission loop ${a.enabled ? 'on' : 'off'} · ceiling L${a.ceiling}`;
}

/** Planner runs in the hour before `now` (the planner's own limit counts
 *  `planned` events the same way). The events are the newest page, so the
 *  count is exact unless that page ends inside the hour. */
export function plannerRunsThisHour(events: readonly MissionEvent[], now: number): number {
  return events.filter((e) => e.kind === 'planned' && e.at >= now - 3600).length;
}

/** The Planner line's value: "2 of 6 runs this hour". */
export function plannerLine(detail: MissionDetail, now = Math.floor(Date.now() / 1000)): string {
  const max = detail.mission.policy?.max_planner_runs_per_hour ?? POLICY_DEFAULT_PLANNER_RUNS;
  return `${plannerRunsThisHour(detail.events ?? [], now)} of ${max} runs this hour`;
}

/** "Pause on spent budget or 2 h without progress"; without a budget on
 *  the grant, only the time. */
export function brakesLine(policy: MissionPolicy | undefined, budgetMicros?: number | null): string {
  const time = `${durationWords(policy?.no_progress_secs ?? POLICY_DEFAULT_NO_PROGRESS_SECS)} without progress`;
  return budgetMicros ? `Pause on spent budget (${dollars(budgetMicros)}) or ${time}` : `Pause after ${time}`;
}

/** "You · 32bit", "Ana · 32bit", "person 7"; `null` when the mission has
 *  neither an owner nor an org. */
export function ownerLine(
  m: Pick<Mission, 'owner_person_id' | 'org_id'>,
  me: number | null,
  nameOf: (personId: number) => string | null,
  orgName: (orgId: number) => string | null,
): string | null {
  const id = m.owner_person_id;
  const who = id == null ? null : id === me ? 'You' : (nameOf(id) ?? `person ${id}`);
  const org = m.org_id != null ? orgName(m.org_id) : null;
  const parts = [who, org].filter((p): p is string => !!p);
  return parts.length ? parts.join(' · ') : null;
}

/** One run of a mission: a worker the loop or a person started on a task. */
export interface MissionRun {
  task_id: number;
  item_id: number | null;
  /** implement, review, test, … or the step kind. */
  role: string;
  attempt: number | null;
  /** The attempt's state when it is a task's latest; `started` when only
   *  the log knows it (an earlier attempt). */
  state: string;
  /** When it was started, when the log still holds that. */
  at: number | null;
  /** Who started it: `loop`, `person:3`. */
  actor: string | null;
}

/** The runs the mission's log and graph know of, newest first: every step
 *  that started a task, with each task's latest attempt for its state. */
export function runsOf(detail: MissionDetail): MissionRun[] {
  const by = new Map<number, MissionRun>();
  for (const e of detail.events ?? []) {
    if (e.kind !== 'step') continue;
    const p = (e.payload ?? {}) as Record<string, unknown>;
    const id = typeof p.task_id === 'number' ? p.task_id : null;
    if (id == null || by.has(id)) continue;
    by.set(id, {
      task_id: id,
      item_id: e.work_item_id ?? null,
      role: String(p.role ?? p.step ?? 'run'),
      attempt: null,
      state: 'started',
      at: e.at,
      actor: e.actor,
    });
  }
  for (const n of detail.graph?.nodes ?? []) {
    const a = n.attempt;
    if (!a) continue;
    const seen = by.get(a.task_id);
    by.set(a.task_id, {
      task_id: a.task_id,
      item_id: n.item_id,
      role: a.role ?? seen?.role ?? 'run',
      attempt: a.attempt ?? null,
      state: a.state,
      at: seen?.at ?? null,
      actor: seen?.actor ?? null,
    });
  }
  return [...by.values()].sort((a, b) => b.task_id - a.task_id);
}

/** A run's state as one of the six words, with the raw state after " · "
 *  when the word alone hides it. */
export function runStateLabel(state: string): string {
  switch (state) {
    case 'running':
      return 'Working';
    case 'queued':
      return 'Working · queued';
    case 'started':
      // Only the log knows it: an earlier attempt, since retried.
      return 'Idle · earlier run';
    case 'done':
      return 'Done';
    case 'failed':
      return 'Failed';
    case 'cancelled':
      return 'Idle · cancelled';
    default:
      return `Idle · ${state}`;
  }
}

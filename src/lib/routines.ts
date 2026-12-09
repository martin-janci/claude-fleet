// Routines (Orbit Fleet redesign 8.6; the backend is 8.5's
// `service::routines`): a saved prompt that starts a session on a cron
// schedule, a session event or Run now. The Automation screen's Routines tab
// (RoutinesPanel) edits them; the Inbox lists the ones whose newest run
// failed, with Fix, Retry and Pause (RoutineFailures). Every call is the one
// `routines` command, which routes to the hub's `routines` tool on a paired
// desktop. Mirrors `fleet_core::store::RoutineRow` / `RoutineRunRow`.
import { derived, get, writable } from 'svelte/store';
import { listen as tauriListen } from '@tauri-apps/api/event';
import { invokeCmd, type Result } from './result';
import { RUN_CHANGED_EVENT } from './events';
import { pollWhileShown } from './window_hidden';
import type { AccountRow } from './accounts';
import { sessions } from './sessions';
import { hosts } from './hosts';
import { selectSessionExplicitly } from './selection';
import { goTo } from './destination';
import { requestHostsView } from './app_views';
import { openAccount } from './account_pill';
import { automationTab, money } from './automation';
import type { RunRow } from './runs';
import type { OfState } from './kit/status';
import type { LoopHealth } from './ipc';

export type RoutineTrigger = 'cron' | 'event' | 'manual';
export type RoutineOverlap = 'skip' | 'parallel';

/** One routine. Optional fields are absent on the wire. */
export interface RoutineRow {
  id: number;
  org_id?: number;
  owner_person_id?: number;
  name: string;
  enabled: boolean;
  trigger: RoutineTrigger | string;
  cron?: string;
  utc_offset_min: number;
  event?: string;
  host_alias: string;
  project_id: number;
  profile?: string;
  prompt: string;
  budget_run_micros?: number;
  budget_day_micros?: number;
  overlap: RoutineOverlap | string;
  next_run_at?: number;
  skip_next: boolean;
  /** Why the scheduler turned it off (over its budget); absent for a person's switch. */
  paused_reason?: string;
  created_at: number;
  updated_at: number;
  /** A pull request event fires only for this repo: `owner/name` or `name` (M15 G2.4). */
  event_repo?: string;
  /** `anyone`: PRs of any session in its org; absent = its owner's. */
  event_author?: string;
  /** At most one run per PR (or session) in this many seconds. */
  event_rate_secs?: number;
  /** Only events on this host (migration 201): a host event, a session or a PR there. */
  event_host?: string;
  /** The IANA zone it was saved in, shown with the schedule (M15 G3.8). */
  time_zone?: string;
  /** A run still going after this many seconds is stopped and failed. */
  run_max_secs?: number;
  /** Where a run starts when its host cannot take it. */
  fallback_host?: string;
  /** A failed run is started again once. */
  retry_once?: boolean;
  /** 0 report only | 1 ask before push; absent = push and open PRs. */
  autonomy?: number;
  /** The notebooks its runs read and rewrite (migration 204); absent = none. */
  memory?: RoutineMemoryMode;
  /** The fleet notes each finished run in the notebook. */
  memory_auto?: boolean;
  /** Its runs skip what earlier runs handled unless it changed (migration
   *  212); absent from a hub older than it. */
  track_seen?: boolean;
}

/** `routines.memory`: which notebooks a routine's runs use. */
export type RoutineMemoryMode = 'routine' | 'project' | 'both';
/** A notebook: the routine's own, or its project's (shared by its routines). */
export type RoutineNotebook = 'routine' | 'project';

/** One notebook (fleet-core `store::RoutineMemoryRow`). */
export interface RoutineMemoryRow {
  scope: RoutineNotebook;
  owner_id: number;
  circle?: number;
  body: string;
  updated_at: number;
  /** person | run | fleet */
  updated_by: string;
  updated_run_id?: number;
}

/** `memory`: the notebooks a routine uses (fleet-core
 *  `routines::memory::RoutineMemory`). A notebook nothing wrote is absent. */
export interface RoutineMemory {
  routine_id: number;
  memory?: RoutineMemoryMode;
  memory_auto: boolean;
  routine?: RoutineMemoryRow;
  project?: RoutineMemoryRow;
  max_chars: number;
  may_change: boolean;
}

/** One run of a routine. */
export interface RoutineRunRow {
  id: number;
  routine_id: number;
  /** cron | event | run_now */
  trigger: string;
  trigger_ref?: string;
  /** running | done | failed | skipped */
  state: string;
  reason?: string;
  session_id?: number;
  cost_micros: number;
  scheduled_for?: number;
  started_at: number;
  finished_at?: number;
  /** did_work | nothing | failed | needs_person (8.10). */
  outcome?: string;
  outcome_source?: string;
  /** Why it failed, as a code: `E_SSH`, `E_RUN_TIME_CAP`, … (G3.8). */
  error_code?: string;
  /** The host its session started on: the routine's, or its fallback. */
  host_alias?: string;
}

/** The named fix of a failed run (fleet-core `routines::fix::RunFix`). */
export interface RunFix {
  run_id: number;
  code: string;
  /** "Log in again on mac". */
  label: string;
  /** edit | host | accounts | session | retry */
  action: string;
  host?: string;
}

/** `budget`: every routine's runs in this UTC day against
 *  `automation.daily_budget` (absent = none). */
export interface FleetBudget {
  spent_micros: number;
  budget_micros?: number;
  since: number;
}

/** `get`: the routine and its last runs. */
export interface RoutineDetail {
  routine: RoutineRow;
  runs: RoutineRunRow[];
  may_change: boolean;
  account?: RoutineAccount;
  /** Each failed run's named fix (G3.8); absent from an older hub. */
  fixes?: RunFix[];
}

/** The account a routine's login bills (fleet-core
 *  `account_limits::LoginAccount`): the login's own fields are flattened
 *  into it, there is no nested `login`. */
export interface RoutineAccount {
  host_alias: string;
  /** `null` / absent = the host's own login; else the profile's name. */
  profile?: string | null;
  account_uuid: string;
  used_pct?: number | null;
  email?: string;
  /** At or past `accounts.pause_at`. */
  over: boolean;
}

/** Who a routine runs as: the profile's name, else the account the way
 *  `accountLabel` names it (nickname, email, then the uuid's first 8). */
export function routineAccountLabel(a: RoutineAccount, row?: Pick<AccountRow, 'nickname' | 'email'> | null): string {
  const profile = a.profile?.trim();
  if (profile) return profile;
  const nickname = row?.nickname?.trim();
  if (nickname) return nickname;
  const email = a.email?.trim() || row?.email?.trim();
  if (email) return email;
  return a.account_uuid.slice(0, 8);
}

/** `failing`: a routine whose newest run failed, for the Inbox. */
export interface FailingRoutine {
  routine: RoutineRow;
  run: RoutineRunRow;
  may_change: boolean;
  /** Its named fix (G3.8); absent from an older hub. */
  fix?: RunFix;
}

/** What `save` writes: the whole routine. */
export interface RoutineInput {
  name: string;
  enabled?: boolean;
  trigger: RoutineTrigger;
  cron?: string;
  utc_offset_min?: number;
  event?: string;
  host_alias: string;
  project_id: number;
  profile?: string;
  prompt: string;
  budget_run_micros?: number;
  budget_day_micros?: number;
  overlap?: RoutineOverlap;
  event_repo?: string;
  event_author?: EventAuthor;
  event_rate_secs?: number;
  event_host?: string;
  time_zone?: string;
  run_max_secs?: number;
  fallback_host?: string;
  retry_once?: boolean;
  autonomy?: number;
  /** Sent only when it keeps a notebook, so a hub without memory still
   *  saves it; `''` turns a routine's off (a change without it keeps it). */
  memory?: RoutineMemoryMode | '';
  memory_auto?: boolean;
  /** Sent only to a hub whose rows carry it (an older one refuses the
   *  field); a change without it keeps the routine's. */
  track_seen?: boolean;
}

/** `preview`: the editor's dry run (gap plan G2.3, fleet-core
 *  `routines::RoutinePreview`). Nothing is written. */
export interface RoutinePreview {
  /** The schedule's next fires (unix seconds), in the routine's zone when
   *  `zoned`, else at the offset below. */
  next_runs: number[];
  utc_offset_min: number;
  /** The fires follow the routine's time zone, so a clock change does not
   *  move them; absent from a hub that reads only the offset. */
  zoned?: boolean;
  /** Why save would refuse it; absent when it would save. */
  problem?: string;
  /** The account the chosen login bills. */
  account?: RoutineAccount;
  /** Every login on the host on a known account, the host's own first. */
  logins: RoutineAccount[];
}

/** A saved routine as `save` takes it back, unchanged: what the editor
 *  opens on, and what Undo writes after an edit (G7.4). `clearsMemory`:
 *  the routine now keeps a notebook `r` did not, so `memory: ''` goes too
 *  (a change without `memory` keeps the routine's). */
export function routineInputOf(r: RoutineRow, clearsMemory = false): RoutineInput {
  return {
    name: r.name,
    enabled: r.enabled,
    trigger: r.trigger as RoutineTrigger,
    cron: r.cron,
    utc_offset_min: r.utc_offset_min,
    event: r.event,
    host_alias: r.host_alias,
    project_id: r.project_id,
    profile: r.profile,
    prompt: r.prompt,
    budget_run_micros: r.budget_run_micros,
    budget_day_micros: r.budget_day_micros,
    overlap: r.overlap === 'parallel' ? 'parallel' : 'skip',
    event_repo: r.event_repo,
    event_author: r.event_author === 'anyone' ? 'anyone' : undefined,
    event_rate_secs: r.event_rate_secs,
    event_host: r.event_host,
    time_zone: r.time_zone,
    run_max_secs: r.run_max_secs,
    fallback_host: r.fallback_host,
    retry_once: r.retry_once,
    autonomy: r.autonomy,
    ...(r.memory ? { memory: r.memory, memory_auto: r.memory_auto ?? false } : clearsMemory ? { memory: '' as const } : {}),
    ...(r.track_seen !== undefined ? { track_seen: r.track_seen } : {}),
  };
}

type Args = {
  action: string;
  routine_id?: number;
  routine?: RoutineInput;
  enabled?: boolean;
  skip?: boolean;
  limit?: number;
  run_id?: number;
  outcome?: string;
  event_id?: number;
  notebook?: RoutineNotebook;
  text?: string;
};

function call<T>(args: Args): Promise<Result<T>> {
  return invokeCmd<T>('routines', { args });
}

export const listRoutines = () => call<RoutineRow[]>({ action: 'list' });
export const getRoutine = (id: number) => call<RoutineDetail>({ action: 'get', routine_id: id });
export const failingRoutines = () => call<FailingRoutine[]>({ action: 'failing' });
export const routineBudget = () => call<FleetBudget>({ action: 'budget' });
export const saveRoutine = (routine: RoutineInput, id?: number) =>
  call<RoutineRow>({ action: 'save', routine, ...(id !== undefined ? { routine_id: id } : {}) });
export const previewRoutine = (routine: RoutineInput, id?: number) =>
  call<RoutinePreview>({ action: 'preview', routine, ...(id !== undefined ? { routine_id: id } : {}) });
export const deleteRoutine = (id: number) => call<{ removed: boolean }>({ action: 'delete', routine_id: id });
export const setRoutineEnabled = (id: number, enabled: boolean) =>
  call<RoutineRow>({ action: 'set_enabled', routine_id: id, enabled });
export const skipNextRun = (id: number, skip = true) => call<RoutineRow>({ action: 'skip_next', routine_id: id, skip });
export const runRoutineNow = (id: number) => call<RoutineRunRow>({ action: 'run_now', routine_id: id });
/** A person's answer to what a finished run came to (G7.9): Send to Inbox
 *  is `needs_person`, Change picks any of the three. A failed run stays
 *  failed (E_INVALID_STATE). */
export type PersonOutcome = 'did_work' | 'nothing' | 'needs_person';
export const setRunOutcome = (id: number, runId: number, outcome: PersonOutcome) =>
  call<RoutineRunRow>({ action: 'set_run_outcome', routine_id: id, run_id: runId, outcome });
/** The notebooks a routine's runs read and rewrite (migration 204). */
export const routineMemory = (id: number) => call<RoutineMemory>({ action: 'memory', routine_id: id });
/** Rewrite one notebook; `''` clears it. */
export const setRoutineMemory = (id: number, notebook: RoutineNotebook, text: string) =>
  call<RoutineMemory>({ action: 'set_memory', routine_id: id, notebook, text });

/** One item a routine's runs handled (fleet-core `store::RoutineSeenRow`). */
export interface RoutineSeenRow {
  /** Its stable name: `pr owner/repo#12`. */
  item: string;
  /** What the run that reported it last saw. */
  state: string;
  first_seen_at: number;
  seen_at: number;
  changed_at: number;
  run_id?: number;
}

/** `seen` (migration 212, fleet-core `routines::seen::RoutineSeen`). */
export interface RoutineSeen {
  routine_id: number;
  track_seen: boolean;
  items: RoutineSeenRow[];
  total: number;
  may_change: boolean;
}

/** What a routine's runs already handled, the last seen first. */
export const routineSeen = (id: number) => call<RoutineSeen>({ action: 'seen', routine_id: id });
/** Forget one item (the next run looks at it again), or all without one. */
export const forgetRoutineSeen = (id: number, item?: string) =>
  call<RoutineSeen>({ action: 'forget_seen', routine_id: id, ...(item !== undefined ? { text: item } : {}) });

// ---- debugging (migration 186; `service::routines::debug`) -----------------

/** One check a fire passes or fails, in the scheduler's order. */
export interface RoutineCheck {
  /** enabled | automation | scheduler | schedule | event | overlap | day_budget | fleet_budget | account | host */
  name: string;
  state: 'ok' | 'warn' | 'block';
  detail: string;
}

/** What one timeline event does to an event routine. */
export interface EventVerdict {
  event_id: number;
  kind: string;
  /** Absent for a fleet event. */
  session_id?: number;
  /** What a fleet event is about: `host:mac`, `account:…`, `mission:4`. */
  subject?: string;
  at: number;
  /** The routine's cursor is past it. */
  read: boolean;
  fires: boolean;
  reason?: string;
  reference?: string;
}

export interface EventExplain {
  kind: string;
  cursor: number;
  /** Counted for an unrestricted caller only. */
  unread?: number;
  recent: EventVerdict[];
}

/** One scheduler decision in a routine's trace. */
export interface RoutineDecision {
  id: number;
  routine_id: number;
  at: number;
  trigger: string;
  verdict: 'fired' | 'failed' | 'skipped' | 'dropped' | 'filtered';
  reason?: string;
  trigger_ref?: string;
  event_id?: number;
  session_id?: number;
  run_id?: number;
}

export interface RoutineExplain {
  routine_id: number;
  name: string;
  trigger: string;
  summary: string;
  state: 'ok' | 'warn' | 'block';
  checks: RoutineCheck[];
  next_run_at?: number;
  scheduler?: LoopHealth;
  event?: EventExplain;
  decisions: RoutineDecision[];
}

export interface RoutineDryRun {
  routine_id: number;
  starts: boolean;
  reason?: string;
  note?: string;
  session: { host_alias: string; project_id: number; profile?: string; owner_person_id?: number };
  prompt: string;
  event?: EventVerdict;
  /** What only a scheduled fire must also pass; Run now skips them. */
  scheduled_only: RoutineCheck[];
}

export const explainRoutine = (id: number, limit?: number) =>
  call<RoutineExplain>({ action: 'explain', routine_id: id, ...(limit !== undefined ? { limit } : {}) });
export const dryRunRoutine = (id: number, eventId?: number) =>
  call<RoutineDryRun>({ action: 'dry_run', routine_id: id, ...(eventId !== undefined ? { event_id: eventId } : {}) });

/** A check's name, as the Debug tab lists it. */
export function checkLabel(name: string): string {
  return (
    (
      {
        enabled: 'Turned on',
        automation: 'Pause all',
        scheduler: 'Scheduler',
        schedule: 'Schedule',
        event: 'Event',
        overlap: 'Overlap',
        day_budget: 'Day budget',
        fleet_budget: 'Fleet budget',
        account: 'Account',
        host: 'Host',
      } as Record<string, string>
    )[name] ?? name
  );
}

/** A decision's verdict, in the trace's words. */
export function decisionLabel(verdict: string): string {
  return (
    (
      {
        fired: 'Started',
        failed: 'Start failed',
        skipped: 'Skipped',
        dropped: 'Dropped',
        filtered: 'Not its event',
      } as Record<string, string>
    )[verdict] ?? verdict
  );
}

/** A check's or decision's dot. */
export function debugDot(state: string): OfState {
  switch (state) {
    case 'ok':
    case 'fired':
      return 'done';
    case 'warn':
    case 'skipped':
    case 'dropped':
      return 'waiting';
    case 'block':
    case 'failed':
      return 'failed';
    default:
      return 'idle';
  }
}

/** The Change menu's choices, in the run list's words. */
export const PERSON_OUTCOMES: readonly { value: PersonOutcome; label: string }[] = [
  { value: 'did_work', label: 'Did work' },
  { value: 'nothing', label: 'Nothing to do' },
  { value: 'needs_person', label: 'Needs you' },
];

// ---- the Inbox ------------------------------------------------------------

/** The routines whose newest run failed, newest first. An older hub (no
 *  `failing` action) or a refused read leaves it empty: the Inbox is never
 *  wrong about sessions because of it. */
export const failing = writable<FailingRoutine[]>([]);

export async function loadFailing(): Promise<void> {
  setFailing(await failingRoutines());
}

/** A read that answered replaces the list. One that failed in passing (the
 *  hub restarting, a timeout) keeps the last one: "nothing failed" would
 *  drop the Inbox's rows and the badge until the next good poll (review
 *  w11-9). A hub that refuses the read has nothing to list. */
function setFailing(r: Result<FailingRoutine[]>): void {
  if (r.ok) failing.set(Array.isArray(r.value) ? r.value : []);
  else if (REFUSED.has(r.error.code)) failing.set([]);
}

const REFUSED: ReadonlySet<string> = new Set(['E_INVALID', 'E_FORBIDDEN']);

/** The scheduled routine that runs next (G7.15, States board "Inbox
 *  empty"): the calm Inbox names it. Null when none is scheduled or the
 *  read failed; the line is then left out. */
export const nextRoutine = writable<RoutineRow | null>(null);

/** The routines ⌘K finds by name (review w18-5), read each time it opens.
 *  A failed read leaves the last list. */
export const switcherRoutines = writable<RoutineRow[]>([]);

export async function loadSwitcherRoutines(): Promise<void> {
  const r = await listRoutines();
  if (r.ok && Array.isArray(r.value)) switcherRoutines.set(r.value);
}

export async function loadNextRoutine(nowSec = Math.floor(Date.now() / 1000)): Promise<void> {
  const r = await listRoutines();
  nextRoutine.set(r.ok && Array.isArray(r.value) ? soonestRoutine(r.value, nowSec) : null);
}

/** The enabled, scheduled routine whose next run comes first, after `nowSec`. */
export function soonestRoutine<T extends Pick<RoutineRow, 'enabled' | 'trigger' | 'next_run_at' | 'skip_next'>>(
  rows: readonly T[],
  nowSec: number,
): T | null {
  let best: T | null = null;
  for (const r of rows) {
    if (!r.enabled || r.trigger !== 'cron' || r.skip_next || !r.next_run_at || r.next_run_at <= nowSec) continue;
    if (!best || r.next_run_at < best.next_run_at!) best = r;
  }
  return best;
}

/** "The next routine is Morning PR sweep at 07:30." — today's runs by the
 *  time alone, a later day's with its date ("on Fri 23 Oct, 07:30"). */
export function nextRoutineLine(r: Pick<RoutineRow, 'name' | 'next_run_at'>, nowSec: number, timeZone?: string): string | null {
  if (!r.next_run_at) return null;
  const day = (sec: number) => new Intl.DateTimeFormat('en-GB', { timeZone, dateStyle: 'short' }).format(new Date(sec * 1000));
  const when =
    day(r.next_run_at) === day(nowSec)
      ? `at ${new Intl.DateTimeFormat('en-GB', { timeZone, hour: '2-digit', minute: '2-digit', hourCycle: 'h23' }).format(new Date(r.next_run_at * 1000))}`
      : `on ${nextRunLabel(r.next_run_at, timeZone)}`;
  return `The next routine is ${r.name} ${when}.`;
}

/** How many failed runs the Inbox counts: added to its Needs you count.
 *  Only the ones this viewer may change (review w11-6): a teammate's
 *  routine has no button here, so it would hold the badge until its owner
 *  acts. Those are listed, uncounted (`failingOthersCount`). */
export const failingCount = derived(failing, ($f) => $f.filter((f) => f.may_change).length);

/** The failed routines listed for the viewer to see but not to change. */
export const failingOthersCount = derived(failing, ($f) => $f.filter((f) => !f.may_change).length);

/** What a Run now or Retry answer says. The hub answers ok for a run it
 *  skipped (a login past the line, a spent budget, a run still open) or
 *  could not start too, so the run's state decides (review R6): `started`
 *  only for a run that is running. */
export function runNowNote(
  name: string,
  run: RoutineRunRow | null | undefined,
  started: string,
): { kind: 'success' | 'warning' | 'error'; message: string } {
  const why = run?.reason ? `: ${run.reason}` : '';
  if (run?.state === 'skipped') return { kind: 'warning', message: `${name} did not run${why}.` };
  if (run?.state === 'failed') return { kind: 'error', message: `${name} could not start${why}.` };
  return { kind: 'success', message: started };
}

/** Retry: run it again now; a newer run that did something takes it out of
 *  the Inbox (one the hub skipped leaves the failure there). */
export async function retryRoutine(f: FailingRoutine): Promise<Result<RoutineRunRow>> {
  const r = await runRoutineNow(f.routine.id);
  await loadFailing();
  return r;
}

/** Pause: switch it off; a person's pause takes it out of the Inbox. */
export async function pauseRoutine(f: FailingRoutine): Promise<Result<RoutineRow>> {
  const r = await setRoutineEnabled(f.routine.id, false);
  await loadFailing();
  return r;
}

/** A request to show the Routines (the Automation screen's tab), on one
 *  routine and tab when set. `at` makes two identical requests distinct. */
export interface RoutinesRequest {
  select?: number;
  tab?: RoutineTab;
  /** Open a new routine from this template. */
  template?: string;
  at: number;
}
export type RoutineTab = 'runs' | 'definition' | 'limits' | 'debug';

export const routinesRequest = writable<RoutinesRequest | null>(null);

/** Open the Routines: Automation's Routines tab (8.4), on `r`'s routine. */
export function openRoutines(r: Omit<RoutinesRequest, 'at'> = {}): void {
  routinesRequest.set({ ...r, at: Date.now() });
  automationTab.set('routines');
  goTo('automation');
}

/**
 * Fix: the run's named fix (G3.8) when the hub names one: open the host,
 * the accounts, the session, the routine's editor, or run it again. An
 * older hub names none: what a failed run needs is in its session, so Fix
 * opens it there, and a run that never started a session (an unreachable
 * host, a refused start) opens the routine's definition instead. Answers
 * what it opened.
 */
/** The account the run's login bills, from the host rows: the profile's
 *  account, else the host's own. `null` when the hosts do not say. */
function routineAccountUuid(f: FailingRoutine): string | null {
  const alias = f.run.host_alias ?? f.routine.host_alias;
  const h = get(hosts).find((x) => x.alias === alias);
  if (!h) return null;
  const p = f.routine.profile;
  return (p ? h.claude_profiles?.find((x) => x.name === p)?.account_uuid : h.account_uuid) ?? null;
}

export function fixRoutine(f: FailingRoutine): 'session' | 'definition' | 'host' | 'accounts' | 'retry' {
  const action = f.fix?.action;
  if (action === 'host') {
    // The run's host, focused (review w03-6).
    requestHostsView(f.run.host_alias ?? f.routine.host_alias);
    goTo('hosts');
    return 'host';
  }
  if (action === 'accounts') {
    // The routine's own account, not the page's first (review w03-6).
    const uuid = routineAccountUuid(f);
    if (uuid) openAccount(uuid);
    else goTo('accounts');
    return 'accounts';
  }
  if (action === 'retry') {
    void retryRoutine(f);
    return 'retry';
  }
  const id = f.run.session_id;
  const s = id !== undefined ? get(sessions).find((x) => x.id === id) : undefined;
  if (action !== 'edit' && s && s.status !== 'ghost') {
    selectSessionExplicitly(s);
    goTo('session');
    return 'session';
  }
  openRoutines({ select: f.routine.id, tab: action === 'edit' ? 'limits' : 'definition' });
  return 'definition';
}

/** The Fix button's words: the named fix, else Fix. */
export function fixLabel(fix: RunFix | undefined): string {
  return fix?.label ?? 'Fix';
}

// ---- guards (M15 G3.8) ------------------------------------------------------

/** What a run does while the last one is still going. */
export function overlapWords(r: Pick<RoutineRow, 'overlap'>): string {
  return r.overlap === 'parallel' ? 'Runs alongside the last run' : 'Skip if the last run is still going';
}

/** "acme/web": a project as the routine screens name it. */
export function repoName(p: { owner: string; repo: string }): string {
  return `${p.owner}/${p.repo}`;
}

/** A routine's project by id; "project 7" once it is gone. */
export function projectName(list: readonly { project: { id: number; owner: string; repo: string } }[], id: number): string {
  const p = list.find((x) => x.project.id === id)?.project;
  return p ? repoName(p) : `project ${id}`;
}

/** "mac, else nas" when there is a fallback host. */
export function hostWords(r: Pick<RoutineRow, 'host_alias' | 'fallback_host'>): string {
  return r.fallback_host ? `${r.host_alias}, else ${r.fallback_host}` : r.host_alias;
}

/** The autonomy levels the editor offers; 2 is stored as none. */
export const AUTONOMY_CHOICES: readonly { level: number; label: string; short: string }[] = [
  { level: 0, label: 'L0 · report only, changes nothing', short: 'L0 · reports only' },
  { level: 1, label: 'L1 · asks before push', short: 'L1 · asks before push' },
  { level: 2, label: 'L2 · pushes and opens pull requests', short: 'L2 · pushes and opens PRs' },
];

/** "L1 · asks before push". */
export function autonomyWords(level: number | undefined): string {
  return (AUTONOMY_CHOICES.find((c) => c.level === (level ?? 2)) ?? AUTONOMY_CHOICES[2]).short;
}

/** The inspector's On failure row. */
export function onFailureWords(r: Pick<RoutineRow, 'retry_once'>): string {
  return r.retry_once ? 'Retry once, then Inbox as Failed until you retry or pause it' : 'Inbox as Failed until you retry or pause it';
}

/** Where each outcome goes (8.10's routing, as it is): needs you to the
 *  Inbox, nothing to do stays in Runs, failed to the Inbox. */
export const OUTCOME_ROUTING = 'Needs you goes to the Inbox; Nothing to do stays in Runs; Failed goes to the Inbox';

/** The minutes field of the editor as seconds; empty = no cap. */
export function capSecsOf(text: string): number | undefined {
  const t = text.trim();
  if (t === '') return undefined;
  const n = Number(t);
  return Number.isFinite(n) && n > 0 ? Math.round(n * 60) : undefined;
}

/** What an event run's `trigger_ref` is about, in words (review w06-12):
 *  `session:12:345` → "session #12", `pr:3:9` → "a pull request",
 *  `fleet:host:mac:42` → "host mac", `fleet:mission:4:7` → "mission #4",
 *  `fleet:account:u-1:8` → "account u-1", `fleet:login:mac:work:9` →
 *  "the work login on mac". `null` for a ref it does not know. */
export function triggerRefWords(ref: string | undefined | null): string | null {
  if (!ref) return null;
  const p = ref.split(':');
  if (p[0] === 'session' && /^\d+$/.test(p[1] ?? '')) return `session #${p[1]}`;
  if (p[0] === 'pr' && /^\d+$/.test(p[1] ?? '')) return 'a pull request';
  if (p[0] !== 'fleet' || p.length < 4) return null;
  // The fleet event's subject sits between `fleet:` and its event id.
  const subject = p.slice(1, -1);
  const [what, ...rest] = subject;
  const name = rest.join(':');
  if (!name) return null;
  if (what === 'host') return `host ${name}`;
  if (what === 'mission') return `mission #${name}`;
  if (what === 'account') return `account ${name}`;
  if (what === 'login' && rest.length === 2) return rest[1] === '-' ? `the default login on ${rest[0]}` : `the ${rest[1]} login on ${rest[0]}`;
  return null;
}

/** What started a run, for its Details: a retry names the run it retried;
 *  an event says what it was about ("an event on session #12"). */
export function startedByWords(run: Pick<RoutineRunRow, 'trigger' | 'trigger_ref'>): string {
  const by: Record<string, string> = { cron: 'its schedule', event: 'an event', run_now: 'Run now' };
  const what = by[run.trigger] ?? run.trigger;
  const ref = run.trigger_ref;
  if (ref?.startsWith('retry:')) return `${what}, retried once after run ${ref.slice(6)} failed`;
  const about = triggerRefWords(ref);
  if (about) return `${what} on ${about}`;
  return ref ? `${what} (${ref})` : what;
}

// ---- words ----------------------------------------------------------------

const DAYS = ['Sundays', 'Mondays', 'Tuesdays', 'Wednesdays', 'Thursdays', 'Fridays', 'Saturdays'];
const pad = (n: number) => String(n).padStart(2, '0');

/** A cron line in words: `30 7 * * 1-5` → `Weekdays 07:30`. A line it does
 *  not know is shown as it is. */
export function cronWords(cron: string | undefined): string {
  const c = (cron ?? '').trim();
  if (c === '@hourly') return 'Hourly';
  if (c === '@daily') return 'Daily 00:00';
  if (c === '@weekly') return 'Sundays 00:00';
  const p = c.split(/\s+/);
  if (p.length !== 5) return c;
  const [min, hour, dom, mon, dow] = p;
  if (!/^\d+$/.test(min)) return c;
  if (hour === '*' && dom === '*' && mon === '*' && dow === '*') return `Hourly at :${pad(Number(min))}`;
  if (!/^\d+$/.test(hour) || dom !== '*' || mon !== '*') return c;
  const at = `${pad(Number(hour))}:${pad(Number(min))}`;
  if (dow === '*') return `Daily ${at}`;
  if (dow === '1-5') return `Weekdays ${at}`;
  if (dow === '0,6' || dow === '6,0') return `Weekends ${at}`;
  if (/^[0-6]$/.test(dow)) return `${DAYS[Number(dow)]} ${at}`;
  return c;
}

/** When it runs, in words. */
export function triggerWords(r: Pick<RoutineRow, 'trigger' | 'cron' | 'event'>): string {
  if (r.trigger === 'cron') return cronWords(r.cron);
  if (r.trigger === 'event') return `When ${eventLabel(r.event).replace(/^(A|An) /, (a) => a.toLowerCase())}`;
  return 'Run now only';
}

// Session events (fleet-core `routines::EVENTS`): "A session is …", unless
// SESSION_EVENT_LABELS names it whole (review w06-9; the phone's
// AutomationViewModel.eventLabel says the same).
const SESSION_EVENT_LABELS: Record<string, string> = {
  stop_failure: 'A session’s turn fails',
  auto_restore_failed: 'An automatic restore attempt fails',
  account_switch_failed: 'An account switch fails',
};
const EVENT_WORDS: Record<string, string> = {
  turn_done: 'done with a turn',
  needs_you: 'waiting for you',
  stuck: 'stuck',
  lost: 'lost',
  stop_failure: 'failed at a turn',
  task_done: 'done with its task',
  task_failed: 'failed at its task',
  session_restore_failed: 'not restored after a reboot',
  workspace_repair_failed: 'left with a broken workspace',
  auto_restored: 'brought back automatically',
  auto_restore_failed: 'not brought back by an automatic restore attempt',
  account_switched: 'moved to another account',
  account_switch_failed: 'not moved by an account switch',
  session_moved: 'moved to another host',
};
export function eventWords(e: string | undefined): string {
  return (e && EVENT_WORDS[e]) || e || 'event';
}

// Fleet events (fleet-core `routines::FLEET_EVENTS`, migration 201): what
// happened to a host, an account or a mission, written once per change.
const FLEET_EVENT_LABELS: Record<string, string> = {
  host_offline: 'A host goes offline',
  host_online: 'A host is back online',
  host_low: 'A host runs low on disk or memory',
  account_limited: 'An account hits its limit',
  account_available: 'An account is under its limit again',
  login_signed_out: 'A Claude login is signed out',
  mission_done: 'A mission completes',
  mission_failed: 'A mission fails',
  ticket_done: 'A ticket is marked done',
  check_passed: 'An AI check passes',
  check_failed: 'An AI check fails',
};
/** The fleet events about no host: they take no host filter. */
const HOSTLESS_EVENTS = new Set([
  'account_limited',
  'account_available',
  'mission_done',
  'mission_failed',
  'ticket_done',
  'check_passed',
  'check_failed',
]);
export function isFleetEvent(e: string | undefined): boolean {
  return !!e && e in FLEET_EVENT_LABELS;
}
/** Whether an event may narrow to one host. */
export function takesHostFilter(e: string | undefined): boolean {
  return !!e && !HOSTLESS_EVENTS.has(e);
}

// Pull request triggers (M15 step G2.4; fleet-core `routines::PR_EVENTS`):
// reconcile writes one on the timeline of the session that opened a PR when
// its review, checks or state change. Only they take a repo filter and
// `anyone`; every event may hold a rate.
export type EventAuthor = 'me' | 'anyone';
const PR_EVENT_LABELS: Record<string, string> = {
  pr_opened: 'A pull request is opened',
  pr_review: 'A pull request gets a review',
  pr_ci_failed: 'A pull request’s checks fail',
  pr_ci_passed: 'A pull request’s checks pass',
  pr_merged: 'A pull request is merged',
};
/** The events the editor offers, in its groups: sessions, pull requests, the fleet. */
export const EVENT_GROUPS: readonly { label: string; events: readonly string[] }[] = [
  { label: 'Sessions', events: Object.keys(EVENT_WORDS) },
  { label: 'Pull requests', events: Object.keys(PR_EVENT_LABELS) },
  { label: 'Hosts, accounts, missions and tickets', events: Object.keys(FLEET_EVENT_LABELS) },
];
export function isPrEvent(e: string | undefined): boolean {
  return !!e && e in PR_EVENT_LABELS;
}
/** An event as the editor's select names it. */
export function eventLabel(e: string | undefined): string {
  return (e && (PR_EVENT_LABELS[e] || FLEET_EVENT_LABELS[e] || SESSION_EVENT_LABELS[e])) || `A session is ${eventWords(e)}`;
}
/** The rate choices: absent is "every time". */
export const RATE_CHOICES: readonly { secs?: number; label: string }[] = [
  { label: 'every time' },
  { secs: 600, label: 'once per 10 minutes' },
  { secs: 3600, label: 'once per hour' },
  { secs: 86400, label: 'once per day' },
];

/** An event routine's filters, as the editor holds them. */
export interface EventFilter {
  repo: string;
  author: EventAuthor;
  /** A host alias, '' for any host. */
  host: string;
  /** Seconds as text, '' for every time. */
  rate: string;
}
export function eventFilterOf(
  r: Pick<RoutineInput, 'event_repo' | 'event_author' | 'event_rate_secs' | 'event_host'>,
): EventFilter {
  return {
    repo: r.event_repo ?? '',
    author: r.event_author === 'anyone' ? 'anyone' : 'me',
    host: r.event_host ?? '',
    rate: r.event_rate_secs ? String(r.event_rate_secs) : '',
  };
}
/** The fields `save` sends for `event`: none for another trigger, the
 *  repo and author only for a pull request event (the hub refuses them on
 *  a session one), and the host only for an event about a host. */
export function eventFilterInput(
  trigger: string,
  event: string | undefined,
  f: EventFilter,
): Pick<RoutineInput, 'event_repo' | 'event_author' | 'event_rate_secs' | 'event_host'> {
  if (trigger !== 'event') return {};
  const rate = Number(f.rate);
  const out: Pick<RoutineInput, 'event_repo' | 'event_author' | 'event_rate_secs' | 'event_host'> =
    Number.isInteger(rate) && rate > 0 ? { event_rate_secs: rate } : {};
  const host = (f.host ?? '').trim();
  if (host && takesHostFilter(event)) out.event_host = host;
  if (!isPrEvent(event)) return out;
  const repo = f.repo.trim();
  if (repo) out.event_repo = repo;
  if (f.author === 'anyone') out.event_author = 'anyone';
  return out;
}
/** What one rate counts: a PR, a session, or what a fleet event is about. */
export function rateSubject(e: string | undefined): string {
  if (isPrEvent(e)) return 'PR';
  if (!isFleetEvent(e)) return 'session';
  // The hub counts a signed-out login per login (`login:<host>:<profile>`),
  // not per host (review w06-10).
  if (e === 'login_signed_out') return 'login';
  if (e?.startsWith('host_')) return 'host';
  return e?.startsWith('account_') ? 'account' : 'mission';
}
/** The hosts "Only on host" offers (review w06-11): every unhidden one, but
 *  for a fleet event only those in the routine's host's org, as the hub
 *  refuses the rest at save. Without a routine host, every unhidden one. */
export function eventHostChoices(
  hosts: readonly { alias: string; hidden?: boolean; org_id?: number | null }[],
  event: string | undefined,
  routineHost: string | undefined,
): string[] {
  const shown = hosts.filter((h) => !h.hidden);
  const own = routineHost ? hosts.find((h) => h.alias === routineHost) : undefined;
  if (!own || !isFleetEvent(event)) return shown.map((h) => h.alias);
  const org = own.org_id ?? null;
  return shown.filter((h) => (h.org_id ?? null) === org).map((h) => h.alias);
}
/** "only in acme/web · on mac · anyone's · once per PR per hour", or '' when nothing narrows it. */
export function eventFilterWords(
  r: Pick<RoutineRow, 'event' | 'event_repo' | 'event_author' | 'event_rate_secs' | 'event_host'>,
): string {
  const pr = isPrEvent(r.event);
  const parts: string[] = [];
  if (pr && r.event_repo) parts.push(`only in ${r.event_repo}`);
  if (r.event_host) parts.push(`on ${r.event_host}`);
  if (pr) parts.push(r.event_author === 'anyone' ? 'anyone’s' : 'mine');
  if (r.event_rate_secs) parts.push(rateWords(r.event_rate_secs, r.event));
  return parts.join(' · ');
}

/** On / Paused / Paused by fleet, the routine's switch in words. */
export function routineStateWords(r: Pick<RoutineRow, 'enabled' | 'paused_reason'>): string {
  if (r.enabled) return 'On';
  return r.paused_reason ? 'Paused by fleet' : 'Paused';
}

/** A run's result in the status words (Working, Failed, Done, Needs you). */
export function runWords(run: Pick<RoutineRunRow, 'state' | 'outcome' | 'reason'>): string {
  if (run.state === 'running') return 'Working';
  if (run.state === 'skipped') return run.reason ? `Skipped: ${run.reason}` : 'Skipped';
  if (run.state === 'failed' || run.outcome === 'failed') return run.reason ? `Failed: ${run.reason}` : 'Failed';
  if (run.outcome === 'needs_person') return 'Needs you';
  if (run.outcome === 'nothing') return 'Nothing to do';
  return 'Done';
}

/** Who read a run's outcome, when it was Jev (step 8.10): its answer is a
 *  reading of the run's last screen, which the exit and the rules override.
 *  `undefined` for the exit and the rules, which say it themselves. */
export function runSourceHint(run: Pick<RoutineRunRow, 'outcome' | 'outcome_source'>): string | undefined {
  if (run.outcome_source !== 'jev' || !run.outcome) return undefined;
  return "Jev read this from the run's last screen. Open the run's session to check it.";
}

/** Dollars typed by a person as micro-dollars; empty or bad is no limit
 *  (`budgetProblem` says which, so a bad one never saves as none). A
 *  comma is a decimal point too ("5,50", the Slovak way). */
export function microsOf(text: string): number | undefined {
  const t = text.trim().replace(/^\$\s*/, '').replace(',', '.');
  if (t === '' || !/^\d+(\.\d{1,2})?$/.test(t)) return undefined;
  return Math.round(Number(t) * 1_000_000);
}

/** What is wrong with a budget field, or null when it is empty (no
 *  limit) or an amount above $0 (review w05-5, w05-6). */
export function budgetProblem(text: string): string | null {
  if (text.trim() === '') return null;
  const m = microsOf(text);
  if (m === undefined) return 'Write an amount like 5 or 5.50.';
  return m > 0 ? null : 'A budget is above $0; leave it empty for no limit.';
}

/** The longest time cap in minutes: six hours, past which the hub fails any run. */
export const CAP_MAX_MIN = 360;

/** What is wrong with the Time cap field, or null when it is empty (no
 *  cap) or whole minutes from 1 to 360 (the hub's 60 s to six hours). */
export function capProblem(text: string): string | null {
  const t = text.trim();
  if (t === '') return null;
  const n = Number(t);
  return /^\d+$/.test(t) && n >= 1 && n <= CAP_MAX_MIN ? null : `Whole minutes, 1 to ${CAP_MAX_MIN}; leave it empty for no cap.`;
}

/** "once per 30 minutes": an event rate in words, for one the presets lack. */
export function rateLabel(secs: number): string {
  const unit = (n: number, w: string) => (n === 1 ? `once per ${w}` : `once per ${n} ${w}s`);
  if (secs % 86400 === 0) return unit(secs / 86400, 'day');
  if (secs % 3600 === 0) return unit(secs / 3600, 'hour');
  if (secs % 60 === 0) return unit(secs / 60, 'minute');
  return unit(secs, 'second');
}

/** "once per session per 30 minutes": a rate as the editor and the
 *  definition both say it, counted per what the event is about. */
export function rateWords(secs: number, event: string | undefined): string {
  return rateLabel(secs).replace('once per', `once per ${rateSubject(event)} per`);
}

/** A preview `problem` that is about the cron line itself (it does not
 *  parse, or never fires), as the cron parser words it. */
export function isCronProblem(problem: string | undefined): boolean {
  return !!problem && /^(a schedule has five fields|(minute|hour|day of month|month|weekday): )|never fires$|needs cron$/.test(problem);
}

// ---- templates ------------------------------------------------------------

/** The device's offset east of UTC, in minutes, which a cron line is read at. */
export function deviceOffsetMin(): number {
  return -new Date().getTimezoneOffset();
}

/** The first template (step 8.6): every weekday morning, review the open
 *  PRs that changed since yesterday; comment on real defects, never push. */
export function morningPrSweep(host_alias: string, project_id: number, repo?: string): RoutineInput {
  return {
    name: 'Morning PR sweep',
    enabled: true,
    trigger: 'cron',
    cron: '30 7 * * 1-5',
    utc_offset_min: deviceOffsetMin(),
    host_alias,
    project_id,
    prompt:
      `Review every open PR in ${repo ?? 'this repository'} that changed since yesterday: ` +
      'CI, merge conflicts and open review threads. Comment on real defects only. Never push.',
    budget_run_micros: 2_000_000,
    budget_day_micros: 5_000_000,
    overlap: 'skip',
  };
}

export const TEMPLATES: { id: string; label: string; description: string }[] = [
  { id: 'morning-pr-sweep', label: 'Morning PR sweep', description: 'Weekdays 07:30 · CI, conflicts and review threads' },
];

/** The safety read of the failed runs for the badge: `run:changed` drives
 *  it, this only catches a missed event. */
export const FAILING_EVERY_MS = 15 * 60_000;
/** A run step arrived: read this long after it, so a burst is one read. */
export const FAILING_SETTLE_MS = 2_000;
/** At most one event-driven read this often while runs keep stepping. */
export const FAILING_GAP_MS = 60_000;

type RunListen = (event: string, on: (e: { payload: unknown }) => void) => Promise<() => void>;

/**
 * Keep `failing` fresh for the Needs you badge, whatever view shows. Read it
 * now, then when a routine run records a step (`run:changed`, settled and at
 * most once a minute), and every 15 minutes in case an event was missed.
 * The 15-minute tick waits while the window is hidden or behind another app
 * (and reads once when it returns); a run event reads at once even then, so
 * a routine that fails at night is notified and badged (review w58-1). An older hub answers E_INVALID for
 * `failing`, which leaves it empty and stops the reads. Returns the stop.
 */
export function trackFailingRoutines(
  deps: {
    load?: () => Promise<Result<FailingRoutine[]>>;
    doc?: Document | null;
    win?: Window | null;
    every?: number;
    listen?: RunListen;
  } = {},
): () => void {
  const load = deps.load ?? failingRoutines;
  const listen = deps.listen ?? (tauriListen as RunListen);
  let lastRead = 0;
  let stopped = false;
  const poller = pollWhileShown(
    async () => {
      lastRead = Date.now();
      const r = await load();
      if (stopped) return false;
      setFailing(r);
      if (!r.ok && r.error.code === 'E_INVALID') return stop();
    },
    { every: deps.every ?? FAILING_EVERY_MS, doc: deps.doc, win: deps.win, pokeWhileAway: true },
  );
  let pending: ReturnType<typeof setTimeout> | null = null;
  let unlisten: (() => void) | null = null;
  void listen(RUN_CHANGED_EVENT, (e) => {
    const ref = (e.payload as { run_ref?: unknown } | null)?.run_ref;
    // Only a routine's run can change which routines are failing.
    if (typeof ref === 'string' && !ref.startsWith('routine:')) return;
    if (pending !== null || stopped) return;
    const wait = Math.max(FAILING_SETTLE_MS, lastRead + FAILING_GAP_MS - Date.now());
    pending = setTimeout(() => {
      pending = null;
      poller.poke();
    }, wait);
  })
    .then((u) => (stopped ? u() : (unlisten = u)))
    .catch(() => {});
  function stop(): false {
    stopped = true;
    poller.stop();
    unlisten?.();
    if (pending !== null) clearTimeout(pending);
    return false;
  }
  return () => void stop();
}

// ---- the Automation list and detail (board Automation) ---------------------

/** A cron line's days and time apart: `30 7 * * 1-5` → Weekdays, 07:30.
 *  `at` is absent for a line without one fixed time. */
export function cronParts(cron: string | undefined): { days: string; at?: string } {
  const words = cronWords(cron);
  const m = /^(.*) (\d\d:\d\d)$/.exec(words);
  return m ? { days: m[1], at: m[2] } : { days: words };
}

/** A routine run as the list reads it: the newest fire that ran, and, when
 *  fires after it were skipped, the newest skip's reason. */
export type LastRun = RunRow & { skipped?: string; onlySkipped?: true };

/** A skipped fire in the unified runs view: the hub maps `skipped` to
 *  `nothing_to_do` and it started no session (store/runs.rs ROUTINE_BRANCH). */
export function isSkippedFire(r: Pick<RunRow, 'outcome' | 'session_ids'>): boolean {
  return r.outcome === 'nothing_to_do' && (r.session_ids?.length ?? 0) === 0;
}

/** The newest run of each routine that was not skipped, from `list_runs`
 *  rows. A skip is not "nothing to do": the hub's `failing` passes over skips
 *  too, so a failed run followed by a night of skips still reads failed
 *  (review w85-2). A skip newer than that run rides along as `skipped`. */
export function lastRunByRoutine(runs: readonly RunRow[]): Map<number, LastRun> {
  const ran = new Map<number, RunRow>();
  const skip = new Map<number, RunRow>();
  for (const r of runs) {
    if (r.routine_id === undefined) continue;
    const into = isSkippedFire(r) ? skip : ran;
    const had = into.get(r.routine_id);
    if (!had || r.started_at > had.started_at) into.set(r.routine_id, r);
  }
  const out = new Map<number, LastRun>();
  for (const [id, sk] of skip) {
    const r = ran.get(id);
    if (!r || sk.started_at > r.started_at) {
      const why = (sk.summary ?? '').replace(/^[a-z_]+(: )?/, '');
      out.set(id, r ? { ...r, skipped: why } : { ...sk, skipped: why, onlySkipped: true });
    }
  }
  for (const [id, r] of ran) if (!out.has(id)) out.set(id, r);
  return out;
}

const LAST_WORDS: Record<string, string> = {
  ok: 'last run OK',
  failed: 'last run failed',
  needs_person: 'last run needs you',
  nothing_to_do: 'last run had nothing to do',
};

function inWords(secs: number): string {
  if (secs < 60) return `${Math.max(0, Math.floor(secs))}s`;
  if (secs < 3600) return `${Math.floor(secs / 60)}m`;
  if (secs < 86400) return `${Math.floor(secs / 3600)}h`;
  return `${Math.floor(secs / 86400)}d`;
}

/** A routine's state as the list's dot says it: running now, its newest run
 *  failed, paused, or on. */
export function routineDot(r: Pick<RoutineRow, 'enabled'>, last?: Pick<RunRow, 'outcome'> & Pick<LastRun, 'onlySkipped'>): OfState {
  if (last?.outcome === 'running') return 'working';
  // Only skips so far: nothing ran, so nothing to call done.
  if (last?.onlySkipped) return 'idle';
  if (last?.outcome === 'failed') return 'failed';
  if (last?.outcome === 'needs_person') return 'waiting';
  return r.enabled ? 'done' : 'idle';
}

/** The list row's second line: "Weekdays · last run OK · next in 18h",
 *  "Daily · running now on mercury", "Fridays 16:00 · paused by you". */
export function routineLine(
  r: Pick<RoutineRow, 'enabled' | 'paused_reason' | 'trigger' | 'cron' | 'event' | 'next_run_at' | 'skip_next' | 'host_alias'>,
  last: (Pick<RunRow, 'outcome'> & Pick<LastRun, 'skipped' | 'onlySkipped'>) | undefined,
  nowSec: number,
): string {
  const when = r.trigger === 'cron' ? cronParts(r.cron) : null;
  if (!r.enabled) {
    return `${triggerWords(r)} · ${r.paused_reason ? 'paused by fleet' : 'paused by you'}`;
  }
  const parts = [when ? when.days : triggerWords(r)];
  if (last?.outcome === 'running') return `${parts[0]} · running now on ${r.host_alias}`;
  if (!last?.onlySkipped) parts.push(last ? (LAST_WORDS[last.outcome] ?? 'last run done') : 'not run yet');
  if (last?.skipped !== undefined) parts.push(last.skipped ? `last fire skipped: ${last.skipped}` : 'last fire skipped');
  if (r.skip_next) parts.push('next one skipped');
  else if (r.next_run_at) parts.push(r.next_run_at > nowSec ? `next in ${inWords(r.next_run_at - nowSec)}` : 'due now');
  return parts.join(' · ');
}

/** A run's state for its dot in the Runs list. */
export function runDot(run: Pick<RoutineRunRow, 'state' | 'outcome'>): OfState {
  if (run.state === 'running') return 'working';
  if (run.state === 'skipped') return 'idle';
  if (run.state === 'failed' || run.outcome === 'failed') return 'failed';
  if (run.outcome === 'needs_person') return 'waiting';
  return 'done';
}

/** "$0.42 · 6 min": what the finished runs cost and took on average. */
export function averageRun(runs: readonly RoutineRunRow[]): string | null {
  const done = runs.filter((r) => r.finished_at !== undefined && r.state !== 'skipped');
  if (done.length === 0) return null;
  const cost = done.reduce((s, r) => s + r.cost_micros, 0) / done.length;
  const secs = done.reduce((s, r) => s + (r.finished_at! - r.started_at), 0) / done.length;
  return `${money(Math.round(cost))} · ${secs < 60 ? `${Math.floor(secs)}s` : `${Math.round(secs / 60)} min`}`;
}

/**
 * When a run started, for the run list: `Today 08:30`, within six days
 * `Mon 08:30`, older `Mon 9 Nov 08:30`. The list holds up to
 * `ROUTINE_RUNS_SHOWN` runs, which for a daily routine is three weeks: a
 * bare weekday then names three different days (review w30-4).
 */
export function runClock(sec: number, nowMs: number = Date.now(), locale?: string): string {
  const d = new Date(sec * 1000);
  if (Number.isNaN(d.getTime())) return '—';
  const hm = `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`;
  if (d.toDateString() === new Date(nowMs).toDateString()) return `Today ${hm}`;
  const far = Math.abs(nowMs - d.getTime()) >= 6 * 86_400_000;
  const day = new Intl.DateTimeFormat(locale, far ? { weekday: 'short', day: 'numeric', month: 'short' } : { weekday: 'short' })
    .format(d)
    .replace(',', '');
  return `${day} ${hm}`;
}

/** When it runs next, in words: "in 18h", "Next one skipped", "Paused". */
export function nextRunWords(r: Pick<RoutineRow, 'enabled' | 'trigger' | 'next_run_at' | 'skip_next'>, nowSec: number): string {
  if (!r.enabled) return 'Paused';
  if (r.trigger === 'manual') return 'Only with Run now';
  if (r.trigger === 'event') return 'On its event';
  if (r.skip_next) return 'Next one skipped';
  if (!r.next_run_at) return 'Not scheduled';
  return r.next_run_at > nowSec ? `in ${inWords(r.next_run_at - nowSec)}` : 'Due now';
}

/** What the routine's runs spent since `since` (unix seconds). */
export function spentSince(runs: readonly RoutineRunRow[], since: number): number {
  return runs.filter((r) => r.started_at >= since).reduce((s, r) => s + r.cost_micros, 0);
}

/** How many runs `get` returns at most (fleet-core `routines::RUNS_SHOWN`):
 *  a detail holding this many may have more. */
export const ROUTINE_RUNS_SHOWN = 20;

/** What deleting a routine loses, for the destructive confirm (G1.4): only
 *  the routine. Its runs stay in Runs under its name (fleet-core
 *  `delete_routine`, migration 166, gap plan G7.4) and the sessions they
 *  started keep running, so nothing counted is lost: `loss` is 0 and `lead`
 *  says what stays. */
export function routineDeleteLoss(detail: Pick<RoutineDetail, 'runs'>): { loss: number; lead: string } {
  const n = detail.runs.length;
  const runs =
    n === 0
      ? 'It has no runs yet.'
      : n >= ROUTINE_RUNS_SHOWN
        ? `Its ${n} or more runs stay in Runs under its name.`
        : `Its ${n === 1 ? 'run stays' : `${n} runs stay`} in Runs under its name.`;
  return { loss: 0, lead: `${runs} Sessions it started keep running. The routine itself can't be brought back.` };
}

// ---- the schedule picker and its next run (gap plan G2.3) -----------------

/** The picker's days: each a cron day-of-week field, `hourly` and `custom`
 *  aside. */
export type ScheduleDays = 'daily' | 'weekdays' | 'weekends' | '0' | '1' | '2' | '3' | '4' | '5' | '6' | 'hourly' | 'custom';

export const SCHEDULE_DAYS: { id: ScheduleDays; label: string }[] = [
  { id: 'weekdays', label: 'Weekdays' },
  { id: 'daily', label: 'Every day' },
  { id: 'weekends', label: 'Weekends' },
  ...['1', '2', '3', '4', '5', '6', '0'].map((d) => ({ id: d as ScheduleDays, label: DAYS[Number(d)] })),
  { id: 'hourly', label: 'Every hour' },
  { id: 'custom', label: 'Custom (cron)' },
];

const DOW: Partial<Record<ScheduleDays, string>> = { daily: '*', weekdays: '1-5', weekends: '0,6' };

/** A cron line as the picker reads it: days and an `HH:MM` time (for
 *  `hourly`, the minute as `:MM`); a line it cannot show is `custom`. */
export function schedulePick(cron: string | undefined): { days: ScheduleDays; time: string } {
  const c = (cron ?? '').trim();
  const custom = { days: 'custom' as const, time: '09:00' };
  if (c === '@hourly') return { days: 'hourly', time: '00' };
  if (c === '@daily') return { days: 'daily', time: '00:00' };
  const p = c.split(/\s+/);
  if (p.length !== 5) return custom;
  const [min, hour, dom, mon, dow] = p;
  if (!/^\d{1,2}$/.test(min) || Number(min) > 59 || dom !== '*' || mon !== '*') return custom;
  if (hour === '*' && dow === '*') return { days: 'hourly', time: pad(Number(min)) };
  if (!/^\d{1,2}$/.test(hour) || Number(hour) > 23) return custom;
  const time = `${pad(Number(hour))}:${pad(Number(min))}`;
  const days = (Object.keys(DOW) as ScheduleDays[]).find((k) => DOW[k] === dow) ?? (dow === '6,0' ? 'weekends' : /^[0-6]$/.test(dow) ? (dow as ScheduleDays) : null);
  return days ? { days, time } : custom;
}

/** The cron line the picker means; `null` for `custom` or a bad time. */
export function scheduleCron(days: ScheduleDays, time: string): string | null {
  if (days === 'custom') return null;
  if (days === 'hourly') {
    const m = /^:?(\d{1,2})$/.exec(time.trim()) ?? /^\d{1,2}:(\d{2})$/.exec(time.trim());
    if (!m || Number(m[1]) > 59) return null;
    return `${Number(m[1])} * * * *`;
  }
  const m = /^(\d{1,2}):(\d{2})$/.exec(time.trim());
  if (!m || Number(m[1]) > 23 || Number(m[2]) > 59) return null;
  return `${Number(m[2])} ${Number(m[1])} * * ${DOW[days] ?? days}`;
}

/** The device's IANA time zone ("Europe/Bratislava"), or null. */
export function deviceZone(): string | null {
  try {
    return Intl.DateTimeFormat().resolvedOptions().timeZone || null;
  } catch {
    return null;
  }
}

/** Minutes east of UTC in `timeZone` (the device's when absent) at `sec`. */
export function zoneOffsetMin(sec: number, timeZone?: string): number {
  if (!timeZone) return -new Date(sec * 1000).getTimezoneOffset();
  const name = new Intl.DateTimeFormat('en-US', { timeZone, timeZoneName: 'longOffset' })
    .formatToParts(new Date(sec * 1000))
    .find((p) => p.type === 'timeZoneName')?.value;
  const m = /GMT([+-])(\d{2}):?(\d{2})?/.exec(name ?? '');
  if (!m) return 0;
  return (m[1] === '-' ? -1 : 1) * (Number(m[2]) * 60 + Number(m[3] ?? 0));
}

/** Zones a routine's Time zone select offers: every zone this runtime
 *  knows (`Intl.supportedValuesOf`), else a short list of common ones,
 *  always with UTC, the device's zone and `keep` (the routine's own, so
 *  editing never drops it). Sorted, each once. */
export function zoneChoices(keep?: string | null): string[] {
  let all: string[] = [];
  try {
    const sv = (Intl as unknown as { supportedValuesOf?: (k: string) => string[] }).supportedValuesOf;
    all = sv ? sv('timeZone') : [];
  } catch {
    all = [];
  }
  if (all.length === 0) {
    all = ['Europe/London', 'Europe/Berlin', 'Europe/Bratislava', 'Europe/Prague', 'America/New_York', 'America/Chicago', 'America/Los_Angeles', 'Asia/Tokyo', 'Australia/Sydney'];
  }
  const set = new Set(all);
  set.add('UTC');
  const device = deviceZone();
  if (device) set.add(device);
  if (keep) set.add(keep);
  return [...set].sort((a, b) => a.localeCompare(b));
}

/** The clock a cron routine is read at, when it is not this device's: its
 *  zone, or its UTC offset for a routine saved without one (every routine
 *  saved over MCP, offset 0, reads "UTC"). Null when it matches the device,
 *  so a local routine keeps its plain "09:00" (review w30-3). */
export function routineClockLabel(
  r: Pick<RoutineRow, 'time_zone' | 'utc_offset_min'>,
  zone: string | null = deviceZone(),
  offsetMin: number = deviceOffsetMin(),
): string | null {
  if (r.time_zone) return r.time_zone === zone ? null : r.time_zone;
  const off = r.utc_offset_min ?? 0;
  if (off === offsetMin) return null;
  return off === 0 ? 'UTC' : offsetWords(off);
}

/** The start of the day `nowMs` falls in, in a routine's own clock: its
 *  zone, else its offset. The hub reads a routine's day budget so
 *  (`local_day_start_in`), not in this device's day (review w30-4). */
export function routineDayStart(r: Pick<RoutineRow, 'time_zone' | 'utc_offset_min'>, nowMs: number): number {
  const now = Math.floor(nowMs / 1000);
  let off = r.utc_offset_min ?? 0;
  if (r.time_zone) {
    try {
      off = zoneOffsetMin(now, r.time_zone);
    } catch {
      // An unknown zone: the saved offset.
    }
  }
  const local = now + off * 60;
  return local - (((local % 86400) + 86400) % 86400) - off * 60;
}

/** "UTC+02:00" from minutes east. */
export function offsetWords(min: number): string {
  const a = Math.abs(min);
  return `UTC${min < 0 ? '−' : '+'}${pad(Math.floor(a / 60))}:${pad(a % 60)}`;
}

/** A fire as the board says it: "Mon 12 Oct, 08:30", in `timeZone` (the
 *  device's when absent). */
export function nextRunLabel(sec: number, timeZone?: string): string {
  const d = new Date(sec * 1000);
  const parts = new Intl.DateTimeFormat('en-GB', {
    timeZone,
    weekday: 'short',
    day: 'numeric',
    month: 'short',
    hour: '2-digit',
    minute: '2-digit',
    hourCycle: 'h23',
  }).formatToParts(d);
  const v = (t: string) => parts.find((p) => p.type === t)?.value ?? '';
  return `${v('weekday')} ${v('day')} ${v('month')}, ${v('hour')}:${v('minute')}`;
}

/**
 * The first of `runs` whose wall-clock time moved because a clock change
 * lies between now and it: a routine read at the UTC offset it was saved
 * at (no zone, or a hub that predates zones: fleet-core `routines::cron`)
 * fires an hour off past a daylight-saving change. `null` when none moved.
 */
export function clockChange(
  runs: readonly number[],
  savedOffsetMin: number,
  timeZone?: string,
): { at: number; shiftMin: number } | null {
  for (const at of runs) {
    const shift = zoneOffsetMin(at, timeZone) - savedOffsetMin;
    if (shift !== 0) return { at, shiftMin: shift };
  }
  return null;
}

/** The clock-change warning a dry run earns: none when the hub reads the
 *  schedule in its zone (`zoned`), where a clock change moves nothing. */
export function previewClockChange(
  p: Pick<RoutinePreview, 'next_runs' | 'utc_offset_min' | 'zoned'>,
  timeZone?: string,
): { at: number; shiftMin: number } | null {
  return p.zoned ? null : clockChange(p.next_runs, p.utc_offset_min, timeZone);
}

/** The editor's dry-run line: "Dry run: on mercury, in acme/web, as
 *  me@x.com, at most $2.00 a run." */
export function dryRunLine(
  d: { host_alias: string; profile?: string; budget_run_micros?: number },
  project: string,
  account: string | null,
): string {
  const as = account ?? (d.profile ? `profile ${d.profile}` : "the host's own login");
  const cap = d.budget_run_micros !== undefined ? `at most ${money(d.budget_run_micros)} a run` : 'no limit a run';
  return `Dry run: on ${d.host_alias}, in ${project}, as ${as}, ${cap}.`;
}

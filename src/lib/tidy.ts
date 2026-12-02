// Tidy-up (work graph M7): what fleet suggests cleaning up, and the user's
// choices. The backend plans (`work { action: tidy }`) and applies
// (`work_link { action: tidy_apply }`); this module holds the last report,
// the vocabulary, and the pure helpers the sheet and Attention use.
//
// Nothing here acts on its own: every destructive action is a person's
// confirm in the sheet (or the backend's opt-in auto-tidy).

import { get, writable } from 'svelte/store';
import { invokeCmd, type Result } from './result';
import { acceptCommandRow, dismissGhostSession, type SessionRow } from './sessions';
import { ALL_SCOPES } from './orgs';
import { sizeText } from './hosts_table';
import { sessionIdBlocked } from './share';
import { errorText } from './error_copy';

/** `service::gc::tidy::TidyReason` — tolerant of values a newer hub adds. */
export type TidyReason =
  | 'done_idle'
  | 'pr_merged_idle'
  | 'not_planned'
  | 'duplicate_worktree'
  | 'same_work'
  | 'ghost_expiring'
  | 'idle_unlinked'
  | (string & {});

/** `service::gc::tidy::TidyAction`. */
export type TidyAction = 'archive' | 'safe_kill' | 'kill' | 'resume_or_expire' | (string & {});

/** The sheet's per-row choice: an action, or leaving the row alone. */
export type TidyChoice = 'safe_kill' | 'kill' | 'archive' | 'snooze' | 'never' | 'keep' | 'expire';

/** Reason order: the backend's ranking, the sheet's group order. */
export const TIDY_REASONS = [
  'done_idle',
  'pr_merged_idle',
  'not_planned',
  'duplicate_worktree',
  'same_work',
  'ghost_expiring',
  'idle_unlinked',
] as const;

/** Reasons auto-tidy never acts on, whatever the settings say (work graph
 *  M11.3, decision D19). */
export const NEVER_AUTO_REASONS: ReadonlySet<string> = new Set(['idle_unlinked', 'same_work']);

/** Reasons that rest on Jev's answer (redesign 6.9, Tidy › Duplicates): New
 *  layout only, and never ticked for the person. */
export const JEV_REASONS: ReadonlySet<string> = new Set(['same_work']);

/** Days a "Keep" holds a session out of the sheet. */
export const KEEP_DAYS = 7;

export const TIDY_REASON_LABELS: Record<string, string> = {
  done_idle: 'Done and idle',
  pr_merged_idle: 'PR merged, idle',
  not_planned: "Won't do / duplicate",
  duplicate_worktree: 'Duplicate on one worktree',
  same_work: 'Same work as another session',
  ghost_expiring: 'Lost session about to expire',
  idle_unlinked: 'Idle, no work linked',
};

/** The choice names the Tidy board uses (G3.12). Snooze (per link) and
 *  Keep (per session) read the same to a person: never both on one row. */
export const TIDY_CHOICE_LABELS: Record<TidyChoice, string> = {
  safe_kill: 'Clean up',
  kill: 'Kill',
  archive: 'Archive',
  snooze: `Keep for ${KEEP_DAYS} days`,
  never: 'Never',
  keep: `Keep for ${KEEP_DAYS} days`,
  expire: 'Expire',
};

/** What each choice does, in the words of the sheet's legend. They say what
 *  the backend's `tidy_apply` does, not more: Archive only folds the session
 *  into its work's Done section, a plain Kill removes no tree of its own. */
export const TIDY_CHOICE_HELP: Record<TidyChoice, string> = {
  safe_kill: 'Claude commits and pushes first; the worktree goes only if that succeeds',
  kill: 'Ends the pane now; offered only where it has no worktree of its own to remove (a shared tree, a shell, a review)',
  archive: "Folds it into its work's Done section; the pane, worktree and transcript stay",
  snooze: 'Out of Tidy for a week',
  never: 'Never suggest it again for this work',
  keep: 'Out of Tidy for a week',
  expire: 'Forgets a stopped session now instead of at the time shown; it can no longer be restored',
};

/** The legend's Restore line, shown when the sheet has stopped sessions. */
export const TIDY_RESTORE_HELP =
  'Brings the stopped sessions back, each resuming its Claude conversation; left alone, one expires at the time shown';

/** The legend: one line per choice the shown rows offer, in the sheet's
 *  order, a label once (Keep and Snooze read the same), and Restore when a
 *  stopped session is among them. */
export function tidyLegend(cands: readonly TidyCandidate[]): { label: string; help: string }[] {
  const offered = new Set<TidyChoice>();
  for (const c of cands) for (const ch of choicesFor(c)) offered.add(ch);
  const order: TidyChoice[] = ['safe_kill', 'kill', 'archive', 'snooze', 'keep', 'never', 'expire'];
  const out: { label: string; help: string }[] = [];
  const seen = new Set<string>();
  for (const ch of order) {
    if (!offered.has(ch) || seen.has(TIDY_CHOICE_LABELS[ch])) continue;
    seen.add(TIDY_CHOICE_LABELS[ch]);
    out.push({ label: TIDY_CHOICE_LABELS[ch], help: TIDY_CHOICE_HELP[ch] });
  }
  if (cands.some((c) => c.reason === 'ghost_expiring')) out.push({ label: 'Restore all', help: TIDY_RESTORE_HELP });
  return out;
}

export function tidyReasonLabel(r: string): string {
  return TIDY_REASON_LABELS[r] ?? r.replace(/_/g, ' ');
}

/** One suggestion (`service::gc::tidy::TidyCandidate`). */
export interface TidyCandidate {
  session_id: number;
  link_id?: number | null;
  host_alias: string;
  tmux_name: string;
  kind?: string;
  reason: TidyReason;
  secondary?: TidyReason[];
  action: TidyAction;
  since: number;
  label?: string | null;
  key?: string | null;
  item_status?: string | null;
  branch?: string | null;
  pr_url?: string | null;
  idle_secs?: number;
  expires_at?: number | null;
  archived?: boolean;
  /** Auto-tidy (when on) would act on it. */
  auto?: boolean;
  /** `same_work`: the session Jev says does the same work (the one kept). */
  same_as?: number | null;
  /** A `safe_kill` row's own worktree size in kB, as the host probe last
   *  measured it; absent when not measured (or from an older hub). */
  worktree_kb?: number | null;
  /** A `safe_kill` row's own worktree, the tree a clean up removes (G3.12);
   *  absent without one (or from an older hub). */
  worktree_path?: string | null;
}

/** `work { action: tidy }`. */
export interface TidyReport {
  candidates: TidyCandidate[];
  auto_tidy: boolean;
  auto_reasons: string[];
  done_days: number;
  idle_hours: number;
  /** `work.tidy_idle_unlinked_days` (absent from an older hub). */
  idle_unlinked_days?: number;
}

export interface TidyApplyItem {
  session_id: number;
  action: TidyChoice;
  link_id?: number | null;
  days?: number;
}

export interface TidyApplyResult {
  session_id: number;
  action: string;
  ok: boolean;
  outcome?: string | null;
  error?: string | null;
}

/** Work open again with past sessions (`store::ReopenedWork`). */
export interface ReopenedWork {
  item_id: number;
  key?: string | null;
  title: string;
  status_name?: string | null;
  url?: string | null;
  reopened_at: number;
  past_sessions: number;
  live_sessions?: number;
  last_host?: string | null;
}

export const EMPTY_REPORT: TidyReport = {
  candidates: [],
  auto_tidy: false,
  auto_reasons: [],
  done_days: 2,
  idle_hours: 4,
  idle_unlinked_days: 7,
};

/** The last tidy report and reopened list (refreshed by `refreshTidy`). */
export const tidyReport = writable<TidyReport>(EMPTY_REPORT);
export const reopenedWork = writable<ReopenedWork[]>([]);
/** Successful reads of the reopened list: the first is the baseline a
 *  "reopened" toast is measured against. */
export const reopenedLoads = writable(0);

/** Re-read the candidates and the reopened list. Errors keep the last value
 *  (an older hub without the actions answers E_INVALID: nothing to show). */
export async function refreshTidy(): Promise<void> {
  const [t, r] = await Promise.all([
    invokeCmd<TidyReport>('work_tidy'),
    invokeCmd<ReopenedWork[]>('work_reopened'),
  ]);
  if (t.ok && t.value) tidyReport.set({ ...EMPTY_REPORT, ...t.value });
  if (r.ok && Array.isArray(r.value)) {
    reopenedWork.set(r.value);
    reopenedLoads.update((n) => n + 1);
  }
}

/** Items of `list` not in `seen` (a newly reopened item toasts once). */
export function newlyReopened(seen: ReadonlySet<number>, list: ReopenedWork[]): ReopenedWork[] {
  return list.filter((w) => !seen.has(w.item_id));
}

// ── pure helpers ──

/** The choices a candidate's row offers. A kill is offered only for a live
 *  session; a plain kill only where the backend itself chose one (a shared
 *  worktree, bg / shell / review rows) — everywhere else a kill is the safe
 *  kill. Snooze / never / archive need a link to live on; a live session
 *  without one is kept per session instead (work graph M11.3). */
export function choicesFor(c: TidyCandidate): TidyChoice[] {
  const out: TidyChoice[] = [];
  if (c.action === 'safe_kill') out.push('safe_kill');
  if (c.action === 'kill') out.push('kill');
  if (c.link_id != null) {
    if (c.action !== 'resume_or_expire' && !c.archived) out.push('archive');
    out.push('snooze', 'never');
  } else if (c.action === 'safe_kill' || c.action === 'kill') {
    out.push('keep');
  }
  // G7.9: a stopped session can be let go now (`dismiss_ghost_session`),
  // last, so it is never the preselected choice of a linked row.
  if (c.action === 'resume_or_expire') out.push('expire');
  return out;
}

/** The preselected choice: the backend's action when the row offers it
 *  (`resume_or_expire` preselects nothing destructive: snooze). */
export function defaultChoice(c: TidyCandidate): TidyChoice | null {
  const choices = choicesFor(c);
  if ((choices as string[]).includes(c.action)) return c.action as TidyChoice;
  return choices[0] ?? null;
}

/** What the ticked rows free, in kB: the measured worktree of every ticked
 *  row whose choice is a safe kill (the one that removes its tree). `null`
 *  when none of them has a measured size, so the sheet says nothing rather
 *  than "frees about 0 MB". */
export function freedKb(
  candidates: readonly TidyCandidate[],
  ticked: ReadonlySet<number>,
  choice: ReadonlyMap<number, TidyChoice>,
): number | null {
  let total: number | null = null;
  for (const c of candidates) {
    if (!ticked.has(c.session_id) || c.worktree_kb == null) continue;
    if ((choice.get(c.session_id) ?? defaultChoice(c)) !== 'safe_kill') continue;
    total = (total ?? 0) + c.worktree_kb;
  }
  return total;
}

/** What an applied tidy frees, in kB: the measured worktree of every row
 *  whose safe kill went through. `null` when none of them was measured, so
 *  the toast says nothing rather than "0 MB". */
export function freedByResults(
  candidates: readonly TidyCandidate[],
  results: readonly TidyApplyResult[],
): number | null {
  const byId = new Map(candidates.map((c) => [c.session_id, c] as const));
  let total: number | null = null;
  for (const r of results) {
    const kb = byId.get(r.session_id)?.worktree_kb;
    if (!r.ok || r.action !== 'safe_kill' || kb == null) continue;
    total = (total ?? 0) + kb;
  }
  return total;
}

/**
 * The selected row's explanation (G3.12): why fleet suggests it, from what
 * the candidate carries, then what the chosen action does to it — the tree
 * a clean up removes, with its measured size. Whether that tree is clean or
 * pushed is not known until the clean up inspects it, so it is not claimed.
 */
export function tidyDetail(
  c: TidyCandidate,
  choice: TidyChoice | null,
  nowSecs: number = Math.floor(Date.now() / 1000),
): string {
  const facts: string[] = [];
  if (c.reason === 'pr_merged_idle') facts.push('PR merged');
  if (c.key && c.item_status) facts.push(`${c.key} is ${c.item_status}`);
  if (c.branch) facts.push(`branch ${c.branch}`);
  if (c.expires_at) facts.push(`stopped, ${expiresWords(c.expires_at, nowSecs)}`);
  else facts.push(tidyEvidence(c, nowSecs));
  const why = `${tidyReasonLabel(c.reason)}: ${facts.join(', ')}.`;
  let what: string;
  switch (choice) {
    case 'safe_kill': {
      const tree = c.worktree_path
        ? `${c.worktree_path}${c.worktree_kb != null ? ` (${sizeText(c.worktree_kb)})` : ''}`
        : 'its worktree';
      what =
        c.reason === 'idle_unlinked'
          ? `Clean up removes ${tree} only if it is clean and pushed; otherwise it is refused.`
          : `Clean up has Claude commit and push first, then removes ${tree}.`;
      break;
    }
    case 'kill':
      what = 'Kill ends the pane now; no worktree of its own is removed.';
      break;
    case 'archive':
      what = "Archive folds it into its work's Done section; nothing on the host changes.";
      break;
    case 'snooze':
    case 'keep':
      what = `Kept out of Tidy for ${KEEP_DAYS} days.`;
      break;
    case 'never':
      what = 'Never suggested again for this work.';
      break;
    case 'expire':
      what = 'Expire forgets the stopped session now; it can no longer be restored.';
      break;
    default:
      what = c.action === 'resume_or_expire' ? 'Resume or Restore all brings it back.' : '';
  }
  return what ? `${why} ${what}` : why;
}

/** "Restore all" on the stopped group: the group's session ids by host (the
 *  batch `restore_host_sessions` takes is per host), only those `allowed`. */
export function restoreBatches(
  cands: readonly TidyCandidate[],
  allowed: (sessionId: number) => boolean = () => true,
): { host: string; ids: number[] }[] {
  const byHost = new Map<string, number[]>();
  for (const c of cands) {
    if (c.reason !== 'ghost_expiring' || !allowed(c.session_id)) continue;
    const list = byHost.get(c.host_alias);
    if (list) list.push(c.session_id);
    else byHost.set(c.host_alias, [c.session_id]);
  }
  return [...byHost.entries()]
    .sort(([a], [b]) => a.localeCompare(b))
    .map(([host, ids]) => ({ host, ids }));
}

/** Whether a row starts ticked: every row whose default is an action,
 *  except a lost session (Resume is its own button) and a session with no
 *  work linked (M11.3: fleet cannot know what it was for, so a person ticks
 *  it, or uses its own Keep / Safe kill buttons), and Jev's `same_work`
 *  (6.9: a model's answer is a suggestion, a person ticks it). */
export function preselected(c: TidyCandidate): boolean {
  return (
    c.action !== 'resume_or_expire' &&
    c.reason !== 'idle_unlinked' &&
    !JEV_REASONS.has(c.reason) &&
    defaultChoice(c) !== null
  );
}

/** The evidence line of a candidate: "idle 9 d · no work linked" for an
 *  unlinked one (quiet since its last use), else "idle 5 h". */
export function tidyEvidence(c: TidyCandidate, nowSecs: number = Math.floor(Date.now() / 1000)): string {
  if (c.reason === 'idle_unlinked') return `idle ${formatIdle(nowSecs - c.since)} · no work linked`;
  return `idle ${formatIdle(c.idle_secs)}`;
}

/** Candidates grouped by primary reason, in reason order. */
export function groupByReason(cands: TidyCandidate[]): { reason: string; items: TidyCandidate[] }[] {
  const order = new Map<string, number>(TIDY_REASONS.map((r, i) => [r, i]));
  const groups = new Map<string, TidyCandidate[]>();
  for (const c of cands) {
    const list = groups.get(c.reason) ?? [];
    list.push(c);
    groups.set(c.reason, list);
  }
  return [...groups.entries()]
    .sort((a, b) => (order.get(a[0]) ?? 99) - (order.get(b[0]) ?? 99))
    .map(([reason, items]) => ({ reason, items }));
}

/** When a stopped session's row goes: "expires in 2 d", and "expiring
 *  now" once the time has passed (`formatIdle` clamps at "1 min", which
 *  read as "expires 1 min" for good; review w30-6). */
export function expiresWords(expiresAt: number, nowSecs: number = Math.floor(Date.now() / 1000)): string {
  const left = expiresAt - nowSecs;
  return left <= 0 ? 'expiring now' : `expires in ${formatIdle(left)}`;
}

/** "4 h", "2 d". */
export function formatIdle(secs: number | undefined | null): string {
  const s = Math.max(0, secs ?? 0);
  if (s >= 86_400) return `${Math.floor(s / 86_400)} d`;
  if (s >= 3_600) return `${Math.floor(s / 3_600)} h`;
  return `${Math.max(1, Math.floor(s / 60))} min`;
}

/** The items to send for the ticked rows. */
export function applyItems(
  cands: TidyCandidate[],
  ticked: ReadonlySet<number>,
  choice: ReadonlyMap<number, TidyChoice>,
): TidyApplyItem[] {
  const out: TidyApplyItem[] = [];
  for (const c of cands) {
    if (!ticked.has(c.session_id)) continue;
    const action = choice.get(c.session_id) ?? defaultChoice(c);
    if (!action) continue;
    const item: TidyApplyItem = { session_id: c.session_id, action };
    if (c.link_id != null) item.link_id = c.link_id;
    if (action === 'snooze') item.days = 7;
    if (action === 'keep') item.days = KEEP_DAYS;
    out.push(item);
  }
  return out;
}

// ── commands ──

export async function applyTidy(items: TidyApplyItem[]): Promise<Result<{ results: TidyApplyResult[] }>> {
  const r = await invokeCmd<{ results: TidyApplyResult[] }>('tidy_apply', { args: { items } });
  void refreshTidy();
  return r;
}

/** Apply the sheet's items: the Expire ones through `dismiss_ghost_session`
 *  (G7.9), one call each, the rest in one `tidy_apply`. Every item is
 *  reported in the order given; an `expire` that fails is a failed result,
 *  never a dropped one. Fails whole only when `tidy_apply` itself does. */
export async function applyTidyChoices(items: TidyApplyItem[]): Promise<Result<{ results: TidyApplyResult[] }>> {
  const expire = items.filter((i) => i.action === 'expire');
  const rest = items.filter((i) => i.action !== 'expire');
  const byId = new Map<number, TidyApplyResult>();
  if (rest.length > 0) {
    const r = await invokeCmd<{ results: TidyApplyResult[] }>('tidy_apply', { args: { items: rest } });
    if (!r.ok) {
      void refreshTidy();
      return r;
    }
    for (const x of r.value.results) byId.set(x.session_id, x);
  }
  // The write's own gate (`dismiss_ghost_session` is `drive`): a session
  // this client may not drive is refused here, whatever the sheet showed.
  const $sessionIdBlocked = get(sessionIdBlocked);
  for (const i of expire) {
    const blocked = $sessionIdBlocked(i.session_id, 'dismiss_ghost_session');
    if (blocked !== null) {
      byId.set(i.session_id, { session_id: i.session_id, action: 'expire', ok: false, outcome: null, error: blocked });
      continue;
    }
    const r = await dismissGhostSession(i.session_id);
    byId.set(i.session_id, {
      session_id: i.session_id,
      action: 'expire',
      ok: r.ok,
      outcome: r.ok ? 'expired' : null,
      error: r.ok ? null : (errorText(r.error) ?? 'expire failed'),
    });
  }
  void refreshTidy();
  const results = items.map((i) => byId.get(i.session_id)).filter((x): x is TidyApplyResult => x !== undefined);
  return { ok: true, value: { results } };
}

async function rowCmd(cmd: string, args: Record<string, unknown>): Promise<Result<SessionRow>> {
  const r = await invokeCmd<SessionRow>(cmd, { args });
  if (r.ok) acceptCommandRow(r.value);
  return r;
}

/** Un-archive (one click) — also the touch an attach sends. */
export function unarchiveSession(sessionId: number): Promise<Result<SessionRow>> {
  return rowCmd('unarchive_session_work', { session_id: sessionId });
}

export async function dismissReopened(itemId: number): Promise<Result<{ dismissed: boolean }>> {
  const r = await invokeCmd<{ dismissed: boolean }>('dismiss_reopened', { args: { item_id: itemId } });
  if (r.ok) reopenedWork.update((list) => list.filter((w) => w.item_id !== itemId));
  return r;
}

// ── group-by-work (M7.3) ──

/** A work group's sessions split into those shown and those archived into
 *  its Done section. A row that needs the user is never collapsed away,
 *  archived or not. */
export function splitArchived<T extends { work?: { archived_at?: number | null } | null }>(
  sessions: T[],
  needsYou: (s: T) => boolean = () => false,
): { live: T[]; archived: T[] } {
  const live: T[] = [];
  const archived: T[] = [];
  for (const s of sessions) {
    if (s.work?.archived_at != null && !needsYou(s)) archived.push(s);
    else live.push(s);
  }
  return { live, archived };
}

/** Reopened work by key, for the group headers' badge. */
export function reopenedByKey(list: ReopenedWork[]): Map<string, ReopenedWork> {
  const out = new Map<string, ReopenedWork>();
  for (const w of list) if (w.key) out.set(w.key, w);
  return out;
}

/** "reopened · 2 past sessions". */
export function reopenedBadge(w: ReopenedWork): string {
  return `reopened · ${w.past_sessions} past session${w.past_sessions === 1 ? '' : 's'}`;
}

/** Dry run: the candidates auto-tidy would act on with `reasons` allowed —
 *  whether or not it is on (the backend's `auto` flag says only "on and
 *  allowed"). Safe kill or archive only, never a plain kill. */
export function autoTidyPreview(cands: TidyCandidate[], reasons: ReadonlySet<string>): TidyCandidate[] {
  return cands.filter(
    (c) =>
      (c.action === 'safe_kill' || c.action === 'archive') &&
      reasons.has(c.reason) &&
      !NEVER_AUTO_REASONS.has(c.reason),
  );
}

/** Candidates whose session is in `scope` (`all` keeps every one; a
 *  candidate whose row is not loaded is kept). */
export function inScope(
  cands: TidyCandidate[],
  rows: readonly SessionRow[],
  scope: string,
  scopeOf: (s: SessionRow) => string,
): TidyCandidate[] {
  if (scope === ALL_SCOPES) return cands;
  const byId = new Map(rows.map((r) => [r.id, r]));
  return cands.filter((c) => {
    const r = byId.get(c.session_id);
    return !r || scopeOf(r) === scope;
  });
}

/**
 * A request to open the Tidy-up sheet from elsewhere (the Today view's Stale
 * section, work graph M9): `sessionIds` are ticked, the sheet shows only
 * them until "Show all" (M10.4), and the cursor starts on the first of them;
 * an empty list keeps the sheet's own preselection. The
 * sheet lives in the sidebar, so App expands a collapsed sidebar on a
 * request, and the sheet takes it once it has candidates. A request older
 * than {@link TIDY_REQUEST_TTL_MS} is dropped rather than opening the sheet
 * out of the blue later.
 */
export interface TidyRequest {
  sessionIds: number[];
  at: number;
}

export const TIDY_REQUEST_TTL_MS = 15_000;

export const tidyRequest = writable<TidyRequest | null>(null);

export function requestTidy(sessionIds: number[] = [], now: number = Date.now()): void {
  tidyRequest.set({ sessionIds, at: now });
}

/** Whether a request is still worth honouring at `now`. */
export function tidyRequestLive(r: TidyRequest | null, now: number = Date.now()): r is TidyRequest {
  return r !== null && now - r.at <= TIDY_REQUEST_TTL_MS;
}

/** Which rows a sheet opened by `r` ticks: the requested ones it can act on
 *  (never an unlinked one: M11.3, a person ticks those), or — with none
 *  requested — the usual preselection. */
export function requestedTicks(cands: readonly TidyCandidate[], r: TidyRequest): Set<number> {
  if (r.sessionIds.length === 0) return new Set(cands.filter(preselected).map((c) => c.session_id));
  const want = new Set(r.sessionIds);
  return new Set(
    cands
      .filter(
        (c) =>
          want.has(c.session_id) && choicesFor(c).length > 0 && c.reason !== 'idle_unlinked' && !JEV_REASONS.has(c.reason),
      )
      .map((c) => c.session_id),
  );
}

/**
 * What a sheet opened by a request shows (work graph M10.4): just the
 * requested candidates, so the Today view's Stale action opens a sheet about
 * those links and nothing else. `null` — the sheet's own opening, or a
 * request none of whose sessions is still a candidate — shows everything.
 */
export function requestedOnly(cands: readonly TidyCandidate[], sessionIds: readonly number[]): Set<number> | null {
  if (sessionIds.length === 0) return null;
  const hit = candidatesFor(cands, sessionIds);
  return hit.length > 0 ? new Set(hit.map((c) => c.session_id)) : null;
}

/** The candidates behind the given sessions (the Today view's Stale rows). */
export function candidatesFor(cands: readonly TidyCandidate[], sessionIds: readonly number[]): TidyCandidate[] {
  const ids = new Set(sessionIds);
  return cands.filter((c) => ids.has(c.session_id));
}

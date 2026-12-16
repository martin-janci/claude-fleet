// Limit handling (Orbit Fleet redesign step 4.4): whether a login on a host
// is past `accounts.pause_at`, and which other login there has headroom.
// Mirrors `service::account_limits`. A hub client asks the hub, which
// answers from the usage it followed (hub contract 14).
import { get, writable } from 'svelte/store';
import { accounts, accountsForbiddenFor } from './accounts';
import { modelFamily } from './attention';
import { hosts } from './hosts';
import { orgs, projectOrgId, sessionOrgOn } from './orgs';
import { projects } from './projects';
import { invokeCmd, type IpcError, type Result } from './result';
import { errorText } from './error_copy';
import { formatResetShort, leftOfUsed } from './account_usage';

/** Mirrors `account_limits::HostLogin`. */
export interface HostLogin {
  /** `null` = the host's own login. */
  profile: string | null;
  account_uuid: string;
  used_pct: number | null;
  /** When `used_pct` was read (unix seconds). Absent without a reading, and
   *  from an older backend. */
  read_at?: number | null;
  /** Fleet knows this login is signed out: a start or switch onto it opens
   *  `/login`, whatever its last reading says. Absent = signed in (or an
   *  older backend). */
  signed_out?: boolean;
  /** A login conflict names this login (a copied login, the macOS Keychain
   *  and a file, two logins on one account): a pick ranks it after every
   *  other, still used when nothing else is left (review w09-9). Absent =
   *  none (or an older backend). */
  conflicted?: boolean;
}

/** Of two candidates, whether `a` ranks before `b`: a conflicted login after
 *  every other, then the least used (review w09-9; the hub's `min_pick`). */
function ranksBefore(a: HostLogin, b: HostLogin): boolean {
  const ca = !!a.conflicted;
  const cb = !!b.conflicted;
  if (ca !== cb) return cb;
  return (a.used_pct as number) < (b.used_pct as number);
}

/** Mirrors `account_limits::Headroom`. */
export interface Headroom {
  pause_at_pct: number;
  chosen: HostLogin | null;
  over: boolean;
  suggestion: HostLogin | null;
  logins: HostLogin[];
  /** Why the login asked about may not take Claude work in the project at
   *  all, as the hub knows it. Absent when it may (or an older hub). */
  refusal?: { code: string; message: string } | null;
}

/** `projectId`: the project the work is in, so the suggestion is never a
 *  login on an account it forbids (docs/accounts.md, *Keep an account off a
 *  project*). `model`: the model the session runs or will run on
 *  (`launch_model`), so that model's own weekly window counts toward each
 *  login's use (review w10-5). Each sent only when known: an older hub
 *  ignores them either way. */
export function checkAccountHeadroom(
  hostAlias: string,
  profile: string | null,
  projectId?: number | null,
  model?: string | null,
): Promise<Result<Headroom>> {
  const args: Record<string, unknown> = { host_alias: hostAlias, profile };
  if (projectId != null) args.project_id = projectId;
  if (model) args.model = model;
  return invokeCmd<Headroom>('check_account_headroom', { args });
}

/** How a login reads in a choice: "work (m.janci@…)" or the account alone. */
export function loginLabel(l: HostLogin, accountName: (uuid: string) => string): string {
  const who = accountName(l.account_uuid);
  return l.profile ? `${l.profile} (${who})` : who;
}

/** A login's reading older than this is no longer the account's figure
 *  (3 h, the Accounts card's own limit and the phone's `STALE_ROOM_SECS`). */
export const STALE_ROOM_SECS = 3 * 3_600;

/** "5% left", "no reading", or "signed out": every usage figure in the app
 *  reads as % left (review 2026-11-03 D8). A reading older than
 *  `STALE_ROOM_SECS` is an estimate and says its age, as the phone does:
 *  "~60% left · read 4 d ago" (review w07-6). */
export function usedText(l: HostLogin, now: number = Math.floor(Date.now() / 1000)): string {
  if (l.signed_out) return 'signed out';
  if (l.used_pct == null) return 'no reading';
  const left = `${leftOfUsed(l.used_pct)}% left`;
  const age = l.read_at == null ? 0 : now - l.read_at;
  if (age <= STALE_ROOM_SECS) return left;
  const ago = age >= 2 * 86_400 ? `${Math.floor(age / 86_400)} d ago` : `${Math.floor(age / 3_600)} h ago`;
  return `~${left} · read ${ago}`;
}

/** When a paused row's limit resets, for its Wait button, the Wait toast
 *  and the routine hold line, worded as the Accounts card words it
 *  (`formatResetShort`, review w03-12): "15:10" for a reset within five
 *  hours (a 5-hour window's), "Fri 11:00" within the week, and "Oct 26
 *  11:00" six days or more ahead, where a weekday alone would read as
 *  today's. */
export function resetText(
  resetsAt: number,
  opts: { now?: number; locale?: string; timeZone?: string } = {},
): string {
  const now = opts.now ?? Math.floor(Date.now() / 1000);
  const ahead = resetsAt - now;
  if (ahead >= 6 * 86_400 && Number.isFinite(resetsAt)) {
    const parts = new Intl.DateTimeFormat(opts.locale, {
      month: 'short',
      day: 'numeric',
      hour: '2-digit',
      minute: '2-digit',
      hourCycle: 'h23',
      timeZone: opts.timeZone,
    }).formatToParts(new Date(resetsAt * 1000));
    const get = (k: string) => parts.find((p) => p.type === k)?.value ?? '';
    return `${get('month')} ${get('day')} ${get('hour')}:${get('minute')}`;
  }
  return formatResetShort(ahead <= 5 * 3600 ? '5h' : 'weekly', resetsAt, now, opts.locale, opts.timeZone).replace(
    /^resets? (at )?/,
    '',
  );
}

/** Rows a person chose to wait out, by session id, with the reset they wait
 *  for. In memory only: a paused row asks again after a restart of the app,
 *  and once its limit has reset it is no longer paused at all. */
export const waitingOut = writable<ReadonlyMap<number, number>>(new Map());

/** The account each wait was chosen on, beside `waitingOut` (same keys). */
const waitedOn = new Map<number, { at: number; account: string | null }>();

export function waitOut(sessionId: number, resetsAt: number, accountUuid?: string | null): void {
  waitedOn.set(sessionId, { at: resetsAt, account: accountUuid ?? null });
  waitingOut.update((m) => new Map(m).set(sessionId, resetsAt));
}

/** PURE over `m`: the reset `sess` waits for, or undefined when it has no
 *  wait, or the wait was chosen while it was on another account: that
 *  account's reset says nothing about the one it is paused on now (w17-6). */
export function waitOf(
  m: ReadonlyMap<number, number>,
  sess: { id: number; account_uuid?: string | null },
): number | undefined {
  const w = m.get(sess.id);
  if (w == null) return undefined;
  const on = waitedOn.get(sess.id);
  if (on && on.at === w && on.account != null && sess.account_uuid != null && on.account !== sess.account_uuid)
    return undefined;
  return w;
}

/** Take a "Wait until …" back (review w49-4): the row offers its switches again. */
export function unwait(sessionId: number): void {
  waitedOn.delete(sessionId);
  waitingOut.update((m) => {
    if (!m.has(sessionId)) return m;
    const next = new Map(m);
    next.delete(sessionId);
    return next;
  });
}

/** The accounts a start of `project` on `hostAlias` may not use, as the
 *  hub's `forbidden_accounts_on` answers: those the project forbids itself
 *  or through its own org, plus those the org a session there would be
 *  filed under forbids (`sessionOrgOn`: the best rule, else the host's org).
 *  Pure, for a component that reads the stores reactively. */
export function forbiddenAccountsOn(
  project: { id: number; owner: string; repo: string; base_path: string },
  hostAlias: string | null | undefined,
  accountList: Parameters<typeof accountsForbiddenFor>[1],
  hostList: readonly { alias: string; org_id?: number | null }[],
  orgList: Parameters<typeof projectOrgId>[1],
): string[] {
  const own = accountsForbiddenFor(project.id, accountList, projectOrgId(project, orgList));
  if (!hostAlias) return own;
  const hostOrg = hostList.find((h) => h.alias === hostAlias)?.org_id ?? null;
  const there = sessionOrgOn(project, hostAlias, hostOrg, orgList);
  if (there == null) return own;
  return [...new Set([...own, ...accountsForbiddenFor(project.id, accountList, there)])];
}

/** The accounts the project forbids, itself or through its org, from the
 *  accounts, projects and orgs stores, plus those the org the session is
 *  filed under on its host forbids (its `org_id`, else the org a session of
 *  the project would have there): the hub's `forbidden_accounts_on` counts
 *  that org too, so a switch the project's own org allows can still be
 *  refused there (review w10-4), and one the host's org alone would refuse
 *  is allowed when a rule files the project elsewhere (review w43-4). */
export function forbiddenOf(s: { project_id?: number | null; host_alias?: string; org_id?: number | null }): string[] {
  const projectId = s.project_id;
  if (projectId == null) return [];
  const list = get(accounts);
  const p = get(projects).find((t) => t.project.id === projectId)?.project;
  if (p && s.org_id == null) return forbiddenAccountsOn(p, s.host_alias, list, get(hosts), get(orgs));
  const own = accountsForbiddenFor(projectId, list, p ? projectOrgId(p, get(orgs)) : null);
  const hostOrg = s.org_id ?? (s.host_alias ? (get(hosts).find((h) => h.alias === s.host_alias)?.org_id ?? null) : null);
  if (hostOrg == null) return own;
  return [...new Set([...own, ...accountsForbiddenFor(projectId, list, hostOrg)])];
}

type SwitchSession = {
  host_alias: string;
  claude_profile?: string | null;
  account_uuid?: string | null;
  project_id?: number | null;
  org_id?: number | null;
  launch_model?: string | null;
};

/** Where a paused session would go: the login on its host with the most
 *  headroom, on another account. `null` when no login is under the line or
 *  the check failed; {@link switchCheck} tells the two apart. */
export async function switchTarget(sess: SwitchSession): Promise<HostLogin | null> {
  const r = await switchCheck(sess);
  return r.ok ? r.value.target : null;
}

/** {@link switchTarget} with the whole answer (review w03-9): the target,
 *  the host's logins, and an error kept as an error, so "no room" is never
 *  said for a check that did not run. */
export async function switchCheck(
  sess: SwitchSession,
  opts: { signedOut?: boolean } = {},
): Promise<Result<{ target: HostLogin | null; headroom: Headroom | null }>> {
  const h = await checkAccountHeadroom(sess.host_alias, sess.claude_profile ?? null, sess.project_id, sess.launch_model);
  if (!h.ok) return h;
  // An empty answer (an older backend): nothing to propose.
  if (!h.value) return { ok: true, value: { target: null, headroom: null } };
  // Never a login on an account the session's project forbids.
  const forbidden = forbiddenOf(sess);
  const headroom = headroomForAccount(h.value, sess.account_uuid, forbidden);
  if (opts.signedOut) {
    // A session whose login is signed out (review w03-3) goes to any other
    // signed-in login with room, whether or not its own account is over.
    const own = sess.claude_profile ?? null;
    const others = headroom.logins.filter(
      (l) =>
        (l.profile ?? null) !== own &&
        !l.signed_out &&
        !forbidden.includes(l.account_uuid) &&
        (l.used_pct == null || l.used_pct < headroom.pause_at_pct),
    );
    return { ok: true, value: { target: freestLogin(others) ?? others[0] ?? null, headroom } };
  }
  return { ok: true, value: { target: headroom.suggestion, headroom } };
}

/** The soonest a login on the host frees up, for the "no room" line (review
 *  w03-9): per signed-in login, the latest reset among its windows at or
 *  past the line (the login is over until all of them reset), then the
 *  soonest of those that is still ahead. `null` without one. `launchModel`
 *  is the session's: its family's own weekly window counts, as it counted
 *  in the headroom this line explains (review r4 w07-5). */
export function nextReset(
  h: Headroom,
  usage: Readonly<
    Record<
      string,
      { usage: { five_hour: Win; seven_day: Win; seven_day_opus?: Win; seven_day_sonnet?: Win } | null } | undefined
    >
  >,
  now: number,
  launchModel?: string | null,
): { login: HostLogin; at: number } | null {
  let best: { login: HostLogin; at: number } | null = null;
  const seen = new Set<string>();
  const family = modelFamily(launchModel);
  for (const l of h.logins) {
    if (l.signed_out || seen.has(l.account_uuid)) continue;
    seen.add(l.account_uuid);
    const u = usage[l.account_uuid]?.usage;
    if (!u) continue;
    const own = family === 'opus' ? u.seven_day_opus : family === 'sonnet' ? u.seven_day_sonnet : null;
    const over = [u.five_hour, u.seven_day, own ?? null].filter(
      (w): w is NonNullable<Win> => w != null && w.utilization >= h.pause_at_pct && w.resets_at != null,
    );
    if (over.length === 0) continue;
    const at = Math.max(...over.map((w) => w.resets_at as number));
    if (at > now && (best == null || at < best.at)) best = { login: l, at };
  }
  return best;
}
type Win = { utilization: number; resets_at: number | null } | null;

/** The headroom answer for the account a session actually bills. The
 *  check reads the login by profile, but a row's `account_uuid` is what it
 *  runs on (a profile can be re-logged into another account since the
 *  start), so when the row names an account the host has a login for, `over`
 *  and the suggestion are read for that account, as `account_limits::
 *  headroom` reads them for a profile (review r05). */
export function headroomForAccount(
  h: Headroom,
  accountUuid: string | null | undefined,
  forbidden: readonly string[] = [],
): Headroom {
  const chosen = accountUuid ? h.logins.find((l) => l.account_uuid === accountUuid) : undefined;
  if (!chosen) {
    if (h.suggestion && forbidden.includes(h.suggestion.account_uuid)) return { ...h, suggestion: null };
    return h;
  }
  const over = chosen.used_pct != null && chosen.used_pct >= h.pause_at_pct;
  let suggestion: HostLogin | null = null;
  if (over) {
    for (const l of h.logins) {
      if (l.account_uuid === chosen.account_uuid || l.signed_out || l.used_pct == null || l.used_pct >= h.pause_at_pct) continue;
      if (forbidden.includes(l.account_uuid)) continue;
      if (suggestion == null || ranksBefore(l, suggestion)) suggestion = l;
    }
  }
  return { ...h, chosen, over, suggestion };
}

/** Bulk move (step 4.4): resume each session under the login with the most
 *  headroom on its host. Sessions already under the line stay put; the
 *  answer counts what moved, what had nowhere to go, and what failed. */
export interface MoveRow {
  host_alias: string;
  tmux_name: string;
  claude_profile?: string | null;
  account_uuid?: string | null;
  project_id?: number | null;
  org_id?: number | null;
  launch_model?: string | null;
}

/** What a bulk move did: the counts, and each row that failed with why
 *  (review w35-5), so the caller can name it and keep it selected. */
export interface MoveOutcome<R> {
  moved: number;
  stayed: number;
  nowhere: number;
  failed: number;
  failures: { row: R; why: string }[];
}

function failOn<R>(out: MoveOutcome<R>, row: R, e: Pick<IpcError, 'code' | 'message' | 'details'>): void {
  out.failed += 1;
  out.failures.push({ row, why: errorText(e) });
}

export async function moveToHeadroom<R extends MoveRow>(
  rows: readonly R[],
  restart: (host: string, name: string, profile: string) => Promise<Result<unknown>>,
): Promise<MoveOutcome<R>> {
  const out: MoveOutcome<R> = { moved: 0, stayed: 0, nowhere: 0, failed: 0, failures: [] };
  for (const s of rows) {
    const r0 = await checkAccountHeadroom(s.host_alias, s.claude_profile ?? null, s.project_id, s.launch_model);
    if (!r0.ok) {
      failOn(out, s, r0.error);
      continue;
    }
    const h = headroomForAccount(r0.value, s.account_uuid, forbiddenOf(s));
    if (!h.over) {
      out.stayed += 1;
      continue;
    }
    const to = h.suggestion;
    if (!to) {
      out.nowhere += 1;
      continue;
    }
    const r = await restart(s.host_alias, s.tmux_name, to.profile ?? '');
    if (r.ok) out.moved += 1;
    else failOn(out, s, r.error);
  }
  return out;
}

/** Bulk move to an account the person picked (step 4.4): resume each
 *  session under the login on its host that is logged in to `accountUuid`.
 *  `null` is the default, the login with the most headroom
 *  ({@link moveToHeadroom}). A session already on that account stays; one
 *  whose host has no login on it has nowhere to go. A picked account moves
 *  a session whether or not it is past the line: the person chose it. */
export async function moveToAccount<R extends MoveRow>(
  rows: readonly R[],
  accountUuid: string | null,
  restart: (host: string, name: string, profile: string) => Promise<Result<unknown>>,
): Promise<MoveOutcome<R>> {
  if (accountUuid === null) return moveToHeadroom(rows, restart);
  const out: MoveOutcome<R> = { moved: 0, stayed: 0, nowhere: 0, failed: 0, failures: [] };
  for (const s of rows) {
    const r0 = await checkAccountHeadroom(s.host_alias, s.claude_profile ?? null, s.project_id, s.launch_model);
    if (!r0.ok) {
      failOn(out, s, r0.error);
      continue;
    }
    const h = headroomForAccount(r0.value, s.account_uuid);
    if ((s.account_uuid ?? h.chosen?.account_uuid) === accountUuid) {
      out.stayed += 1;
      continue;
    }
    const to = forbiddenOf(s).includes(accountUuid)
      ? undefined
      : h.logins.find((l) => l.account_uuid === accountUuid && !l.signed_out);
    if (!to) {
      out.nowhere += 1;
      continue;
    }
    const r = await restart(s.host_alias, s.tmux_name, to.profile ?? '');
    if (r.ok) out.moved += 1;
    else failOn(out, s, r.error);
  }
  return out;
}

/** The New session dialog's default (step 4.5): the login with the most
 *  headroom among the signed-in ones with a reading, a conflicted one only
 *  when no other has one (review w09-9); `null` when none has one. */
export function freestLogin(logins: readonly HostLogin[]): HostLogin | null {
  let best: HostLogin | null = null;
  for (const l of logins) {
    if (l.used_pct == null || l.signed_out) continue;
    if (best == null || ranksBefore(l, best)) best = l;
  }
  return best;
}

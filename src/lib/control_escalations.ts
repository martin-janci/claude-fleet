// Thread room escalations (parity doc 2026-10-14, "New things"): what in the
// fleet needs the person, as amber cards in Control's chat, so the chat says
// it where the person is looking instead of only counting it in the Needs
// you tab. A session asking a question or for a permission, stuck, failed,
// out of its account's limit, without a login, or on a host that is down.
//
// Pure apart from the `later` and `escalationScope` stores, which persist in
// prefs (F18, review 2026-10-17): Later survives a restart, and by default
// only Control's own threads (`controlSessionIds`: what it started or handed
// work to, while the hub still follows it and nobody muted it) raise a card, with an "All fleet" switch for the rest. The rows
// and the triage are the Needs you tab's own (`visibleFleet`, `classify`), so
// a card and the tab never disagree. Control's own session is a card in its
// own chat only when its account is at its limit or without a login (control
// review F7): what it cannot say for itself. A signed-out Claude login is one
// card per host and login (F6, `hosts.signed_out_logins`), saying how to sign
// it in, whatever the scope.
import { writable } from 'svelte/store';
import { classify, displayName, type AttentionOptions, type TriageBucket } from './attention';
import { stillFollowed, type FollowMark } from './control_journal';
import type { ControlHandoff } from './handoffs';
import type { HostRow, SignedOutLogin } from './hosts';
import { isFinal, type Mission } from './missions';
import { readPref, writePref } from './prefs';
import type { SessionRow } from './sessions';

/** The buckets that escalate, worst first, and how a card says each. */
const WHY: Partial<Record<TriageBucket, string>> = {
  waiting: 'is waiting for your answer',
  host_down: 'is on a host that is down',
  stuck: 'is stuck',
  stop_failed: 'stopped with an error',
  failed: 'failed',
  account_limit: 'hit its account limit',
  no_credentials: 'needs a login',
};
const ORDER = Object.keys(WHY) as TriageBucket[];

export interface Escalation {
  /** The card's identity: the session, why, and its turn, so a dismissed card
   *  comes back when the same session needs you again later. */
  key: string;
  /** The session to open; null for a card about a login or a mission. */
  session: SessionRow | null;
  /** The mission to open, for a mission that waits on the person (w04-7). */
  missionId?: number;
  /** The signed-out login a login card is about, for its Sign in again. */
  login?: { host: string; profile: string | null; token: boolean };
  bucket: TriageBucket;
  /** "fed-v2 is waiting for your answer". */
  line: string;
  /** The question or the command a permission asks for, when the pane shows one. */
  detail: string | null;
}

/** How many cards the chat draws; the rest are "N more in Needs you". */
export const ESCALATIONS_SHOWN = 3;

export function escalationKey(s: SessionRow, bucket: TriageBucket): string {
  const key = `${s.id}:${bucket}:${s.turn_seq}`;
  if (bucket !== 'waiting') return key;
  // `turn_seq` moves only when a turn ends, and one turn can ask more than
  // once: Later on "may I git fetch" must not hide "may I git push --force"
  // of the same turn (review w27-4). So a waiting card is also keyed by
  // what is asked.
  const asked = s.pending_form?.form_id ?? shortHash(s.pending_input?.detail ?? s.pending_input?.question ?? '');
  return asked ? `${key}:${asked}` : key;
}

/** A waiting card's key before what it asks is known: the Notification
 *  hook marks the row blocked a probe before `pending_input` lands. */
function waitingBaseKey(s: SessionRow): string {
  return `${s.id}:waiting:${s.turn_seq}`;
}

/** PURE: the Later entries to carry forward (review w04-3): a waiting card
 *  put off before what it asks was known comes back keyed by what it asks,
 *  and that is the same card. Each pair is `[base, key]`: `key` takes the
 *  Later and `base` gives it up, so a second, different ask of the same
 *  turn still shows. */
export function laterCarries(rows: readonly SessionRow[], later: ReadonlySet<string>): [string, string][] {
  const out: [string, string][] = [];
  for (const s of rows) {
    const base = waitingBaseKey(s);
    if (!later.has(base)) continue;
    const key = escalationKey(s, 'waiting');
    if (key !== base && !later.has(key)) out.push([base, key]);
  }
  return out;
}

/** A short stable hash (FNV-1a) of what a session asks; '' for nothing. */
function shortHash(text: string): string {
  if (!text) return '';
  let h = 0x811c9dc5;
  for (let i = 0; i < text.length; i++) {
    h ^= text.charCodeAt(i);
    h = Math.imul(h, 0x01000193);
  }
  return (h >>> 0).toString(36);
}

/** Control's own row escalates only for these: the rest it reports itself. */
const OWN: Partial<Record<TriageBucket, string>> = {
  account_limit: "Control's account hit its limit; it moves to a login with headroom when one is free",
  no_credentials: "Control's login is signed out",
};

/** "Aug 9" (UTC), as `login_health::day_label`. */
export function dayLabel(at: number): string {
  const d = new Date(at * 1000);
  const m = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'][d.getUTCMonth()];
  return `${m} ${d.getUTCDate()}`;
}

/** Mirrors `login_health::is_setup_token`: the login `profile` on `h` holds
 *  a setup token fleet wrote, not a `/login`. */
export function isSetupToken(h: Pick<HostRow, 'claude_profiles'>, profile: string | null): boolean {
  if (!profile) return false;
  return (h.claude_profiles ?? []).some((p) => p.name === profile && p.credential === 'setup_token');
}

/** Mirrors `login_health::card_text`: "Claude login expired on htz (since
 *  Aug 9) · ssh htz then claude /login"; a setup-token profile (`token`)
 *  is renewed with a new token instead. */
export function loginCardText(host: string, l: SignedOutLogin, token = false): string {
  const whose = l.profile ? `${host} (profile ${l.profile})` : host;
  const cmd =
    l.profile && token
      ? `make a new token with \`claude setup-token\`, then + Add account → Setup token on ${host}, profile ${l.profile}`
      : l.profile
        ? `ssh ${host} then CLAUDE_CONFIG_DIR=~/.claude-profiles/${l.profile} claude /login`
        : `ssh ${host} then claude /login`;
  return `Claude ${token ? 'setup token' : 'login'} expired on ${whose} (since ${dayLabel(l.since)}) · ${cmd}`;
}

/** The sign-in command a person can paste into a terminal on this machine:
 *  `ssh -t htz 'CLAUDE_CONFIG_DIR=~/.claude-profiles/work claude /login'`,
 *  or the bare `claude /login` line for the `local` host. The card text's
 *  "ssh htz then …" reads well but does not run (review 2026-11-03 D1).
 *  For a setup-token profile (`token`) it is `claude setup-token`, whose
 *  token then goes into + Add account. */
function shq(s: string): string {
  return /^[A-Za-z0-9_.@%+=:,/-]+$/.test(s) ? s : `'${s.replace(/'/g, `'\\''`)}'`;
}

export function loginShellCommand(host: string, profile: string | null, token = false): string {
  const inner = token
    ? 'claude setup-token'
    : profile
      ? `CLAUDE_CONFIG_DIR=~/.claude-profiles/${profile} claude /login`
      : 'claude /login';
  return host === 'local' ? inner : `ssh -t ${shq(host)} ${shq(inner)}`;
}

/** One card per signed-out login on a visible host, minus those put off. */
export function loginEscalations(hosts: readonly HostRow[], later: ReadonlySet<string>): Escalation[] {
  const out: Escalation[] = [];
  for (const h of hosts) {
    if (h.hidden) continue;
    for (const l of h.signed_out_logins ?? []) {
      const key = `login:${h.alias}:${l.profile ?? ''}:${l.since}`;
      if (later.has(key)) continue;
      const token = isSetupToken(h, l.profile ?? null);
      out.push({
        key,
        session: null,
        bucket: 'no_credentials',
        line: loginCardText(h.alias, l, token),
        detail: null,
        login: { host: h.alias, profile: l.profile ?? null, token },
      });
    }
  }
  return out;
}

/**
 * The sessions that are Control's threads, as `control_threads.ts` lists
 * them: those its agent started (`origin = 'operator'`), those a session or
 * task receipt names, and the workers of a mission a receipt names.
 * `follows` is the hub's follow state (`control_journal` read, F10): a
 * thread muted or no longer followed (done, killed, merged, quiet) is left
 * out, and so are the workers of such a mission; a thread it does not name,
 * or no `follows` at all (an older hub), stays in.
 */
export function controlSessionIds(
  rows: readonly SessionRow[],
  handoffs: readonly ControlHandoff[],
  follows: ReadonlyMap<string, FollowMark> | null = null,
): Set<number> {
  const followed = (key: string) => stillFollowed(follows?.get(key));
  const ids = new Set<number>();
  const missions = new Set<number>();
  for (const h of handoffs) {
    if (h.session_id != null && (h.kind === 'session' || h.kind === 'task')) ids.add(h.session_id);
    if (h.mission_id != null && followed(`m:${h.mission_id}`)) missions.add(h.mission_id);
  }
  // The hub names every thread of its last 500 receipts; `handoffs` holds
  // only the newest 20 (review w04-1).
  for (const [key, mark] of follows ?? []) {
    const id = Number(key.slice(2));
    if (!Number.isFinite(id) || !stillFollowed(mark)) continue;
    if (key.startsWith('s:')) ids.add(id);
    else if (key.startsWith('m:')) missions.add(id);
  }
  for (const s of rows) {
    if (s.origin === 'operator') ids.add(s.id);
    else if (s.origin === 'mission' && s.origin_ref && missions.has(Number(s.origin_ref))) ids.add(s.id);
  }
  for (const id of [...ids]) if (!followed(`s:${id}`)) ids.delete(id);
  return ids;
}

/** How a mission card says what it waits on (`MissionWait.reason`). */
const MISSION_WHY: Record<string, string> = {
  sign_grant: 'needs its grant signed',
  question: 'asks you a question',
  confirm: 'has a step waiting for your OK',
};

/** The missions that are Control's threads: those a receipt or the hub's
 *  follows name, still followed (not muted, not finished). */
export function controlMissionIds(
  handoffs: readonly ControlHandoff[],
  follows: ReadonlyMap<string, FollowMark> | null = null,
): Set<number> {
  const ids = new Set<number>();
  for (const h of handoffs) if (h.mission_id != null) ids.add(h.mission_id);
  for (const key of follows?.keys() ?? []) if (key.startsWith('m:')) ids.add(Number(key.slice(2)));
  for (const id of [...ids]) if (!stillFollowed(follows?.get(`m:${id}`))) ids.delete(id);
  return ids;
}

/**
 * A card for each unfinished mission that waits on the person — a grant to
 * sign, a question, a step to OK (review w04-7) — minus those put off.
 * `scope`, when given, keeps only those missions (Control's); `null` is the
 * whole fleet. A card put off comes back when the mission waits on
 * something else, or on the same kind of thing asked anew.
 */
export function missionEscalations(
  missions: readonly Mission[],
  later: ReadonlySet<string>,
  scope: ReadonlySet<number> | null = null,
): Escalation[] {
  const out: Escalation[] = [];
  for (const m of missions) {
    const reason = m.waiting_on?.reason;
    if (!reason || isFinal(m.state)) continue;
    if (scope && !scope.has(m.id)) continue;
    // Keyed with when it started waiting (the oldest open card), as a
    // session card is with its turn: Later puts off this ask, not the
    // mission's next question (review 23b w09-4).
    const key = `mission:${m.id}:${reason}:${m.waiting_on?.since ?? 0}`;
    if (later.has(key)) continue;
    out.push({ key, session: null, missionId: m.id, bucket: 'waiting', line: `${m.name} ${MISSION_WHY[reason] ?? 'waits on you'}`, detail: null });
  }
  return out;
}

/**
 * What needs the person, worst first, leaving out the cards put off and,
 * for Control itself, everything but its own limit or login. `scope`, when
 * given, keeps only those sessions (Control's threads); `null` is the whole
 * fleet. The signed-out logins of `hosts` are cards whatever the scope.
 */
export function escalations(
  rows: readonly SessionRow[],
  opts: AttentionOptions,
  operatorId: number | null,
  later: ReadonlySet<string>,
  hosts: readonly HostRow[] = [],
  scope: ReadonlySet<number> | null = null,
): Escalation[] {
  const out: Escalation[] = loginEscalations(hosts, later);
  // A host that is down is one card, not one per session on it.
  const down = new Map<string, Escalation & { count: number }>();
  for (const s of rows) {
    if (scope && !scope.has(s.id) && s.id !== operatorId) continue;
    const bucket = classify(s, opts);
    if (s.id === operatorId) {
      const own = OWN[bucket];
      const key = escalationKey(s, bucket);
      if (own && !later.has(key)) out.push({ key, session: s, bucket, line: own, detail: null });
      continue;
    }
    const why = WHY[bucket];
    if (!why) continue;
    if (bucket === 'host_down') {
      const key = `host:${s.host_alias}`;
      if (later.has(key)) continue;
      const seen = down.get(s.host_alias);
      if (seen) seen.count += 1;
      else down.set(s.host_alias, { key, session: s, bucket, line: '', detail: null, count: 1 });
      continue;
    }
    const key = escalationKey(s, bucket);
    if (later.has(key)) continue;
    // Put off before what it asks was known: the same card (review w04-3);
    // `laterCarries` moves the Later onto its key.
    if (bucket === 'waiting' && key !== waitingBaseKey(s) && later.has(waitingBaseKey(s))) continue;
    const p = s.pending_input;
    const detail = bucket === 'waiting' && p ? (p.detail ?? p.question ?? null) : null;
    out.push({ key, session: s, bucket, line: `${displayName(s, true)} ${why}`, detail });
  }
  for (const [host, e] of down) {
    const { count, ...rest } = e;
    const one = e.session ? displayName(e.session, true) : host;
    out.push({ ...rest, line: `${host} is down: ${count === 1 ? `${one} waits on it` : `${count} sessions wait on it`}` });
  }
  return out.sort((a, b) => ORDER.indexOf(a.bucket) - ORDER.indexOf(b.bucket));
}

/** The pref Later is kept in: `[key, unix seconds]` pairs, newest last. */
export const LATER_PREF = 'control.escalationsLater';
/** How many put-off cards are remembered; the oldest go first. */
export const LATER_KEPT = 200;
/** How long a put-off card stays put off, at most: a week. */
export const LATER_MAX_AGE_SECS = 7 * 86_400;

type LaterEntry = [string, number];

const isLater = (v: unknown): v is LaterEntry[] =>
  Array.isArray(v) && v.every((e) => Array.isArray(e) && e.length === 2 && typeof e[0] === 'string' && typeof e[1] === 'number');

/** PURE: the entries still worth keeping at `now`, newest `LATER_KEPT`. */
export function pruneLater(entries: readonly LaterEntry[], now: number): LaterEntry[] {
  return entries.filter(([, at]) => now - at < LATER_MAX_AGE_SECS).slice(-LATER_KEPT);
}

const nowSecs = () => Math.floor(Date.now() / 1000);
let laterEntries: LaterEntry[] = pruneLater(readPref<LaterEntry[]>(LATER_PREF, [], isLater), nowSecs());

/** Cards put off with Later, kept across restarts (prefs). */
export const laterEscalations = writable<ReadonlySet<string>>(new Set(laterEntries.map(([k]) => k)));

/** Move a Later from `base` to `key` (`laterCarries`). */
export function carryLater(base: string, key: string): void {
  laterEntries = pruneLater([...laterEntries.filter(([k]) => k !== key && k !== base), [key, nowSecs()]], nowSecs());
  writePref(LATER_PREF, laterEntries);
  laterEscalations.set(new Set(laterEntries.map(([k]) => k)));
}

export function putOff(key: string): void {
  laterEntries = pruneLater([...laterEntries.filter(([k]) => k !== key), [key, nowSecs()]], nowSecs());
  writePref(LATER_PREF, laterEntries);
  laterEscalations.set(new Set(laterEntries.map(([k]) => k)));
}

/** PURE: `entries` without the host-down cards of hosts that are up again. A
 *  host-down key names the host, not the outage, so a Later on one outage
 *  must end when the host recovers or it would hide the next outage too. */
export function dropRecoveredHosts(entries: readonly LaterEntry[], hosts: readonly HostRow[]): LaterEntry[] {
  const up = new Set(hosts.filter((h) => h.reachable).map((h) => `host:${h.alias}`));
  return entries.filter(([k]) => !up.has(k));
}

/** Forget the Later of every host-down card whose host is reachable again. */
export function forgetRecoveredHosts(hosts: readonly HostRow[]): void {
  const kept = dropRecoveredHosts(laterEntries, hosts);
  if (kept.length === laterEntries.length) return;
  laterEntries = kept;
  writePref(LATER_PREF, laterEntries);
  laterEscalations.set(new Set(laterEntries.map(([k]) => k)));
}

/** `control`: only Control's threads raise a card (the default); `fleet`: every session. */
export type EscalationScope = 'control' | 'fleet';
export const SCOPE_PREF = 'control.escalationsScope';
const isScope = (v: unknown): v is EscalationScope => v === 'control' || v === 'fleet';

export const escalationScope = writable<EscalationScope>(readPref<EscalationScope>(SCOPE_PREF, 'control', isScope));
escalationScope.subscribe((v) => writePref(SCOPE_PREF, v));

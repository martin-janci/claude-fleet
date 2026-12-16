// Autofix findings (crates/fleet-core/src/service/autofix, spec
// docs/superpowers/specs/2026-10-17-autofix-design.md): known broken fleet
// states, each with a plain-language explanation and, where one exists, a
// fix. Safe fixes run on the hub by themselves; the rest wait here for a
// person's Fix. The panel's "Problems & fixes", the `fix` chat card, the
// host chip's count and Control's own finding all read this one store.
import { derived, get, writable } from 'svelte/store';
import { invokeCmd, type IpcError, type Result } from './result';

export type Safety = 'safe' | 'needs_approval';

export interface FixInfo {
  summary: string;
  /** What the fix writes, and where: the confirm lists these. */
  changes: string[];
  safety: Safety;
  reversible: boolean;
  /** Whether the hub may run it by itself when it is safe. */
  auto: boolean;
}

/** A step the app takes when fleet has no fix to run (a login on a host). */
export interface ClientAction {
  action: 'login';
  host: string;
}

/** `retired`: no longer checked (its host or session is gone, or the
 *  check was turned off); an apply can answer it, the list never holds it. */
export type FindingState = 'open' | 'verifying' | 'apply_failed' | 'dismissed' | 'cleared' | 'retired';

/** The states the list holds: everything else (cleared, retired) is over. */
const LIVE: readonly FindingState[] = ['open', 'verifying', 'apply_failed', 'dismissed'];
export function isLive(f: Pick<Finding, 'state'>): boolean {
  return LIVE.includes(f.state);
}

/** How long the hub re-checks a fix before it calls it failed: mirrors
 *  `AUTOFIX_VERIFY_SECS` (crates/fleet-core/src/service/autofix/sync.rs). */
export const VERIFY_SECS = 600;
/** How long a fix may still be running after it started, as FixCard's
 *  `running` reads it. */
export const RUNNING_SECS = 60;

export interface Finding {
  id: number;
  kind: string;
  /** `host:<alias>`, `session:<id>`, `token:<name>` or `hub`. */
  subject: string;
  host_alias?: string | null;
  severity: 'blocking' | 'degraded' | 'info';
  state: FindingState;
  first_seen_at: number;
  last_seen_at: number;
  attempts: number;
  last_attempt_at?: number | null;
  last_error?: string | null;
  dismissed_until?: number | null;
  title?: string | null;
  explanation?: string | null;
  evidence: string[];
  fix?: FixInfo | null;
  action?: ClientAction | null;
  /** Whether the hub will try the fix by itself: false when it will not
   *  (automatic fixes off or paused, its tries for the last day spent).
   *  Absent from a hub older than the field. */
  auto_runs?: boolean | null;
  /** When it next tries (unix seconds), when `auto_runs`. */
  auto_next_at?: number | null;
}

export interface Findings {
  findings: Finding[];
  fixed: Finding[];
  can_apply: boolean;
}

/** Live findings, oldest first. */
export const findings = writable<Finding[]>([]);
/** Cleared in the last day after a fix ran. */
export const fixedRecently = writable<Finding[]>([]);
/** This device may press Fix and Later (the desktop, or a trusted device). */
export const canApplyFixes = writable<boolean>(false);
/** The list was read at least once. */
export const findingsLoaded = writable<boolean>(false);
/** The last read failed (the hub unreachable, timed out, or without the
 *  tool): what the store holds is not the hub's answer, so a finding missing
 *  from it is unknown, not resolved. Null once a read succeeds. */
export const findingsError = writable<IpcError | null>(null);

/** The findings a person is asked about: everything live but the dismissed. */
export const openFindings = derived(findings, ($f) => $f.filter((x) => x.state !== 'dismissed'));

/** Hidden with Later, until the hub shows them again: the panel's own fold. */
export const hiddenFindings = derived(findings, ($f) => $f.filter((x) => x.state === 'dismissed'));

/** What a fixed row says ran: the fix's summary, and how many tries it took. */
export function fixedWords(f: Finding): string {
  const what = f.fix?.summary || 'Fixed';
  return f.attempts > 1 ? `${what} · ${f.attempts} tries` : what;
}

/** Open findings per host alias, for the host chip. */
export const findingsByHost = derived(openFindings, ($f) => {
  const m = new Map<string, number>();
  for (const x of $f) if (x.host_alias) m.set(x.host_alias, (m.get(x.host_alias) ?? 0) + 1);
  return m;
});

/** Control's own finding (its token belongs to nobody), when open. */
export const operatorFinding = derived(openFindings, ($f) => $f.find((x) => x.kind === 'operator_unbound') ?? null);

export async function loadFindings(): Promise<Result<Findings>> {
  return take(await invokeCmd<Findings>('autofix_findings', {}));
}

/** Check now: the hub re-reads every host and re-runs its checks (it
 *  applies nothing), then answers with the list as `loadFindings` does. */
export async function scanFindings(): Promise<Result<Findings>> {
  return take(await invokeCmd<Findings>('autofix_scan', {}));
}

function take(r: Result<Findings>): Result<Findings> {
  // A hub older than autofix answers nothing usable: no findings, read-only.
  if (r.ok && r.value) {
    findings.set(r.value.findings ?? []);
    fixedRecently.set(r.value.fixed ?? []);
    canApplyFixes.set(r.value.can_apply === true);
  }
  findingsError.set(r.ok ? null : r.error);
  findingsLoaded.set(true);
  return r;
}

/** Put the hub's answer for `asked` in the list. The answer may be another
 *  row (review r17-3: the problem came back as a new episode while the fix
 *  ran, and the hub retired the old one), so both ids go. Only a cleared row
 *  that a fix ran on lists as fixed; a retired one was not fixed (r17-10). */
function replace(row: Finding, asked: number = row.id) {
  const live = isLive(row);
  const drop = (x: Finding) => x.id !== row.id && x.id !== asked;
  findings.set([...get(findings).filter(drop), ...(live ? [row] : [])].sort((a, b) => a.first_seen_at - b.first_seen_at || a.id - b.id));
  if (row.state === 'cleared' && row.attempts > 0) fixedRecently.set([row, ...get(fixedRecently).filter(drop)]);
}

/** Fix: the hub runs the fix and re-checks. The row comes back as it now
 *  stands: `cleared`, `verifying` (still showing; the hub re-checks), or
 *  `apply_failed` with the reason. */
export async function applyFinding(id: number): Promise<Result<Finding>> {
  const r = await invokeCmd<Finding>('autofix_apply', { id });
  if (r.ok && r.value) replace(r.value, id);
  return r;
}

/** Later: hide it for a day. */
export async function dismissFinding(id: number): Promise<Result<Finding>> {
  const r = await invokeCmd<Finding>('autofix_dismiss', { id, until: null });
  if (r.ok && r.value) replace(r.value, id);
  return r;
}

const POLL_MS = 60_000;
let users = 0;
let timer: ReturnType<typeof setInterval> | undefined;

/** Keep the store fresh while a view shows it; returns the release. The
 *  hub's own pass is once a minute, so polling faster shows nothing new. */
export function watchFindings(): () => void {
  users += 1;
  if (users === 1) {
    void loadFindings();
    timer = setInterval(() => void loadFindings(), POLL_MS);
  }
  return () => {
    users = Math.max(0, users - 1);
    if (users === 0 && timer !== undefined) {
      clearInterval(timer);
      timer = undefined;
    }
  };
}

/** What the subject names, in words: "host mercury", "session #12". */
export function subjectWords(subject: string): string {
  const [k, ...rest] = subject.split(':');
  const v = rest.join(':');
  if (k === 'host') return `host ${v}`;
  if (k === 'session') return `session #${v}`;
  if (k === 'token') return `token ${v}`;
  return subject;
}

/** For a safe automatic fix: whether fleet will run it by itself, and
 *  when, or that it stopped. Null for any other fix. */
export function autoWords(f: Finding, nowSecs: number): string | null {
  if (f.fix?.safety !== 'safe' || !f.fix.auto) return null;
  if (f.state !== 'open' && f.state !== 'apply_failed') return null;
  if (f.auto_runs == null) return 'Safe: fleet runs this fix by itself unless automatic fixes are off.';
  if (!f.auto_runs) {
    if (f.attempts > 0) {
      const times = f.attempts === 1 ? 'once' : `${f.attempts} times`;
      return `Fleet tried this fix ${times} and stopped trying by itself; fix it here.`;
    }
    return 'Fleet will not run this fix by itself (automatic fixes are off or paused); fix it here.';
  }
  const mins = Math.ceil(((f.auto_next_at ?? nowSecs) - nowSecs) / 60);
  if (mins <= 1) return 'Fleet runs this fix by itself on its next check.';
  return `Fleet tries this fix again by itself in ~${mins} min.`;
}

/** A clock time, "14:32", for the card's lines. */
function clock(secs: number): string {
  return new Date(secs * 1000).toLocaleTimeString([], { hour: '2-digit', minute: '2-digit' });
}

const COULD_NOT_CHECK = 'could not check: ';

/** The state of a finding in a few words, for the card's status line. */
export function stateWords(f: Finding, nowSecs: number = Date.now() / 1000): string | null {
  const err = f.last_error?.trim() || null;
  switch (f.state) {
    case 'verifying':
      // Review r17-6 (r08-2): the fix's own re-check already ran by the time
      // a row sits here, so say so, and until when fleet keeps looking.
      if (f.last_attempt_at == null) return 'Fix applied — checking that it worked…';
      if (nowSecs - f.last_attempt_at < RUNNING_SECS) return 'Fix running — checking that it worked…';
      return `The fix ran, but fleet still sees the problem. It checks again until ${clock(f.last_attempt_at + VERIFY_SECS)}.`;
    case 'apply_failed':
      return err ? `The fix did not work: ${err}` : 'The fix did not work.';
    case 'open':
      // Review r17-2: an open row with a note is not a fresh finding. Either a
      // fix ran and nobody could check it, or the last try was not run.
      if (!err) return null;
      if (err.startsWith(COULD_NOT_CHECK)) return `A fix ran, but fleet could not check that it worked: ${err.slice(COULD_NOT_CHECK.length)}`;
      return f.attempts > 0 ? `A fix ran, but fleet could not confirm it: ${err}` : `The last try did not run: ${err}`;
    case 'dismissed':
      return 'Hidden until later.';
    case 'cleared':
      return 'Resolved.';
    case 'retired':
      return 'No longer checked.';
    default:
      return null;
  }
}

/** The AI's answer words in stuck.ai's evidence (review r17-12), as a person
 *  reads them. A hub that already words them passes through unchanged. */
const AI_STEP_WORDS: Record<string, string> = {
  enter: 'press Enter',
  recreate: 'restart Claude Code',
  wait: 'wait, it is recovering',
  needs_person: 'a person has to answer',
};

/** One "What fleet saw" line, with any raw AI answer word put in words. */
export function evidenceWords(line: string): string {
  const m = /^(the AI's suggested step[^:]*: )([a-z_]+)$/.exec(line);
  return m && AI_STEP_WORDS[m[2]] ? m[1] + AI_STEP_WORDS[m[2]] : line;
}

/** The session a `session:<id>` subject names, or null. */
export function subjectSession(subject: string): number | null {
  const m = /^session:(\d+)$/.exec(subject);
  return m ? Number(m[1]) : null;
}

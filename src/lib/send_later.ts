// Send later from the composer (Orbit Fleet gap plan step G2.7, the
// FormsSession board's "composer › Send later"): the time choices turned into
// the `queue_prompt` timing G1.8 added (`not_before`, `until_limit_reset`,
// `skip_if_archived`). Pure and clock-taking, so the tests hold the time;
// SendLaterSheet.svelte renders it.
import type { SendLaterTiming } from './sessions';
import { readPref, writePref } from './prefs';

export type SendLaterChoice = 'idle' | 'hour' | 'tomorrow' | 'limit' | 'at';

export const SEND_LATER_CHOICES: readonly { value: SendLaterChoice; label: string }[] = [
  { value: 'idle', label: 'When it is idle' },
  { value: 'hour', label: 'In 1 hour' },
  { value: 'tomorrow', label: 'Tomorrow 09:00' },
  { value: 'limit', label: 'When the usage limit resets' },
  { value: 'at', label: 'At…' },
];

/** 09:00 local time on the day after `nowMs`. */
export function tomorrowAtNine(nowMs: number): Date {
  const d = new Date(nowMs);
  d.setDate(d.getDate() + 1);
  d.setHours(9, 0, 0, 0);
  return d;
}

/** A `datetime-local` value ("2026-10-11T09:00") as local time; null when
 *  it does not read as one. */
export function parseLocalDateTime(value: string): Date | null {
  const m = /^(\d{4})-(\d{2})-(\d{2})T(\d{2}):(\d{2})$/.exec(value.trim());
  if (!m) return null;
  const [y, mo, d, h, mi] = m.slice(1).map(Number);
  const out = new Date(y, mo - 1, d, h, mi, 0, 0);
  return out.getMonth() === mo - 1 && out.getDate() === d ? out : null;
}

/** `Date` → the `datetime-local` value for it, in local time. */
export function toLocalDateTime(d: Date): string {
  const p = (n: number) => String(n).padStart(2, '0');
  return `${d.getFullYear()}-${p(d.getMonth() + 1)}-${p(d.getDate())}T${p(d.getHours())}:${p(d.getMinutes())}`;
}

export interface SendLaterPlan {
  timing: SendLaterTiming;
  /** When it goes, for the toast: "at Sat 09:00", "when it is idle". */
  when: string;
  /** Why it cannot be scheduled; null when it can. */
  error: string | null;
}

/** "Sat 09:00"; from six days ahead "Sat 12 Dec 09:00", so a time three
 *  weeks out does not read as this Saturday (review r4 w15-6; the rule of
 *  `resetText` in account_limits.ts). */
function whenAt(d: Date, nowMs: number, locale?: string): string {
  const far = d.getTime() - nowMs >= 6 * 86_400_000;
  const day = new Intl.DateTimeFormat(locale, far ? { weekday: 'short', day: 'numeric', month: 'short' } : { weekday: 'short' })
    .format(d)
    .replace(',', '');
  const p = (n: number) => String(n).padStart(2, '0');
  return `${day} ${p(d.getHours())}:${p(d.getMinutes())}`;
}

/** The `queue_prompt` timing for a choice at `nowMs`. `at` is the
 *  `datetime-local` value of "At…". */
export function sendLaterPlan(
  choice: SendLaterChoice,
  nowMs: number,
  at: string,
  skipIfArchived: boolean,
  locale?: string,
): SendLaterPlan {
  const skip = skipIfArchived ? { skipIfArchived: true } : {};
  switch (choice) {
    case 'idle':
      return { timing: { ...skip }, when: 'when it is idle', error: null };
    case 'hour': {
      const d = new Date(nowMs + 3600_000);
      return { timing: { notBefore: Math.floor(d.getTime() / 1000), ...skip }, when: `at ${whenAt(d, nowMs, locale)}`, error: null };
    }
    case 'tomorrow': {
      const d = tomorrowAtNine(nowMs);
      return { timing: { notBefore: Math.floor(d.getTime() / 1000), ...skip }, when: `at ${whenAt(d, nowMs, locale)}`, error: null };
    }
    case 'limit':
      return { timing: { untilLimitReset: true, ...skip }, when: 'when the usage limit resets', error: null };
    case 'at': {
      const d = parseLocalDateTime(at);
      if (!d) return { timing: {}, when: '', error: 'Pick a day and a time.' };
      if (d.getTime() <= nowMs) return { timing: {}, when: '', error: 'That time has passed. Pick a later one.' };
      return { timing: { notBefore: Math.floor(d.getTime() / 1000), ...skip }, when: `at ${whenAt(d, nowMs, locale)}`, error: null };
    }
  }
}

/** The prompts of a `queued_prompts` answer that are still waiting to go out
 *  (review w13-9): not delivered, failed, cancelled or skipped. */
export function waitingPrompts<
  T extends { delivered_at?: number | null; failed_at?: number | null; cancelled_at?: number | null; skipped_at?: number | null },
>(rows: readonly T[]): T[] {
  return rows.filter((q) => !q.delivered_at && !q.failed_at && !q.cancelled_at && !q.skipped_at);
}

/** How long a prompt whose typing failed stays on show (review w92-3). */
export const FAILED_SHOWN_SECS = 24 * 3600;

/** The prompts of a `queued_prompts` answer whose typing failed in the last
 *  day, newest first: the hub keeps them with their `error`, and without
 *  this they vanished as if sent (review w92-3). */
export function failedPrompts<T extends { failed_at?: number | null; cancelled_at?: number | null; id: number }>(
  rows: readonly T[],
  nowSec: number,
  dismissed: ReadonlySet<number> = new Set(),
): T[] {
  return rows
    .filter((q) => !!q.failed_at && !q.cancelled_at && nowSec - q.failed_at <= FAILED_SHOWN_SECS && !dismissed.has(q.id))
    .sort((a, b) => (b.failed_at ?? 0) - (a.failed_at ?? 0));
}

const DISMISSED_KEY = 'scheduled.failed.dismissed';
type Dismissed = [id: number, failedAt: number][];
const isDismissed = (v: unknown): v is Dismissed =>
  Array.isArray(v) && v.every((e) => Array.isArray(e) && e.length === 2 && e.every((n) => typeof n === 'number'));
function readDismissed(nowSec: number): Dismissed {
  return readPref<Dismissed>(DISMISSED_KEY, [], isDismissed).filter(([, at]) => nowSec - at <= FAILED_SHOWN_SECS);
}

/** The failed prompts the person dismissed or sent again, kept across a
 *  relaunch and the pop-out for as long as the hub shows them (review
 *  w99-3): forgotten, a chip whose words already went came back with its
 *  Send again. */
export function dismissedFailed(nowSec: number): Set<number> {
  return new Set(readDismissed(nowSec).map(([id]) => id));
}

/** Remember `q` as dismissed, dropping entries past the shown window. */
export function dismissFailed(q: { id: number; failed_at?: number | null }, nowSec: number): void {
  const kept = readDismissed(nowSec).filter(([id]) => id !== q.id);
  writePref<Dismissed>(DISMISSED_KEY, [...kept, [q.id, q.failed_at ?? nowSec]]);
}

/** When a waiting prompt goes, in the words the sheet used to schedule it. */
export function scheduledWhen(
  q: { not_before?: number | null; until_limit_reset?: boolean },
  nowMs: number,
  locale?: string,
): string {
  if (q.not_before && q.not_before * 1000 > nowMs) {
    const at = `at ${whenAt(new Date(q.not_before * 1000), nowMs, locale)}`;
    return q.until_limit_reset ? `${at}, after the usage limit resets` : at;
  }
  if (q.until_limit_reset) return 'when the usage limit resets';
  return 'when it is idle';
}

/** How long a failed Send later press is repeated as it was (the hub
 *  replays a `client_msg_id` for ten minutes). */
export const SEND_LATER_RETRY_MS = 10 * 60_000;

/** One press of Schedule: the timing it asked for and the `client_msg_id`
 *  it carried. Kept after a failure, so the next press of the same thing
 *  sends the SAME call: a hub that did queue the first one and lost the
 *  answer then replays it instead of queueing a second copy. */
export interface SendLaterAttempt {
  /** What was asked: the message and every choice on the sheet. */
  key: string;
  id: string;
  plan: SendLaterPlan;
  /** When it was last sent (ms). */
  at: number;
}

/** The attempt a press of Schedule sends at `nowMs`. `failed` is the sheet's
 *  last failed attempt: while the message and the choices are unchanged (and
 *  it is no older than `SEND_LATER_RETRY_MS`) it is sent again as it was,
 *  the same id AND the same timing. "In 1 hour" is `now + 1 h`, so a plan
 *  computed again five seconds later is another `not_before`, which the
 *  hub cannot tell from a new prompt (review w01-1). */
export function sendLaterAttempt(
  failed: SendLaterAttempt | null,
  asked: { message: string; choice: SendLaterChoice; at: string; skipIfArchived: boolean },
  nowMs: number,
  newId: () => string,
): SendLaterAttempt {
  const key = JSON.stringify([asked.message, asked.choice, asked.choice === 'at' ? asked.at : '', asked.skipIfArchived]);
  if (failed && failed.key === key && nowMs - failed.at <= SEND_LATER_RETRY_MS) {
    return { ...failed, at: nowMs };
  }
  return { key, id: newId(), plan: sendLaterPlan(asked.choice, nowMs, asked.at, asked.skipIfArchived), at: nowMs };
}

import { describe, it, expect } from 'vitest';
import {
  parseLocalDateTime,
  SEND_LATER_RETRY_MS,
  sendLaterAttempt,
  sendLaterPlan,
  toLocalDateTime,
  tomorrowAtNine,
} from './send_later';

// A held clock: Saturday 10 October 2026, 14:20 local time.
const NOW = new Date(2026, 9, 10, 14, 20, 0, 0).getTime();
const sec = (d: Date) => Math.floor(d.getTime() / 1000);

describe('Send later times (G2.7 on G1.8)', () => {
  it('When it is idle sends no time at all, so an older hub reads the call it knows', () => {
    expect(sendLaterPlan('idle', NOW, '', false)).toEqual({ timing: {}, when: 'when it is idle', error: null });
  });

  it('In 1 hour holds it until an hour from now', () => {
    const p = sendLaterPlan('hour', NOW, '', false, 'en-US');
    expect(p.timing).toEqual({ notBefore: sec(new Date(NOW + 3600_000)) });
    expect(p.when).toBe('at Sat 15:20');
  });

  it('Tomorrow 09:00 is nine in the morning, local time, the next day', () => {
    expect(tomorrowAtNine(NOW)).toEqual(new Date(2026, 9, 11, 9, 0, 0, 0));
    const p = sendLaterPlan('tomorrow', NOW, '', true, 'en-US');
    expect(p.timing).toEqual({ notBefore: sec(new Date(2026, 9, 11, 9, 0)), skipIfArchived: true });
    expect(p.when).toBe('at Sun 09:00');
  });

  it('When the usage limit resets waits for the account, not a time', () => {
    expect(sendLaterPlan('limit', NOW, '', true).timing).toEqual({ untilLimitReset: true, skipIfArchived: true });
  });

  it('At… takes a local date and time, and refuses one that has passed', () => {
    const p = sendLaterPlan('at', NOW, '2026-10-12T08:30', false, 'en-US');
    expect(p.timing).toEqual({ notBefore: sec(new Date(2026, 9, 12, 8, 30)) });
    expect(p.when).toBe('at Mon 08:30');
    // r4 w15-6: six days or more ahead, a weekday alone reads as this week's.
    expect(sendLaterPlan('at', NOW, '2026-10-31T09:00', false, 'en-US').when).toBe('at Sat Oct 31 09:00');
    expect(sendLaterPlan('at', NOW, '2026-10-10T14:00', false).error).toBe('That time has passed. Pick a later one.');
    expect(sendLaterPlan('at', NOW, '', false).error).toBe('Pick a day and a time.');
  });

  it('reads and writes the datetime-local value in local time', () => {
    const d = new Date(2026, 0, 2, 3, 4);
    expect(toLocalDateTime(d)).toBe('2026-01-02T03:04');
    expect(parseLocalDateTime('2026-01-02T03:04')).toEqual(d);
    expect(parseLocalDateTime('2026-02-31T03:04')).toBeNull();
    expect(parseLocalDateTime('soon')).toBeNull();
  });
});

// Review w01-1: "In 1 hour" is `now + 1 h`, so a second press five seconds
// after a failed one used to ask for another `not_before` under another
// `client_msg_id`, and a hub that had queued the first one queued a second.
describe('a retry of a failed Send later', () => {
  const asked = { message: 'rebase and continue', choice: 'hour' as const, at: '', skipIfArchived: true };
  let n = 0;
  const newId = () => `id-${++n}`;

  it('sends the same id and the same not_before five seconds later', () => {
    const first = sendLaterAttempt(null, asked, NOW, newId);
    expect(first.plan.timing.notBefore).toBe(Math.floor((NOW + 3_600_000) / 1000));
    const again = sendLaterAttempt(first, asked, NOW + 5_000, newId);
    expect(again.id).toBe(first.id);
    expect(again.plan.timing).toEqual(first.plan.timing);
    // Each use is remembered from when it was sent, not from the first.
    expect(again.at).toBe(NOW + 5_000);
    const third = sendLaterAttempt(again, asked, NOW + 5_000 + SEND_LATER_RETRY_MS, newId);
    expect(third.id).toBe(first.id);
  });

  it('is a new prompt once the message or a choice changed, or after ten quiet minutes', () => {
    const first = sendLaterAttempt(null, asked, NOW, newId);
    expect(sendLaterAttempt(first, { ...asked, message: 'rebase' }, NOW + 5_000, newId).id).not.toBe(first.id);
    expect(sendLaterAttempt(first, { ...asked, choice: 'idle' }, NOW + 5_000, newId).id).not.toBe(first.id);
    expect(sendLaterAttempt(first, { ...asked, skipIfArchived: false }, NOW + 5_000, newId).id).not.toBe(first.id);
    const late = sendLaterAttempt(first, asked, NOW + SEND_LATER_RETRY_MS + 1, newId);
    expect(late.id).not.toBe(first.id);
    expect(late.plan.timing.notBefore).toBe(Math.floor((NOW + SEND_LATER_RETRY_MS + 1 + 3_600_000) / 1000));
    // With nothing failed before, every press is its own prompt.
    expect(sendLaterAttempt(null, asked, NOW, newId).id).not.toBe(first.id);
  });

  it('the At… time counts only for At…', () => {
    const at = { ...asked, choice: 'at' as const, at: '2026-10-12T08:30' };
    const first = sendLaterAttempt(null, at, NOW, newId);
    expect(sendLaterAttempt(first, { ...at, at: '2026-10-12T09:30' }, NOW + 1_000, newId).id).not.toBe(first.id);
    const hour = sendLaterAttempt(null, asked, NOW, newId);
    expect(sendLaterAttempt(hour, { ...asked, at: '2026-10-12T09:30' }, NOW + 1_000, newId).id).toBe(hour.id);
  });
});

import { describe, it, expect } from 'vitest';
import { controlMissionIds, controlSessionIds, escalations, laterCarries, missionEscalations, escalationKey, loginCardText, loginShellCommand, isSetupToken, pruneLater, LATER_KEPT, LATER_MAX_AGE_SECS } from './control_escalations';
import type { ControlHandoff } from './handoffs';
import type { HostRow } from './hosts';
import type { SessionRow } from './sessions';
import type { AttentionOptions } from './attention';

const opts: AttentionOptions = { idleSecs: 3600, now: 1_800_000_000 };
const row = (over: Partial<SessionRow>): SessionRow =>
  ({
    id: 1,
    tmux_name: 's',
    friendly_name: null,
    host_alias: 'alpha',
    kind: 'claude',
    status: 'running',
    claude_status: 'idle',
    lost_at: null,
    stuck_kind: null,
    pending_input: null,
    turn_seq: 3,
    ...over,
  }) as SessionRow;

describe('escalations', () => {
  it('a session asking a question is a card that names the question; Control is never one', () => {
    const asking = row({
      id: 2,
      tmux_name: 'fed-v2',
      claude_status: 'blocked',
      pending_input: { kind: 'permission', question: 'Do you want to proceed?', options: [], detail: 'Bash(git push)' },
    });
    const control = row({ id: 9, tmux_name: 'fleet-operator', claude_status: 'blocked' });
    const out = escalations([asking, control, row({ id: 3 })], opts, 9, new Set());
    expect(out).toHaveLength(1);
    expect(out[0].line).toBe('fed-v2 is waiting for your answer');
    expect(out[0].detail).toBe('Bash(git push)');
  });

  it('Later puts a card off until the session needs you again', () => {
    const asking = row({ id: 2, claude_status: 'blocked' });
    const later = new Set([escalationKey(asking, 'waiting')]);
    expect(escalations([asking], opts, null, later)).toEqual([]);
    expect(escalations([{ ...asking, turn_seq: 4 }], opts, null, later)).toHaveLength(1);
  });

  // Review w27-4: `turn_seq` moves only when the turn ends.
  it('Later on one question does not hide the next question of the same turn', () => {
    const ask = (detail: string) =>
      row({ id: 2, claude_status: 'blocked', pending_input: { kind: 'permission', question: 'Do you want to proceed?', options: [], detail } });
    const fetch = ask('Bash(git fetch)');
    const later = new Set([escalationKey(fetch, 'waiting')]);
    expect(escalations([fetch], opts, null, later)).toEqual([]);
    // A row event for the same question (another field moved) stays put off.
    expect(escalations([{ ...fetch, last_activity_at: 999 }], opts, null, later)).toEqual([]);
    const push = ask('Bash(git push --force)');
    expect(push.turn_seq).toBe(fetch.turn_seq);
    expect(escalations([push], opts, null, later)).toHaveLength(1);
  });

  // Review w04-3: the row is blocked a probe before `pending_input` lands.
  it('Later pressed before the question was known follows the card when it is', () => {
    const bare = row({ id: 2, claude_status: 'blocked' });
    const later = new Set([escalationKey(bare, 'waiting')]);
    const ask = (detail: string) =>
      row({ id: 2, claude_status: 'blocked', pending_input: { kind: 'permission', question: 'Do you want to proceed?', options: [], detail } });
    const fetch = ask('Bash(git fetch)');
    // The same card, now with its command: still put off, and carried.
    expect(escalations([fetch], opts, null, later)).toEqual([]);
    const carries = laterCarries([fetch], later);
    expect(carries).toEqual([[escalationKey(bare, 'waiting'), escalationKey(fetch, 'waiting')]]);
    // After the carry, a different ask of the same turn shows.
    const carried = new Set([escalationKey(fetch, 'waiting')]);
    expect(escalations([fetch], opts, null, carried)).toEqual([]);
    expect(escalations([ask('Bash(git push --force)')], opts, null, carried)).toHaveLength(1);
  });

  it('a failed session is a card, after the ones waiting on you', () => {
    const out = escalations([row({ id: 4, tmux_name: 'b', claude_status: 'failed' }), row({ id: 2, tmux_name: 'a', claude_status: 'blocked' })], opts, null, new Set());
    expect(out.map((e) => e.bucket)).toEqual(['waiting', 'stop_failed']);
  });

  it("Control's own limit is a card in its own chat (review F7); its other states are not", () => {
    const limited: AttentionOptions = { ...opts, facts: { limited_accounts: { acct: { window: 'five_hour', resets_at: null } } } };
    const control = row({ id: 9, tmux_name: 'fleet-operator', account_uuid: 'acct' } as Partial<SessionRow>);
    const out = escalations([control], limited, 9, new Set());
    expect(out).toHaveLength(1);
    expect(out[0].bucket).toBe('account_limit');
    expect(out[0].line).toMatch(/^Control's account hit its limit/);
    expect(escalations([control], limited, 9, new Set([out[0].key]))).toEqual([]);
  });

  it('a signed-out login is one card per host and login, with the command (review F6)', () => {
    // 2026-08-09 12:00 UTC.
    const since = 1_786_276_800;
    const host = { alias: 'htz', hidden: false, signed_out_logins: [{ profile: null, since }, { profile: 'work', since }] } as unknown as HostRow;
    const hidden = { alias: 'gone', hidden: true, signed_out_logins: [{ profile: null, since }] } as unknown as HostRow;
    const out = escalations([], opts, null, new Set(), [host, hidden]);
    expect(out.map((e) => e.line)).toEqual([
      'Claude login expired on htz (since Aug 9) · ssh htz then claude /login',
      'Claude login expired on htz (profile work) (since Aug 9) · ssh htz then CLAUDE_CONFIG_DIR=~/.claude-profiles/work claude /login',
    ]);
    expect(out.every((e) => e.session === null)).toBe(true);
    expect(escalations([], opts, null, new Set([out[0].key]), [host])).toHaveLength(1);
    expect(loginCardText('htz', { profile: null, since })).toContain('(since Aug 9)');
  });

  it('copies a sign-in command that runs as pasted (review 2026-11-03 D1)', () => {
    expect(loginShellCommand('htz', 'work')).toBe("ssh -t htz 'CLAUDE_CONFIG_DIR=~/.claude-profiles/work claude /login'");
    expect(loginShellCommand('htz', null)).toBe("ssh -t htz 'claude /login'");
    expect(loginShellCommand('local', 'work')).toBe('CLAUDE_CONFIG_DIR=~/.claude-profiles/work claude /login');
  });

  it('tells a signed-out setup-token profile to make a new token, not to /login', () => {
    const since = 1_786_276_800;
    const host = {
      alias: 'htz',
      hidden: false,
      claude_profiles: [{ name: 'tok', account_uuid: 'a', email: null, credential: 'setup_token' }],
      signed_out_logins: [{ profile: 'tok', since }],
    } as unknown as HostRow;
    expect(isSetupToken(host, 'tok')).toBe(true);
    // The card carries its login, for Sign in again (here: New token…).
    expect(escalations([], opts, null, new Set(), [host])[0].login).toEqual({ host: 'htz', profile: 'tok', token: true });
    expect(isSetupToken(host, null)).toBe(false);
    const [card] = escalations([], opts, null, new Set(), [host]);
    expect(card.line).toBe(
      'Claude setup token expired on htz (profile tok) (since Aug 9) · make a new token with `claude setup-token`, then + Add account → Setup token on htz, profile tok',
    );
    expect(loginShellCommand('htz', 'tok', true)).toBe("ssh -t htz 'claude setup-token'");
    expect(loginShellCommand('local', 'tok', true)).toBe('claude setup-token');
  });

  it("by default only Control's threads raise a card; null scope is the whole fleet", () => {
    const mine = row({ id: 2, tmux_name: 'mine', claude_status: 'blocked', origin: 'operator' } as Partial<SessionRow>);
    const handed = row({ id: 5, tmux_name: 'handed', claude_status: 'failed' });
    const worker = row({ id: 6, tmux_name: 'worker', claude_status: 'failed', origin: 'mission', origin_ref: '11' } as Partial<SessionRow>);
    const stranger = row({ id: 3, tmux_name: 'other', claude_status: 'blocked' });
    const receipts = [
      { kind: 'session', session_id: 5, mission_id: null },
      { kind: 'mission', session_id: null, mission_id: 11 },
    ] as unknown as ControlHandoff[];
    const scope = controlSessionIds([mine, handed, worker, stranger], receipts);
    expect([...scope].sort()).toEqual([2, 5, 6]);
    const rows = [mine, handed, worker, stranger];
    expect(escalations(rows, opts, null, new Set(), [], scope).map((e) => e.session?.id).sort()).toEqual([2, 5, 6]);
    expect(escalations(rows, opts, null, new Set(), [], null)).toHaveLength(4);
  });
});

describe("Control's threads and the hub's follow state (F10)", () => {
  const blocked = (id: number, extra: Partial<SessionRow> = {}) => row({ id, tmux_name: `s${id}`, claude_status: 'blocked', ...extra } as Partial<SessionRow>);
  const rows = [
    blocked(2, { origin: 'operator' } as Partial<SessionRow>),
    blocked(5),
    blocked(6, { origin: 'mission', origin_ref: '11' } as Partial<SessionRow>),
    blocked(7),
    blocked(8, { origin: 'mission', origin_ref: '12' } as Partial<SessionRow>),
  ];
  const receipts = [
    { kind: 'session', session_id: 5, mission_id: null },
    { kind: 'session', session_id: 7, mission_id: null },
    { kind: 'mission', session_id: null, mission_id: 11 },
    { kind: 'mission', session_id: null, mission_id: 12 },
  ] as unknown as ControlHandoff[];

  it('leaves out a muted thread, one no longer followed, and the workers of a muted mission', () => {
    const follows = new Map([
      ['s:2', { state: 'following', muted: false }],
      ['s:5', { state: 'muted', muted: true }],
      ['s:7', { state: 'done', muted: false }],
      ['m:11', { state: 'following', muted: false }],
      ['m:12', { state: 'muted', muted: true }],
    ]);
    const scope = controlSessionIds(rows, receipts, follows);
    expect([...scope].sort()).toEqual([2, 6]);
    expect(escalations(rows, opts, null, new Set(), [], scope).map((e) => e.session?.id).sort()).toEqual([2, 6]);
    // All fleet still shows every one of them.
    expect(escalations(rows, opts, null, new Set(), [], null)).toHaveLength(5);
  });

  it('takes a followed thread whose receipt fell out of the newest 20 (w04-1)', () => {
    const follows = new Map([
      ['s:7', { state: 'following', muted: false }],
      ['m:12', { state: 'following', muted: false }],
    ]);
    expect([...controlSessionIds(rows, [], follows)].sort()).toEqual([2, 7, 8]);
  });

  it('keeps every thread when the hub has not said (an older hub, no read yet)', () => {
    expect([...controlSessionIds(rows, receipts, null)].sort()).toEqual([2, 5, 6, 7, 8]);
    expect([...controlSessionIds(rows, receipts, new Map())].sort()).toEqual([2, 5, 6, 7, 8]);
  });
});

describe('pruneLater', () => {
  it('forgets a put-off card after a week and keeps the newest few hundred', () => {
    const now = 10_000_000;
    expect(pruneLater([['old', now - LATER_MAX_AGE_SECS], ['new', now - 60]], now)).toEqual([['new', now - 60]]);
    const many = Array.from({ length: LATER_KEPT + 5 }, (_, i) => [`k${i}`, now] as [string, number]);
    const kept = pruneLater(many, now);
    expect(kept).toHaveLength(LATER_KEPT);
    expect(kept[0][0]).toBe('k5');
  });
});

describe('Later', () => {
  it('survives a restart: a fresh module reads it back from prefs', async () => {
    const { vi } = await import('vitest');
    vi.resetModules();
    const first = await import('./control_escalations');
    first.putOff('7:waiting:3');
    vi.resetModules();
    const again = await import('./control_escalations');
    const { get } = await import('svelte/store');
    expect(get(again.laterEscalations).has('7:waiting:3')).toBe(true);
  });
});

describe('a host-down card put off with Later', () => {
  const hostRow = (alias: string, reachable: boolean) => ({ alias, reachable, hidden: false }) as unknown as HostRow;

  it('is forgotten once the host is up again, so its next outage raises a card', async () => {
    const { vi } = await import('vitest');
    vi.resetModules();
    const m = await import('./control_escalations');
    const { get } = await import('svelte/store');
    m.putOff('host:mac');
    m.putOff('7:waiting:3');
    m.forgetRecoveredHosts([hostRow('mac', false)]);
    expect(get(m.laterEscalations).has('host:mac')).toBe(true);
    m.forgetRecoveredHosts([hostRow('mac', true)]);
    expect(get(m.laterEscalations).has('host:mac')).toBe(false);
    expect(get(m.laterEscalations).has('7:waiting:3')).toBe(true);
  });

  it('dropRecoveredHosts keeps every other card', async () => {
    const { dropRecoveredHosts } = await import('./control_escalations');
    const entries: [string, number][] = [['host:mac', 1], ['host:htz', 2], ['login:mac::5', 3]];
    expect(dropRecoveredHosts(entries, [hostRow('mac', true), hostRow('htz', false)])).toEqual([['host:htz', 2], ['login:mac::5', 3]]);
  });
});

describe('mission cards (w04-7)', () => {
  const m = (id: number, over: Record<string, unknown> = {}) =>
    ({ id, name: `M${id}`, goal: '', mode: 'finite', state: 'active', level: 2, plan_version: 1, created_at: 1, updated_at: 1, version: 1, ...over }) as never;

  it('an unfinished mission waiting on the person is a card; Later and the scope leave it out', () => {
    const ms = [m(4, { waiting_on: { reason: 'sign_grant' } }), m(5), m(6, { state: 'cancelled', waiting_on: { reason: 'question' } })];
    const cards = missionEscalations(ms, new Set());
    expect(cards.map((c) => [c.missionId, c.line])).toEqual([[4, 'M4 needs its grant signed']]);
    expect(missionEscalations(ms, new Set([cards[0].key]))).toEqual([]);
    expect(missionEscalations(ms, new Set(), new Set([5]))).toEqual([]);
  });

  it('a paused mission a brake asked a question on is a card (review 23b w09-1)', () => {
    const ms = [m(7, { state: 'paused', waiting_on: { reason: 'question' } }), m(8, { state: 'paused' })];
    expect(missionEscalations(ms, new Set()).map((c) => c.missionId)).toEqual([7]);
  });

  it('Later puts off this ask, not the next question (review 23b w09-4)', () => {
    const asked = [m(9, { waiting_on: { reason: 'question', since: 100 } })];
    const [card] = missionEscalations(asked, new Set());
    expect(missionEscalations(asked, new Set([card.key]))).toEqual([]);
    const next = [m(9, { waiting_on: { reason: 'question', since: 200 } })];
    expect(missionEscalations(next, new Set([card.key])).map((c) => c.missionId)).toEqual([9]);
  });

  it("Control's missions are those a receipt or the hub names, while followed", () => {
    const receipts = [{ kind: 'mission', mission_id: 4 }] as unknown as ControlHandoff[];
    const follows = new Map([
      ['m:7', { state: 'following', muted: false }],
      ['m:8', { state: 'muted', muted: true }],
    ]);
    expect([...controlMissionIds(receipts, follows)].sort()).toEqual([4, 7]);
  });
});

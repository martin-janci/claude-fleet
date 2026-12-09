import { describe, it, expect, vi, beforeEach } from 'vitest';
import { get } from 'svelte/store';

vi.mock('./result', async (importOriginal) => {
  const actual = await importOriginal<typeof import('./result')>();
  return { ...actual, invokeCmd: vi.fn() };
});
import { invokeCmd, type Result } from './result';
import {
  moves, transferSheetFor, startMove, applyMoveProgress, dismissMove,
  activeMoveFor, stepNumber, displaySteps, runForSession, resetMovesForTest,
  SETTLE_GRACE_MS, retryMove, resolveMoveRun, adoptPartial, cancelWait, adoptWait,
  putRunForTest, recheckWaitingRuns,
} from './moves';
import { hubConnection } from './hub_connection';
import { UNDONE } from './moveErrors';
import type { MoveProgress, MoveStep, MoveStepState } from './moveProgress';
import { MOVE_STEPS } from './moveProgress';
import type { MoveReport } from './moveSession';
import { sessions, type SessionRow } from './sessions';
import { selectSession, selectedSession } from './selection';
import { toasts, clearToasts } from './toasts';
import { dispatchTimelineEvents } from './live_events';
import type { SessionEvent } from './timeline';

const invoked = invokeCmd as ReturnType<typeof vi.fn>;

// A refused retry/resolve still goes through `pushError`, which now also
// fires a `report_client_error` telemetry call — not a move-related IPC.
// Counts below track only the latter.
const moveCallCount = () => invoked.mock.calls.filter((c) => c[0] !== 'report_client_error').length;

const row = (over: Partial<SessionRow>): SessionRow =>
  ({
    id: 5, tmux_name: 'dev-foo', host_alias: 'mefistos', project_id: 1, worktree_id: 10,
    created_at: 1, last_activity_at: 1, status: 'running', notes: null, account_uuid: null,
    kind: 'work', reviews_session_id: null, worktree_key: null, lost_at: null,
    claude_session_id: '550e8400-e29b-41d4-a716-446655440000', claude_status: null,
    effort_level: null, pr_url: null, current_activity: null, friendly_name: null,
    safe_kill_state: null, safe_kill_nonce: null, safe_kill_detail: null,
    safe_kill_requested_at: null, context_pct: null, stuck_kind: null, idle_since: null,
    stuck_since: null, last_playbook_at: null, last_prompt: null, started_at: null,
    last_turn_at: null, ci_status: null, turn_seq: 0, last_stop_at: null,
    parent_session_id: null, tags: [], model: null, context_tokens: null,
    context_window: null, context_source: null, context_at: null, context_stale: false,
    tmux_pane_id: null, ...over,
  }) as SessionRow;

const source = row({});
const target = row({ id: 6, host_alias: 'turanga', parent_session_id: 5 });

/** The report a completed `move_session` (or `retryMove`) settles the run
 *  with. A function, like `row`, so a test can override just what it cares
 *  about. */
function report(over: Partial<MoveReport> = {}): MoveReport {
  return {
    source_session_id: 5, target_session_id: 6, from_host: 'mefistos', to_host: 'turanga',
    tmux_name: 'dev-foo', claude_session_id: source.claude_session_id!, branch: 'feat',
    target_cwd: '/r/.claude/worktrees/feat', transcript_bytes: 10, source_killed: true,
    warnings: [],
    carried: {
      commits: 0, bundle_bytes: 0, dirty_entries: [], ignored_carried: [],
      ignored_left_behind: [], target_seeded: 'existing',
      session_state: { carried: [], kept_target: [], left_behind: [] },
      memory: { carried: [], kept_target: [], identical: 0, index_lines_added: 0, left_behind: [] },
    },
    target,
    ...over,
  };
}

/** What `invokeCmd` resolves to on success / on failure — it never rejects,
 *  it always answers with a `Result`. */
function ok<T>(value: T): Result<T> {
  return { ok: true, value };
}
function err<T = never>(code: string, message: string, details?: unknown): Result<T> {
  return { ok: false, error: { code, message, details } };
}

const ev = (step: MoveStep, state: MoveStepState, over: Partial<MoveProgress> = {}): MoveProgress => ({
  session_id: 5, to_host: 'turanga', step, index: MOVE_STEPS.indexOf(step) + 1,
  total: 9, state, detail: null, ...over,
});

const states = (id = 5) => get(moves).get(id)!.steps.map((s) => s.state);

/** A `move_session` call the test resolves by hand. */
function pending() {
  let doResolve!: (v: unknown) => void;
  invoked.mockImplementation(
    (cmd: string) =>
      cmd === 'move_session'
        ? new Promise((res) => { doResolve = res; })
        : Promise.resolve(ok(undefined)),
  );
  return {
    // `move_session` now answers a `MoveOutcome`: `moveSession()` narrows a
    // `moved` one back to the `MoveReport` these tests build with `report()`.
    resolve: (v: unknown) => doResolve(ok({ kind: 'moved', ...(v as object) })),
    reject: (e: { code: string; message: string; details?: unknown }) =>
      doResolve(err(e.code, e.message, e.details)),
  };
}
const flush = () => new Promise((r) => setTimeout(r, 0));

beforeEach(() => {
  invoked.mockReset();
  resetMovesForTest();
  sessions.set([source]);
  selectSession(null);
  clearToasts();
});

describe('startMove', () => {
  it('creates a running local run with nine pending steps and invokes once', () => {
    pending();
    startMove(source, 'turanga', { keepSource: false });
    const run = get(moves).get(5)!;
    expect(run).toMatchObject({
      sessionId: 5, sessionName: 'dev-foo', fromHost: 'mefistos', toHost: 'turanga',
      keepSource: false, origin: 'local', status: 'running', report: null, error: null,
      cleanTarget: false, attempt: 1,
    });
    expect(run.steps.map((s) => s.step)).toEqual([...MOVE_STEPS]);
    expect(states()).toEqual(Array(9).fill('pending'));
    expect(activeMoveFor(5)).toBe(run);
    expect(invoked).toHaveBeenCalledWith('move_session', {
      args: {
        session_id: 5, target_host_alias: 'turanga', keep_source: false, strict: false,
        clean_target: false, dry_run: false, when: 'idle',
      },
    });
  });

  it('refuses a second start while one is running', () => {
    pending();
    startMove(source, 'turanga', { keepSource: false });
    startMove(source, 'turanga', { keepSource: true });
    expect(invoked.mock.calls.filter((c) => c[0] === 'move_session')).toHaveLength(1);
    expect(get(moves).get(5)!.keepSource).toBe(false);
  });

  it('settles done from the result, keeps warned steps, and follows the selection', async () => {
    const p = pending();
    selectSession(source);
    transferSheetFor.set(5);
    startMove(source, 'turanga', { keepSource: false });
    applyMoveProgress(ev('ignored', 'warned', { detail: '0 files' }));
    p.resolve(report());
    await flush();
    const run = get(moves).get(5)!;
    expect(run.status).toBe('done');
    expect(run.report?.target_session_id).toBe(6);
    expect(displaySteps(run).map((s) => s.state))
      .toEqual(['done', 'done', 'done', 'done', 'done', 'warned', 'done', 'done', 'done']);
    expect(get(selectedSession)?.id).toBe(6);
    expect(get(toasts)).toHaveLength(0); // the sheet is open on this run
    expect(activeMoveFor(5)).toBeUndefined();
  });

  it('toasts when the sheet is closed, and leaves another selection alone', async () => {
    const p = pending();
    const other = row({ id: 9, tmux_name: 'other' });
    sessions.set([source, other]);
    selectSession(other);
    startMove(source, 'turanga', { keepSource: false });
    p.resolve(report());
    await flush();
    expect(get(selectedSession)?.id).toBe(9);
    expect(get(toasts).some((t) => t.kind === 'success' && t.message === 'Moved dev-foo to turanga')).toBe(true);
  });

  it('settles failed and marks the step that was running', async () => {
    const p = pending();
    startMove(source, 'turanga', { keepSource: false });
    applyMoveProgress(ev('git', 'started'));
    p.reject({ code: 'E_MOVE_CARRY', message: 'fetch failed', details: { step: 'fetch' } });
    await flush();
    const run = get(moves).get(5)!;
    expect(run.status).toBe('failed');
    expect(run.error?.code).toBe('E_MOVE_CARRY');
    expect(displaySteps(run).map((s) => s.state))
      .toEqual(['done', 'done', 'done', 'failed', 'pending', 'pending', 'pending', 'pending', 'pending']);
    expect(get(toasts).some((t) => t.kind === 'error')).toBe(true);
  });

  it('settles partial on E_MOVE_PARTIAL', async () => {
    const p = pending();
    startMove(source, 'turanga', { keepSource: false });
    p.reject({ code: 'E_MOVE_PARTIAL', message: 'x', details: { target_session_id: 6 } });
    await flush();
    expect(get(moves).get(5)!.status).toBe('partial');
  });
});

describe('applyMoveProgress', () => {
  it('only moves a step forward', () => {
    pending();
    startMove(source, 'turanga', { keepSource: false });
    applyMoveProgress(ev('check', 'done'));
    applyMoveProgress(ev('check', 'started'));
    expect(states()[0]).toBe('done');
  });

  it('fills the gap before a later step', () => {
    pending();
    startMove(source, 'turanga', { keepSource: false });
    applyMoveProgress(ev('git', 'started', { detail: null }));
    expect(states().slice(0, 4)).toEqual(['done', 'done', 'done', 'started']);
    expect(stepNumber(get(moves).get(5)!)).toBe(4);
  });

  it('drops an event whose index and step disagree', () => {
    pending();
    startMove(source, 'turanga', { keepSource: false });
    applyMoveProgress(ev('git', 'done', { index: 2 }));
    applyMoveProgress(ev('git', 'done', { index: 0 }));
    applyMoveProgress(ev('git', 'done', { index: 10 }));
    expect(states()).toEqual(Array(9).fill('pending'));
  });

  it('truncates the detail at 80 characters', () => {
    pending();
    startMove(source, 'turanga', { keepSource: false });
    applyMoveProgress(ev('git', 'done', { detail: 'x'.repeat(200) }));
    expect(get(moves).get(5)!.steps[3].detail).toHaveLength(80);
  });

  it('creates an observed run for a move started elsewhere and settles it from events', () => {
    applyMoveProgress(ev('check', 'started'));
    let run = get(moves).get(5)!;
    expect(run).toMatchObject({
      origin: 'observed', sessionName: 'dev-foo', fromHost: 'mefistos', toHost: 'turanga',
      keepSource: null, status: 'running',
    });
    applyMoveProgress(ev('handoff', 'done'));
    run = get(moves).get(5)!;
    expect(run.status).toBe('done');
    expect(run.report).toBeNull();
  });

  it('an observed run fails on a failed step, with no error object', () => {
    applyMoveProgress(ev('check', 'started'));
    applyMoveProgress(ev('check', 'failed'));
    expect(get(moves).get(5)).toMatchObject({ status: 'failed', error: null });
  });

  it('names an unknown session by its id', () => {
    applyMoveProgress(ev('check', 'started', { session_id: 77 }));
    expect(get(moves).get(77)).toMatchObject({ sessionName: 'session 77', fromHost: '' });
  });

  it('ignores events for a settled run, except a fresh check:started', () => {
    applyMoveProgress(ev('check', 'started'));
    applyMoveProgress(ev('check', 'failed'));
    applyMoveProgress(ev('git', 'done'));
    expect(get(moves).get(5)!.status).toBe('failed');
    applyMoveProgress(ev('check', 'started'));
    expect(get(moves).get(5)).toMatchObject({ status: 'running', origin: 'observed' });
    expect(states()[0]).toBe('started');
  });

  it('a local run never settles from events', () => {
    pending();
    startMove(source, 'turanga', { keepSource: false });
    applyMoveProgress(ev('handoff', 'done'));
    expect(get(moves).get(5)!.status).toBe('running');
  });
});

// F7 + P-T3: the payload crosses an IPC boundary from a hub that may be a
// version ahead, and `applyMoveProgress` indexes an array with `index` and
// keys the run map with `session_id`. One malformed event must change
// nothing and must never throw — a throw inside the event batch loses the
// whole batch.
describe('applyMoveProgress validates the event', () => {
  const started = () => {
    pending();
    startMove(source, 'turanga', { keepSource: false });
  };

  it('drops an event whose state is not one of the four', () => {
    started();
    applyMoveProgress(ev('git', 'done'));
    applyMoveProgress(ev('git', 'bogus' as never));
    applyMoveProgress(ev('git', 'pending' as never));
    expect(states()).toEqual(['done', 'done', 'done', 'done', 'pending', 'pending', 'pending', 'pending', 'pending']);
  });

  it('never lets a `pending` state fill the gap before a step', () => {
    started();
    applyMoveProgress(ev('claude_state', 'pending' as never));
    expect(states()).toEqual(Array(9).fill('pending'));
  });

  it('stores null for a detail that is not a string, without throwing', () => {
    started();
    expect(() => applyMoveProgress(ev('git', 'done', { detail: undefined as never }))).not.toThrow();
    expect(get(moves).get(5)!.steps[3].detail).toBeNull();
    expect(() => applyMoveProgress(ev('replay', 'done', { detail: 5 as never }))).not.toThrow();
    expect(get(moves).get(5)!.steps[4].detail).toBeNull();
  });

  it('drops an event whose session_id or to_host has the wrong type', () => {
    applyMoveProgress(ev('check', 'started', { session_id: '5' as never }));
    applyMoveProgress(ev('check', 'started', { session_id: 7, to_host: null as never }));
    expect(get(moves).size).toBe(0);
  });

  it('never throws on a payload that is not an object at all', () => {
    expect(() => applyMoveProgress(null as never)).not.toThrow();
    expect(() => applyMoveProgress(undefined as never)).not.toThrow();
    expect(get(moves).size).toBe(0);
  });
});

// F2: settling used to rewrite the step list, so a result that arrived
// before the events it raced left the sheet showing the wrong step — or, for
// a failure, the step BEFORE the one that actually failed.
describe('displaySteps and the settle grace', () => {
  it('shows step 1 failed when the result beat every event, and keeps the real error', async () => {
    vi.useFakeTimers();
    try {
      const p = pending();
      startMove(source, 'turanga', { keepSource: false });
      p.reject({ code: 'E_MOVE_CARRY', message: 'x', details: { step: 'seed' } });
      await vi.advanceTimersByTimeAsync(0);
      expect(displaySteps(get(moves).get(5)!).map((s) => s.state)[0]).toBe('failed');
      applyMoveProgress(ev('check', 'started'));
      applyMoveProgress(ev('check', 'failed'));
      const run = get(moves).get(5)!;
      expect(run.origin).toBe('local');
      expect(run.status).toBe('failed');
      expect(run.error?.code).toBe('E_MOVE_CARRY');
      expect(displaySteps(run).map((s) => s.state)[0]).toBe('failed');
    } finally {
      vi.useRealTimers();
    }
  });

  it('lets queued events name the step that failed, without touching the result', async () => {
    vi.useFakeTimers();
    try {
      const p = pending();
      startMove(source, 'turanga', { keepSource: false });
      p.reject({ code: 'E_MOVE_CARRY', message: 'x', details: { step: 'fetch' } });
      await vi.advanceTimersByTimeAsync(0);
      applyMoveProgress(ev('git', 'started'));
      applyMoveProgress(ev('git', 'failed'));
      const run = get(moves).get(5)!;
      expect(run.status).toBe('failed');
      expect(run.error?.code).toBe('E_MOVE_CARRY');
      expect(displaySteps(run).map((s) => s.state)).toEqual([
        'done', 'done', 'done', 'failed', 'pending', 'pending', 'pending', 'pending', 'pending',
      ]);
    } finally {
      vi.useRealTimers();
    }
  });

  it('never marks a step the user watched finish as the one that failed', async () => {
    vi.useFakeTimers();
    try {
      const p = pending();
      startMove(source, 'turanga', { keepSource: false });
      applyMoveProgress(ev('git', 'done', { detail: '2 commits' }));
      p.reject({ code: 'E_MOVE_CARRY', message: 'x', details: { step: 'target' } });
      await vi.advanceTimersByTimeAsync(0);
      // Nothing is `started`, and the first four steps are known to be done:
      // the failure belongs to the step the move had got to.
      expect(displaySteps(get(moves).get(5)!).map((s) => s.state)).toEqual([
        'done', 'done', 'done', 'done', 'failed', 'pending', 'pending', 'pending', 'pending',
      ]);
    } finally {
      vi.useRealTimers();
    }
  });

  it('shows every step done for a result with no events at all, keeping warned', async () => {
    const p = pending();
    startMove(source, 'turanga', { keepSource: false });
    applyMoveProgress(ev('ignored', 'warned', { detail: '0 files' }));
    p.resolve(report());
    await flush();
    const run = get(moves).get(5)!;
    // The stored steps are left alone; only what the sheet renders is filled in.
    expect(run.steps[8].state).toBe('pending');
    expect(displaySteps(run).map((s) => s.state)).toEqual([
      'done', 'done', 'done', 'done', 'done', 'warned', 'done', 'done', 'done',
    ]);
  });

  it('replaces a settled local run with a fresh observed one once the grace is over', async () => {
    vi.useFakeTimers();
    try {
      const p = pending();
      startMove(source, 'turanga', { keepSource: false });
      p.resolve(report());
      await vi.advanceTimersByTimeAsync(0);
      expect(get(moves).get(5)!.status).toBe('done');
      vi.setSystemTime(Date.now() + SETTLE_GRACE_MS + 1000);
      applyMoveProgress(ev('check', 'started'));
      expect(get(moves).get(5)).toMatchObject({ status: 'running', origin: 'observed' });
    } finally {
      vi.useRealTimers();
    }
  });
});

// F1: the hub answered nothing. The move is very probably still running
// there, so calling it failed is a lie — and the user must still be able to
// stop following it (F3).
describe('a lost hub connection', () => {
  const lost = { code: 'E_HUB_UNREACHABLE', message: 'hub did not answer', details: null };

  it('keeps the run running as an observed one, with no error toast', async () => {
    const p = pending();
    startMove(source, 'turanga', { keepSource: false });
    p.reject(lost);
    await flush();
    const run = get(moves).get(5)!;
    expect(run.status).toBe('running');
    expect(run.origin).toBe('observed');
    expect(run.error?.code).toBe('E_HUB_UNREACHABLE');
    expect(get(toasts).some((t) => t.kind === 'error')).toBe(false);
    // From here events settle it like any other observed run.
    applyMoveProgress(ev('handoff', 'done'));
    expect(get(moves).get(5)!.status).toBe('done');
  });

  // m4: the outcome is only unknown while the events have not said it. If
  // they already did, following a move that is over is the wrong thing.
  it('is not "unknown" when the events already reported a failed step', async () => {
    const p = pending();
    startMove(source, 'turanga', { keepSource: false });
    applyMoveProgress(ev('git', 'started'));
    applyMoveProgress(ev('git', 'failed'));
    p.reject(lost);
    await flush();
    const run = get(moves).get(5)!;
    expect(run.status).toBe('failed');
    expect(run.error?.code).toBe('E_HUB_UNREACHABLE');
    expect(activeMoveFor(5)).toBeUndefined();
  });

  it('is not "unknown" when the events already reported the last step done', async () => {
    const p = pending();
    startMove(source, 'turanga', { keepSource: false });
    applyMoveProgress(ev('handoff', 'warned', { detail: '1 file' }));
    p.reject(lost);
    await flush();
    const run = get(moves).get(5)!;
    expect(run.status).toBe('done');
    expect(run.report).toBeNull();
    expect(activeMoveFor(5)).toBeUndefined();
  });

  it('is still "unknown" in the middle of the move', async () => {
    const p = pending();
    startMove(source, 'turanga', { keepSource: false });
    applyMoveProgress(ev('git', 'started'));
    p.reject(lost);
    await flush();
    expect(get(moves).get(5)!.status).toBe('running');
  });
});

// F1: a timed-out call is the same "no answer" as a lost connection — the
// hub may have taken the request and be running it still.
describe('a timed-out hub call', () => {
  const lost = { code: 'E_HUB_TIMEOUT', message: 'hub did not answer', details: null };

  it('keeps the run running as an observed one, with no error toast', async () => {
    const p = pending();
    startMove(source, 'turanga', { keepSource: false });
    p.reject(lost);
    await flush();
    const run = get(moves).get(5)!;
    expect(run.status).toBe('running');
    expect(run.origin).toBe('observed');
    expect(run.error?.code).toBe('E_HUB_TIMEOUT');
    expect(get(toasts).some((t) => t.kind === 'error')).toBe(false);
    // From here events settle it like any other observed run.
    applyMoveProgress(ev('handoff', 'done'));
    expect(get(moves).get(5)!.status).toBe('done');
  });

  // m4: the outcome is only unknown while the events have not said it. If
  // they already did, following a move that is over is the wrong thing.
  it('is not "unknown" when the events already reported a failed step', async () => {
    const p = pending();
    startMove(source, 'turanga', { keepSource: false });
    applyMoveProgress(ev('git', 'started'));
    applyMoveProgress(ev('git', 'failed'));
    p.reject(lost);
    await flush();
    const run = get(moves).get(5)!;
    expect(run.status).toBe('failed');
    expect(run.error?.code).toBe('E_HUB_TIMEOUT');
    expect(activeMoveFor(5)).toBeUndefined();
  });

  it('is not "unknown" when the events already reported the last step done', async () => {
    const p = pending();
    startMove(source, 'turanga', { keepSource: false });
    applyMoveProgress(ev('handoff', 'warned', { detail: '1 file' }));
    p.reject(lost);
    await flush();
    const run = get(moves).get(5)!;
    expect(run.status).toBe('done');
    expect(run.report).toBeNull();
    expect(activeMoveFor(5)).toBeUndefined();
  });

  it('is still "unknown" in the middle of the move', async () => {
    const p = pending();
    startMove(source, 'turanga', { keepSource: false });
    applyMoveProgress(ev('git', 'started'));
    p.reject(lost);
    await flush();
    expect(get(moves).get(5)!.status).toBe('running');
  });
});

// R2: this window's Transfer was refused because ANOTHER move of the same
// session is already running (reachable after Stop following, or after a
// lost-hub run was dismissed, then Transfer again). The refusal is about the
// click, not about the move — settling a failed run would show a step failing
// that never did, and would then be patched by the REAL move's events.
describe('a Transfer refused because a move is already running', () => {
  const busy = {
    code: 'E_INVALID_STATE',
    message: 'a move of session 5 is already in progress',
    details: null,
  };

  it('follows the real move instead of inventing a failure, and says why', async () => {
    const p = pending();
    startMove(source, 'turanga', { keepSource: false });
    p.reject(busy);
    await flush();
    const run = get(moves).get(5)!;
    expect(run).toMatchObject({
      status: 'running',
      origin: 'observed',
      error: null,
      keepSource: null,
      settledAt: null,
    });
    expect(get(toasts).some((t) => t.kind === 'error' && t.message.includes('already in progress')))
      .toBe(true);
    // The real move's events now patch it like any other observed run, and
    // nothing is shown as failed.
    applyMoveProgress(ev('replay', 'started'));
    const patched = get(moves).get(5)!;
    expect(displaySteps(patched).some((s) => s.state === 'failed')).toBe(false);
    expect(displaySteps(patched).map((s) => s.state).slice(0, 5))
      .toEqual(['done', 'done', 'done', 'done', 'started']);
  });

  it('tells the user even when the sheet is open on the run', async () => {
    const p = pending();
    transferSheetFor.set(5);
    startMove(source, 'turanga', { keepSource: false });
    p.reject(busy);
    await flush();
    expect(get(toasts).some((t) => t.kind === 'error')).toBe(true);
  });
});

describe('dismissMove', () => {
  it('removes a settled run and refuses a running local one', () => {
    pending();
    startMove(source, 'turanga', { keepSource: false });
    dismissMove(5);
    expect(get(moves).has(5)).toBe(true);
    resetMovesForTest();
    applyMoveProgress(ev('check', 'started'));
    applyMoveProgress(ev('check', 'failed'));
    dismissMove(5);
    expect(get(moves).has(5)).toBe(false);
  });

  // F3: an observed run is only this window's view of someone else's move.
  // Refusing to let go of it left a running observed run on screen forever.
  it('removes a RUNNING observed run, which the next event re-creates', () => {
    applyMoveProgress(ev('check', 'started'));
    expect(get(moves).get(5)!.status).toBe('running');
    dismissMove(5);
    expect(get(moves).has(5)).toBe(false);
    applyMoveProgress(ev('git', 'started'));
    expect(get(moves).get(5)!.status).toBe('running');
  });
});

// F4 / F5: by the time the result arrives the source row is usually gone.
describe('what a finished move leaves behind', () => {
  it('selects the target even though the source row (and the selection) went away', async () => {
    const p = pending();
    selectSession(source);
    startMove(source, 'turanga', { keepSource: false });
    sessions.set([]); // the kill removed the row, which clears the selection
    expect(get(selectedSession)).toBeNull();
    p.resolve(report());
    await flush();
    expect(get(selectedSession)?.id).toBe(6);
  });

  it('toasts a result with a View action, sticky only when there are warnings', async () => {
    const p = pending();
    startMove(source, 'turanga', { keepSource: false });
    p.resolve(report({ warnings: ['one thing'], source_killed: false }));
    await flush();
    const t = get(toasts).find((x) => x.kind === 'success')!;
    expect(t.message).toBe('Moved dev-foo to turanga · 1 warning · the source keeps running');
    expect(t.sticky).toBe(true);
    expect(t.action?.label).toBe('View');
    t.action!.run();
    expect(get(transferSheetFor)).toBe(5);
  });

  it('does not stick a clean result, and says nothing about the source', async () => {
    const p = pending();
    startMove(source, 'turanga', { keepSource: false });
    p.resolve(report());
    await flush();
    const t = get(toasts).find((x) => x.kind === 'success')!;
    expect(t.message).toBe('Moved dev-foo to turanga');
    expect(t.sticky).toBe(false);
  });
});

// F5: session row ids are reused, so a run must prove it belongs to the row
// the chip is rendering for.
describe('runForSession', () => {
  it('finds the session\'s own run only when the name and host still match', async () => {
    const p = pending();
    startMove(source, 'turanga', { keepSource: false });
    expect(runForSession(get(moves), source)?.sessionId).toBe(5);
    expect(runForSession(get(moves), row({ id: 5, tmux_name: 'something-else' }))).toBeUndefined();
    expect(runForSession(get(moves), row({ id: 5, host_alias: 'elsewhere' }))).toBeUndefined();
    p.resolve(report());
    await flush();
    // The session the move produced finds the source's run.
    expect(runForSession(get(moves), target)?.sessionId).toBe(5);
  });

  // m2a: the target id is reused too — the report has to name this row.
  it('holds the target branch to the same guard as the source branch', async () => {
    const p = pending();
    startMove(source, 'turanga', { keepSource: false });
    p.resolve(report());
    await flush();
    expect(runForSession(get(moves), row({ id: 6, tmux_name: 'someone-else', host_alias: 'turanga' })))
      .toBeUndefined();
    expect(runForSession(get(moves), row({ id: 6, tmux_name: 'dev-foo', host_alias: 'elsewhere' })))
      .toBeUndefined();
  });

  // m2b: an observed run created before its row was known has no name or
  // host to compare — the id is all it ever had, so the guard cannot apply.
  it('still finds a placeholder observed run once its row turns up', () => {
    applyMoveProgress(ev('check', 'started', { session_id: 77 }));
    expect(get(moves).get(77)).toMatchObject({ sessionName: 'session 77', fromHost: '' });
    expect(runForSession(get(moves), row({ id: 77, tmux_name: 'late-row', host_alias: 'alpha' }))?.sessionId)
      .toBe(77);
  });
});

// Task 8: retrying a failed transfer re-runs move_session on the SAME run
// entry; resolving a partial calls resolve_move with the TARGET session's id
// (the run is keyed by the source's id) and settles the run as done/undone.
describe('retryMove', () => {
  it('retries the same target and options, on the same run', async () => {
    const session = row({ id: 7, tmux_name: 's', host_alias: 'alpha' });
    invoked.mockResolvedValueOnce(err('E_MOVE_TARGET_DIRTY', 'dirty', { leftovers: 'ours', ours: ['a.txt'] }));
    startMove(session, 'beta', { keepSource: false });
    await flush();
    expect(get(moves).get(7)!.status).toBe('failed');

    invoked.mockResolvedValueOnce(ok({ kind: 'moved', ...report({ target_session_id: 8 }) }));
    retryMove(7);
    await flush();
    const run = get(moves).get(7)!;
    expect(run.status).toBe('done');
    expect(run.attempt).toBe(2);
    expect(run.toHost).toBe('beta');
    // The second call carried the same options and no cleanup, and — like the
    // first start — asks for `idle`, so a source busy again on retry waits
    // instead of refusing outright.
    expect(invoked.mock.calls.at(-1)![1].args).toMatchObject({
      session_id: 7,
      target_host_alias: 'beta',
      keep_source: false,
      clean_target: false,
      when: 'idle',
    });
  });

  it('retries with clean_target when asked, and records it on the run', async () => {
    const session = row({ id: 7, tmux_name: 's', host_alias: 'alpha' });
    invoked.mockResolvedValueOnce(err('E_MOVE_TARGET_DIRTY', 'dirty', { leftovers: 'ours', ours: ['a.txt'] }));
    startMove(session, 'beta', { keepSource: false });
    await flush();
    invoked.mockResolvedValueOnce(ok({ kind: 'moved', ...report({ target_session_id: 8 }) }));
    retryMove(7, { cleanTarget: true });
    await flush();
    expect(invoked.mock.calls.at(-1)![1].args).toMatchObject({ clean_target: true });
    expect(get(moves).get(7)!.cleanTarget).toBe(true);
  });

  // Work graph M5: the org-boundary refusal (`E_FORBIDDEN`, `cross_org`) is
  // retried with `force_cross_org`, which then sticks to the run: a cleanup
  // retry after it must not run into the same refusal again.
  it('retries with force_cross_org when asked, and keeps it for later retries', async () => {
    const session = row({ id: 7, tmux_name: 's', host_alias: 'alpha' });
    invoked.mockResolvedValueOnce(
      err('E_FORBIDDEN', 'crosses', { cross_org: true, work_org_id: 1, session_org_id: 2 }),
    );
    startMove(session, 'beta', { keepSource: false });
    await flush();
    expect(get(moves).get(7)!.forceCrossOrg).toBe(false);
    expect(invoked.mock.calls.at(-1)![1].args).not.toHaveProperty('force_cross_org');

    invoked.mockResolvedValueOnce(err('E_MOVE_TARGET_DIRTY', 'dirty', { leftovers: 'ours', ours: ['a.txt'] }));
    retryMove(7, { forceCrossOrg: true });
    await flush();
    expect(invoked.mock.calls.at(-1)![1].args).toMatchObject({ force_cross_org: true });
    expect(get(moves).get(7)!.forceCrossOrg).toBe(true);

    invoked.mockResolvedValueOnce(ok({ kind: 'moved', ...report({ target_session_id: 8 }) }));
    retryMove(7, { cleanTarget: true });
    await flush();
    expect(invoked.mock.calls.at(-1)![1].args).toMatchObject({ clean_target: true, force_cross_org: true });
    expect(get(moves).get(7)!.status).toBe('done');
  });

  it('refuses to retry a run that is running or partial', async () => {
    const session = row({ id: 7, tmux_name: 's', host_alias: 'alpha' });
    let resolveIt: (v: unknown) => void = () => {};
    invoked.mockReturnValueOnce(new Promise((r) => (resolveIt = r)));
    startMove(session, 'beta', { keepSource: false });
    await flush();
    const calls = moveCallCount();
    retryMove(7);
    expect(moveCallCount()).toBe(calls);
    resolveIt(err('E_MOVE_PARTIAL', 'partial', { step: 'killing the source s on alpha', target_session_id: 8 }));
    await flush();
    expect(get(moves).get(7)!.status).toBe('partial');
    retryMove(7);
    expect(moveCallCount()).toBe(calls); // unchanged
  });

  // Fix round 1, Finding 1: `move:progress` carries only the session id, so
  // once `retryMove` puts the run back to `running` with blank steps, a
  // straggler from the FIRST attempt (still in flight when the retry began)
  // looks exactly like the retry's own next step to `applyMoveProgress`.
  it("drops a late event from the attempt it replaced, and applies its own from the first step", async () => {
    const session = row({ id: 7, tmux_name: 's', host_alias: 'alpha' });
    invoked.mockResolvedValueOnce(err('E_MOVE_CARRY', 'x', { step: 'fetch' }));
    startMove(session, 'beta', { keepSource: false });
    await flush();
    expect(get(moves).get(7)!.status).toBe('failed');

    invoked.mockReturnValueOnce(new Promise(() => {})); // the retry's own call never settles here
    retryMove(7);
    // A straggler from the FIRST attempt, naming the LAST step failed.
    applyMoveProgress(ev('handoff', 'failed', { session_id: 7, to_host: 'beta' }));
    let run = get(moves).get(7)!;
    expect(run.status).toBe('running');
    expect(run.steps.map((s) => s.state)).toEqual(Array(9).fill('pending'));

    // The retry's own first event is accepted, from its own first step.
    applyMoveProgress(ev('check', 'started', { session_id: 7, to_host: 'beta' }));
    run = get(moves).get(7)!;
    expect(run.steps[0].state).toBe('started');
    expect(run.steps.slice(1).every((s) => s.state === 'pending')).toBe(true);
  });
});

// Task 7: `when: 'idle'` lets a busy source's move come back `waiting`
// instead of a move: the run parks at `status: 'waiting'` with a deadline,
// resumes to `running` once the waiter's own move actually starts, and — if
// the wait ends any other way (cancelled, timed out, the session gone, a
// refusal, a hub restart) — settles as `failed` from the session's own
// timeline, since nothing else tells this window when a wait it is not
// polling has ended.
describe('a waiting run', () => {
  const waitingEvent = (over: Partial<SessionEvent> = {}): SessionEvent => ({
    id: 1,
    session_id: 7,
    at: 1,
    kind: 'session_move_wait_ended',
    detail: JSON.stringify({ reason: 'timed_out', to_host: 'beta' }),
    claude_session_id: null,
    ...over,
  });

  it('parks the run at waiting with the deadline, on a waiting answer', async () => {
    const session = row({ id: 7, tmux_name: 's', host_alias: 'alpha' });
    invoked.mockResolvedValueOnce(
      ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
    );
    startMove(session, 'beta', { keepSource: false });
    await flush();
    const run = get(moves).get(7)!;
    expect(run.status).toBe('waiting');
    expect(run.deadlineUnix).toBe(2_000_000_000);
    expect(run.waitEnded).toBeNull();
    expect(run.origin).toBe('local');
  });

  it("becomes running when the waiter's move starts", async () => {
    invoked.mockResolvedValueOnce(
      ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
    );
    startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
    await flush();
    expect(get(moves).get(7)?.status).toBe('waiting');
    applyMoveProgress({
      session_id: 7, to_host: 'beta', step: 'check', index: 1, total: 9, state: 'started', detail: null,
    });
    expect(get(moves).get(7)?.status).toBe('running');
  });

  it('never shows a waiting run as though a step had failed', async () => {
    invoked.mockResolvedValueOnce(
      ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
    );
    startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
    await flush();
    const run = get(moves).get(7)!;
    expect(displaySteps(run).every((s) => s.state === 'pending')).toBe(true);
  });

  it('settles failed with the reason when the wait ends without a move', async () => {
    invoked.mockResolvedValueOnce(
      ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
    );
    startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
    await flush();
    dispatchTimelineEvents([waitingEvent()]);
    const run = get(moves).get(7)!;
    expect(run.status).toBe('failed');
    expect(run.waitEnded).toBe('timed_out');
    // Only `refused` ever carries one — nothing else in `record_wait_ended`
    // writes a `code`/`message`.
    expect(run.waitRefusal).toBeNull();
  });

  // Fix round 1, finding 1: `record_wait_ended` (wait.rs) writes `code` and
  // `message` on a `refused` end; the sheet needs them to say more than "the
  // move was refused".
  it('carries the refusal (code and message) when the wait ends refused', async () => {
    invoked.mockResolvedValueOnce(
      ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
    );
    startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
    await flush();
    dispatchTimelineEvents([
      waitingEvent({
        detail: JSON.stringify({ reason: 'refused', code: 'E_MOVE_DIRTY', message: 'dirty' }),
      }),
    ]);
    const run = get(moves).get(7)!;
    expect(run.status).toBe('failed');
    expect(run.waitEnded).toBe('refused');
    expect(run.waitRefusal).toEqual({ code: 'E_MOVE_DIRTY', message: 'dirty' });
  });

  // The detail may lack `code`/`message` (an older backend, or a `refused`
  // this build cannot fully parse) — `waitRefusal` must fall back to `null`
  // rather than half-populating or throwing.
  it('falls back to no refusal when the detail lacks code or message', async () => {
    invoked.mockResolvedValueOnce(
      ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
    );
    startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
    await flush();
    dispatchTimelineEvents([waitingEvent({ detail: JSON.stringify({ reason: 'refused' }) })]);
    const run = get(moves).get(7)!;
    expect(run.status).toBe('failed');
    expect(run.waitEnded).toBe('refused');
    expect(run.waitRefusal).toBeNull();
  });

  // Review w91-1: a waiter's attempt that fails past `check` is not settled
  // by that step; its `partial` wait end is, from the timeline's record.
  it('a wait that ends partial settles partial with the target, not failed', async () => {
    invoked.mockResolvedValueOnce(
      ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
    );
    startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
    await flush();
    applyMoveProgress(ev('check', 'started', { session_id: 7, to_host: 'beta' }));
    applyMoveProgress(ev('check', 'done', { session_id: 7, to_host: 'beta' }));
    applyMoveProgress(ev('start', 'failed', { session_id: 7, to_host: 'beta' }));
    expect(get(moves).get(7)!.status).toBe('running');
    invoked.mockResolvedValueOnce(
      ok([
        waitingEvent({ id: 3, kind: 'session_move_wait_ended', detail: JSON.stringify({ reason: 'partial' }) }),
        waitingEvent({
          id: 2,
          kind: 'session_move_partial',
          detail: JSON.stringify({ to_session_id: 12, from_session_id: 7, from_host: 'alpha', to_host: 'beta', step: 'start', kept_source: false }),
        }),
      ]),
    );
    dispatchTimelineEvents([waitingEvent({ detail: JSON.stringify({ reason: 'partial' }) })]);
    await flush();
    const run = get(moves).get(7)!;
    expect(run.status).toBe('partial');
    expect(run.error?.code).toBe('E_MOVE_PARTIAL');
    expect((run.error?.details as { target_session_id?: number }).target_session_id).toBe(12);
  });

  // Fix wave I1(b): a `moved` end on a run still `waiting` (its move's
  // `move:progress` never reached this window — a dropped stream, a hub
  // restart) used to be ignored, leaving the run waiting for ever. It settles
  // the run as done, and the move's own events arriving afterwards do not
  // settle it a second time.
  it('a "moved" wait_ended settles a still-waiting run as done, exactly once', async () => {
    invoked.mockResolvedValueOnce(
      ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
    );
    startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
    await flush();
    dispatchTimelineEvents([
      waitingEvent({ detail: JSON.stringify({ reason: 'moved', to_host: 'beta' }) }),
    ]);
    const run = get(moves).get(7)!;
    expect(run.status).toBe('done');
    expect(run.waitEnded).toBe('moved');
    const settledAt = run.settledAt;
    expect(settledAt).not.toBeNull();
    const successes = get(toasts).filter((t) => t.kind === 'success').length;
    // The move's own events, late: they may fill in the steps, never settle again.
    for (const step of MOVE_STEPS) {
      applyMoveProgress(ev(step, 'started', { session_id: 7, to_host: 'beta' }));
      applyMoveProgress(ev(step, 'done', { session_id: 7, to_host: 'beta' }));
    }
    const after = get(moves).get(7)!;
    expect(after.status).toBe('done');
    expect(after.settledAt).toBe(settledAt);
    expect(get(toasts).filter((t) => t.kind === 'success').length).toBe(successes);
  });

  it('a "moved" wait_ended after move:progress already finished the run changes nothing', async () => {
    invoked.mockResolvedValueOnce(
      ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
    );
    startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
    await flush();
    for (const step of MOVE_STEPS) {
      applyMoveProgress(ev(step, 'started', { session_id: 7, to_host: 'beta' }));
      applyMoveProgress(ev(step, 'done', { session_id: 7, to_host: 'beta' }));
    }
    const before = get(moves).get(7)!;
    expect(before.status).toBe('done');
    dispatchTimelineEvents([
      waitingEvent({ detail: JSON.stringify({ reason: 'moved', to_host: 'beta' }) }),
    ]);
    expect(get(moves).get(7)).toBe(before);
  });

  it('ignores a wait_ended for a session that is not (or no longer) waiting', async () => {
    invoked.mockResolvedValueOnce(
      ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
    );
    startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
    await flush();
    // A straggler for the wrong session id: session 9 has no run at all.
    dispatchTimelineEvents([waitingEvent({ session_id: 9 })]);
    expect(get(moves).has(9)).toBe(false);
    expect(get(moves).get(7)!.status).toBe('waiting');
  });

  describe('cancelWait', () => {
    it('sends the target host, and settles nothing itself — the timeline does', async () => {
      invoked.mockResolvedValueOnce(
        ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
      );
      startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
      await flush();
      invoked.mockResolvedValueOnce(ok({ kind: 'wait_cancelled', session_id: 7, was_waiting: true }));
      cancelWait(7);
      await flush();
      expect(invoked).toHaveBeenCalledWith('move_session', {
        args: {
          session_id: 7, target_host_alias: 'beta', keep_source: false, strict: false,
          clean_target: false, dry_run: false, when: 'cancel',
        },
      });
      // The cancel itself does not settle the run: the backend's own
      // `session_move_wait_ended` (reason: cancelled) does that, exactly like
      // any other way a wait can end.
      expect(get(moves).get(7)!.status).toBe('waiting');
      dispatchTimelineEvents([waitingEvent({ detail: JSON.stringify({ reason: 'cancelled' }) })]);
      const run = get(moves).get(7)!;
      expect(run.status).toBe('failed');
      expect(run.waitEnded).toBe('cancelled');
    });

    // Fix wave I1(a): `was_waiting: false` used to leave the run `waiting`
    // for ever when the end event had been missed. The run re-reads its own
    // timeline and settles from the end recorded there.
    it('on was_waiting: false, settles from the end the timeline recorded', async () => {
      invoked.mockResolvedValueOnce(
        ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
      );
      startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
      await flush();
      invoked.mockResolvedValueOnce(ok({ kind: 'wait_cancelled', session_id: 7, was_waiting: false }));
      invoked.mockResolvedValueOnce(
        ok([
          waitingEvent({ id: 3, detail: JSON.stringify({ reason: 'timed_out' }) }),
          waitingEvent({ id: 2, kind: 'session_move_waiting', detail: JSON.stringify({ to_host: 'beta', deadline_unix: 2_000_000_000 }) }),
        ]),
      );
      cancelWait(7);
      await flush();
      expect(invoked).toHaveBeenCalledWith('session_history', { args: { session_id: 7, limit: null } });
      const run = get(moves).get(7)!;
      expect(run.status).toBe('failed');
      expect(run.waitEnded).toBe('timed_out');
    });

    it('on was_waiting: false with no end recorded and no move started, settles as ended without inventing why', async () => {
      invoked.mockResolvedValueOnce(
        ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
      );
      startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
      await flush();
      invoked.mockResolvedValueOnce(ok({ kind: 'wait_cancelled', session_id: 7, was_waiting: false }));
      invoked.mockResolvedValueOnce(
        ok([waitingEvent({ id: 2, kind: 'session_move_waiting', detail: JSON.stringify({ to_host: 'beta' }) })]),
      );
      cancelWait(7);
      await flush();
      const run = get(moves).get(7)!;
      expect(run.status).toBe('failed');
      expect(run.waitEnded).toBe('unknown');
      expect(get(toasts).some((t) => t.message.includes('Nothing was left to cancel'))).toBe(true);
      // A real end recorded later still names what happened.
      dispatchTimelineEvents([waitingEvent({ detail: JSON.stringify({ reason: 'cancelled' }) })]);
      expect(get(moves).get(7)!.waitEnded).toBe('cancelled');
    });

    it('on was_waiting: false with the move under way, leaves the run to its progress', async () => {
      invoked.mockResolvedValueOnce(
        ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
      );
      startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
      await flush();
      let answerCancel!: (v: unknown) => void;
      invoked.mockImplementationOnce(() => new Promise((res) => { answerCancel = res; }));
      invoked.mockResolvedValueOnce(
        ok([waitingEvent({ id: 2, kind: 'session_move_waiting', detail: JSON.stringify({ to_host: 'beta' }) })]),
      );
      cancelWait(7);
      // The waiter's move started before the cancel reached it (M2).
      applyMoveProgress(ev('check', 'started', { session_id: 7, to_host: 'beta' }));
      applyMoveProgress(ev('check', 'done', { session_id: 7, to_host: 'beta' }));
      answerCancel(ok({ kind: 'wait_cancelled', session_id: 7, was_waiting: false }));
      await flush();
      const run = get(moves).get(7)!;
      expect(run.status).toBe('running');
      expect(run.waitEnded).toBeNull();
    });
  });

  // Fix wave I1(c): a waiting run this window can no longer prove is pending
  // must be dismissable, or a missed end blocks every later Transfer.
  describe('dismissMove on a waiting run', () => {
    it('is refused while the deadline is ahead and the wait is watched', async () => {
      invoked.mockResolvedValueOnce(
        ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
      );
      startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
      await flush();
      dismissMove(7);
      expect(get(moves).get(7)?.status).toBe('waiting');
    });

    it('is allowed once the deadline has passed', async () => {
      invoked.mockResolvedValueOnce(
        ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: Math.floor(Date.now() / 1000) - 5 }),
      );
      startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
      await flush();
      expect(get(moves).get(7)?.status).toBe('waiting');
      dismissMove(7);
      expect(get(moves).has(7)).toBe(false);
      // …and the watcher went with it: a late end creates no run.
      dispatchTimelineEvents([waitingEvent({ detail: JSON.stringify({ reason: 'timed_out' }) })]);
      expect(get(moves).has(7)).toBe(false);
    });

    it('is allowed for a stale run nothing is watching', () => {
      putRunForTest({
        sessionId: 7, sessionName: 's', fromHost: 'alpha', toHost: 'beta', keepSource: null,
        origin: 'local', steps: MOVE_STEPS.map((step) => ({ step, state: 'pending' as const, detail: null })),
        status: 'waiting', report: null, error: null, resolveError: null, startedAt: 1, settledAt: null,
        cleanTarget: false, forceCrossOrg: false, attempt: 1, resolving: false, awaitingStart: false,
        deadlineUnix: 2_000_000_000, waitEnded: null, waitRefusal: null,
      });
      dismissMove(7);
      expect(get(moves).has(7)).toBe(false);
    });
  });

  // Fix wave I1(d): an end missed while the event stream was down is found
  // again from the timeline when the hub link comes back, or on focus.
  describe('re-checking waiting runs', () => {
    beforeEach(() => hubConnection.set({ state: 'connected' }));

    it('settles a waiting run from its timeline when the hub link comes back', async () => {
      invoked.mockResolvedValueOnce(
        ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
      );
      startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
      await flush();
      hubConnection.set({ state: 'reconnecting', attempt: 1, retry_in_secs: 1, reason: 'x' });
      invoked.mockResolvedValueOnce(
        ok([
          waitingEvent({ id: 3, detail: JSON.stringify({ reason: 'refused', code: 'E_MOVE_MIDOP', message: 'midop' }) }),
          waitingEvent({ id: 2, kind: 'session_move_waiting', detail: JSON.stringify({ to_host: 'beta' }) }),
        ]),
      );
      hubConnection.set({ state: 'connected' });
      await flush();
      const run = get(moves).get(7)!;
      expect(run.status).toBe('failed');
      expect(run.waitEnded).toBe('refused');
      expect(run.waitRefusal).toEqual({ code: 'E_MOVE_MIDOP', message: 'midop' });
    });

    it('leaves a run waiting whose wait the timeline still shows pending', async () => {
      invoked.mockResolvedValueOnce(
        ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
      );
      startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
      await flush();
      invoked.mockResolvedValueOnce(
        ok([waitingEvent({ id: 2, kind: 'session_move_waiting', detail: JSON.stringify({ to_host: 'beta' }) })]),
      );
      await recheckWaitingRuns();
      expect(get(moves).get(7)!.status).toBe('waiting');
    });

    it('recheckWaitingRuns (the focus path) settles from a recorded end', async () => {
      invoked.mockResolvedValueOnce(
        ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
      );
      startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
      await flush();
      invoked.mockResolvedValueOnce(ok([waitingEvent({ id: 3, detail: JSON.stringify({ reason: 'hub_restarted' }) })]));
      await recheckWaitingRuns();
      expect(get(moves).get(7)!.waitEnded).toBe('hub_restarted');
    });
  });

  // Fix wave I2: a busy-again attempt inside a live wait emits check:started
  // then check:failed. The run used to become an observed run and fail, with
  // the watcher gone and Cancel with it, while the backend was still waiting.
  describe('a busy-again attempt inside a wait', () => {
    it('returns the run to waiting with its deadline, and keeps the watcher', async () => {
      invoked.mockResolvedValueOnce(
        ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
      );
      startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
      await flush();
      applyMoveProgress(ev('check', 'started', { session_id: 7, to_host: 'beta' }));
      expect(get(moves).get(7)!.status).toBe('running');
      applyMoveProgress(ev('check', 'failed', { session_id: 7, to_host: 'beta' }));
      const run = get(moves).get(7)!;
      expect(run.status).toBe('waiting');
      expect(run.deadlineUnix).toBe(2_000_000_000);
      expect(displaySteps(run).every((s) => s.state === 'pending')).toBe(true);
      expect(activeMoveFor(7)).toBe(run);
      // The watcher survived the attempt: the wait's end still settles it.
      dispatchTimelineEvents([waitingEvent({ detail: JSON.stringify({ reason: 'cancelled' }) })]);
      expect(get(moves).get(7)!.waitEnded).toBe('cancelled');
    });

    it('a genuine failure past check still fails the run', async () => {
      invoked.mockResolvedValueOnce(
        ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
      );
      startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
      await flush();
      applyMoveProgress(ev('check', 'started', { session_id: 7, to_host: 'beta' }));
      applyMoveProgress(ev('check', 'done', { session_id: 7, to_host: 'beta' }));
      applyMoveProgress(ev('transcript', 'started', { session_id: 7, to_host: 'beta' }));
      applyMoveProgress(ev('transcript', 'failed', { session_id: 7, to_host: 'beta' }));
      // The step shows failed, but the outcome is the wait's end: it may be
      // `partial`, or `refused` with its reason (review w91-1).
      expect(get(moves).get(7)!.status).toBe('running');
      expect(get(moves).get(7)!.steps[1].state).toBe('failed');
      dispatchTimelineEvents([
        waitingEvent({ detail: JSON.stringify({ reason: 'refused', code: 'E_MOVE_CARRY', message: 'm' }) }),
      ]);
      expect(get(moves).get(7)!.status).toBe('failed');
      expect(get(moves).get(7)!.waitRefusal).toEqual({ code: 'E_MOVE_CARRY', message: 'm' });
    });

    it('a refused end arriving before the check:failed event settles it, and the late event changes nothing', async () => {
      invoked.mockResolvedValueOnce(
        ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
      );
      startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
      await flush();
      applyMoveProgress(ev('check', 'started', { session_id: 7, to_host: 'beta' }));
      dispatchTimelineEvents([
        waitingEvent({ detail: JSON.stringify({ reason: 'refused', code: 'E_MOVE_MIDOP', message: 'm' }) }),
      ]);
      expect(get(moves).get(7)!.waitEnded).toBe('refused');
      applyMoveProgress(ev('check', 'failed', { session_id: 7, to_host: 'beta' }));
      expect(get(moves).get(7)!.status).toBe('failed');
      expect(get(moves).get(7)!.waitEnded).toBe('refused');
    });
  });

  // Fix wave M1 (and the Rust fix's I5a order): the stale-idle fall-through
  // emits check:started and check:failed BEFORE the call answers `waiting`,
  // and the waiter's own move may even start before the answer lands.
  describe('progress that arrives before the waiting answer', () => {
    function manual() {
      let answer!: (v: unknown) => void;
      invoked.mockImplementationOnce(() => new Promise((res) => { answer = res; }));
      return (v: unknown) => answer(v);
    }

    it('a failed check before the answer ends up waiting, with a clean step list', async () => {
      const answer = manual();
      startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
      applyMoveProgress(ev('check', 'started', { session_id: 7, to_host: 'beta' }));
      applyMoveProgress(ev('check', 'failed', { session_id: 7, to_host: 'beta' }));
      answer(ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }));
      await flush();
      const run = get(moves).get(7)!;
      expect(run.status).toBe('waiting');
      expect(run.deadlineUnix).toBe(2_000_000_000);
      expect(displaySteps(run).every((s) => s.state === 'pending')).toBe(true);
      dispatchTimelineEvents([waitingEvent({ detail: JSON.stringify({ reason: 'cancelled' }) })]);
      expect(get(moves).get(7)!.waitEnded).toBe('cancelled');
    });

    it('a real move already under way before the answer ends up running, not parked', async () => {
      const answer = manual();
      startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
      applyMoveProgress(ev('check', 'started', { session_id: 7, to_host: 'beta' }));
      applyMoveProgress(ev('check', 'done', { session_id: 7, to_host: 'beta' }));
      applyMoveProgress(ev('transcript', 'started', { session_id: 7, to_host: 'beta' }));
      answer(ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }));
      await flush();
      expect(get(moves).get(7)!.status).toBe('running');
      // …and it is settled by its events, as any followed move is.
      for (const step of MOVE_STEPS.slice(1)) {
        applyMoveProgress(ev(step, 'started', { session_id: 7, to_host: 'beta' }));
        applyMoveProgress(ev(step, 'done', { session_id: 7, to_host: 'beta' }));
      }
      expect(get(moves).get(7)!.status).toBe('done');
    });

    it('a waiting run whose attempt skipped a lost check:started still follows the move', async () => {
      invoked.mockResolvedValueOnce(
        ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
      );
      startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
      await flush();
      applyMoveProgress(ev('transcript', 'started', { session_id: 7, to_host: 'beta' }));
      expect(get(moves).get(7)!.status).toBe('running');
    });
  });

  // Fix wave M5: a second window's Transfer is refused with "already waiting
  // to move". It follows the wait the timeline records instead of failing.
  describe('a Transfer refused because the session is already waiting', () => {
    it('adopts the recorded wait', async () => {
      invoked.mockResolvedValueOnce(err('E_INVALID_STATE', 'session 7 is already waiting to move'));
      invoked.mockResolvedValueOnce(
        ok([
          waitingEvent({
            id: 2, kind: 'session_move_waiting',
            detail: JSON.stringify({ to_host: 'gamma', deadline_unix: 2_100_000_000 }),
          }),
        ]),
      );
      startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
      await flush();
      const run = get(moves).get(7)!;
      expect(run.status).toBe('waiting');
      expect(run.toHost).toBe('gamma');
      expect(run.deadlineUnix).toBe(2_100_000_000);
      dispatchTimelineEvents([waitingEvent({ detail: JSON.stringify({ reason: 'cancelled' }) })]);
      expect(get(moves).get(7)!.waitEnded).toBe('cancelled');
    });

    it('fails with the refusal when the timeline records no pending wait', async () => {
      invoked.mockResolvedValueOnce(err('E_INVALID_STATE', 'session 7 is already waiting to move'));
      invoked.mockResolvedValueOnce(ok([]));
      startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
      await flush();
      const run = get(moves).get(7)!;
      expect(run.status).toBe('failed');
      expect(run.error?.message).toContain('already waiting to move');
    });
  });

  describe('adoptWait', () => {
    it('rebuilds a waiting run from a recorded wait after a reopen', () => {
      adoptWait({ sessionId: 7, toHost: 'beta', deadlineUnix: 2_000_000_000 }, 's');
      const run = get(moves).get(7)!;
      expect(run.status).toBe('waiting');
      expect(run.toHost).toBe('beta');
      expect(run.deadlineUnix).toBe(2_000_000_000);
      expect(run.sessionName).toBe('s');
    });

    it('is a no-op when a run already exists for the session', async () => {
      invoked.mockResolvedValueOnce(
        ok({ kind: 'waiting', session_id: 7, to_host: 'beta', deadline_unix: 2_000_000_000 }),
      );
      startMove(row({ id: 7, tmux_name: 's', host_alias: 'alpha' }), 'beta', { keepSource: false });
      await flush();
      adoptWait({ sessionId: 7, toHost: 'gamma', deadlineUnix: 1 }, 'other-name');
      const run = get(moves).get(7)!;
      expect(run.toHost).toBe('beta');
      expect(run.sessionName).toBe('s');
    });
  });
});

describe('resolveMoveRun and adoptPartial', () => {
  it('finishing a partial settles the run as done', async () => {
    const session = row({ id: 7, tmux_name: 's', host_alias: 'alpha' });
    invoked.mockResolvedValueOnce(
      err('E_MOVE_PARTIAL', 'partial', { step: 'killing the source s on alpha', target_session_id: 8 }),
    );
    startMove(session, 'beta', { keepSource: false });
    await flush();
    invoked.mockResolvedValueOnce(
      ok({
        action: 'finish',
        source_session_id: 7,
        target_session_id: 8,
        from_host: 'alpha',
        to_host: 'beta',
        source_killed: true,
        target_killed: false,
        warnings: [],
      }),
    );
    resolveMoveRun(7, 'finish');
    await flush();
    expect(invoked.mock.calls.at(-1)![0]).toBe('resolve_move');
    expect(invoked.mock.calls.at(-1)![1].args).toEqual({ session_id: 8, action: 'finish' });
    expect(get(moves).get(7)!.status).toBe('done');
  });

  it('adopts a recorded partial so the sheet can act on it after a restart', () => {
    adoptPartial(
      { targetSessionId: 8, sourceSessionId: 7, fromHost: 'alpha', toHost: 'beta', step: 'killing the source s on alpha', keptSource: null },
      's',
    );
    const run = get(moves).get(7)!;
    expect(run.status).toBe('partial');
    expect(run.toHost).toBe('beta');
    expect(run.error?.details).toMatchObject({ target_session_id: 8 });
  });

  it('undoing a partial leaves the run failed and says so', async () => {
    const session = row({ id: 7, tmux_name: 's', host_alias: 'alpha' });
    invoked.mockResolvedValueOnce(
      err('E_MOVE_PARTIAL', 'partial', { step: 'killing the source s on alpha', target_session_id: 8 }),
    );
    startMove(session, 'beta', { keepSource: false });
    await flush();
    invoked.mockResolvedValueOnce(
      ok({
        action: 'undo',
        source_session_id: 7,
        target_session_id: 8,
        from_host: 'alpha',
        to_host: 'beta',
        source_killed: false,
        target_killed: true,
        warnings: [],
      }),
    );
    resolveMoveRun(7, 'undo');
    await flush();
    const run = get(moves).get(7)!;
    expect(run.status).toBe('failed');
    expect(run.error?.code).toBe(UNDONE);
    // …and that marker is frontend-only: it must not mint an `E_*` code.
    expect(UNDONE.startsWith('E_')).toBe(false);
  });

  // Fix round 1, Finding 2: the backend really can answer E_MOVE_PARTIAL
  // with `target_session_id: null` (crates/fleet-core/.../move_session/mod.rs
  // :2609, :2693). This is the guard that stops the SOURCE id ever reaching
  // `resolve_move`, so it gets its own test.
  it('refuses to resolve when the partial names no target, and toasts instead', async () => {
    const p = pending();
    startMove(source, 'turanga', { keepSource: false });
    p.reject({ code: 'E_MOVE_PARTIAL', message: 'partial', details: { step: 'x', target_session_id: null } });
    await flush();
    expect(get(moves).get(5)!.status).toBe('partial');
    const calls = invoked.mock.calls.length;
    resolveMoveRun(5, 'finish');
    await flush();
    expect(invoked.mock.calls.length).toBe(calls);
    expect(get(toasts).some((t) => t.kind === 'error')).toBe(true);
  });

  // Fix round 1, Finding 3: called on anything but a partial, `resolveMoveRun`
  // would fire `resolve_move` at a move that is not partial (e.g. `report`'s
  // target on a DONE run) and the backend would answer E_INVALID_STATE — a
  // wasted round-trip and a confusing toast. Mirrors `retryMove`'s own guard.
  it('refuses to resolve a run that is not partial', async () => {
    const p = pending();
    startMove(source, 'turanga', { keepSource: false });
    p.resolve(report());
    await flush();
    expect(get(moves).get(5)!.status).toBe('done');
    const calls = invoked.mock.calls.length;
    resolveMoveRun(5, 'finish');
    await flush();
    expect(invoked.mock.calls.length).toBe(calls);
  });
});

// Whole-branch review, findings 3, 4, 5 and 8: what the run store still got
// wrong once retry, resolve and the recorded-partial path were all in place.
describe('a run that outlives the ids it started with', () => {
  /** A local run left `partial` by a move of session 7 onto `beta`. */
  async function partialRun(over: Record<string, unknown> = {}) {
    const session = row({ id: 7, tmux_name: 's', host_alias: 'alpha' });
    invoked.mockResolvedValueOnce(
      err('E_MOVE_PARTIAL', 'partial', {
        step: 'killing the source s on alpha',
        target_session_id: 8,
        target_host: 'beta',
        target_tmux_name: 's',
        ...over,
      }),
    );
    startMove(session, 'beta', { keepSource: false });
    await flush();
    expect(get(moves).get(7)!.status).toBe('partial');
    return session;
  }

  const resolved = (action: string, over: Record<string, unknown> = {}) =>
    ok({
      action,
      source_session_id: 7,
      target_session_id: 8,
      from_host: 'alpha',
      to_host: 'beta',
      source_killed: action === 'finish',
      target_killed: action === 'undo',
      warnings: [],
      ...over,
    });

  // Finding 3: Finish settles with `report: null` and the run stays keyed to
  // a source id it just reaped, so the only row left that could render it —
  // the target — has to be able to find it through the partial's details.
  it("a finished partial's target row finds the run", async () => {
    await partialRun();
    invoked.mockResolvedValueOnce(resolved('finish'));
    resolveMoveRun(7, 'finish');
    await flush();
    expect(get(moves).get(7)!.status).toBe('done');
    const targetRow = row({ id: 8, tmux_name: 's', host_alias: 'beta' });
    expect(runForSession(get(moves), targetRow)?.sessionId).toBe(7);
    // The same id-reuse guard as the report branch: a different session that
    // inherited the id must not wear this run.
    expect(runForSession(get(moves), row({ id: 8, tmux_name: 'other', host_alias: 'beta' })))
      .toBeUndefined();
    expect(runForSession(get(moves), row({ id: 8, tmux_name: 's', host_alias: 'gamma' })))
      .toBeUndefined();
  });

  // Finding 4: after an Undo the run is `failed`, so Retry is offered — and
  // a run rebuilt from a recorded partial must not coerce an unknown
  // `keep_source` into "kill the source".
  it('a retry after an undo keeps a source the transfer was told to keep', async () => {
    adoptPartial(
      {
        targetSessionId: 8,
        sourceSessionId: 7,
        fromHost: 'alpha',
        toHost: 'beta',
        step: 'killing the source s on alpha',
        keptSource: true,
      },
      's',
    );
    expect(get(moves).get(7)!.keepSource).toBe(true);
    invoked.mockResolvedValueOnce(resolved('undo'));
    resolveMoveRun(7, 'undo');
    await flush();
    expect(get(moves).get(7)!.status).toBe('failed');
    invoked.mockResolvedValueOnce(ok({ kind: 'moved', ...report({ target_session_id: 9 }) }));
    retryMove(7);
    await flush();
    expect(invoked.mock.calls.at(-1)![1].args).toMatchObject({ keep_source: true });
  });

  // Finding 5: `startMove` reuses the map key of a stale failed run, so a
  // straggler from the attempt before it lands on the fresh step list —
  // and a stale `failed` step then settles an E_HUB_UNREACHABLE run as
  // failed, though the move is still running on the hub.
  it('a straggler from the previous attempt cannot settle a fresh start', async () => {
    const session = row({ id: 7, tmux_name: 's', host_alias: 'alpha' });
    invoked.mockResolvedValueOnce(err('E_MOVE_CARRY', 'x', { step: 'fetch' }));
    startMove(session, 'beta', { keepSource: false });
    await flush();
    expect(get(moves).get(7)!.status).toBe('failed');

    let settle!: (v: unknown) => void;
    invoked.mockReturnValueOnce(new Promise((r) => (settle = r)));
    startMove(session, 'beta', { keepSource: false });
    // The previous attempt's last event, arriving after the fresh start.
    applyMoveProgress(ev('handoff', 'failed', { session_id: 7, to_host: 'beta' }));
    expect(get(moves).get(7)!.steps.every((s) => s.state === 'pending')).toBe(true);

    // The hub never answered, so the move is most likely still running there.
    settle(err('E_HUB_UNREACHABLE', 'no answer'));
    await flush();
    const run = get(moves).get(7)!;
    expect(run.status).toBe('running');
    expect(run.origin).toBe('observed');

    // This attempt's own first event is still accepted.
    applyMoveProgress(ev('check', 'started', { session_id: 7, to_host: 'beta' }));
    expect(get(moves).get(7)!.steps[0].state).toBe('started');
  });

  // Finding 8: Finish and Undo each kill a live session. A double click must
  // not fire two of them — the second refusal would land on a run that is
  // already `done`, where no view renders it.
  it('fires one resolve_move for a double click, and allows a retry after a refusal', async () => {
    await partialRun();
    let settle!: (v: unknown) => void;
    invoked.mockReturnValueOnce(new Promise((r) => (settle = r)));
    resolveMoveRun(7, 'finish');
    resolveMoveRun(7, 'finish');
    const resolves = () => invoked.mock.calls.filter((c) => c[0] === 'resolve_move').length;
    expect(resolves()).toBe(1);

    settle(err('E_INVALID_STATE', 'the target took a turn'));
    await flush();
    expect(get(moves).get(7)!.resolveError?.code).toBe('E_INVALID_STATE');
    // The refusal released the guard: the user may try the other action.
    invoked.mockResolvedValueOnce(resolved('undo'));
    resolveMoveRun(7, 'undo');
    await flush();
    expect(resolves()).toBe(2);
    expect(get(moves).get(7)!.status).toBe('failed');
  });
});

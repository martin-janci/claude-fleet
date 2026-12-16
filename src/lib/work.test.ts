// work.ts loaders (roadmap M2.5): past work merged per key, the resume
// plan's older-hub detection, and the argument shapes of the commands.
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { get } from 'svelte/store';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
import { invoke } from '@tauri-apps/api/core';
import {
  loadPastWork,
  pastWork,
  pastWorkSummary,
  workPurgeImpact,
  workResumePlan,
  RESUME_UNSUPPORTED,
  describeEvidence,
  isAutoLink,
  workWhy,
  bumpWorkChanged,
  onWorkChangedDebounced,
  openDue,
  ownerDueChip,
  type WorkLink,
} from './work';

const link = (id: number, key: string, ended: number | null, state = 'confirmed'): WorkLink => ({
  id,
  ref_key: key,
  state,
  source: 'manual',
  created_at: 1,
  ended_at: ended,
});

beforeEach(() => {
  vi.mocked(invoke).mockReset();
  pastWork.set(new Map());
});

describe('loadPastWork', () => {
  it('merges the recent read with each live key, deduped and newest first', async () => {
    vi.mocked(invoke).mockImplementation(async (_cmd: string, a?: unknown) => {
      const key = (a as { args: { key?: string } }).args.key;
      if (key === undefined) return [link(1, 'ABC-1', 100), link(2, 'DEF-2', 300)];
      if (key === 'ABC-1') return [link(1, 'ABC-1', 100), link(3, 'ABC-1', 200), link(4, 'ABC-1', null)];
      return [];
    });
    const out = await loadPastWork(['ABC-1']);
    expect(out.get('ABC-1')!.map((l) => l.id)).toEqual([3, 1]);
    expect(out.get('DEF-2')!.map((l) => l.id)).toEqual([2]);
    expect(get(pastWork)).toBe(out);
  });

  it('an older hub refusing the empty read leaves only the per-key past', async () => {
    vi.mocked(invoke).mockImplementation(async (_cmd: string, a?: unknown) => {
      const key = (a as { args: { key?: string } }).args.key;
      if (key === undefined) throw { code: 'E_INVALID', message: 'pass exactly one' };
      return [link(7, 'ABC-1', 50)];
    });
    const out = await loadPastWork(['ABC-1']);
    expect([...out.keys()]).toEqual(['ABC-1']);
  });
});

describe('resume commands', () => {
  it('a plan without modes (an older hub) is reported as unsupported', async () => {
    vi.mocked(invoke).mockResolvedValue([link(1, 'ABC-1', 1)]);
    const r = await workResumePlan('ABC-1');
    expect(r.ok).toBe(false);
    if (!r.ok) expect(r.error.message).toBe(RESUME_UNSUPPORTED);
  });

  it('a hub without resume_plan reads as unsupported, not as its refusal (review w15-8)', async () => {
    vi.mocked(invoke).mockRejectedValueOnce({ code: 'E_INVALID', message: 'unknown work action "resume_plan"; one of tree' });
    const r = await workResumePlan('ABC-1');
    expect(r.ok).toBe(false);
    if (!r.ok) expect(r.error.message).toBe(RESUME_UNSUPPORTED);
  });

  it('sends the plan and purge arguments the commands expect', async () => {
    vi.mocked(invoke).mockResolvedValueOnce({ key: 'ABC-1', modes: [] });
    await workResumePlan('ABC-1', { linkId: 4, withBrief: true });
    expect(vi.mocked(invoke)).toHaveBeenLastCalledWith('work_resume_plan', {
      args: { key: 'ABC-1', link_id: 4, host_alias: null, with_brief: true },
    });
    vi.mocked(invoke).mockResolvedValueOnce({ keys: ['ABC-1'] });
    const r = await workPurgeImpact(3, ['h']);
    expect(vi.mocked(invoke)).toHaveBeenLastCalledWith('work_purge_impact', {
      args: { project_id: 3, host_aliases: ['h'] },
    });
    expect(r).toEqual({ ok: true, value: ['ABC-1'] });
  });

  it('summarises past work', () => {
    const now = 10 * 86400 * 1000;
    expect(pastWorkSummary([link(1, 'A-1', 8 * 86400), link(2, 'A-1', 5 * 86400)], now)).toBe(
      '2 sessions, last 2d ago',
    );
    expect(pastWorkSummary([link(1, 'A-1', null)], now)).toBe('1 session');
  });
});

// Work graph M4.6: Claude's answer to the classification nudge is a guess
// (`agent_inferred`, rule R11), explained as one.
describe('agent_inferred', () => {
  it('reads as a suggestion Claude made when asked', () => {
    expect(workWhy({ source: 'agent_inferred', state: 'suggested', rule: 'R11' })).toBe(
      'suggested by Claude when asked · rule R11',
    );
    expect(
      describeEvidence({ signal: 'agent_inferred', rule: 'R11', text: 'PAY-7', at: 0 }),
    ).toMatch(/^Claude named PAY-7 when asked at \d\d:\d\d · R11$/);
  });

  it('is a detection source, so a guess is never shown as a person\'s link', () => {
    expect(isAutoLink({ source: 'agent_inferred', state: 'suggested' })).toBe(false);
    expect(isAutoLink({ source: 'agent_inferred', state: 'confirmed' })).toBe(true);
  });
});

describe('onWorkChangedDebounced', () => {
  it('runs once after a quiet burst, never for the initial call', () => {
    vi.useFakeTimers();
    try {
      const fn = vi.fn();
      const off = onWorkChangedDebounced(fn, () => 100);
      vi.advanceTimersByTime(500);
      expect(fn).not.toHaveBeenCalled();
      bumpWorkChanged();
      vi.advanceTimersByTime(60);
      bumpWorkChanged();
      vi.advanceTimersByTime(60);
      expect(fn).not.toHaveBeenCalled();
      vi.advanceTimersByTime(50);
      expect(fn).toHaveBeenCalledTimes(1);
      bumpWorkChanged();
      off();
      vi.advanceTimersByTime(500);
      expect(fn).toHaveBeenCalledTimes(1);
    } finally {
      vi.useRealTimers();
    }
  });

  // Review w45-2: a bump that is only `prs` reaches the readers that ask for it.
  it('skips a prs-only bump unless the reader asked for it', () => {
    vi.useFakeTimers();
    try {
      const tree = vi.fn();
      const prs = vi.fn();
      const offTree = onWorkChangedDebounced(tree, () => 100);
      const offPrs = onWorkChangedDebounced(prs, () => 100, undefined, { prs: true });
      bumpWorkChanged('prs');
      vi.advanceTimersByTime(200);
      expect(tree).not.toHaveBeenCalled();
      expect(prs).toHaveBeenCalledTimes(1);
      bumpWorkChanged('prs', 'placement');
      vi.advanceTimersByTime(200);
      expect(tree).toHaveBeenCalledTimes(1);
      offTree();
      offPrs();
    } finally {
      vi.useRealTimers();
    }
  });

  it('with a max wait, a steady stream of bumps cannot hold the run back', () => {
    vi.useFakeTimers();
    try {
      const fn = vi.fn();
      const off = onWorkChangedDebounced(fn, () => 100, () => 250);
      // A bump every 50 ms: the plain debounce would never fire.
      for (let i = 0; i < 5; i++) {
        bumpWorkChanged();
        vi.advanceTimersByTime(50);
      }
      expect(fn).toHaveBeenCalledTimes(1);
      // The window restarts after a run.
      bumpWorkChanged();
      vi.advanceTimersByTime(99);
      expect(fn).toHaveBeenCalledTimes(1);
      vi.advanceTimersByTime(1);
      expect(fn).toHaveBeenCalledTimes(2);
      off();
    } finally {
      vi.useRealTimers();
    }
  });
});

describe('openDue', () => {
  // Thursday 2026-10-15, mid-afternoon local time.
  const now = new Date(2026, 9, 15, 15, 30);
  it("says the chip's words; a past date is overdue", () => {
    expect(openDue('2026-10-16', 'todo', now)).toEqual({ text: 'Tomorrow', overdue: false, chip: 'Due Tomorrow' });
    expect(openDue('2026-10-02', 'in_progress', now)).toEqual({ text: 'Oct 2', overdue: true, chip: 'Overdue · Oct 2' });
    expect(openDue('2026-10-02', null, now)?.overdue).toBe(true);
    expect(openDue(null, 'todo', now)).toBeNull();
  });
  it('a done task shows no due date, here and on the Board card', () => {
    expect(openDue('2026-10-02', 'done', now)).toBeNull();
    expect(openDue('2026-10-20', 'done', now)).toBeNull();
    expect(ownerDueChip({ assignees: ['Ana'], due_at: '2026-10-01', status_category: 'done' }, now)).toEqual({ text: 'Ana', overdue: false });
    expect(ownerDueChip({ due_at: '2026-10-01', status_category: 'done' }, now)).toBeNull();
  });
});

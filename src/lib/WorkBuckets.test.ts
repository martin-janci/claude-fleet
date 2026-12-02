// "Close sprint" (E9): a refusal is said in the close panel itself, and the
// sprint is read again so the next press is not refused the same way
// (review w26-6).
import { render, screen, fireEvent } from '@testing-library/svelte';
import { describe, it, expect, beforeEach, vi } from 'vitest';
import { tick } from 'svelte';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
import { invoke } from '@tauri-apps/api/core';
import WorkBuckets from './WorkBuckets.svelte';
import { hubStatus, STANDALONE } from './hub';

async function flush() {
  for (let i = 0; i < 12; i++) await tick();
}
const calls = (cmd: string) =>
  vi
    .mocked(invoke)
    .mock.calls.filter((c) => c[0] === cmd)
    .map((c) => (c[1] as { args: Record<string, unknown> }).args);

const sprint = (over: Record<string, unknown> = {}) => ({
  id: 4,
  kind: 'sprint',
  name: 'Sprint 24',
  state: 'active',
  created_at: 0,
  updated_at: 0,
  version: 1,
  ...over,
});
const member = (id: number, status = 'todo') => ({
  item: { id, key: `TASK-${id}`, title: `Task ${id}`, source: 'local', status_category: status },
  source: 'manual',
  added_at: 0,
});

describe('WorkBuckets: closing a sprint', () => {
  beforeEach(() => {
    hubStatus.set(STANDALONE);
    vi.mocked(invoke).mockReset();
  });

  it('a refused close says why in the panel and re-reads the sprint', async () => {
    let version = 1;
    let members = [member(1), member(2), member(3)];
    let refuse = true;
    vi.mocked(invoke).mockImplementation(async (cmd: string, raw?: unknown) => {
      const a = (raw as { args: Record<string, unknown> } | undefined)?.args ?? {};
      if (cmd === 'work_buckets') return [sprint({ version }), sprint({ id: 5, name: 'Sprint 25', state: 'planned' })];
      if (cmd === 'work_bucket') return { bucket: sprint({ version }), members };
      if (cmd === 'work_bucket_admin' && a.action === 'bucket_close') {
        if (refuse) throw { code: 'E_INVALID', message: 'item 2 is not unfinished work of this sprint' };
        return { bucket: sprint({ state: 'closed' }), ended: [], carried: a.carry, carry_to: a.carry_to };
      }
      return null;
    });
    const onclose = vi.fn();
    render(WorkBuckets, { props: { onclose, closeId: 4 } });
    await flush();
    // The person leaves task 3 behind.
    await fireEvent.click(screen.getAllByTestId('bucket-carry-item')[2]);
    // Meanwhile task 2 was finished and the sprint moved on.
    members = [member(1), member(2, 'done'), member(3)];
    version = 2;
    await fireEvent.click(screen.getByTestId('bucket-close-confirm'));
    await flush();
    expect(screen.getByTestId('bucket-close-error').textContent).toContain('not unfinished work');
    expect(onclose).not.toHaveBeenCalled();
    expect(screen.getAllByTestId('bucket-carry-item')).toHaveLength(2);
    expect((screen.getByTestId('bucket-close-confirm') as HTMLButtonElement).disabled).toBe(false);

    refuse = false;
    await fireEvent.click(screen.getByTestId('bucket-close-confirm'));
    await flush();
    // The fresh version and list, with the person's own untick kept.
    expect(calls('work_bucket_admin')[1]).toEqual({
      action: 'bucket_close',
      bucket_id: 4,
      expected_version: 2,
      carry_to: 5,
      carry: [1],
    });
    expect(onclose).toHaveBeenCalled();
  });
});

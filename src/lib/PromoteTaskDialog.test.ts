// The Promote dialog keeps what the person picked while the task page
// behind it re-reads the task (review w26-2): every re-read hands a new
// `targets` array with the same content.
import { render, screen, fireEvent } from '@testing-library/svelte';
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { tick } from 'svelte';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
import { invoke } from '@tauri-apps/api/core';
import PromoteTaskDialog from './PromoteTaskDialog.svelte';
import type { PromoteTarget } from './work_view';
import { hubStatus, STANDALONE } from './hub';

async function flush() {
  for (let i = 0; i < 10; i++) await tick();
}

const jira = (): PromoteTarget[] => [
  {
    tracker_id: 1,
    tracker: 'Jira',
    provider: 'jira',
    containers: [
      ['ABC', 'Alpha'],
      ['DEF', 'Delta'],
      ['GHI', 'Gamma'],
    ],
    container_required: true,
  },
  { tracker_id: 2, tracker: 'Asana', provider: 'asana', containers: [['9', 'Roadmap']], container_required: false },
];

describe('PromoteTaskDialog', () => {
  beforeEach(() => {
    hubStatus.set(STANDALONE);
    vi.mocked(invoke).mockReset();
    vi.mocked(invoke).mockResolvedValue(null);
  });
  afterEach(() => vi.clearAllMocks());

  it('a refresh of the targets keeps the picked project', async () => {
    const view = render(PromoteTaskDialog, { props: { itemId: 5, title: 'T', targets: jira(), onclose: vi.fn() } });
    await flush();
    const select = () => screen.getByTestId('promote-task-container') as HTMLSelectElement;
    expect(select().value).toBe('');
    await fireEvent.change(select(), { target: { value: 'DEF' } });
    await view.rerender({ targets: jira() });
    await flush();
    expect(select().value).toBe('DEF');
    expect((screen.getByTestId('promote-task-submit') as HTMLButtonElement).disabled).toBe(false);
  });

  it('a refresh keeps a typed repository', async () => {
    const gh = (): PromoteTarget[] => [{ tracker_id: 3, tracker: 'GitHub', provider: 'github', containers: [], container_required: true }];
    const view = render(PromoteTaskDialog, { props: { itemId: 5, title: 'T', targets: gh(), onclose: vi.fn() } });
    await flush();
    const input = () => screen.getByTestId('promote-task-container-text') as HTMLInputElement;
    await fireEvent.input(input(), { target: { value: 'acme/a' } });
    await view.rerender({ targets: gh() });
    await flush();
    expect(input().value).toBe('acme/a');
  });

  it('another tracker starts over', async () => {
    render(PromoteTaskDialog, { props: { itemId: 5, title: 'T', targets: jira(), onclose: vi.fn() } });
    await flush();
    await fireEvent.change(screen.getByTestId('promote-task-container'), { target: { value: 'DEF' } });
    await fireEvent.change(screen.getByTestId('promote-task-tracker'), { target: { value: '2' } });
    await flush();
    expect((screen.getByTestId('promote-task-container') as HTMLSelectElement).value).toBe('');
  });
});

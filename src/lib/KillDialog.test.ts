// Kill reads the worktree first (redesign step 1.7): a dirty tree is listed,
// file by file, and Clean up commits and pushes through the agent before it
// removes; a clean one is removed at once; Kill stays the caller's.
import { render, screen, fireEvent } from '@testing-library/svelte';
import { describe, it, expect, beforeEach, vi } from 'vitest';
import { tick } from 'svelte';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
import { invoke } from '@tauri-apps/api/core';
import KillDialog from './KillDialog.svelte';
import { cleanUpBlocked, workLine } from './kill_check';
import { hubStatus, STANDALONE } from './hub';
import { hubConnection, type HubConnection } from './hub_connection';
import { myPersonId } from './access';
import { session } from './hosts_fixture';

const flush = async () => {
  for (let i = 0; i < 8; i++) {
    await Promise.resolve();
    await tick();
  }
};
const calls = (cmd: string) => vi.mocked(invoke).mock.calls.filter((c) => c[0] === cmd);

const dirty = {
  has_worktree: true,
  worktree_path: '/w/api--fix',
  branch: 'fix-login',
  upstream: 'origin/fix-login',
  dirty_files: [
    { status: 'M', path: 'src/login.ts' },
    { status: '??', path: 'notes.md' },
  ],
  unpushed_commits: 2,
  safe_to_remove: false,
  error: null,
};
const clean = { ...dirty, dirty_files: [], unpushed_commits: 0, safe_to_remove: true };

let inspections: Record<string, unknown>;
beforeEach(() => {
  inspections = {};
  vi.mocked(invoke).mockReset();
  vi.mocked(invoke).mockImplementation(async (cmd: string, raw?: unknown) => {
    const a = (raw as { args?: { tmux_name?: string } } | undefined)?.args ?? {};
    if (cmd === 'inspect_safe_kill') return inspections[a.tmux_name ?? ''];
    if (cmd === 'safe_kill_session') return session('mac', a.tmux_name ?? '', { id: 1, safe_kill_state: 'requested' });
    if (cmd === 'discard_kill_session') return 2;
    return null;
  });
});

describe('KillDialog', () => {
  it('lists the uncommitted files and unpushed commits of a dirty tree', async () => {
    inspections['api--fix'] = dirty;
    const onkill = vi.fn();
    render(KillDialog, { targets: [session('mac', 'api--fix', { id: 1 })], onkill, oncleaned: vi.fn(), oncancel: vi.fn() });
    expect(screen.getByTestId('kill-checking')).toBeTruthy();
    await flush();
    const row = screen.getByTestId('kill-dirty-row');
    expect(row.textContent).toContain('2 uncommitted files and 2 commits not pushed');
    expect(row.textContent).toContain('src/login.ts');
    expect(row.textContent).toContain('notes.md');
    expect(calls('inspect_safe_kill')).toHaveLength(1);
    // Kill is still one click away and stays the caller's.
    await fireEvent.click(screen.getByTestId('confirm-kill'));
    expect(onkill).toHaveBeenCalledOnce();
  });

  it('Clean up asks the agent to commit and push a dirty tree, and removes a clean one at once', async () => {
    inspections['api--fix'] = dirty;
    inspections['api--done'] = clean;
    const oncleaned = vi.fn();
    const a = session('mac', 'api--fix', { id: 1 });
    const b = session('mac', 'api--done', { id: 2 });
    render(KillDialog, { targets: [a, b], mode: 'cleanup', onkill: vi.fn(), oncleaned, oncancel: vi.fn() });
    await flush();
    expect(screen.getByRole('dialog', { name: 'Clean up 2 sessions?' })).toBeTruthy();
    expect(screen.getAllByTestId('kill-dirty-row')).toHaveLength(1);
    await fireEvent.click(screen.getByTestId('kill-cleanup'));
    await flush();
    expect(calls('safe_kill_session').map((c) => (c[1] as { args: { tmux_name: string } }).args.tmux_name)).toEqual(['api--fix']);
    expect(calls('discard_kill_session')).toHaveLength(1);
    expect((calls('discard_kill_session')[0][1] as { force: boolean }).force).toBe(false);
    expect(calls('kill_session')).toHaveLength(0);
    const [removed, asked] = oncleaned.mock.calls[0];
    expect(removed.map((r: { id: number }) => r.id)).toEqual([2]);
    expect(asked.map((r: { id: number }) => r.id)).toEqual([1]);
  });

  // Review w31-6: a Clean up that failed for every session used to close
  // the dialog (and the bulk caller cleared the selection with it).
  it('stays open when Clean up failed for every session, and names what failed otherwise', async () => {
    inspections['api--done'] = clean;
    inspections['api--also'] = clean;
    const oncleaned = vi.fn();
    const a = session('mac', 'api--done', { id: 2 });
    const b = session('mac', 'api--also', { id: 3 });
    let fail: (name: string) => boolean = () => true;
    const base = vi.mocked(invoke).getMockImplementation() as unknown as (cmd: string, raw?: unknown) => Promise<unknown>;
    vi.mocked(invoke).mockImplementation(async (cmd: string, raw?: unknown): Promise<unknown> => {
      const name = (raw as { args?: { tmux_name?: string } } | undefined)?.args?.tmux_name ?? '';
      if (cmd === 'discard_kill_session' && fail(name)) throw { code: 'E_SSH', message: 'host is offline' };
      return base(cmd, raw);
    });
    render(KillDialog, { targets: [a, b], mode: 'cleanup', onkill: vi.fn(), oncleaned, oncancel: vi.fn() });
    await flush();
    await fireEvent.click(screen.getByTestId('kill-cleanup'));
    await flush();
    expect(oncleaned).not.toHaveBeenCalled();
    expect((screen.getByTestId('kill-cleanup') as HTMLButtonElement).disabled).toBe(false);
    fail = (name) => name === 'api--also';
    await fireEvent.click(screen.getByTestId('kill-cleanup'));
    await flush();
    const [removed, , failed] = oncleaned.mock.calls[0];
    expect(removed.map((r: { id: number }) => r.id)).toEqual([2]);
    expect(failed.map((r: { id: number }) => r.id)).toEqual([3]);
  });

  // Review w31-1: a target that joins an open dialog is checked too.
  it('checks a target that replaces the one the dialog opened for', async () => {
    inspections['api--fix'] = dirty;
    inspections['api--done'] = clean;
    const props = { onkill: vi.fn(), oncleaned: vi.fn(), oncancel: vi.fn() };
    const r = render(KillDialog, { targets: [session('mac', 'api--fix', { id: 1 })], ...props });
    await flush();
    await r.rerender({ targets: [session('mac', 'api--done', { id: 2 })], ...props });
    await flush();
    expect(calls('inspect_safe_kill')).toHaveLength(2);
    expect(screen.queryAllByTestId('kill-dirty-row')).toHaveLength(0);
  });

  it('says so when the tree is clean', async () => {
    inspections['api--done'] = clean;
    render(KillDialog, {
      targets: [session('mac', 'api--done', { id: 2 })],
      onkill: vi.fn(),
      oncleaned: vi.fn(),
      oncancel: vi.fn(),
    });
    await flush();
    expect(screen.getByTestId('kill-clean')).toBeTruthy();
  });

  it('a merged PR whose branch was pruned reads clean, with the PR named, and is removed directly (review w30-7)', async () => {
    inspections['api--merged'] = { ...clean, upstream: null, merged: true };
    render(KillDialog, {
      targets: [session('mac', 'api--merged', { id: 4 })],
      onkill: vi.fn(),
      oncleaned: vi.fn(),
      oncancel: vi.fn(),
    });
    await flush();
    expect(screen.getByTestId('kill-clean').textContent).toContain('its PR is merged');
    await fireEvent.click(screen.getByTestId('kill-cleanup'));
    await flush();
    expect(calls('discard_kill_session')).toHaveLength(1);
    expect(calls('safe_kill_session')).toHaveLength(0);
  });

  it('a failed read is shown, never hidden as clean', async () => {
    inspections['api--odd'] = { ...dirty, error: 'git: not a repository' };
    render(KillDialog, { targets: [session('mac', 'api--odd', { id: 3 })], onkill: vi.fn(), oncleaned: vi.fn(), oncancel: vi.fn() });
    await flush();
    expect(screen.queryByTestId('kill-clean')).toBeNull();
    expect(screen.getByTestId('kill-unknown').textContent).toContain('not a repository');
  });

  // w10-2: a session in a project's main checkout has no tracked worktree,
  // so the backend did not look. It is never shown as clean, and Clean up
  // asks the agent to commit and push rather than just killing it.
  it('a session with no tracked worktree in a project is not clean, and Clean up asks the agent', async () => {
    inspections['api'] = { ...clean, has_worktree: false, worktree_path: null, branch: null };
    const oncleaned = vi.fn();
    const row = session('mac', 'api', { id: 4, project_id: 7 });
    render(KillDialog, { targets: [row], mode: 'cleanup', onkill: vi.fn(), oncleaned, oncancel: vi.fn() });
    await flush();
    expect(screen.queryByTestId('kill-clean')).toBeNull();
    expect(screen.getByTestId('kill-unknown').textContent).toContain('no tracked worktree');
    await fireEvent.click(screen.getByTestId('kill-cleanup'));
    await flush();
    expect(calls('safe_kill_session')).toHaveLength(1);
    expect(calls('discard_kill_session')).toHaveLength(0);
  });

  // r4 w04-1: a shell would run the request as commands, and a ghost cannot
  // be typed to. With nobody to ask, the row is removed directly.
  it.each([
    ['a shell', { kind: 'shell' }],
    ['a ghost', { status: 'ghost' }],
  ])('Clean up removes %s in a main checkout directly, never through the agent', async (_name, over) => {
    inspections['api'] = { ...clean, has_worktree: false, worktree_path: null, branch: null };
    const row = session('mac', 'api', { id: 5, project_id: 7, ...over });
    render(KillDialog, { targets: [row], mode: 'cleanup', onkill: vi.fn(), oncleaned: vi.fn(), oncancel: vi.fn() });
    await flush();
    expect(screen.getByTestId('kill-unknown').textContent).toContain('no tracked worktree, not checked');
    await fireEvent.click(screen.getByTestId('kill-cleanup'));
    await flush();
    expect(calls('safe_kill_session')).toHaveLength(0);
    expect(calls('discard_kill_session')).toHaveLength(1);
  });

  // r5-03-4: `safe_kill_session` refuses a session with no agent, so the
  // desktop neither offers nor sends it.
  it('a dirty shell session is not sent to the agent\'s Safe remove', async () => {
    inspections['api--sh'] = dirty;
    const row = session('mac', 'api--sh', { id: 6, kind: 'shell' });
    render(KillDialog, { targets: [row], mode: 'cleanup', onkill: vi.fn(), oncleaned: vi.fn(), oncancel: vi.fn() });
    await flush();
    await fireEvent.click(screen.getByTestId('kill-cleanup'));
    await flush();
    expect(calls('safe_kill_session')).toHaveLength(0);
    expect(calls('discard_kill_session')).toHaveLength(0);
  });

  it('a paired desktop offers no Clean up for a shell: no agent, and no direct remove', () => {
    hubStatus.set({ ...STANDALONE, remote: true, url: 'https://hub.example' });
    hubConnection.set({ state: 'connected' } as HubConnection);
    myPersonId.set(3);
    try {
      expect(cleanUpBlocked(session('mac', 'sh', { id: 8, kind: 'shell', owner_person_id: 3 }))).toContain('no agent');
      expect(cleanUpBlocked(session('mac', 'cl', { id: 9, owner_person_id: 3 }))).toBeNull();
    } finally {
      myPersonId.set(null);
      hubStatus.set({ ...STANDALONE });
      hubConnection.set({ state: 'standalone' });
    }
  });

  it('words the summary', () => {
    expect(workLine({ state: 'dirty', files: [{ status: 'M', path: 'a' }], unpushed: 0, branch: null })).toBe('1 uncommitted file');
    expect(workLine({ state: 'dirty', files: [], unpushed: 1, branch: null })).toBe('1 commit not pushed');
    // w10-3: no upstream yet (`-1`) is said, not an empty reason.
    expect(workLine({ state: 'dirty', files: [], unpushed: -1, branch: 'fix-login' })).toBe('branch never pushed');
    // Review w30-7: a merged PR's pruned branch is not "never pushed".
    expect(workLine({ state: 'dirty', files: [{ status: 'M', path: 'a' }], unpushed: 0, branch: null, merged: true })).toBe(
      '1 uncommitted file; its PR is merged',
    );
    expect(workLine({ state: 'dirty', files: [{ status: 'M', path: 'a' }], unpushed: -1, branch: null })).toBe(
      '1 uncommitted file and branch never pushed',
    );
    expect(workLine({ state: 'clean' })).toBeNull();
  });
});

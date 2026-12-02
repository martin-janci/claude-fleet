import { describe, it, expect, vi, beforeEach } from 'vitest';
import { get } from 'svelte/store';

vi.mock('@tauri-apps/api/core', () => ({
  invoke: vi.fn(),
}));

import { invoke as mockedInvoke } from '@tauri-apps/api/core';
import { sessions, loadSessions, killSession, renameSession, restartSession, rewindConversation, repairSession, restoreHostSessions, discoverLostSessions, adoptSession, newSessionAbortable, newBgSession, dismissAgentSession, hasNoPane, isInactiveAgent, purgeProject, showBgAgents, resetTombstonesForTests, applySessionEvents } from './sessions';
import { formatCostMicros, formatTokens, sessionUsageTokens, lostReasonLabel, sessionAgent, queuePrompt } from './sessions';
import type { SessionRow } from './sessions';

beforeEach(() => {
  (mockedInvoke as ReturnType<typeof vi.fn>).mockReset();
  resetTombstonesForTests();
  sessions.set([]);
});

describe('usage formatting', () => {
  it('formats token counts compactly', () => {
    expect(formatTokens(0)).toBe('0');
    expect(formatTokens(null)).toBe('0');
    expect(formatTokens(950)).toBe('950');
    expect(formatTokens(1_234)).toBe('1.2k');
    expect(formatTokens(123_456)).toBe('123k');
    expect(formatTokens(4_560_000)).toBe('4.56M');
    expect(formatTokens(245_000_000)).toBe('245.0M');
    expect(formatTokens(2_500_000_000)).toBe('2.50B');
    // The unit follows the rounded value at every boundary.
    expect(formatTokens(9_999)).toBe('10k');
    expect(formatTokens(999_600)).toBe('1.00M');
    expect(formatTokens(9_999_999)).toBe('10.0M');
    expect(formatTokens(999_960_000)).toBe('1.00B');
  });

  it('formats estimated cost from micro-USD', () => {
    expect(formatCostMicros(0)).toBe('$0.00');
    expect(formatCostMicros(undefined)).toBe('$0.00');
    expect(formatCostMicros(5_000)).toBe('<$0.01');
    expect(formatCostMicros(1_234_567)).toBe('$1.23');
    expect(formatCostMicros(1_234_000_000)).toBe('$1,234');
  });

  it('labels lost_reason for the reasons with dedicated wording, null otherwise', () => {
    expect(lostReasonLabel('host_reboot')).toBe('host rebooted');
    expect(lostReasonLabel('tmux_server_gone')).toBe('tmux server stopped');
    expect(lostReasonLabel('process_died')).toBe('its process stopped (out of memory or killed)');
    expect(lostReasonLabel('local_disabled')).toBe('local host is off on this hub');
    expect(lostReasonLabel('missing')).toBeNull();
    expect(lostReasonLabel(null)).toBeNull();
    expect(lostReasonLabel(undefined)).toBeNull();
  });

  it('sums every token counter and treats missing fields as zero', () => {
    expect(sessionUsageTokens({ usage_input_tokens: 1, usage_output_tokens: 2, usage_cache_write_tokens: 3, usage_cache_read_tokens: 4 })).toBe(10);
    expect(sessionUsageTokens({})).toBe(0);
  });
});

const base: SessionRow = { id: 1, tmux_name: 'dev-foo', host_alias: 'local', project_id: null, worktree_id: null, created_at: 1, last_activity_at: 2, status: 'running', notes: null, account_uuid: null, kind: 'work', reviews_session_id: null, worktree_key: null, lost_at: null, claude_session_id: null, claude_status: null, effort_level: null, pr_url: null, current_activity: null, friendly_name: null, safe_kill_state: null, safe_kill_nonce: null, safe_kill_detail: null, safe_kill_requested_at: null, context_pct: null, stuck_kind: null, idle_since: null, stuck_since: null, last_playbook_at: null, last_prompt: null, started_at: null, last_turn_at: null, ci_status: null, turn_seq: 0, last_stop_at: null, parent_session_id: null, tags: [], model: null, context_tokens: null, context_window: null, context_source: null, context_at: null, context_stale: false, tmux_pane_id: null, pending_input: null };

const sample = [base];

describe('sessions store', () => {
  it('loadSessions populates on Ok', async () => {
    (mockedInvoke as ReturnType<typeof vi.fn>).mockResolvedValueOnce(sample);
    const r = await loadSessions();
    expect(r.ok).toBe(true);
    expect(get(sessions)).toHaveLength(1);
  });

  it('killSession returns Ok with deleted id and removes from store', async () => {
    sessions.set(sample);
    (mockedInvoke as ReturnType<typeof vi.fn>).mockResolvedValueOnce(1); // kill_session returns id
    const r = await killSession('local', 'dev-foo');
    expect(r.ok).toBe(true);
    if (r.ok) expect(r.value).toBe(1);
    expect(get(sessions)).toHaveLength(0);
  });

  it('killSession whose kill landed but whose reconcile failed is a kill', async () => {
    sessions.set(sample);
    (mockedInvoke as ReturnType<typeof vi.fn>).mockRejectedValueOnce({
      code: 'E_SSH',
      message: 'reconcile failed',
      details: { kill_landed: true },
    });
    const r = await killSession('local', 'dev-foo');
    expect(r.ok).toBe(true);
    if (r.ok) expect(r.value).toBe(1);
    expect(get(sessions)).toHaveLength(0);
  });

  it('killSession that did not land stays a failure and keeps the row', async () => {
    sessions.set(sample);
    (mockedInvoke as ReturnType<typeof vi.fn>).mockRejectedValueOnce({ code: 'E_SSH', message: 'no route' });
    const r = await killSession('local', 'dev-foo');
    expect(r.ok).toBe(false);
    expect(get(sessions)).toHaveLength(1);
  });

  it('renameSession passes old/new and merges into store', async () => {
    const renamed = { ...sample[0], tmux_name: 'dev-bar' };
    sessions.set(sample);
    (mockedInvoke as ReturnType<typeof vi.fn>).mockResolvedValueOnce(renamed); // rename_session
    const r = await renameSession('local', 'dev-foo', 'dev-bar');
    expect(r.ok).toBe(true);
    expect((mockedInvoke as ReturnType<typeof vi.fn>).mock.calls[0]).toEqual([
      'rename_session',
      { args: { host_alias: 'local', old_name: 'dev-foo', new_name: 'dev-bar' } },
    ]);
    expect(get(sessions)[0].tmux_name).toBe('dev-bar');
  });

  it('restartSession returns Ok and merges into store', async () => {
    (mockedInvoke as ReturnType<typeof vi.fn>).mockResolvedValueOnce(sample[0]); // restart_session
    const r = await restartSession('local', 'dev-foo');
    expect(r.ok).toBe(true);
    expect((mockedInvoke as ReturnType<typeof vi.fn>).mock.calls[0]).toEqual([
      'restart_session',
      { args: { host_alias: 'local', name: 'dev-foo' } },
    ]);
  });

  it('rewindConversation invokes the command with snake_case args and accepts the row', async () => {
    (mockedInvoke as ReturnType<typeof vi.fn>).mockResolvedValueOnce(sample[0]);
    const r = await rewindConversation(7, 'fork', 'aaaaaaaa-0000-0000-0000-000000000002');
    expect(r.ok).toBe(true);
    expect(mockedInvoke).toHaveBeenCalledWith('rewind_conversation', {
      args: {
        session_id: 7,
        mode: 'fork',
        anchor_uuid: 'aaaaaaaa-0000-0000-0000-000000000002',
        new_worktree: null,
      },
    });
  });

  it('rewindConversation passes a null anchor through as null', async () => {
    // Forking the newest turn has no later prompt, and null means "keep it all".
    (mockedInvoke as ReturnType<typeof vi.fn>).mockResolvedValueOnce(sample[0]);
    await rewindConversation(7, 'fork', null);
    const args = (mockedInvoke as ReturnType<typeof vi.fn>).mock.calls.at(-1)![1].args;
    expect(args.anchor_uuid).toBeNull();
  });

  it('repairSession passes the session id and returns the report untouched', async () => {
    sessions.set(sample);
    const report = {
      session_id: 1, host_alias: 'local', tmux_name: 'dev-foo', project_root: '/repo', cwd: '/repo/.worktrees/x',
      healthy: false, actions: ['git worktree prune', 'git worktree add /repo/.worktrees/x x'],
      warnings: [], branch_source: 'branch_local', tmux: 'respawned', tmux_alive: true,
      tmux_cwd_stale: false, worktree_row_updated: false, sibling_session_ids: [],
    };
    (mockedInvoke as ReturnType<typeof vi.fn>).mockResolvedValueOnce(report); // repair_session
    const r = await repairSession(1);
    expect(r.ok).toBe(true);
    if (r.ok) expect(r.value).toEqual(report);
    expect((mockedInvoke as ReturnType<typeof vi.fn>).mock.calls[0]).toEqual([
      'repair_session',
      { args: { session_id: 1, explicit: false } },
    ]);
    // Row events carry any store change; the wrapper itself merges nothing.
    expect(get(sessions)).toEqual(sample);
  });

  it('repairSession surfaces the backend E_* code on failure', async () => {
    (mockedInvoke as ReturnType<typeof vi.fn>).mockRejectedValueOnce({
      code: 'E_REPO_MISSING',
      message: 'project repository is missing',
    });
    const r = await repairSession(1);
    expect(r.ok).toBe(false);
    if (!r.ok) expect(r.error.code).toBe('E_REPO_MISSING');
  });

  it('repairSession defaults to the automatic check; explicit must be asked for', async () => {
    (mockedInvoke as ReturnType<typeof vi.fn>).mockResolvedValue(null);
    await repairSession(3, { explicit: true });
    await repairSession(4, {});
    expect((mockedInvoke as ReturnType<typeof vi.fn>).mock.calls).toEqual([
      ['repair_session', { args: { session_id: 3, explicit: true } }],
      ['repair_session', { args: { session_id: 4, explicit: false } }],
    ]);
  });

  it('restoreHostSessions passes host_alias/dry_run/session_ids and returns the report untouched', async () => {
    sessions.set(sample);
    const report = {
      host_alias: 'mefistos',
      dry_run: true,
      plan: [
        {
          session_id: 1,
          tmux_name: 'dev-foo',
          cwd: '/repo',
          claude_session_id: 'uuid-1',
          friendly_name: null,
          action: 'restore',
          reason: null,
        },
      ],
      results: [],
    };
    (mockedInvoke as ReturnType<typeof vi.fn>).mockResolvedValueOnce(report); // restore_host_sessions
    const r = await restoreHostSessions('mefistos', { dryRun: true, sessionIds: [1, 2] });
    expect(r.ok).toBe(true);
    if (r.ok) expect(r.value).toEqual(report);
    expect((mockedInvoke as ReturnType<typeof vi.fn>).mock.calls[0]).toEqual([
      'restore_host_sessions',
      { args: { host_alias: 'mefistos', dry_run: true, session_ids: [1, 2] } },
    ]);
    // Row events carry any store change; the wrapper itself merges nothing.
    expect(get(sessions)).toEqual(sample);
  });

  it('restoreHostSessions defaults dry_run to false and omitted session_ids to null', async () => {
    (mockedInvoke as ReturnType<typeof vi.fn>).mockResolvedValue({
      host_alias: 'mefistos',
      dry_run: false,
      plan: [],
      results: [],
    });
    await restoreHostSessions('mefistos');
    expect((mockedInvoke as ReturnType<typeof vi.fn>).mock.calls[0]).toEqual([
      'restore_host_sessions',
      { args: { host_alias: 'mefistos', dry_run: false, session_ids: null } },
    ]);
  });

  it('discoverLostSessions passes host_alias/limit and returns the candidates untouched', async () => {
    const candidates = [
      {
        cwd: '/repo',
        git_branch: 'feat',
        claude_session_id: 'uuid-1',
        transcript_mtime: 1000,
        derived_tmux_name: 'dev-o-r--feat',
        project_id: 1,
        worktree_id: 2,
        existing_session_id: null,
        rank_hint: 'before_boot',
        resumable: true,
      },
    ];
    (mockedInvoke as ReturnType<typeof vi.fn>).mockResolvedValueOnce(candidates); // discover_lost_sessions
    const r = await discoverLostSessions('mefistos', 100);
    expect(r.ok).toBe(true);
    if (r.ok) expect(r.value).toEqual(candidates);
    expect((mockedInvoke as ReturnType<typeof vi.fn>).mock.calls[0]).toEqual([
      'discover_lost_sessions',
      { args: { host_alias: 'mefistos', limit: 100 } },
    ]);
  });

  it('adoptSession sends the id and puts the adopted row in the list', async () => {
    const adopted = { ...base, id: 9, tmux_name: 'scratch', started_at: 100 };
    (mockedInvoke as ReturnType<typeof vi.fn>).mockResolvedValueOnce(adopted); // adopt_session
    const r = await adoptSession(9);
    expect(r.ok).toBe(true);
    expect((mockedInvoke as ReturnType<typeof vi.fn>).mock.calls[0]).toEqual([
      'adopt_session',
      { args: { session_id: 9 } },
    ]);
    expect(get(sessions).find((s) => s.id === 9)?.started_at).toBe(100);
  });

  it('discoverLostSessions defaults omitted limit to null', async () => {
    (mockedInvoke as ReturnType<typeof vi.fn>).mockResolvedValue([]);
    await discoverLostSessions('mefistos');
    expect((mockedInvoke as ReturnType<typeof vi.fn>).mock.calls[0]).toEqual([
      'discover_lost_sessions',
      { args: { host_alias: 'mefistos', limit: null } },
    ]);
  });

  it('newSessionAbortable fires cancel_command on abort', async () => {
    let resolveInvoke: (v: unknown) => void = () => {};
    (mockedInvoke as ReturnType<typeof vi.fn>).mockImplementation((cmd: string) => {
      if (cmd === 'cancel_command') return Promise.resolve(null);
      return new Promise((res) => {
        resolveInvoke = res;
      });
    });
    const ac = new AbortController();
    const p = newSessionAbortable(
      { host_alias: 'local', project_id: 1, worktree_id: null, name: 'dev-test' },
      ac.signal,
    );
    ac.abort();
    await new Promise((r) => setTimeout(r, 0));
    const sawCancel = (mockedInvoke as ReturnType<typeof vi.fn>).mock.calls.some(
      (c) => c[0] === 'cancel_command',
    );
    expect(sawCancel).toBe(true);
    resolveInvoke(null);
    await p;
  });

  it('newSessionAbortable returns E_CANCELLED if signal already aborted', async () => {
    const ac = new AbortController();
    ac.abort();
    const r = await newSessionAbortable(
      { host_alias: 'local', project_id: 1, worktree_id: null, name: 'dev-test' },
      ac.signal,
    );
    expect(r.ok).toBe(false);
    if (!r.ok) expect(r.error.code).toBe('E_CANCELLED');
  });
});

describe('newBgSession', () => {
  it('calls new_bg_session with correct args and returns result', async () => {
    const payload = { claude_session_id: 'abc-123' };
    (mockedInvoke as ReturnType<typeof vi.fn>).mockResolvedValueOnce(payload);
    const r = await newBgSession('local', 'my-session', 'Do the thing');
    expect(r.ok).toBe(true);
    if (r.ok) expect(r.value).toEqual(payload);
    expect((mockedInvoke as ReturnType<typeof vi.fn>).mock.calls[0]).toEqual([
      'new_bg_session',
      {
        args: {
          host_alias: 'local',
          name: 'my-session',
          prompt: 'Do the thing',
          requester_session_id: null,
        },
      },
    ]);
  });
});

describe('hasNoPane', () => {
  it('is true for bg and external, false for anything else', () => {
    expect(hasNoPane({ kind: 'bg' })).toBe(true);
    expect(hasNoPane({ kind: 'external' })).toBe(true);
    expect(hasNoPane({ kind: 'work' })).toBe(false);
    expect(hasNoPane({ kind: 'review' })).toBe(false);
    expect(hasNoPane({ kind: 'shell' })).toBe(false);
  });
});

describe('isInactiveAgent', () => {
  it('is true only for a bg row with claude_status stopped', () => {
    expect(isInactiveAgent({ kind: 'bg', claude_status: 'stopped' })).toBe(true);
    expect(isInactiveAgent({ kind: 'bg', claude_status: 'working' })).toBe(false);
    expect(isInactiveAgent({ kind: 'bg', claude_status: null })).toBe(false);
    expect(isInactiveAgent({ kind: 'external', claude_status: 'stopped' })).toBe(false);
    expect(isInactiveAgent({ kind: 'work', claude_status: 'stopped' })).toBe(false);
  });
});

describe('dismissAgentSession', () => {
  it('calls dismiss_agent_session with the session id and returns null', async () => {
    (mockedInvoke as ReturnType<typeof vi.fn>).mockResolvedValueOnce(null);
    const r = await dismissAgentSession(7);
    expect(r.ok).toBe(true);
    expect((mockedInvoke as ReturnType<typeof vi.fn>).mock.calls[0]).toEqual([
      'dismiss_agent_session',
      { args: { session_id: 7 } },
    ]);
  });
});

describe('purgeProject', () => {
  it('calls purge_project with correct args and returns the report', async () => {
    const report = {
      host_alias: 'box',
      logical_path: '/home/user/my-project',
      physical_path: '/mnt/user/my-project',
      purged: ['/mnt/user/my-project'],
      not_found: ['/home/user/my-project'],
    };
    (mockedInvoke as ReturnType<typeof vi.fn>).mockResolvedValueOnce([report]);
    const r = await purgeProject(['box', 'local'], '/home/user/my-project', 42);
    expect(r.ok).toBe(true);
    if (r.ok) expect(r.value).toEqual([report]);
    expect((mockedInvoke as ReturnType<typeof vi.fn>).mock.calls[0]).toEqual([
      'purge_project',
      {
        args: {
          host_aliases: ['box', 'local'],
          project_path: '/home/user/my-project',
          project_id: 42,
        },
      },
    ]);
  });
});

describe('showBgAgents', () => {
  it('defaults to true and persists changes to localStorage', () => {
    localStorage.clear();
    expect(get(showBgAgents)).toBe(true);
    showBgAgents.set(false);
    expect(localStorage.getItem('cf:pref:show-bg-agents')).toBe('false');
  });
});

describe('optimistic merge guard', () => {
  it('drops a payload whose row_version is older than the row it holds', () => {
    sessions.set([{ ...base, id: 1, friendly_name: 'newer', row_version: 5 }]);
    applySessionEvents([
      { type: 'updated', row: { ...base, id: 1, friendly_name: 'older', row_version: 4 } },
    ]);
    expect(get(sessions)[0].friendly_name).toBe('newer');
  });

  it('applies a payload with an equal or newer row_version, and one without any', () => {
    sessions.set([{ ...base, id: 1, friendly_name: 'v5', row_version: 5 }]);
    applySessionEvents([
      { type: 'updated', row: { ...base, id: 1, friendly_name: 'v5b', row_version: 5 } },
    ]);
    expect(get(sessions)[0].friendly_name).toBe('v5b');
    applySessionEvents([
      { type: 'updated', row: { ...base, id: 1, friendly_name: 'v6', row_version: 6 } },
    ]);
    expect(get(sessions)[0].friendly_name).toBe('v6');
    // A row built client-side (no row_version) is never rejected for lacking one.
    sessions.set([{ ...base, id: 2, friendly_name: 'x' }]);
    applySessionEvents([
      { type: 'updated', row: { ...base, id: 2, friendly_name: 'y', row_version: 1 } },
    ]);
    expect(get(sessions)[0].friendly_name).toBe('y');
  });

  it('loadSessions keeps an event applied while the list was in flight', async () => {
    (mockedInvoke as ReturnType<typeof vi.fn>).mockImplementation(async (cmd: string) => {
      if (cmd === 'list_sessions') {
        // The list was built before the event: an older row_version.
        return [{ ...base, id: 1, friendly_name: 'from-list', row_version: 3 }];
      }
      return null;
    });
    const p = loadSessions();
    applySessionEvents([
      { type: 'updated', row: { ...base, id: 1, friendly_name: 'from-event', row_version: 4 } },
    ]);
    await p;
    expect(get(sessions).find((s) => s.id === 1)?.friendly_name).toBe('from-event');
  });

  it('loadSessions drops rows the list no longer has', async () => {
    sessions.set([{ ...base, id: 1 }, { ...base, id: 2, tmux_name: 'gone' }]);
    (mockedInvoke as ReturnType<typeof vi.fn>).mockImplementation(async (cmd: string) =>
      cmd === 'list_sessions' ? [{ ...base, id: 1, row_version: 1 }] : null,
    );
    await loadSessions();
    expect(get(sessions).map((s) => s.id)).toEqual([1]);
  });

  it("loadSessions adopts the list's order", async () => {
    sessions.set([{ ...base, id: 1, row_version: 1 }, { ...base, id: 2, row_version: 1 }]);
    (mockedInvoke as ReturnType<typeof vi.fn>).mockImplementation(async (cmd: string) =>
      cmd === 'list_sessions'
        ? [{ ...base, id: 2, row_version: 2 }, { ...base, id: 1, row_version: 2 }]
        : null,
    );
    await loadSessions();
    expect(get(sessions).map((s) => s.id)).toEqual([2, 1]);
  });

  // r06 D2: the list was read before the row existed, and its
  // `session:created` landed while the call was in flight.
  it('loadSessions keeps a row created by an event while the list was in flight', async () => {
    sessions.set([{ ...base, id: 1, row_version: 1 }]);
    let answer!: (rows: SessionRow[]) => void;
    (mockedInvoke as ReturnType<typeof vi.fn>).mockImplementation((cmd: string) =>
      cmd === 'list_sessions' ? new Promise<SessionRow[]>((res) => (answer = res)) : Promise.resolve(null),
    );
    const p = loadSessions();
    applySessionEvents([{ type: 'created', row: { ...base, id: 7, tmux_name: 'new', row_version: 1 } }]);
    answer([{ ...base, id: 1, row_version: 1 }]);
    await p;
    // Kept after the listed rows (`applyList`); the next list places it.
    expect(get(sessions).map((s) => s.id)).toEqual([1, 7]);
  });

  it('loadSessions still drops a row an event touched only before the call began', async () => {
    applySessionEvents([{ type: 'created', row: { ...base, id: 7, tmux_name: 'old', row_version: 1 } }]);
    let answer!: (rows: SessionRow[]) => void;
    (mockedInvoke as ReturnType<typeof vi.fn>).mockImplementation((cmd: string) =>
      cmd === 'list_sessions' ? new Promise<SessionRow[]>((res) => (answer = res)) : Promise.resolve(null),
    );
    const p = loadSessions();
    answer([{ ...base, id: 1, row_version: 1 }]);
    await p;
    expect(get(sessions).map((s) => s.id)).toEqual([1]);
  });
});

// r06 D3: `sessions.id` is INTEGER PRIMARY KEY without AUTOINCREMENT, so the
// next insert can reuse a just-killed highest id.
describe('a reused session id', () => {
  const killed = { ...base, id: 9, tmux_name: 'old', created_at: 100, row_version: 4 };
  const reborn = { ...base, id: 9, tmux_name: 'fresh', created_at: 200, row_version: 1 };

  it('a session:created for a different row passes the killed id tombstone', () => {
    sessions.set([killed]);
    applySessionEvents([{ type: 'killed', id: 9 }]);
    applySessionEvents([{ type: 'created', row: reborn }]);
    expect(get(sessions).map((s) => s.tmux_name)).toEqual(['fresh']);
  });

  it('...and loadSessions then lists it', async () => {
    sessions.set([killed]);
    applySessionEvents([{ type: 'killed', id: 9 }, { type: 'created', row: reborn }]);
    (mockedInvoke as ReturnType<typeof vi.fn>).mockImplementation(async (cmd: string) =>
      cmd === 'list_sessions' ? [reborn] : null,
    );
    await loadSessions();
    expect(get(sessions).map((s) => s.tmux_name)).toEqual(['fresh']);
  });

  it('a missed kill (resync after a long sleep) does not hide the new row behind the dead one', async () => {
    // The kill and the reuse both happened while this client was away: it
    // still holds the dead row at version 4; the new one starts at 1.
    sessions.set([killed]);
    applySessionEvents([{ type: 'updated', row: reborn }]);
    expect(get(sessions).map((s) => s.tmux_name)).toEqual(['fresh']);
    sessions.set([killed]);
    (mockedInvoke as ReturnType<typeof vi.fn>).mockImplementation(async (cmd: string) =>
      cmd === 'list_sessions' ? [reborn] : null,
    );
    await loadSessions();
    expect(get(sessions).map((s) => s.tmux_name)).toEqual(['fresh']);
  });

  it('a late updated or created for the killed row itself is still dropped', () => {
    sessions.set([killed]);
    applySessionEvents([{ type: 'killed', id: 9 }]);
    applySessionEvents([
      { type: 'updated', row: { ...killed, row_version: 5 } },
      { type: 'created', row: killed },
    ]);
    expect(get(sessions)).toEqual([]);
  });

  it('review r06: a command row for the killed row that resolves after the kill does not resurrect it', async () => {
    sessions.set([killed]);
    let answer!: (r: SessionRow) => void;
    (mockedInvoke as ReturnType<typeof vi.fn>).mockImplementation((cmd: string) =>
      cmd === 'rename_session' ? new Promise<SessionRow>((res) => (answer = res)) : Promise.resolve(null),
    );
    const p = renameSession(killed.host_alias, 'old', 'late');
    applySessionEvents([{ type: 'killed', id: 9 }]);
    answer({ ...killed, tmux_name: killed.tmux_name, row_version: 5 });
    await p;
    expect(get(sessions)).toEqual([]);
  });

  it('...but a command row for a new session reusing the id is shown', async () => {
    sessions.set([killed]);
    applySessionEvents([{ type: 'killed', id: 9 }]);
    (mockedInvoke as ReturnType<typeof vi.fn>).mockImplementation(async (cmd: string) =>
      cmd === 'rename_session' ? reborn : null,
    );
    await renameSession(reborn.host_alias, 'x', 'fresh');
    expect(get(sessions).map((s) => s.tmux_name)).toEqual(['fresh']);
  });
});

describe('sessionAgent', () => {
  it('reads the row, and an older hub\'s missing field from the kind', () => {
    expect(sessionAgent({ agent: 'codex', kind: 'work' })).toBe('codex');
    expect(sessionAgent({ agent: 'shell', kind: 'shell' })).toBe('shell');
    expect(sessionAgent({ kind: 'work' })).toBe('claude');
    expect(sessionAgent({ kind: 'bg' })).toBe('claude');
    expect(sessionAgent({ kind: 'shell' })).toBe('shell');
    // An older hub's shell row, after the Rust row's serde default.
    expect(sessionAgent({ agent: 'claude', kind: 'shell' })).toBe('shell');
  });
});

describe('queuePrompt (Send later, M15 G1.8)', () => {
  const sent = () => (mockedInvoke as ReturnType<typeof vi.fn>).mock.calls.map((c) => [c[0], (c[1] as { args: unknown }).args]);

  it('sends only the plain call when no time is chosen', async () => {
    (mockedInvoke as ReturnType<typeof vi.fn>).mockResolvedValueOnce({ session_id: 4, delivered: true });
    const r = await queuePrompt(4, 'status?');
    expect(r.ok).toBe(true);
    expect(sent()).toEqual([['queue_prompt', { session_id: 4, prompt: 'status?', client_msg_id: expect.any(String) }]]);
  });

  it('carries the time, the limit wait and skip-if-archived when chosen', async () => {
    (mockedInvoke as ReturnType<typeof vi.fn>).mockResolvedValueOnce({ session_id: 4, delivered: false, queued_id: 2 });
    await queuePrompt(4, 'rebase', { notBefore: 1_800_003_600.7, untilLimitReset: true, skipIfArchived: true });
    expect(sent()).toEqual([
      [
        'queue_prompt',
        {
          session_id: 4,
          prompt: 'rebase',
          not_before: 1_800_003_600,
          until_limit_reset: true,
          skip_if_archived: true,
          client_msg_id: expect.any(String),
        },
      ],
    ]);
  });

  // r4 w01-4 / w09-3: the hub dedupes on `client_msg_id`, so a retry after a
  // lost answer must carry the id of the first attempt.
  it('a retry after a failure carries the same client_msg_id; a repeat after success a new one', async () => {
    const mock = mockedInvoke as ReturnType<typeof vi.fn>;
    const idOf = (n: number) => (mock.mock.calls[n][1] as { args: { client_msg_id: string } }).args.client_msg_id;
    mock.mockRejectedValueOnce({ code: 'E_HUB_UNREACHABLE', message: 'cut' });
    mock.mockResolvedValueOnce({ session_id: 4, delivered: true });
    mock.mockResolvedValueOnce({ session_id: 4, delivered: true });
    const base = mock.mock.calls.length;
    expect((await queuePrompt(4, 'ship it')).ok).toBe(false);
    expect((await queuePrompt(4, 'ship it')).ok).toBe(true);
    expect((await queuePrompt(4, 'ship it')).ok).toBe(true);
    expect(idOf(base)).toBe(idOf(base + 1));
    expect(idOf(base + 2)).not.toBe(idOf(base));
  });

  // Review w01-1: a caller that holds the id (Send later) repeats its own.
  it('carries the id its caller holds, whatever the timing', async () => {
    const mock = mockedInvoke as ReturnType<typeof vi.fn>;
    const argsOf = (n: number) => (mock.mock.calls[n][1] as { args: Record<string, unknown> }).args;
    mock.mockRejectedValueOnce({ code: 'E_HUB_UNREACHABLE', message: 'cut' });
    mock.mockResolvedValueOnce({ session_id: 4, delivered: false, queued_id: 9 });
    const base = mock.mock.calls.length;
    expect((await queuePrompt(4, 'later', { notBefore: 1_800_003_600 }, { clientMsgId: 'held-1' })).ok).toBe(false);
    expect((await queuePrompt(4, 'later', { notBefore: 1_800_003_600 }, { clientMsgId: 'held-1' })).ok).toBe(true);
    expect(argsOf(base)).toEqual({ session_id: 4, prompt: 'later', not_before: 1_800_003_600, client_msg_id: 'held-1' });
    expect(argsOf(base + 1)).toEqual(argsOf(base));
  });
});

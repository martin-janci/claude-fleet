// A task in Details (work graph M14): where its org and group come from,
// every session with its why, Continue / Start new, and the edits — the
// placement (with its conflict), the org move behind its impact preview, and
// a rule saved only after a preview.
import { render, screen, fireEvent, within } from '@testing-library/svelte';
import { describe, it, expect, beforeEach, vi } from 'vitest';
import { tick } from 'svelte';
import { get } from 'svelte/store';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('./open_external', () => ({ openExternal: vi.fn(async () => true) }));
vi.mock('./clipboard', async (orig) => ({ ...(await orig<typeof import('./clipboard')>()), copyText: vi.fn(async () => true) }));
import { invoke } from '@tauri-apps/api/core';
import { copyText } from './clipboard';
import { openExternal } from './open_external';
import WorkTaskDetail from './WorkTaskDetail.svelte';
import { expectAccessible } from './a11y_check';
import { expectOnePrimary } from './action_hierarchy_check';
import { sessions } from './sessions';
import { selectedSession, clearSelection } from './selection';
import { session } from './hosts_fixture';
import { link, task } from './work_view_fixture';
import {
  knownWorkFacets,
  noteWorkChanged,
  selectedTaskId,
  sidebarView,
  workTreeMeta,
  workViewFilters,
  type OrgImpact,
  type TaskDetail,
} from './work_view';
import { fleetSettings, SETTING_DEFAULTS } from './fleet_settings';
import { holdTaskBrief, taskBriefDrafts } from './start_preview';

const trackerTask: TaskDetail = {
  task: task({
    sessions: [
      link({ link_id: 42, session_id: 7, primary: true, evidence: [{ signal: 'branch', rule: 'R3', text: 'abc-12-login', at: 1790000000 }] }),
      link({ link_id: 45, session_id: 9, name: 'web', state: 'suggested', primary: false, why: 'mentioned ABC-12 in a prompt · R6' }),
      link({ link_id: 40, session_id: null, name: 'old-1', state: 'ended', primary: false, ended_at: 1789990000 }),
      link({ link_id: 41, session_id: null, name: 'old-2', state: 'ended', primary: false, ended_at: 1789995000 }),
    ],
  }),
  aliases: [],
  description: 'Steps: <script>alert(1)</script> log in',
  last_outcome: { at: 1789995000, name: 'old-2', host: 'mefistos', branch: 'abc-12-login', pr_url: null, summary: 'Fixed the token refresh.' },
  placement: null,
  rules: [],
};

const localTask: TaskDetail = {
  task: task({
    task_id: 'item:77',
    item_id: 77,
    key: null,
    title: 'Clean up the CI cache',
    url: null,
    kind: 'local',
    tracker_id: null,
    tracker_name: null,
    provider: null,
    tracker_state: null,
    org_id: null,
    org_source: 'sessions',
    org_fenced: false,
    group: { id: 'repo:acme/api', label: 'acme/api', source: 'repo' },
    placement_version: 0,
    sessions: [link({ link_id: 5, session_id: 9, name: 'api', host: 'h-a' })],
  }),
  rules: [],
};

const impact = (token: string, over: Partial<OrgImpact> = {}): OrgImpact => ({
  task_id: 'item:77',
  from_org: null,
  to_org: 2,
  allowed: true,
  reason: null,
  links: [{ link_id: 5, session_id: 9, name: 'api', host: 'h-a', state: 'active', session_org: 1, becomes_cross_org: true }],
  hosts_losing: ['h-b'],
  hosts_gaining: ['h-c'],
  bound_clients_losing: 1,
  bound_clients_gaining: 0,
  journal_entries: 4,
  summaries: 1,
  impact_token: token,
  ...over,
});

type Handler = (args: Record<string, unknown>) => unknown;
let handlers: Record<string, Handler>;

function calls(cmd: string) {
  return vi
    .mocked(invoke)
    .mock.calls.filter((c) => c[0] === cmd)
    .map((c) => (c[1] as { args: Record<string, unknown> }).args);
}

async function flush() {
  for (let i = 0; i < 10; i++) await tick();
}

/** The task page's action bar: one WorkButton (redesign 6.6). */
const bar = () => document.querySelector('.wb--bar') as HTMLElement;
async function fromMenu(testid: string) {
  await fireEvent.click(within(bar()).getByTestId('work-button-menu'));
  await flush();
  await fireEvent.click(within(bar()).getAllByTestId(testid)[0]);
  await flush();
}

describe('WorkTaskDetail', () => {
  beforeEach(() => {
    vi.mocked(invoke).mockReset();
    clearSelection();
    selectedTaskId.set(null);
    sessions.set([session('mefistos', 'api', { id: 7 }), session('mefistos', 'web', { id: 9 })]);
    workTreeMeta.set({
      orgs: [
        { id: 1, name: 'Acme', color: null },
        { id: 2, name: 'Globex', color: null },
      ],
      trackers: [{ id: 1, name: 'Jira (acme)', provider: 'jira', state: 'ok', org_id: 1 }],
      groups: [
        { org_id: 1, group: { id: 'label:Payments', label: 'Payments', source: 'rule', rule_id: 3 }, count: 3 },
        { org_id: 1, group: { id: 'label:Infra', label: 'Infra', source: 'manual' }, count: 1 },
      ],
    });
    handlers = {
      work_task: (a) => (a.task_id === 'item:77' ? localTask : trackerTask),
      work_rules: () => [],
    };
    vi.mocked(invoke).mockImplementation(async (cmd: string, raw?: unknown) => {
      const h = handlers[cmd];
      return h ? h((raw as { args: Record<string, unknown> } | undefined)?.args ?? {}) : null;
    });
  });

  it('a local task offers Edit, which opens the edit dialog; a ticket does not', async () => {
    const { unmount } = render(WorkTaskDetail, { props: { taskId: 'ABC-12' } });
    await flush();
    expect(screen.queryByTestId('work-task-edit')).toBeNull();
    unmount();
    render(WorkTaskDetail, { props: { taskId: 'item:77' } });
    await flush();
    await fireEvent.click(screen.getByTestId('work-task-edit'));
    await flush();
    expect(screen.getByTestId('edit-task-dialog')).toBeTruthy();
    expect((screen.getByTestId('edit-task-title') as HTMLInputElement).value).toBe('Clean up the CI cache');
  });

  it('draws the task’s result above the last outcome, and opens a follow-up’s task', async () => {
    handlers.work_result = () => ({
      task_id: 5,
      item_id: 77,
      session_id: 9,
      role: 'wrapup',
      at: 0,
      marker: 'FLEET_TASK_DONE_x',
      report: {
        summary: 'Cache cleaned.',
        outcome: 'done',
        done: [],
        decisions: [],
        remaining: [],
        context: [],
        tests_run: [],
        warnings: [],
        blockers: [],
        followups: ['Prune weekly'],
        confidence: null,
      },
      evidence: null,
      prs: [],
      gate: { state: 'passed', checks: [], open_children: [] },
      followups: [{ text: 'Prune weekly', item_id: 81 }],
    });
    render(WorkTaskDetail, { taskId: 'item:77' });
    await flush();
    expect(calls('work_result')).toEqual([{ item_id: 77 }]);
    await fireEvent.click(screen.getByTestId('work-task-tab-activity'));
    const panel = screen.getByTestId('work-task-result');
    expect(within(panel).getByTestId('task-result-headline').textContent).toContain('Task completed');
    expect(within(panel).getByTestId('task-result-mark-done')).toBeTruthy();
    expect(screen.queryByTestId('work-task-no-activity')).toBeNull();
    expect(screen.queryByTestId('work-task-outcome')).toBeNull();
    await fireEvent.click(within(panel).getByTestId('task-result-followup-open-81'));
    expect(get(selectedTaskId)).toBe('item:81');
  });

  const resultAt = (at: number, session_id: number | null = 9) => () => ({
    task_id: 5,
    item_id: 77,
    session_id,
    role: 'wrapup',
    at,
    marker: 'FLEET_TASK_DONE_x',
    report: { summary: 'Cache cleaned.', outcome: 'done' },
    gate: { state: 'passed', checks: [], open_children: [] },
  });

  it('shows Last outcome beside the result when a session ended after it (review w09-10)', async () => {
    const lastOutcome = { at: 2000, name: 'rework', host: 'h-a', branch: null, pr_url: null, summary: 'Stopped: tests failed.' };
    handlers.work_task = () => ({ ...localTask, last_outcome: lastOutcome });
    handlers.work_result = resultAt(1000);
    render(WorkTaskDetail, { taskId: 'item:77' });
    await flush();
    await fireEvent.click(screen.getByTestId('work-task-tab-activity'));
    expect(screen.getByTestId('work-task-result')).toBeTruthy();
    expect(screen.getByTestId('work-task-outcome').textContent).toContain('Stopped: tests failed.');
  });

  it('keeps an older Last outcome hidden behind the result', async () => {
    handlers.work_task = () => ({ ...localTask, last_outcome: { at: 500, name: 'x', host: null, branch: null, pr_url: null, summary: 'old' } });
    handlers.work_result = resultAt(1000);
    render(WorkTaskDetail, { taskId: 'item:77' });
    await flush();
    await fireEvent.click(screen.getByTestId('work-task-tab-activity'));
    expect(screen.queryByTestId('work-task-outcome')).toBeNull();
  });

  it('Ask about result opens the worker session first (review w09-9)', async () => {
    handlers.work_result = resultAt(1000);
    render(WorkTaskDetail, { taskId: 'item:77' });
    await flush();
    await fireEvent.click(screen.getByTestId('work-task-tab-activity'));
    await fireEvent.click(screen.getByTestId('task-result-ask'));
    expect(get(selectedSession)?.id).toBe(9);
  });

  it('offers no Ask about result once the worker session is gone', async () => {
    handlers.work_result = resultAt(1000, 404);
    render(WorkTaskDetail, { taskId: 'item:77' });
    await flush();
    await fireEvent.click(screen.getByTestId('work-task-tab-activity'));
    expect(screen.getByTestId('work-task-result')).toBeTruthy();
    expect(screen.queryByTestId('task-result-ask')).toBeNull();
  });

  it('a task with no result shows no result panel', async () => {
    render(WorkTaskDetail, { taskId: 'item:77' });
    await flush();
    await fireEvent.click(screen.getByTestId('work-task-tab-activity'));
    expect(screen.queryByTestId('work-task-result')).toBeNull();
  });

  it('finished local work asks to be closed: Mark done sets the status, Keep open does not', async () => {
    handlers.work_task = () => ({ ...localTask, task: { ...localTask.task, close_suggested: true, sessions: [] } });
    handlers.set_work_status = () => ({ id: 77 });
    handlers.keep_work_open = () => ({ id: 77 });
    render(WorkTaskDetail, { taskId: 'item:77' });
    await flush();
    expect(screen.getByTestId('work-task-close-ask').textContent).toContain('Every session of this work has ended');
    await fireEvent.click(screen.getByTestId('work-task-keep-open'));
    await flush();
    expect(calls('keep_work_open')).toEqual([{ item_id: 77 }]);
    await fireEvent.click(screen.getByTestId('work-task-mark-done'));
    await flush();
    expect(calls('set_work_status')).toEqual([{ item_id: 77, status: 'done' }]);
  });

  it("a status move answered after another task opened does not show on it (review w37-6)", async () => {
    const done = { ...localTask, task: { ...localTask.task, close_suggested: true, sessions: [] } };
    handlers.work_task = (a) => (a.task_id === 'item:77' ? done : trackerTask);
    let refuse: (e: unknown) => void = () => {};
    handlers.set_work_status = () => new Promise((_, rej) => (refuse = rej));
    const { rerender } = render(WorkTaskDetail, { taskId: 'item:77' });
    await flush();
    await fireEvent.click(screen.getByTestId('work-task-mark-done'));
    await flush();
    await rerender({ taskId: 'ABC-12' });
    await flush();
    refuse({ code: 'E_INVALID_STATE', message: 'item 77 has no transition to done' });
    await flush();
    expect(screen.queryByTestId('work-task-status-error')).toBeNull();
  });

  it('Archive archives the ticket on the hub; an archived one says so and offers Unarchive', async () => {
    let archivedAt: number | null = null;
    handlers.work_task = () => ({ ...trackerTask, task: { ...trackerTask.task, archived_at: archivedAt } });
    handlers.set_work_archived = (a) => {
      archivedAt = a.on ? 1790000000 : null;
      return { item_id: a.item_id, changed: true };
    };
    render(WorkTaskDetail, { taskId: 'ABC-12' });
    await flush();
    const itemId = trackerTask.task.item_id;
    expect(screen.queryByTestId('work-task-archived-chip')).toBeNull();
    expect(screen.getByTestId('work-task-archive').textContent).toBe('Archive');
    await fireEvent.click(screen.getByTestId('work-task-archive'));
    await flush();
    expect(calls('set_work_archived')).toEqual([{ item_id: itemId, on: true }]);
    expect(screen.getByTestId('work-task-archived-chip')).toBeTruthy();
    expect(screen.getByTestId('work-task-archive').textContent).toBe('Unarchive');
    await fireEvent.click(screen.getByTestId('work-task-archive'));
    await flush();
    expect(calls('set_work_archived')).toEqual([
      { item_id: itemId, on: true },
      { item_id: itemId, on: false },
    ]);
    expect(screen.queryByTestId('work-task-archived-chip')).toBeNull();
  });

  it('a bare task (a key from a prompt, no item, its session gone) archives by task id', async () => {
    let archived = false;
    const bare = {
      ...trackerTask,
      task: {
        ...trackerTask.task,
        task_id: 'ref:martin-janci/claude-fleet#333',
        key: 'martin-janci/claude-fleet#333',
        item_id: null,
        counts: { active: 0, ended: 1, suggested: 0 },
      },
    };
    handlers.work_task = () => ({ ...bare, task: { ...bare.task, archived } });
    handlers.set_work_archived = (a) => {
      archived = a.on as boolean;
      return { item_id: null, task_id: a.task_id, changed: true };
    };
    render(WorkTaskDetail, { taskId: 'ref:martin-janci/claude-fleet#333' });
    await flush();
    expect(screen.getByTestId('work-task-archive').textContent).toBe('Archive');
    await fireEvent.click(screen.getByTestId('work-task-archive'));
    await flush();
    expect(calls('set_work_archived')).toEqual([{ task_id: 'ref:martin-janci/claude-fleet#333', on: true }]);
    expect(screen.getByTestId('work-task-archive').textContent).toBe('Unarchive');
    // No item, so no stamp: the chip still says it is archived (review w10-9).
    expect(screen.getByTestId('work-task-archived-chip').getAttribute('title')).toBe('Archived');
    await fireEvent.click(screen.getByTestId('work-task-archive'));
    await flush();
    expect(calls('set_work_archived')[1]).toEqual({ task_id: 'ref:martin-janci/claude-fleet#333', on: false });
    expect(screen.queryByTestId('work-task-archived-chip')).toBeNull();
  });

  it('a bare task with a session still running cannot be archived, and says why (review w10-13)', async () => {
    handlers.work_task = () => ({
      ...trackerTask,
      task: {
        ...trackerTask.task,
        task_id: 'ref:martin-janci/claude-fleet#334',
        key: 'martin-janci/claude-fleet#334',
        item_id: null,
        archived: false,
        counts: { active: 1, ended: 1, suggested: 0 },
      },
    });
    render(WorkTaskDetail, { taskId: 'ref:martin-janci/claude-fleet#334' });
    await flush();
    const btn = screen.getByTestId('work-task-archive') as HTMLButtonElement;
    expect(btn.textContent).toBe('Archive');
    expect(btn.disabled).toBe(true);
    expect(btn.title).toMatch(/still running/);
  });

  it('a task nobody is asked about, and a ticket, show no close question', async () => {
    render(WorkTaskDetail, { taskId: 'item:77' });
    await flush();
    expect(screen.queryByTestId('work-task-close-ask')).toBeNull();
  });

  it('shows the tracker’s data as text and where the org and group come from', async () => {
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    expect(calls('work_task')[0]).toEqual({ task_id: 'item:12' });
    expect(screen.getByTestId('work-task-status').textContent).toBe('In Review');
    expect(screen.getByTestId('work-task-assignees').textContent).toContain('Ana');
    // Third-party text is text.
    expect(screen.getByTestId('work-task-description').textContent).toBe('Steps: <script>alert(1)</script> log in');
    expect(screen.getByTestId('work-task-org').textContent?.replace(/\s+/g, ' ').trim()).toBe('Acme — from tracker Jira (acme)');
    expect(screen.getByTestId('work-task-group').textContent).toContain('from the tracker: Jira (acme) ABC');
    expect(screen.getByTestId('work-task-group-note').textContent).toBe(
      'Placing it elsewhere is local to fleet: it never changes Jira.',
    );
    expect(screen.getByTestId('work-task-repos').textContent).toBe('acme/api');
    // Every session with its state and why, on the Sessions tab; evidence
    // lines under it.
    await fireEvent.click(screen.getByTestId('work-task-tab-sessions'));
    const links = screen.getAllByTestId('work-task-link');
    expect(links.map((l) => l.getAttribute('data-kind'))).toEqual(['primary', 'suggested', 'past', 'past']);
    expect(within(links[0]).getByTestId('work-task-link-state').textContent).toBe('active · primary');
    expect(within(links[0]).getByTestId('work-task-evidence').textContent).toContain('branch `abc-12-login`');
    expect(within(links[1]).getByTestId('work-task-link-why').textContent).toContain('R6');
    // Past, newest first.
    expect(links[2].textContent).toContain('old-2');
    // The last outcome is Activity's.
    await fireEvent.click(screen.getByTestId('work-task-tab-activity'));
    expect(screen.getByTestId('work-task-outcome').textContent).toContain('Fixed the token refresh.');
    // A tracker's task has no org to assign: its tracker's is its org.
    expect(screen.queryByTestId('work-task-assign-org')).toBeNull();
  });

  it('the rail shows priority, labels and estimate; the header a chip for urgent or high only', async () => {
    handlers.work_task = () => ({
      ...trackerTask,
      task: { ...trackerTask.task, priority: 'urgent', labels: ['billing', 'q4'], estimate: 3, estimate_unit: 'points' },
    });
    const { unmount } = render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    const prio = screen.getByTestId('work-task-priority');
    expect(prio.textContent?.trim()).toBe('Urgent');
    expect(prio.querySelector('.prio-dot--urgent')).not.toBeNull();
    const labels = screen.getByTestId('work-task-labels');
    expect(Array.from(labels.querySelectorAll('.chip')).map((c) => c.textContent)).toEqual(['billing', 'q4']);
    // A label opens Work on the tasks carrying it.
    workViewFilters.set({ priority: 'high', group: 'org:1' });
    await fireEvent.click(screen.getAllByTestId('work-task-label')[1]);
    expect(get(workViewFilters)).toEqual({ priority: 'high', label: 'q4' });
    expect(get(sidebarView)).toBe('work');
    workViewFilters.set({});
    expect(screen.getByTestId('work-task-estimate').textContent).toBe('3 pts');
    expect(screen.getByTestId('work-task-priority-chip').textContent?.trim()).toBe('Urgent');
    unmount();
    // Medium: in the rail, not in the header; hours read as "h".
    handlers.work_task = () => ({
      ...trackerTask,
      task: { ...trackerTask.task, priority: 'medium', labels: [], estimate: 4, estimate_unit: 'hours' },
    });
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    expect(screen.getByTestId('work-task-priority').textContent?.trim()).toBe('Medium');
    expect(screen.queryByTestId('work-task-priority-chip')).toBeNull();
    expect(screen.queryByTestId('work-task-labels')).toBeNull();
    expect(screen.getByTestId('work-task-estimate').textContent).toBe('4 h');
  });

  it("a label filters by the facet's spelling, case and diacritics folded", async () => {
    handlers.work_task = () => ({ ...trackerTask, task: { ...trackerTask.task, labels: ['Q4', 'Café', 'new'] } });
    knownWorkFacets.set({ labels: ['q4', 'cafe'] });
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    const chips = screen.getAllByTestId('work-task-label');
    await fireEvent.click(chips[0]);
    expect(get(workViewFilters).label).toBe('q4');
    await fireEvent.click(chips[1]);
    expect(get(workViewFilters).label).toBe('cafe');
    // One the facets do not hold yet keeps the task's own spelling.
    await fireEvent.click(chips[2]);
    expect(get(workViewFilters).label).toBe('new');
    knownWorkFacets.set(null);
    workViewFilters.set({});
  });

  it('the header says when an open task is past its due date, never a done one', async () => {
    handlers.work_task = () => ({ ...trackerTask, task: { ...trackerTask.task, due_at: '2020-01-02', status_category: 'in_progress' } });
    const { unmount } = render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    expect(screen.getByTestId('work-task-overdue-chip').textContent).toBe('Overdue · Jan 2');
    unmount();
    handlers.work_task = () => ({ ...trackerTask, task: { ...trackerTask.task, due_at: '2020-01-02', status_category: 'done' } });
    const done = render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    expect(screen.queryByTestId('work-task-overdue-chip')).toBeNull();
    done.unmount();
    handlers.work_task = () => ({ ...trackerTask, task: { ...trackerTask.task, due_at: '2999-01-02', status_category: 'todo' } });
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    expect(screen.queryByTestId('work-task-overdue-chip')).toBeNull();
  });

  it('a task without priority, labels or estimate shows no such rows', async () => {
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    for (const id of ['work-task-priority', 'work-task-labels', 'work-task-estimate', 'work-task-priority-chip']) {
      expect(screen.queryByTestId(id), id).toBeNull();
    }
    expect(screen.getByText('Details')).toBeTruthy();
  });

  it('a whole description carries no cut notice', async () => {
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    expect(screen.queryByTestId('work-task-description-cut')).toBeNull();
  });

  it('the notice names shown and full lengths; its link opens the ticket', async () => {
    const excerpt = 'é'.repeat(600);
    handlers.work_task = () => ({ ...trackerTask, description: excerpt, description_chars: 6812, description_truncated: true });
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    const notice = screen.getByTestId('work-task-description-cut');
    expect(notice.textContent?.replace(/\s+/g, ' ').trim()).toBe('Shown 600 of 6812 characters — open the ticket');
    await fireEvent.click(within(notice).getByTestId('work-task-description-open'));
    expect(vi.mocked(openExternal)).toHaveBeenCalledWith(trackerTask.task.url);
  });

  it('a live session with a PR shows its Result; an ended one does not', async () => {
    const now = Math.floor(Date.now() / 1000);
    const head = '1490bc3a9275fba9c26757c531b7702f5a68df8c';
    sessions.set([
      session('mefistos', 'api', {
        id: 7,
        pr_url: 'https://github.com/o/r/pull/5',
        pr_checked_at: now - 60,
        pr_evidence: {
          head_oid: head, local_head: head, ahead: 0, dirty: false, draft: false, state: 'OPEN',
          checks: { total: 2, pending: 0, skipped: 0, failing_total: 1, failing: [{ name: 'rust' }] },
        },
      }),
      session('mefistos', 'web', { id: 9 }),
    ]);
    const withPrs: TaskDetail = {
      ...trackerTask,
      task: {
        ...trackerTask.task,
        sessions: (trackerTask.task.sessions ?? []).map((l) => ({ ...l, pr_url: 'https://github.com/o/r/pull/5' })),
      },
    };
    handlers.work_task = () => withPrs;
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    // The Delivery block names the live PR with its checks.
    expect(screen.getByTestId('work-task-delivery-pr').textContent).toContain('PR #5');
    expect(screen.getByTestId('work-task-delivery-pr').textContent).toContain('✕ 1 failing');
    await fireEvent.click(screen.getByTestId('work-task-tab-sessions'));
    const chips = screen.getAllByTestId('work-task-link-result');
    expect(chips).toHaveLength(1);
    expect(chips[0]).toHaveTextContent('Failed · cannot merge');
    expect(chips[0]).toHaveAttribute('data-verdict', 'blocked');
  });

  it('an inferred org says it is not a boundary', async () => {
    render(WorkTaskDetail, { taskId: 'item:77' });
    await flush();
    expect(screen.getByTestId('work-task-org').textContent).toContain('inferred from its sessions — not a boundary');
    expect(screen.getByTestId('work-task-group').textContent).toContain('most recent session (acme/api)');
  });

  it('the action bar opens the live session; ▾ continues the last conversation and starts new', async () => {
    handlers.resume_work = () => session('mefistos', 'resumed', { id: 11 });
    handlers.start_work = () => session('mefistos', 'fresh', { id: 12 });
    handlers.preview_start_work = () => ({
      key: 'ABC-12',
      title: 'Login',
      item_id: 12,
      plan: { key: 'ABC-12', title: 'Login', item_id: 12, project_id: 3, host_alias: 'mefistos', branch: 'abc-12-login', name: 'ABC-12 Login' },
      projects: [{ id: 3, owner: 'acme', repo: 'api' }],
      hosts: [{ alias: 'mefistos', reachable: true }],
      conflicts: [],
      brief: null,
      checkout: { exists: false },
    });
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    await fireEvent.click(within(bar()).getByTestId('work-button-primary'));
    expect(get(selectedSession)?.id).toBe(7);
    await fromMenu('work-button-continue');
    await flush();
    expect(calls('resume_work')[0]).toEqual({ key: 'ABC-12', mode: 'last', link_id: 41, host_alias: null, brief: null });
    expect(get(selectedSession)?.id).toBe(11);
    await fromMenu('work-button-start-new');
    await flush();
    expect(calls('preview_start_work')[0]).toEqual({ item_id: 12, with_brief: true });
    // Start new… always asks where: the popover, then Start.
    await fireEvent.click(screen.getByTestId('start-popover-go'));
    await flush();
    expect(calls('start_work')[0]).toEqual({ item_id: 12, with_brief: true, project_id: 3, host_alias: 'mefistos' });
    expect(get(selectedSession)?.id).toBe(12);
  });

  it('▾ Start with last settings starts where the last session ran, without asking when clean (G7.6)', async () => {
    sessions.set([session('mefistos', 'api', { id: 7, project_id: 3 }), session('mefistos', 'web', { id: 9 })]);
    handlers.start_work = () => session('mefistos', 'fresh', { id: 12 });
    const plan = { key: 'ABC-12', title: 'Login', item_id: 12, project_id: 3, host_alias: 'mefistos', branch: 'abc-12-login-2', name: 'ABC-12 Login' };
    handlers.preview_start_work = () => ({
      key: 'ABC-12', title: 'Login', item_id: 12, plan,
      projects: [{ id: 3, owner: 'acme', repo: 'api' }],
      hosts: [{ alias: 'mefistos', reachable: true }],
      conflicts: [], brief: null, checkout: { exists: false },
    });
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    await fireEvent.click(within(bar()).getByTestId('work-button-menu'));
    await flush();
    const item = within(bar()).getByTestId('work-button-start-last');
    expect(item.textContent).toContain('Start with last settings');
    expect(item.querySelector('kbd')?.textContent).toBe('s');
    // s in the open menu runs it.
    await fireEvent.keyDown(within(bar()).getByTestId('work-button-menu-list'), { key: 's' });
    await flush();
    expect(calls('preview_start_work')[0]).toEqual({ item_id: 12, with_brief: true, host_alias: 'mefistos', project_id: 3 });
    expect(screen.queryByTestId('start-popover')).toBeNull();
    expect(calls('start_work')[0]).toEqual({ item_id: 12, with_brief: true, project_id: 3, host_alias: 'mefistos' });
    expect(get(selectedSession)?.id).toBe(12);
  });

  it('Esc closes the ▾ menu and gives focus back to its caret; ↓ walks its items (review w18-11)', async () => {
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    const caret = within(bar()).getByTestId('work-button-menu');
    await fireEvent.click(caret);
    await flush();
    const list = within(bar()).getByTestId('work-button-menu-list');
    await fireEvent.keyDown(list, { key: 'ArrowDown' });
    expect(document.activeElement?.getAttribute('role')).toBe('menuitem');
    const esc = new KeyboardEvent('keydown', { key: 'Escape', bubbles: true, cancelable: true });
    document.activeElement!.dispatchEvent(esc);
    await flush();
    expect(esc.defaultPrevented).toBe(true);
    expect(within(bar()).queryByTestId('work-button-menu-list')).toBeNull();
    expect(document.activeElement).toBe(caret);
  });

  it('Start with last settings opens the popover on those settings when something is in the way', async () => {
    handlers.preview_start_work = () => ({
      key: 'ABC-12', title: 'Login', item_id: 12,
      plan: { key: 'ABC-12', title: 'Login', item_id: 12, project_id: 3, host_alias: 'mefistos', branch: 'b', name: 'n' },
      projects: [{ id: 3, owner: 'acme', repo: 'api' }],
      hosts: [{ alias: 'mefistos', reachable: true }],
      conflicts: [{ kind: 'done', message: 'This task is done.' }], brief: null, checkout: { exists: false },
    });
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    await fromMenu('work-button-start-last');
    expect(screen.getByTestId('start-popover').textContent).toContain('This task is done.');
    expect(calls('start_work')).toHaveLength(0);
  });

  it('a task with no session has no Start with last settings', async () => {
    handlers.work_task = () => ({ ...trackerTask, task: { ...trackerTask.task, sessions: [] } });
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    await fireEvent.click(within(bar()).getByTestId('work-button-menu'));
    await flush();
    expect(within(bar()).queryByTestId('work-button-start-last')).toBeNull();
  });

  it('a start preview that answers after another task opened is dropped (review r07)', async () => {
    let release: (v: unknown) => void = () => {};
    handlers.preview_start_work = () => new Promise((r) => (release = r));
    handlers.start_work = () => session('mefistos', 'fresh', { id: 12 });
    const { rerender } = render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    await fireEvent.click(within(bar()).getByTestId('work-button-primary'));
    await rerender({ taskId: 'item:77' });
    await flush();
    release({
      key: 'ABC-12', title: 'Login', item_id: 12, missing: null,
      plan: { key: 'ABC-12', title: 'Login', item_id: 12, project_id: 3, host_alias: 'mefistos', branch: 'abc-12-login', name: 'ABC-12 Login' },
      projects: [{ id: 3, owner: 'acme', repo: 'api' }],
      hosts: [{ alias: 'mefistos', reachable: true }],
      conflicts: [{ kind: 'done', message: 'This task is done.' }],
      brief: null, checkout: { exists: false },
    });
    await flush();
    expect(screen.queryByTestId('start-popover')).toBeNull();
    expect(calls('start_work')).toHaveLength(0);
  });

  it('Start new opens the start popover when something must be chosen, and sends the choice', async () => {
    handlers.start_work = () => session('mefistos', 'fresh', { id: 12 });
    const preview = (over: Record<string, unknown> = {}) => ({
      key: 'ABC-12',
      title: 'Login',
      item_id: 12,
      plan: null,
      missing: 'project',
      projects: [
        { id: 3, owner: 'acme', repo: 'api' },
        { id: 4, owner: 'acme', repo: 'web' },
      ],
      hosts: [
        { alias: 'mefistos', reachable: true },
        { alias: 'oci', reachable: false },
      ],
      conflicts: [{ kind: 'done', message: 'This task is done.' }],
      brief: 'Steps: log in',
      checkout: null,
      ...over,
    });
    handlers.preview_start_work = (a) =>
      a.project_id === 4
        ? preview({
            plan: { key: 'ABC-12', title: 'Login', item_id: 12, project_id: 4, host_alias: 'mefistos', branch: 'abc-12-login', name: 'ABC-12 Login' },
            missing: null,
            checkout: { exists: false },
          })
        : preview();
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    await fromMenu('work-button-start-new');
    await flush();
    const pop = screen.getByTestId('start-popover');
    expect(pop.textContent).toContain('This task is done.');
    expect((screen.getByTestId('start-popover-go') as HTMLButtonElement).disabled).toBe(true);
    expect(screen.getByTestId('start-popover-why').textContent).toBe('Pick a repository.');
    expect(calls('start_work')).toHaveLength(0);
    // The brief is shown as text, on request.
    await fireEvent.click(screen.getByTestId('start-popover-brief-toggle'));
    expect(screen.getByTestId('start-popover-brief-text').textContent).toBe('Steps: log in');
    // Picking a repository re-reads the preview with it.
    await fireEvent.change(screen.getByTestId('start-popover-project'), { target: { value: '4' } });
    await new Promise((r) => setTimeout(r, 300));
    await flush();
    expect(calls('preview_start_work').at(-1)).toEqual({ item_id: 12, with_brief: true, project_id: 4 });
    expect(screen.getByTestId('start-popover-checkout').textContent).toBe('new');
    await fireEvent.click(screen.getByTestId('start-popover-go'));
    await flush();
    expect(calls('start_work')[0]).toEqual({ item_id: 12, with_brief: true, project_id: 4, host_alias: 'mefistos' });
    expect(get(selectedSession)?.id).toBe(12);
    expect(screen.queryByTestId('start-popover')).toBeNull();
  });

  it('the start popover drafts the brief on the planned host and Start sends the draft (redesign 6.10)', async () => {
    fleetSettings.set({ ...SETTING_DEFAULTS, 'work.draft_briefs': 'true' });
    handlers.start_work = () => session('mefistos', 'fresh', { id: 12 });
    const plan = { key: 'ABC-12', title: 'Login', item_id: 12, project_id: 3, host_alias: 'mefistos', branch: 'abc-12-login', name: 'ABC-12 Login' };
    handlers.preview_start_work = (a) => ({
      key: 'ABC-12',
      title: 'Login',
      item_id: 12,
      plan,
      missing: null,
      projects: [{ id: 3, owner: 'acme', repo: 'api' }],
      hosts: [{ alias: 'mefistos', reachable: true }],
      // A conflict keeps the popover open instead of starting at once.
      conflicts: [{ kind: 'done', message: 'This task is done.' }],
      brief: a.draft_brief ? 'Goal: fix the login.' : 'Steps: log in',
      ...(a.draft_brief ? { brief_draft: { model: 'haiku', host_alias: 'mefistos', notes: 3 } } : {}),
      checkout: { exists: false },
    });
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    await fromMenu('work-button-start-new');
    await fireEvent.click(screen.getByTestId('start-popover-brief-draft-ask'));
    await flush();
    expect(calls('preview_start_work').at(-1)).toEqual({
      item_id: 12, with_brief: true, brief: undefined, draft_brief: true, project_id: 3, host_alias: 'mefistos',
    });
    const field = screen.getByTestId('start-popover-brief-draft-input') as HTMLTextAreaElement;
    expect(field.value).toBe('Goal: fix the login.');
    expect(screen.getByTestId('start-popover-brief-draft-meta').textContent).toContain(
      'by haiku on mefistos · from the ticket and 3 earlier notes',
    );
    expect(calls('start_work')).toHaveLength(0);
    await fireEvent.click(screen.getByTestId('start-popover-go'));
    await flush();
    expect(calls('start_work')[0]).toEqual({
      item_id: 12, with_brief: true, project_id: 3, host_alias: 'mefistos', brief: 'Goal: fix the login.',
    });
  });

  it('drafts the brief inside the task, holds it, and the next start sends it (G7.6)', async () => {
    fleetSettings.set({ ...SETTING_DEFAULTS, 'work.draft_briefs': 'true' });
    sessions.set([session('mefistos', 'api', { id: 7, project_id: 3 }), session('mefistos', 'web', { id: 9 })]);
    handlers.start_work = () => session('mefistos', 'fresh', { id: 12 });
    const plan = { key: 'ABC-12', title: 'Login', item_id: 12, project_id: 3, host_alias: 'mefistos', branch: 'abc-12-login', name: 'ABC-12 Login' };
    let n = 0;
    handlers.preview_start_work = (a) => ({
      key: 'ABC-12', title: 'Login', item_id: 12, plan, missing: null,
      projects: [{ id: 3, owner: 'acme', repo: 'api' }],
      hosts: [{ alias: 'mefistos', reachable: true }],
      conflicts: [],
      brief: a.draft_brief ? `Goal: fix the login (${++n}).` : 'Steps: log in',
      ...(a.draft_brief ? { brief_draft: { model: 'haiku', host_alias: 'mefistos', notes: 2 } } : {}),
      checkout: { exists: false },
    });
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    await fireEvent.click(screen.getByTestId('task-brief-draft-ask'));
    await flush();
    expect(calls('preview_start_work').at(-1)).toEqual({ item_id: 12, with_brief: true, brief: undefined, draft_brief: true });
    const field = () => screen.getByTestId('task-brief-draft-input') as HTMLTextAreaElement;
    expect(field().value).toBe('Goal: fix the login (1).');
    expect(screen.getByTestId('task-brief-draft-meta').textContent).toContain('by haiku on mefistos · from the ticket and 2 earlier notes');
    expect(get(taskBriefDrafts).get('item:12')?.brief).toBe('Goal: fix the login (1).');
    // Regenerate, then Undo back to the first draft.
    await fireEvent.click(screen.getByTestId('task-brief-draft-regenerate'));
    await flush();
    expect(field().value).toBe('Goal: fix the login (2).');
    await fireEvent.click(screen.getByTestId('task-brief-draft-undo'));
    await flush();
    expect(field().value).toBe('Goal: fix the login (1).');
    expect(get(taskBriefDrafts).get('item:12')?.brief).toBe('Goal: fix the login (1).');
    // The next start from here sends it.
    await fromMenu('work-button-start-last');
    expect(calls('start_work')[0]).toEqual({
      item_id: 12, with_brief: true, project_id: 3, host_alias: 'mefistos', brief: 'Goal: fix the login (1).',
    });
    // Clear lets it go; Undo brings it back.
    await fireEvent.click(screen.getByTestId('task-brief-draft-clear'));
    await flush();
    expect(get(taskBriefDrafts).has('item:12')).toBe(false);
    await fireEvent.click(screen.getByTestId('task-brief-draft-undo'));
    await flush();
    expect(get(taskBriefDrafts).get('item:12')?.brief).toBe('Goal: fix the login (1).');
    holdTaskBrief('item:12', null);
  });

  it('the Brief block offers no draft with Writing help off, and opens a held draft in the popover', async () => {
    fleetSettings.set({ ...SETTING_DEFAULTS });
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    expect(screen.queryByTestId('task-brief-draft-ask')).toBeNull();
    holdTaskBrief('item:12', { brief: 'Held brief', draft: { model: 'haiku', host_alias: 'mefistos', notes: 0 } });
    await flush();
    handlers.preview_start_work = () => ({
      key: 'ABC-12', title: 'Login', item_id: 12,
      plan: { key: 'ABC-12', title: 'Login', item_id: 12, project_id: 3, host_alias: 'mefistos', branch: 'b', name: 'n' },
      projects: [{ id: 3, owner: 'acme', repo: 'api' }], hosts: [{ alias: 'mefistos', reachable: true }],
      conflicts: [], brief: 'Steps', checkout: { exists: false },
    });
    await fromMenu('work-button-start-new');
    expect((screen.getByTestId('start-popover-brief-draft-input') as HTMLTextAreaElement).value).toBe('Held brief');
    holdTaskBrief('item:12', null);
  });

  it("pre-selects Jev's proposed repository, resolves it, and still waits for Start", async () => {
    handlers.start_work = () => session('mefistos', 'fresh', { id: 12 });
    const base = {
      key: 'ABC-12',
      title: 'Login',
      item_id: 12,
      projects: [
        { id: 3, owner: 'acme', repo: 'api' },
        { id: 4, owner: 'acme', repo: 'web' },
      ],
      hosts: [{ alias: 'mefistos', reachable: true }],
      conflicts: [],
      brief: null,
      checkout: null,
    };
    handlers.preview_start_work = (a) =>
      a.project_id === 4
        ? {
            ...base,
            plan: { key: 'ABC-12', title: 'Login', item_id: 12, project_id: 4, host_alias: 'mefistos', branch: 'abc-12-login', name: 'ABC-12 Login' },
            missing: null,
            checkout: { exists: false },
          }
        : { ...base, plan: null, missing: 'project', suggested_project: { project_id: 4, confidence_pct: 88, run_id: 5 } };
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    await fromMenu('work-button-start-new');
    await flush();
    await flush();
    expect((screen.getByTestId('start-popover-project') as HTMLSelectElement).value).toBe('4');
    expect(screen.getByTestId('start-popover-suggested').textContent).toMatch(/Proposed by Jev\s+likely/);
    // The pre-selection is read back with its host and plan; nothing starts by itself.
    expect(calls('preview_start_work').at(-1)).toEqual({ item_id: 12, with_brief: true, project_id: 4 });
    expect(calls('start_work')).toHaveLength(0);
    await fireEvent.click(screen.getByTestId('start-popover-go'));
    await flush();
    expect(calls('start_work')[0]).toEqual({ item_id: 12, with_brief: true, project_id: 4, host_alias: 'mefistos' });
  });

  it('a hub without the preview starts as before', async () => {
    handlers.start_work = () => session('mefistos', 'fresh', { id: 12 });
    handlers.preview_start_work = () => {
      throw { code: 'E_INVALID', message: 'preview_start needs session_id' };
    };
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    await fromMenu('work-button-start-new');
    await flush();
    expect(calls('start_work')[0]).toEqual({ item_id: 12, with_brief: true });
    expect(get(selectedSession)?.id).toBe(12);
    expect(screen.queryByTestId('start-popover')).toBeNull();
  });

  it('a live session on the key makes Start a parallel start; Esc closes the popover', async () => {
    handlers.preview_start_work = () => ({
      key: 'ABC-12',
      title: 'Login',
      item_id: 12,
      plan: { key: 'ABC-12', title: 'Login', item_id: 12, project_id: 3, host_alias: 'mefistos', branch: 'abc-12-login-2', name: 'ABC-12 Login', parallel: true },
      projects: [{ id: 3, owner: 'acme', repo: 'api' }],
      hosts: [{ alias: 'mefistos', reachable: true }],
      conflicts: [{ kind: 'live_session', message: 'ABC-12 is already open in api on mefistos.', session_id: 7 }],
      brief: null,
      checkout: { exists: false },
    });
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    await fromMenu('work-button-start-new');
    await flush();
    expect(screen.getByTestId('start-popover-go').textContent).toContain('Start parallel');
    expect(screen.getByTestId('start-popover-open-live')).toBeTruthy();
    await fireEvent.keyDown(screen.getByTestId('start-popover'), { key: 'Escape' });
    await flush();
    expect(screen.queryByTestId('start-popover')).toBeNull();
    expect(calls('start_work')).toHaveLength(0);
  });

  it('Assign org shows the impact exactly, then moves with its token', async () => {
    let n = 0;
    handlers.work_org_impact = () => impact(`tok-${++n}`);
    handlers.assign_work_org = () => ({ ...localTask.task, org_id: 2, org_source: 'item' });
    render(WorkTaskDetail, { taskId: 'item:77' });
    await flush();
    await fireEvent.click(screen.getByTestId('work-task-assign-org'));
    await flush();
    expect(screen.getByTestId('work-org-confirm').hasAttribute('disabled')).toBe(true);
    await fireEvent.change(screen.getByTestId('work-org-target'), { target: { value: '2' } });
    await flush();
    expect(calls('work_org_impact')[0]).toEqual({ task_id: 'item:77', org_id: 2 });
    expect(screen.getByTestId('work-org-impact-link').textContent).toContain('api');
    expect(screen.getByTestId('work-org-cross')).toBeTruthy();
    expect(screen.getByTestId('work-org-hosts-losing').textContent).toContain('h-b');
    expect(screen.getByTestId('work-org-hosts-gaining').textContent).toContain('h-c');
    expect(screen.getByTestId('work-org-clients').textContent).toContain('1 stop, 0 start');
    expect(screen.getByTestId('work-org-journal').textContent).toContain('4 journal entries and 1 summary');
    await fireEvent.click(screen.getByTestId('work-org-confirm'));
    await flush();
    expect(calls('assign_work_org')[0]).toEqual({ task_id: 'item:77', org_id: 2, impact_token: 'tok-1' });
    expect(screen.queryByTestId('work-org-dialog')).toBeNull();
  });

  it('Assign org: a changed impact is shown again and never sent with the old token', async () => {
    let n = 0;
    handlers.work_org_impact = () => impact(`tok-${++n}`, n > 1 ? { hosts_losing: ['h-b', 'h-d'] } : {});
    let first = true;
    handlers.assign_work_org = () => {
      if (first) {
        first = false;
        throw { code: 'E_CONFLICT', message: 'impact changed', details: {} };
      }
      return localTask.task;
    };
    render(WorkTaskDetail, { taskId: 'item:77' });
    await flush();
    await fireEvent.click(screen.getByTestId('work-task-assign-org'));
    await fireEvent.change(screen.getByTestId('work-org-target'), { target: { value: '2' } });
    await flush();
    await fireEvent.click(screen.getByTestId('work-org-confirm'));
    await flush();
    expect(screen.getByTestId('work-org-changed').textContent).toContain('The impact changed since you reviewed it');
    expect(screen.getByTestId('work-org-hosts-losing').textContent).toContain('h-d');
    await fireEvent.click(screen.getByTestId('work-org-confirm'));
    await flush();
    expect(calls('assign_work_org').map((a) => a.impact_token)).toEqual(['tok-1', 'tok-2']);
  });

  it('Assign org: an inferred org is not "now"; a changed target drops the old impact', async () => {
    handlers.work_task = () => ({ ...localTask, task: { ...localTask.task, org_id: 1, org_source: 'sessions', org_fenced: false } });
    handlers.work_org_impact = (a) => impact(`tok-${a.org_id}`, { to_org: a.org_id as number });
    render(WorkTaskDetail, { taskId: 'item:77' });
    await flush();
    await fireEvent.click(screen.getByTestId('work-task-assign-org'));
    await flush();
    const dialog = screen.getByTestId('work-org-dialog');
    expect(dialog.textContent).toContain('Now: no organisation');
    // Its sessions' org is a target like any other; "No organisation" is where it is.
    const options = Array.from((screen.getByTestId('work-org-target') as HTMLSelectElement).options, (o) => o.value);
    expect(options).toEqual(['', '1', '2']);
    await fireEvent.change(screen.getByTestId('work-org-target'), { target: { value: '2' } });
    await flush();
    expect(screen.getByTestId('work-org-impact')).toBeTruthy();
    await fireEvent.change(screen.getByTestId('work-org-target'), { target: { value: '1' } });
    await flush();
    // The new target's impact is read at once; the old one is gone.
    expect(calls('work_org_impact').map((a) => a.org_id)).toEqual([2, 1]);
    handlers.assign_work_org = () => localTask.task;
    await fireEvent.click(screen.getByTestId('work-org-confirm'));
    await flush();
    expect(calls('assign_work_org')).toEqual([{ task_id: 'item:77', org_id: 1, impact_token: 'tok-1' }]);
  });

  it('Place in group keeps the placement note unless edited, and shows the new placement at once', async () => {
    const placed = { group: 'Infra', note: 'owned by ops', version: 2, updated_at: null, updated_by: 'mj' };
    handlers.work_task = () => ({ ...trackerTask, task: { ...trackerTask.task, placement_version: 2 }, placement: placed });
    handlers.place_work = () => ({
      ...trackerTask.task,
      group: { id: 'label:Payments', label: 'Payments', source: 'manual' },
      placement_version: 3,
    });
    render(WorkTaskDetail, { taskId: 'item:12', debounceMs: 5 });
    await flush();
    expect(screen.getByTestId('work-task-placement').textContent).toContain('owned by ops');
    await fireEvent.click(screen.getByTestId('work-task-place'));
    await flush();
    expect((screen.getByTestId('work-place-note-input') as HTMLInputElement).value).toBe('owned by ops');
    await fireEvent.input(screen.getByTestId('work-place-group'), { target: { value: 'Payments' } });
    // The detail's next read answers the new placement.
    handlers.work_task = () => ({
      ...trackerTask,
      task: { ...trackerTask.task, placement_version: 3 },
      placement: { ...placed, group: 'Payments', version: 3 },
    });
    await fireEvent.click(screen.getByTestId('work-place-submit'));
    await flush();
    expect(calls('place_work')[0]).toEqual({ task_id: 'item:12', group: 'Payments', note: 'owned by ops', expected_version: 2 });
    // The write's own bump re-reads the detail once (debounced), not twice.
    await new Promise((r) => setTimeout(r, 30));
    await flush();
    expect(calls('work_task')).toHaveLength(2);
  });

  it('a placement change re-reads the task, not the rules; a rule change both', async () => {
    handlers.work_task = () => trackerTask;
    handlers.work_rules = () => [];
    render(WorkTaskDetail, { taskId: 'item:12', debounceMs: 5 });
    await flush();
    const tasks = calls('work_task').length;
    const rules = calls('work_rules').length;
    noteWorkChanged([{ what: 'placement', task_id: 'item:12' }]);
    await new Promise((r) => setTimeout(r, 30));
    await flush();
    expect(calls('work_task')).toHaveLength(tasks + 1);
    expect(calls('work_rules')).toHaveLength(rules);
    noteWorkChanged([{ what: 'rule', rule_id: 3 }]);
    await new Promise((r) => setTimeout(r, 30));
    await flush();
    expect(calls('work_task')).toHaveLength(tasks + 2);
    expect(calls('work_rules')).toHaveLength(rules + 1);
    // A saved view's change is neither's.
    noteWorkChanged([{ what: 'view', view_id: 1 }]);
    await new Promise((r) => setTimeout(r, 30));
    await flush();
    expect(calls('work_task')).toHaveLength(tasks + 2);
    expect(calls('work_rules')).toHaveLength(rules + 1);
  });

  it('a tracker-controlled org is refused with the admin path', async () => {
    handlers.work_org_impact = () => impact('x', { allowed: false, reason: 'tracker_controlled', impact_token: null });
    render(WorkTaskDetail, { taskId: 'item:77' });
    await flush();
    await fireEvent.click(screen.getByTestId('work-task-assign-org'));
    await fireEvent.change(screen.getByTestId('work-org-target'), { target: { value: '2' } });
    await flush();
    expect(screen.getByTestId('work-org-refused').textContent).toContain('assign_tracker');
    expect(screen.getByTestId('work-org-confirm').hasAttribute('disabled')).toBe(true);
  });

  it('Place in group: sends the placement version; a conflict reloads and says so', async () => {
    handlers.place_work = () => {
      throw { code: 'E_CONFLICT', message: 'placement changed', details: { task_id: 'item:12', version: 2, group: 'Infra' } };
    };
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    await fireEvent.click(screen.getByTestId('work-task-place'));
    await flush();
    expect(screen.getByTestId('work-place-note').textContent).toContain('never changes Jira');
    await fireEvent.click(screen.getAllByTestId('work-place-label').find((b) => b.dataset.label === 'Payments')!);
    await fireEvent.click(screen.getByTestId('work-place-submit'));
    await flush();
    expect(calls('place_work')[0]).toEqual({ task_id: 'item:12', group: 'Payments', expected_version: 0 });
    expect(screen.getByTestId('work-place-error').textContent).toContain('placed elsewhere');
    // The current value, with Reload.
    expect(screen.getByTestId('work-conflict-current').textContent).toBe('Now: placed in “Infra” · version 2');
    expect(calls('work_task').length).toBe(2);
    await fireEvent.click(screen.getByTestId('work-conflict-reload'));
    await flush();
    expect(calls('work_task').length).toBe(3);
  });

  it('Place in group, then a rule for similar tasks — saved only after its preview', async () => {
    handlers.place_work = () => ({ ...trackerTask.task, group: { id: 'label:Payments', label: 'Payments', source: 'manual' }, placement_version: 1 });
    handlers.work_rule_preview = () => ({
      affected: [
        {
          task_id: 'item:14',
          key: 'ABC-14',
          title: 'Refund',
          from: { id: 'tracker:1:ABC', label: 'ABC', source: 'tracker' },
          to: { id: 'label:Payments', label: 'Payments', source: 'rule' },
        },
      ],
      total: 1,
      kept_manual: 2,
    });
    handlers.save_work_rule = (a) => ({ id: 9, version: 1, ...(a.rule as object) });
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    await fireEvent.click(screen.getByTestId('work-task-place'));
    await fireEvent.input(screen.getByTestId('work-place-group'), { target: { value: 'Payments' } });
    await fireEvent.click(screen.getByTestId('work-place-submit'));
    await flush();
    expect(screen.getByTestId('work-place-done').textContent).toContain('Payments');
    await fireEvent.click(screen.getByTestId('work-place-make-rule'));
    await flush();
    // Prefilled from where the task came from: its tracker and project.
    expect((screen.getByTestId('rule-group') as HTMLInputElement).value).toBe('Payments');
    expect((screen.getByTestId('rule-container') as HTMLInputElement).value).toBe('ABC');
    expect((screen.getByTestId('rule-tracker') as HTMLSelectElement).value).toBe('1');
    expect(screen.getByTestId('rule-save').hasAttribute('disabled')).toBe(true);
    // The preview runs by itself once the draft is still (G2.2).
    await new Promise((r) => setTimeout(r, 450));
    await flush();
    expect(screen.getAllByTestId('rule-preview-row')[0].textContent).toContain('ABC → Payments');
    expect(screen.getByTestId('rule-preview-kept').textContent).toContain('2 placed by a person');
    // Changing the draft makes the preview stale again.
    await fireEvent.input(screen.getByTestId('rule-key-prefix'), { target: { value: 'ABC' } });
    await flush();
    expect(screen.getByTestId('rule-save').hasAttribute('disabled')).toBe(true);
    expect(screen.getByTestId('rule-preview-stale')).toBeTruthy();
    // The preview runs by itself once the draft is still (G2.2).
    await new Promise((r) => setTimeout(r, 450));
    await flush();
    await fireEvent.click(screen.getByTestId('rule-save'));
    await flush();
    expect(calls('save_work_rule')[0]).toEqual({
      rule: {
        name: 'Payments',
        enabled: true,
        conditions: { tracker_id: 1, container: 'ABC', key_prefix: 'ABC', title_contains: null, repo: null },
        group: 'Payments',
        expected_version: 0,
      },
    });
    expect(calls('work_rule_preview')).toHaveLength(2);
  });

  it('Continue refused because the work is live already offers to open that session', async () => {
    handlers.resume_work = () => {
      throw { code: 'E_EXISTS', message: 'ABC-12 is live in api on mefistos — jump to it' };
    };
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    await fromMenu('work-button-continue');
    await flush();
    expect(screen.getByTestId('work-button-error').textContent).toContain('is live in api');
    await fireEvent.click(screen.getByTestId('work-button-open-existing'));
    expect(get(selectedSession)?.id).toBe(7);
  });

  it('Continue: an E_EXISTS naming its session opens that one', async () => {
    handlers.resume_work = () => {
      throw { code: 'E_EXISTS', message: 'being resumed already', details: { session_id: 9 } };
    };
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    await fromMenu('work-button-continue');
    await flush();
    await fireEvent.click(screen.getByTestId('work-button-open-existing'));
    expect(get(selectedSession)?.id).toBe(9);
  });

  it('a failed refresh keeps the task shown, with a line to retry', async () => {
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    expect(screen.getByTestId('work-task-status').textContent).toBe('In Review');
    handlers.work_task = () => {
      throw { code: 'E_HUB_DOWN', message: 'hub unreachable' };
    };
    await fireEvent.click(screen.getByTestId('work-task-refresh'));
    await flush();
    expect(screen.getByTestId('work-task-status').textContent).toBe('In Review');
    expect(screen.queryByTestId('work-task-error')).toBeNull();
    expect(screen.getByTestId('work-task-refresh-error').textContent).toContain('hub unreachable');
    handlers.work_task = () => trackerTask;
    await fireEvent.click(screen.getByTestId('work-task-refresh-retry'));
    await flush();
    expect(screen.queryByTestId('work-task-refresh-error')).toBeNull();
  });

  it('a first load that fails shows the error', async () => {
    handlers.work_task = () => {
      throw { code: 'E_HUB_DOWN', message: 'hub unreachable' };
    };
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    expect(screen.getByTestId('work-task-error').textContent).toContain('hub unreachable');
  });

  it('a task that is gone (or not visible) says so', async () => {
    handlers.work_task = () => {
      throw { code: 'E_NOTFOUND', message: 'no such task' };
    };
    render(WorkTaskDetail, { taskId: 'item:404' });
    await flush();
    expect(screen.getByTestId('work-task-error').textContent).toContain('no longer exists');
  });

  it('follows a bare key that a sync bound to a ticket', async () => {
    handlers.work_task = () => ({ ...trackerTask, aliases: ['ref:ABC-12'] });
    selectedTaskId.set('ref:ABC-12');
    render(WorkTaskDetail, { taskId: 'ref:ABC-12' });
    await flush();
    expect(get(selectedTaskId)).toBe('item:12');
  });

  it('placement sits in the rail with its why behind a disclosure; the work sections are Overview’s, the steps Activity’s', async () => {
    handlers.work_task = () => ({
      ...trackerTask,
      subtasks: [{ task_id: 'item:41', item_id: 41, key: 'TASK-41', title: 'SELECT stats', origin: 'manual', status: 'todo', live_sessions: 0 }],
      steps: [{ label: 'ABC-12 login', claude_session_id: 'c1', steps: [{ text: 'Read ABC-12', state: 'completed', at: 1 }] }],
    });
    render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    const rail = screen.getByRole('complementary', { name: 'Properties' });
    expect(within(rail).getByTestId('work-task-place')).toBeTruthy();
    expect(within(rail).getByTestId('work-task-org')).toBeTruthy();
    const more = within(rail).getByTestId('work-task-more') as HTMLDetailsElement;
    expect(more.open).toBe(false);
    expect(within(more).getByTestId('work-task-group-note')).toBeTruthy();
    await fireEvent.click(screen.getByText('Why here'));
    expect(screen.getByTestId('task-subtasks')).toBeTruthy();
    expect(screen.queryByTestId('task-steps')).toBeNull();
    await fireEvent.click(screen.getByTestId('work-task-tab-activity'));
    expect(screen.queryByTestId('task-subtasks')).toBeNull();
    expect(screen.getByTestId('task-step').textContent).toContain('Read ABC-12');
  });
  describe('the redesigned page: header, Markdown, rail', () => {
    it('names where the task lives, copies its key, and keeps Start in the header', async () => {
      render(WorkTaskDetail, { taskId: 'item:12' });
      await flush();
      const crumbs = screen.getByTestId('work-task-crumbs');
      expect(crumbs.textContent).toContain('Acme');
      expect(screen.getByTestId('work-task-key').textContent).toBe('ABC-12');
      await fireEvent.click(screen.getByTestId('work-task-copy-key'));
      await flush();
      expect(vi.mocked(copyText)).toHaveBeenCalledWith('ABC-12');
      expect(screen.getByRole('banner').querySelector('.wb--bar')).not.toBeNull();
    });

    it('renders the description and the brief as Markdown, never as HTML', async () => {
      handlers.work_task = () => ({
        ...trackerTask,
        description: '**Map** keyed by `(org, group)`:\n\n- org 2, count 7\n- <img src=x onerror=alert(1)>',
        notes: 'Reproduce with `work tree`.\n\n1. merge\n2. badge',
      });
      render(WorkTaskDetail, { taskId: 'item:12' });
      await flush();
      const d = screen.getByTestId('work-task-description');
      expect(d.querySelector('strong')?.textContent).toBe('Map');
      expect(d.querySelectorAll('li')).toHaveLength(2);
      expect(d.querySelector('img')).toBeNull();
      expect(d.textContent).toContain('<img src=x onerror=alert(1)>');
      const brief = screen.getByTestId('task-notes');
      expect(brief.querySelector('code')?.textContent).toBe('work tree');
      expect(brief.querySelectorAll('ol li')).toHaveLength(2);
    });

    it('shows a native task’s subtask progress among the header chips', async () => {
      handlers.work_task = () => ({
        ...localTask,
        subtasks: [
          { task_id: 'item:41', item_id: 41, title: 'a', origin: 'manual', status: 'done', live_sessions: 0 },
          { task_id: 'item:42', item_id: 42, title: 'b', origin: 'manual', status: 'todo', live_sessions: 0 },
        ],
      });
      render(WorkTaskDetail, { taskId: 'item:77' });
      await flush();
      expect(screen.getByTestId('work-task-subtask-chip').textContent).toBe('✓ 1 / 2');
    });
  });

  describe('promoting a task of fleet\'s own to a ticket', () => {
    it('offers Promote where the hub names a target, and sends the project picked', async () => {
      handlers.work_task = () => ({
        ...localTask,
        promote_targets: [
          {
            tracker_id: 1,
            tracker: 'Jira (acme)',
            provider: 'jira',
            containers: [
              ['ABC', 'ABC'],
              ['OPS', 'OPS'],
            ],
            container_required: true,
          },
        ],
      });
      handlers.promote_work_item = () => ({ id: 77 });
      render(WorkTaskDetail, { taskId: 'item:77' });
      await flush();
      await fireEvent.click(screen.getByTestId('work-task-promote'));
      await flush();
      const submit = screen.getByTestId('promote-task-submit') as HTMLButtonElement;
      expect(submit.disabled).toBe(true);
      await fireEvent.change(screen.getByTestId('promote-task-container'), { target: { value: 'OPS' } });
      await flush();
      expect(submit.disabled).toBe(false);
      await fireEvent.click(submit);
      await flush();
      expect(calls('promote_work_item')).toEqual([{ item_id: 77, tracker_id: 1, container: 'OPS' }]);
    });

    it('a subtask of a ticket picks nothing; one on its way shows instead of the button', async () => {
      handlers.work_task = () => ({
        ...localTask,
        promote_targets: [{ tracker_id: 1, tracker: 'Jira (acme)', provider: 'jira', parent_key: 'ABC-12' }],
      });
      handlers.promote_work_item = () => ({ id: 77 });
      const { unmount } = render(WorkTaskDetail, { taskId: 'item:77' });
      await flush();
      expect(screen.getByTestId('work-task-promote').getAttribute('title')).toBe(
        'Create it as a subtask of ABC-12 in Jira (acme)',
      );
      await fireEvent.click(screen.getByTestId('work-task-promote'));
      await flush();
      expect(screen.getByTestId('promote-task-under').textContent).toContain('ABC-12');
      expect(screen.queryByTestId('promote-task-container')).toBeNull();
      await fireEvent.click(screen.getByTestId('promote-task-submit'));
      await flush();
      expect(calls('promote_work_item')).toEqual([{ item_id: 77 }]);
      unmount();

      handlers.work_task = () => ({
        ...localTask,
        promote_targets: [{ tracker_id: 1, tracker: 'Jira (acme)', provider: 'jira', parent_key: 'ABC-12' }],
        promotion: { state: 'pending', tracker: 'Jira (acme)' },
      });
      render(WorkTaskDetail, { taskId: 'item:77' });
      await flush();
      expect(screen.queryByTestId('work-task-promote')).toBeNull();
      expect(screen.getByTestId('work-task-promotion').textContent?.trim()).toBe('Creating the ticket in Jira (acme)…');
    });

    it('a GitHub tracker narrowed to no repositories takes one typed in', async () => {
      handlers.work_task = () => ({
        ...localTask,
        promote_targets: [{ tracker_id: 4, tracker: 'GitHub (acme)', provider: 'github', container_required: true }],
      });
      handlers.promote_work_item = () => ({ id: 77 });
      render(WorkTaskDetail, { taskId: 'item:77' });
      await flush();
      await fireEvent.click(screen.getByTestId('work-task-promote'));
      await flush();
      const submit = screen.getByTestId('promote-task-submit') as HTMLButtonElement;
      expect(submit.disabled).toBe(true);
      await fireEvent.input(screen.getByTestId('promote-task-container-text'), { target: { value: ' acme/api ' } });
      await flush();
      await fireEvent.click(submit);
      await flush();
      expect(calls('promote_work_item')).toEqual([{ item_id: 77, tracker_id: 4, container: 'acme/api' }]);
    });

    it('a ticket, or a task no tracker takes, offers no Promote', async () => {
      render(WorkTaskDetail, { taskId: 'item:77' });
      await flush();
      expect(screen.queryByTestId('work-task-promote')).toBeNull();
    });

    it('a task no tracker takes yet shows Promote off, saying what turns it on', async () => {
      const hint = 'To promote it, a tracker admin turns on Create tickets for Jira (acme) in Settings → Trackers.';
      handlers.work_task = () => ({ ...localTask, promote_hint: hint });
      render(WorkTaskDetail, { taskId: 'item:77' });
      await flush();
      const button = screen.getByTestId('work-task-promote') as HTMLButtonElement;
      expect(button.disabled).toBe(true);
      expect(button.getAttribute('title')).toBe(hint);
    });
  });

  describe('G3.4: tabs, Delivery, inline status, the start rule', () => {
    it('Sessions counts its links; Activity says when nothing happened', async () => {
      handlers.work_task = () => ({ ...localTask, last_outcome: null, task: { ...localTask.task, sessions: [] } });
      render(WorkTaskDetail, { taskId: 'item:77' });
      await flush();
      expect(screen.getByTestId('work-task-tab-overview').getAttribute('aria-selected')).toBe('true');
      expect(screen.getByTestId('work-task-tab-comments').textContent).toBe('Comments');
      await fireEvent.click(screen.getByTestId('work-task-tab-activity'));
      expect(screen.getByTestId('work-task-no-activity')).toBeTruthy();
    });

    it('Sessions counts its links; Activity lists the sessions that worked on it', async () => {
      handlers.work_task = () => ({
        ...localTask,
        last_outcome: null,
        task: { ...localTask.task, sessions: [link({ link_id: 5, session_id: 9, name: 'api', host: 'h-a', created_at: 1_790_000_000 })] },
      });
      render(WorkTaskDetail, { taskId: 'item:77' });
      await flush();
      expect(screen.getByTestId('work-task-tab-sessions').textContent).toBe('Sessions1');
      await fireEvent.click(screen.getByTestId('work-task-tab-activity'));
      expect(screen.queryByTestId('work-task-no-activity')).toBeNull();
      expect(screen.getByTestId('work-task-events').textContent).toContain('api on h-a started on it');
    });

    // Review w26-5: the page is one instance for every selected task.
    it('Comments: a draft stays with its task when the selection moves, and is there on the way back', async () => {
      const view = render(WorkTaskDetail, { taskId: 'item:77' });
      await flush();
      const composer = async () => {
        await fireEvent.click(screen.getByTestId('work-task-tab-comments'));
        return screen.getByTestId('work-task-comment-input') as HTMLTextAreaElement;
      };
      await fireEvent.input(await composer(), { target: { value: 'for the cache task' } });
      await view.rerender({ taskId: 'item:12' });
      await flush();
      expect((await composer()).value).toBe('');
      await view.rerender({ taskId: 'item:77' });
      await flush();
      expect((await composer()).value).toBe('for the cache task');
    });

    it('Comments: lists them, posts one, and deletes only the reader’s own', async () => {
      const comments = [
        { id: 1, item_id: 77, author: 'client:phone', body: 'Cache is 4 GB', created_at: 1_790_000_000 },
        { id: 2, item_id: 77, author: 'desktop', body: 'Mine', created_at: 1_790_000_100, mine: true },
      ];
      handlers.work_task = () => ({ ...localTask, comments });
      handlers.comment_on_work = (a) => ({ id: 3, item_id: a.item_id, author: 'desktop', body: a.body, created_at: 1_790_000_200 });
      handlers.delete_work_comment = (a) => ({ ...comments[1], id: a.comment_id });
      render(WorkTaskDetail, { taskId: 'item:77' });
      await flush();
      expect(screen.getByTestId('work-task-tab-comments').textContent).toBe('Comments2');
      await fireEvent.click(screen.getByTestId('work-task-tab-comments'));
      const rows = screen.getAllByTestId('work-task-comment');
      expect(rows.map((r) => r.querySelector('strong')?.textContent)).toEqual(['phone', 'You']);
      // Only the reader's own comment offers Delete.
      expect(screen.getAllByTestId('work-task-comment-delete')).toHaveLength(1);

      const input = screen.getByTestId('work-task-comment-input') as HTMLTextAreaElement;
      await fireEvent.input(input, { target: { value: '  Cleared it  ' } });
      await fireEvent.click(screen.getByTestId('work-task-comment-post'));
      await flush();
      expect(calls('comment_on_work')).toEqual([{ item_id: 77, body: 'Cleared it' }]);
      expect(screen.getAllByTestId('work-task-comment')).toHaveLength(3);
      expect(input.value).toBe('');

      // The new one is the reader's too: delete the older of the two.
      await fireEvent.click(screen.getAllByTestId('work-task-comment-delete')[0]);
      await fireEvent.click(screen.getByTestId('work-task-comment-delete-confirm'));
      await flush();
      expect(calls('delete_work_comment')).toEqual([{ comment_id: 2 }]);
    });

    it('Comments: a ticket’s tracker comments load when the tab opens, merged by time, with post states', async () => {
      const comments = [
        { id: 1, item_id: 12, author: 'desktop', body: 'Posted one', created_at: 1_790_000_100, mine: true, tracker_post: { state: 'done', url: 'https://acme.atlassian.net/browse/ABC-12?focusedCommentId=9' } },
        { id: 2, item_id: 12, author: 'desktop', body: 'Queued one', created_at: 1_790_000_300, mine: true, tracker_post: { state: 'pending' } },
        { id: 3, item_id: 12, author: 'desktop', body: 'Refused one', created_at: 1_790_000_400, mine: true, tracker_post: { state: 'failed', error: 'not permitted: 403' } },
      ];
      handlers.work_task = () => ({ ...trackerTask, comments, comments_tracker: 'Jira (acme)', can_post_to_tracker: true });
      handlers.work_tracker_comments = () => ({
        key: 'ABC-12',
        tracker: 'Jira (acme)',
        provider: 'jira',
        comments: [{ id: '7', author: 'Ann Lee', body: 'From Jira', created_at: 1_790_000_200, url: 'https://acme.atlassian.net/browse/ABC-12?focusedCommentId=7' }],
      });
      let next = 4;
      handlers.comment_on_work = (a) => ({ id: next++, item_id: a.item_id, author: 'desktop', body: a.body, created_at: 1_790_000_500, tracker_post: { state: 'pending' } });
      render(WorkTaskDetail, { taskId: 'ABC-12' });
      await flush();
      // Lazily: nothing is asked of the tracker before the tab opens.
      expect(calls('work_tracker_comments')).toHaveLength(0);
      await fireEvent.click(screen.getByTestId('work-task-tab-comments'));
      await flush();
      expect(calls('work_tracker_comments')).toEqual([{ key: 'ABC-12' }]);
      const list = document.querySelector('.comments') as HTMLElement;
      const order = Array.from(list.querySelectorAll('[data-testid=work-task-comment], [data-testid=work-task-tracker-comment]')).map(
        (li) => li.querySelector('.cbody')?.textContent?.trim(),
      );
      expect(order).toEqual(['Posted one', 'From Jira', 'Queued one', 'Refused one']);
      const theirs = screen.getByTestId('work-task-tracker-comment');
      expect(theirs.querySelector('strong')?.textContent).toBe('Ann Lee');
      expect(theirs.querySelector('.badge')?.textContent).toBe('Jira (acme)');
      expect(within(theirs).queryByTestId('work-task-comment-delete')).toBeNull();
      await fireEvent.click(within(theirs).getByText('Open in Jira (acme)'));
      expect(vi.mocked(openExternal)).toHaveBeenCalledWith('https://acme.atlassian.net/browse/ABC-12?focusedCommentId=7');
      expect(screen.getAllByTestId('work-task-comment-post-state').map((e) => e.textContent?.trim())).toEqual([
        'Sent to Jira (acme)',
        'Sending…',
        'Not sent: not permitted: 403',
      ]);
      expect(screen.getByTestId('work-task-tab-comments').textContent).toBe('Comments4');

      // The box is there, ticked by default; posting asks for the post.
      const box = screen.getByTestId('work-task-post-to-tracker') as HTMLInputElement;
      expect(box.checked).toBe(true);
      expect(box.closest('label')?.textContent).toContain('Also post to Jira (acme)');
      await fireEvent.input(screen.getByTestId('work-task-comment-input'), { target: { value: 'Ship it' } });
      await fireEvent.click(screen.getByTestId('work-task-comment-post'));
      await flush();
      expect(calls('comment_on_work')).toEqual([{ item_id: 12, body: 'Ship it', post_to_tracker: true }]);
      // Unticked: a comment kept in fleet only.
      await fireEvent.click(box);
      await fireEvent.input(screen.getByTestId('work-task-comment-input'), { target: { value: 'Just here' } });
      await fireEvent.click(screen.getByTestId('work-task-comment-post'));
      await flush();
      expect(calls('comment_on_work')[1]).toEqual({ item_id: 12, body: 'Just here' });
      expectOnePrimary(screen.getByTestId('work-task-detail'));
      await expectAccessible(screen.getByTestId('work-task-detail'));
    });

    it('Comments: the ticket’s attachments are listed above the comments and open in the tracker', async () => {
      handlers.work_task = () => ({ ...trackerTask, comments: [], comments_tracker: 'Asana' });
      handlers.work_tracker_comments = () => ({
        key: 'ABC-12',
        tracker: 'Asana',
        provider: 'asana',
        comments: [],
        attachments: [
          { id: 'a1', name: 'spec.pdf', url: 'https://app.asana.com/app/asana/-/get_asset?asset_id=1', size: 2048 },
          { id: 'a2', name: 'notes.txt' },
        ],
      });
      render(WorkTaskDetail, { taskId: 'ABC-12' });
      await flush();
      await fireEvent.click(screen.getByTestId('work-task-tab-comments'));
      await flush();
      const rows = screen.getAllByTestId('work-task-tracker-attachment');
      expect(rows.map((r) => r.textContent?.replace(/\s+/g, ' ').trim())).toEqual(['spec.pdf · 2 KB', 'notes.txt']);
      await fireEvent.click(within(rows[0]).getByText('spec.pdf'));
      expect(vi.mocked(openExternal)).toHaveBeenCalledWith('https://app.asana.com/app/asana/-/get_asset?asset_id=1');
      expect(within(rows[1]).queryByRole('button')).toBeNull();
      await expectAccessible(screen.getByTestId('work-task-detail'));
    });

    it('Comments: the tracker’s failing never hides fleet’s own, and Retry asks again', async () => {
      handlers.work_task = () => ({
        ...trackerTask,
        comments: [{ id: 1, item_id: 12, author: 'client:phone', body: 'Ours', created_at: 1_790_000_000 }],
        comments_tracker: 'Jira (acme)',
      });
      let fail = true;
      handlers.work_tracker_comments = () => {
        if (fail) throw { code: 'E_TRACKER', message: 'the tracker could not be reached' };
        return { key: 'ABC-12', tracker: 'Jira (acme)', provider: 'jira', comments: [] };
      };
      render(WorkTaskDetail, { taskId: 'ABC-12' });
      await flush();
      await fireEvent.click(screen.getByTestId('work-task-tab-comments'));
      await flush();
      const state = screen.getByTestId('work-task-tracker-comments');
      expect(state.textContent).toContain('Couldn\'t load the comments on Jira (acme)');
      expect(screen.getAllByTestId('work-task-comment')).toHaveLength(1);
      // Posting is off for this tracker: no box.
      expect(screen.queryByTestId('work-task-post-to-tracker')).toBeNull();
      fail = false;
      await fireEvent.click(within(state).getByText('Retry'));
      await flush();
      expect(calls('work_tracker_comments')).toHaveLength(2);
      expect(screen.getByTestId('work-task-tracker-comments').textContent?.trim()).toBe('');
    });

    it('Comments: fleet’s own work asks no tracker and offers no post', async () => {
      render(WorkTaskDetail, { taskId: 'item:77' });
      await flush();
      await fireEvent.click(screen.getByTestId('work-task-tab-comments'));
      await flush();
      expect(calls('work_tracker_comments')).toHaveLength(0);
      expect(screen.queryByTestId('work-task-tracker-comments')).toBeNull();
      expect(screen.queryByTestId('work-task-post-to-tracker')).toBeNull();
      expect(screen.getByTestId('work-task-comments-empty').textContent).toContain('They stay in fleet');
    });

    it('Attachments: a local task shows the section in Overview; a ticket key with no item does not', async () => {
      handlers.work_task = (a) =>
        a.task_id === 'item:77'
          ? { ...localTask, attachments: [{ id: 5, item_id: 77, name: 'log.txt', mime: 'text/plain', size: 2048, sha256: 'ab', author: 'desktop', created_at: 1_790_000_000, mine: true }] }
          : { ...trackerTask, task: { ...trackerTask.task, item_id: null } };
      const { unmount } = render(WorkTaskDetail, { taskId: 'item:77' });
      await flush();
      expect(screen.getByTestId('task-attachments-count').textContent).toBe('1');
      expect(screen.getByTestId('task-attachment').textContent).toContain('log.txt');
      expectOnePrimary(screen.getByTestId('work-task-detail'));
      unmount();
      render(WorkTaskDetail, { taskId: 'ABC-12' });
      await flush();
      expect(screen.queryByTestId('task-attachments')).toBeNull();
    });

    it('an image pasted into the comment composer is attached, not typed', async () => {
      handlers.attach_to_work = (a) => ({ id: 9, item_id: a.item_id, name: a.name, mime: a.mime, size: 8, sha256: 'x', author: 'desktop', created_at: 1_790_000_300 });
      render(WorkTaskDetail, { taskId: 'item:77' });
      await flush();
      await fireEvent.click(screen.getByTestId('work-task-tab-comments'));
      const file = new File([new Uint8Array([0x89, 0x50, 0x4e, 0x47])], 'image.png', { type: 'image/png' });
      const paste = new Event('paste', { bubbles: true, cancelable: true }) as ClipboardEvent;
      Object.defineProperty(paste, 'clipboardData', { value: { items: [{ kind: 'file', type: 'image/png', getAsFile: () => file }] } });
      screen.getByTestId('work-task-comment-input').dispatchEvent(paste);
      await flush();
      await flush();
      const sent = calls('attach_to_work');
      expect(sent).toHaveLength(1);
      expect(sent[0].item_id).toBe(77);
      expect(String(sent[0].name)).toMatch(/^pasted-\d{8}-\d{6}\.png$/);
      expect(screen.getByTestId('work-task-comment-attached').textContent).toContain('Attached pasted-');
    });

    it('sets a native task’s status from the header, without the edit dialog', async () => {
      handlers.set_work_status = (a) => ({ id: a.item_id, status_category: a.status });
      render(WorkTaskDetail, { taskId: 'item:77' });
      await flush();
      const pick = screen.getByTestId('work-task-status-pick') as HTMLSelectElement;
      expect(pick.value).toBe('in_progress');
      pick.value = 'done';
      await fireEvent.change(pick);
      await flush();
      expect(calls('set_work_status')[0]).toEqual({ item_id: 77, status: 'done' });
    });

    it('a refused status says why on the page', async () => {
      handlers.set_work_status = () => {
        throw { code: 'E_FORBIDDEN', message: 'not yours' };
      };
      render(WorkTaskDetail, { taskId: 'item:77' });
      await flush();
      const pick = screen.getByTestId('work-task-status-pick') as HTMLSelectElement;
      pick.value = 'done';
      await fireEvent.change(pick);
      await flush();
      expect(screen.getByTestId('work-task-status-error').textContent).toContain('not yours');
      // The pick goes back to the status the task still has.
      expect(pick.value).not.toBe('done');
      expect(pick.value).toBe(screen.getByTestId('work-task-status-pick').className.match(/status-pick--(\w+)/)![1]);
    });

    it('a ticket has no inline status pick', async () => {
      render(WorkTaskDetail, { taskId: 'item:12' });
      await flush();
      expect(screen.queryByTestId('work-task-status-pick')).toBeNull();
    });

    it('a ticket whose tracker takes moves is moved there from the header, its own status name kept in view', async () => {
      handlers.work_task = () => ({
        ...trackerTask,
        task: { ...trackerTask.task, status_movable: true, status_name: 'In Review', status_category: 'in_progress', tracker_name: 'Acme Jira' },
      });
      handlers.set_work_status = (a) => ({ id: a.item_id, status_category: a.status });
      render(WorkTaskDetail, { taskId: 'item:12' });
      await flush();
      const pick = screen.getByTestId('work-task-status-pick') as HTMLSelectElement;
      expect(pick.title).toBe('Move it on Acme Jira');
      expect(screen.getByTestId('work-task-status').textContent).toBe('In Review');
      pick.value = 'done';
      await fireEvent.change(pick);
      await flush();
      expect(calls('set_work_status')[0]).toEqual({ item_id: 12, status: 'done' });
    });

    it('Delivery names the column, the spend over its span and the owner; the rule names where a start lands', async () => {
      handlers.work_task = () => ({
        ...trackerTask,
        task: { ...trackerTask.task, key: 'PD-12', status_name: 'QA Review', cost_micros: 4_200_000, assignees: ['Ana'], mine: false },
        last_outcome: { ...trackerTask.last_outcome!, pr_url: 'https://github.com/o/r/pull/9' },
      });
      handlers.start_rules = () => [
        { id: 1, pattern: 'PD-*', project_id: 3, project: 'acme/pos', host_alias: null, state: 'active', created_at: 1, updated_at: 1 },
        { id: 2, pattern: 'PD-1*', project_id: 4, project: 'acme/web', host_alias: 'mac', state: 'active', created_at: 1, updated_at: 1 },
        { id: 3, pattern: 'PD-12', project_id: 5, project: 'acme/old', host_alias: null, state: 'dismissed', created_at: 1, updated_at: 1 },
      ];
      render(WorkTaskDetail, { taskId: 'item:12' });
      await flush();
      expect(screen.getByTestId('work-task-delivery-column').textContent).toBe('QA Review');
      expect(screen.getByTestId('work-task-delivery-spend').textContent?.trim()).toMatch(/^\$4\.20\sover /);
      expect(screen.getByTestId('work-task-delivery-owner').textContent).toBe('Ana');
      // No live PR: the last outcome's.
      expect(screen.getByTestId('work-task-delivery-pr').textContent).toContain('PR #9');
      // The most specific active rule wins; a dismissed one never.
      const rule = screen.getByTestId('work-task-start-rule').textContent?.replace(/\s+/g, ' ');
      expect(rule).toContain('acme/web on mac');
      expect(screen.getByRole('region', { name: 'Starts in' })).toBeTruthy();
      expect(rule).toContain('rule PD-1*');
    });

    it('placement shows the rule\'s host fallback, account, model and effort (G7.1)', async () => {
      handlers.work_task = () => ({ ...trackerTask, task: { ...trackerTask.task, key: 'PD-12' } });
      handlers.start_rules = () => [
        { id: 2, pattern: 'PD-*', project_id: 4, project: 'acme/web', host_alias: 'mac', fallback_host: 'mercury', profile: 'work', model: 'opus', effort: 'high', state: 'active', created_at: 1, updated_at: 1 },
      ];
      render(WorkTaskDetail, { taskId: 'item:12' });
      await flush();
      expect(screen.getByTestId('work-task-start-rule').textContent?.replace(/\s+/g, ' ')).toContain('on mac, else mercury');
      expect(screen.getByTestId('work-task-start-account').textContent).toBe('work');
      expect(screen.getByTestId('work-task-start-model').textContent?.replace(/\s+/g, ' ')).toBe('opus · effort high');
    });

    it('with no start rule, the placing rule says where its sessions start', async () => {
      handlers.work_task = () => ({
        ...trackerTask,
        task: { ...trackerTask.task, key: 'PD-12', group: { id: 'label:Payments', label: 'Payments', source: 'rule', rule_id: 7 } },
      });
      handlers.start_rules = () => [];
      handlers.work_rules = () => [
        { id: 7, name: 'Payments', enabled: true, version: 1, conditions: { key_prefix: 'PD' }, group: 'Payments', host_alias: 'mercury', profile: 'work' },
      ];
      render(WorkTaskDetail, { taskId: 'item:12' });
      await flush();
      const line = screen.getByTestId('work-task-placement-start').textContent?.replace(/\s+/g, ' ');
      expect(line).toContain('Sessions start on mercury · account work');
      expect(line).toContain('rule “Payments”');
    });
  });

  describe('K5: Jev proposes a group (redesign 6.9)', () => {
    const proposed: TaskDetail = {
      ...localTask,
      task: { ...localTask.task, proposals: [{ feature: 'work_placement', value: 'Payments', source: 'jev', confidence_pct: 77 }] },
    };

    it('offers Place in the proposed group, and places on click', async () => {
      handlers.work_task = () => proposed;
      handlers.place_work = () => ({ ...proposed.task, group: { id: 'label:Payments', label: 'Payments', source: 'manual' }, placement_version: 1 });
      render(WorkTaskDetail, { props: { taskId: 'item:77' } });
      await flush();
      expect(screen.getByTestId('work-task-group-proposal').textContent).toContain('Jev proposes “Payments”');
      expect(screen.getByTestId('work-task-group-proposed-by').textContent).toContain('likely');
      await fireEvent.click(screen.getByTestId('work-task-group-proposal-place'));
      await flush();
      expect(calls('place_work')[0]).toEqual({ task_id: 'item:77', group: 'Payments', expected_version: 0 });
      expect(screen.queryByTestId('work-task-group-proposal')).toBeNull();
    });

    it('says the change was Jev’s, and Undo clears the placement it made (G7.15)', async () => {
      handlers.work_task = () => proposed;
      handlers.place_work = () => ({ ...proposed.task, group: { id: 'label:Payments', label: 'Payments', source: 'manual' }, placement_version: 1 });
      render(WorkTaskDetail, { props: { taskId: 'item:77' } });
      await flush();
      await fireEvent.click(screen.getByTestId('work-task-group-proposal-place'));
      await flush();
      expect(screen.getByTestId('work-task-group-ai-change').textContent).toContain('✓ Placed in Payments · Proposed by Jev · you confirmed');
      handlers.place_work = () => ({ ...proposed.task, group: { id: 'none', label: '', source: 'none' }, placement_version: 2 });
      await fireEvent.click(screen.getByTestId('work-task-group-ai-change-undo'));
      await flush();
      expect(calls('place_work')[1]).toEqual({ task_id: 'item:77', group: '', expected_version: 1 });
      expect(screen.queryByTestId('work-task-group-ai-change')).toBeNull();
    });

    it('shows nothing once a person placed the task', async () => {
      handlers.work_task = () => ({ ...proposed, task: { ...proposed.task, group: { id: 'label:Infra', label: 'Infra', source: 'manual' } } });
      render(WorkTaskDetail, { props: { taskId: 'item:77' } });
      await flush();
      expect(screen.queryByTestId('work-task-group-proposal')).toBeNull();
    });
  });

  // Redesign 1.5: one primary per view. A task has nothing destructive to
  // put last: its edits (Place, Assign org, Make a rule) each preview first.
  it('has one primary: the Work button', async () => {
    render(WorkTaskDetail, { props: { taskId: 'ABC-12' } });
    await flush();
    const primary = expectOnePrimary(screen.getByTestId('work-task-detail'));
    expect(primary.closest('[data-testid="work-button"]')).not.toBeNull();
  });

  it('is accessible', async () => {
    handlers.work_task = () => ({
      ...trackerTask,
      subtasks: [{ task_id: 'item:41', item_id: 41, key: 'TASK-41', title: 'SELECT stats', origin: 'manual', status: 'todo', live_sessions: 0 }],
      steps: [{ label: 'ABC-12 login', claude_session_id: 'c1', steps: [{ text: 'Read ABC-12', state: 'completed', at: 1 }] }],
    });
    const { container } = render(WorkTaskDetail, { taskId: 'item:12' });
    await flush();
    (screen.getByTestId('work-task-more') as HTMLDetailsElement).open = true;
    await flush();
    await expectAccessible(container);
  });
});

import { describe, it, expect, beforeEach } from 'vitest';
import { get } from 'svelte/store';
import {
  CONTROL_VIEWS,
  controlViews,
  defaultLayout,
  fleetFolds,
  fleetLine,
  isNativeTask,
  matchesQuery,
  startable,
  taskSection,
  tasksBySection,
  moveView,
  needsYouList,
  normalizeLayout,
  openElsewhere,
  selectView,
  shownViews,
  toggleView,
} from './control_views';
import { inboxQueue, proposalKey } from './inbox';
import { destination } from './destination';
import { missionOpenRequest } from './missions';
import { sidebarView, type WorkTask } from './work_view';
import { automationTab } from './automation';
import { session } from './hosts_fixture';

// Redesign step 9.4: Control's Views panel.

beforeEach(() => controlViews.set(defaultLayout()));

const ALL = CONTROL_VIEWS.filter((v) => v.landed).map((v) => v.id);

describe('control views layout', () => {
  it('starts on Needs you with three tabs pinned and the rest in "+" (Thread room)', () => {
    const l = defaultLayout();
    expect(l.order).toEqual(ALL);
    expect(shownViews(l).map((v) => v.id)).toEqual(['needs-you', 'session', 'prs']);
    expect(l.hidden).toEqual(ALL.filter((id) => !['needs-you', 'session', 'prs'].includes(id)));
    expect(l.active).toBe('needs-you');
    expect(l.open).toBe(true);
    // Every view is still there, Library (9.7) and Missions included.
    expect(ALL).toEqual(expect.arrayContaining(['library', 'missions', 'tasks', 'routines', 'today']));
  });

  it('makes a stored layout whole: unknown ids dropped, new views appended, a hidden active replaced', () => {
    const l = normalizeLayout({ order: ['today', 'bogus', 'today', 'library'], hidden: ['today', 'x'], active: 'today', open: false });
    expect(l.order).toEqual(['today', 'library', ...ALL.filter((id) => id !== 'today' && id !== 'library')]);
    expect(l.hidden).toEqual(['today']);
    expect(l.active).toBe('library');
    expect(l.open).toBe(false);
    expect(normalizeLayout('junk')).toEqual(defaultLayout());
  });

  it('"+" turns views off and on, and never the last one', () => {
    controlViews.set({ ...defaultLayout(), hidden: [] });
    toggleView('prs');
    expect(shownViews(get(controlViews)).map((v) => v.id)).toEqual(ALL.filter((id) => id !== 'prs'));
    for (const id of ALL) if (id !== 'prs' && id !== 'today') toggleView(id);
    expect(get(controlViews).active).toBe('today');
    toggleView('today');
    expect(shownViews(get(controlViews)).map((v) => v.id)).toEqual(['today']);
    toggleView('prs');
    expect(shownViews(get(controlViews)).map((v) => v.id)).toEqual(['prs', 'today']);
  });

  it('"+" reorders within the strip and stops at its ends', () => {
    moveView('today', -1);
    const i = ALL.indexOf('today');
    const want = [...ALL];
    [want[i - 1], want[i]] = [want[i], want[i - 1]];
    expect(get(controlViews).order).toEqual(want);
    moveView('needs-you', -1);
    expect(get(controlViews).order[0]).toBe('needs-you');
  });

  it('selecting a hidden view shows it and opens the column', () => {
    controlViews.update((l) => ({ ...l, open: false, hidden: ['prs'] }));
    selectView('prs');
    expect(get(controlViews)).toMatchObject({ active: 'prs', open: true, hidden: [] });
  });

  it('Needs you is the Inbox query itself', () => {
    expect(needsYouList).toBe(inboxQueue);
  });

  it('links open where the view lives', () => {
    destination.set('control');
    openElsewhere('tasks');
    expect(get(sidebarView)).toBe('work');
    expect(get(destination)).toBe('session');
    // Missions in Work is the Missions tab, not the Tasks one.
    missionOpenRequest.set(null);
    destination.set('control');
    openElsewhere('missions');
    expect(get(destination)).toBe('session');
    expect(get(missionOpenRequest)).toEqual({ id: null });
    missionOpenRequest.set(null);
    destination.set('control');
    openElsewhere('hosts');
    expect(get(destination)).toBe('accounts');
    destination.set('control');
    openElsewhere('routines');
    expect(get(destination)).toBe('automation');
    expect(get(automationTab)).toBe('routines');
  });
});

// Gap plan G3.10 (boards MissionControl, MCTasks).
describe('Needs you folds and search (G3.10)', () => {
  const now = 1_790_000_000;
  const opts = { idleSecs: 600, now };
  const since = now - 3600;
  const rows = [
    session('mac', 'asking', { claude_status: 'blocked' }),
    session('mac', 'busy', { claude_status: 'working', last_activity_at: now - 5 }),
    session('trn', 'busy-too', { claude_status: 'working', last_activity_at: now - 50 }),
    session('mac', 'quiet', { claude_status: 'idle', last_stop_at: now - 7200, last_activity_at: now - 7200 }),
    session('mac', 'shipped', { claude_status: 'idle', last_stop_at: now - 60, last_activity_at: now - 60 }),
  ];

  it('splits the fleet into Needs you, Running, Idle and Done today, and counts it', () => {
    const f = fleetFolds(rows, opts, '', since);
    expect(f.needs.map((s) => s.tmux_name)).toEqual(['asking']);
    expect(f.running.map((s) => s.tmux_name)).toEqual(['busy', 'busy-too']);
    expect(f.doneToday.map((s) => s.tmux_name)).toEqual(['shipped']);
    expect(f.idle.map((s) => s.tmux_name)).toEqual(['quiet']);
    expect(fleetLine(f)).toBe('1 needs you · 2 running · 1 idle · 1 done today');
    expect(fleetLine(fleetFolds([], opts))).toBe('Nothing running');
  });

  it('every state lands in a fold, and a wait that is not mine is no Needs you row (review w93)', () => {
    const more = [
      session('mac', 'unread', { claude_status: 'idle', started_at: now - 90_000, last_viewed_at: now - 90_000, last_stop_at: now - 80_000, last_activity_at: now - 80_000 }),
      session('mac', 'gone', { status: 'ghost', claude_status: 'idle', last_activity_at: now - 500 }),
      session('mac', 'theirs', { claude_status: 'blocked' }),
    ];
    const f = fleetFolds([...rows, ...more], opts, '', since, { mine: (s) => s.tmux_name !== 'theirs' });
    expect(f.needs.map((s) => s.tmux_name)).toEqual(['asking']);
    expect(f.done.map((s) => s.tmux_name)).toEqual(['unread']);
    expect(f.paused.map((s) => s.tmux_name)).toEqual(['gone']);
    expect(fleetLine(f)).toContain('1 done · 1 paused');
    // ...and it is not dropped: it waits on someone else (review w09-4).
    expect(f.others.map((s) => s.tmux_name)).toEqual(['theirs']);
    expect(fleetLine(f)).toContain('1 waiting on someone else');
    const all = [f.needs, f.proposed, f.running, f.idle, f.doneToday, f.done, f.paused, f.others].flat();
    expect(all).toHaveLength(rows.length + more.length);
    expect(new Set(all).size).toBe(all.length);
  });

  it('a "probably waiting" row set aside with Not waiting is an idle session, not gone (review w09-4)', () => {
    const jev = session('mac', 'maybe', { claude_status: 'idle', turn_outcome: 'asked', last_stop_at: now - 7200, last_activity_at: now - 7200 });
    expect(fleetFolds([jev], opts, '', since).proposed).toEqual([jev]);
    const f = fleetFolds([jev], opts, '', since, { setAside: new Set([proposalKey(jev)]) });
    expect(f.proposed).toEqual([]);
    expect(f.idle).toEqual([jev]);
    // Not mine to answer: the same.
    expect(fleetFolds([jev], opts, '', since, { mine: () => false }).idle).toEqual([jev]);
  });

  it('the search narrows every fold by name, host or prompt', () => {
    expect(fleetFolds(rows, opts, 'TRN', since).running.map((s) => s.tmux_name)).toEqual(['busy-too']);
    const f = fleetFolds(rows, opts, 'ship', since);
    expect([f.needs.length, f.running.length, f.idle.length, f.doneToday.length]).toEqual([0, 0, 0, 1]);
    expect(matchesQuery(session('mac', 'x', { last_prompt: 'Fix the login bug' }), 'login')).toBe(true);
  });
});

describe('Tasks view sections (G3.10)', () => {
  const now = 1_790_000_000;
  const t = (id: string, over: Partial<WorkTask> = {}): WorkTask => ({
    task_id: id,
    kind: 'local',
    item_id: Number(id.slice(5)),
    group: { id: 'g', label: 'g', source: 'none' },
    ...over,
  });

  it('puts each task in Needs you, In progress, Up next or Done this week', () => {
    const tasks = [
      t('item:1', { needs_you: true, stage: 'in_progress' }),
      t('item:2', { stage: 'in_progress', counts: { active: 1 } }),
      t('item:3', { stage: 'backlog' }),
      t('item:4', { stage: 'done', last_activity_at: now - 86_400 }),
      t('item:5', { stage: 'done', last_activity_at: now - 30 * 86_400 }),
      t('item:6', { stage: 'backlog', parent_task_id: 'item:3' }),
    ];
    const by = tasksBySection(tasks, { mine: false, claude: false }, now);
    expect(by.needs_you.map((x) => x.task_id)).toEqual(['item:1']);
    expect(by.in_progress.map((x) => x.task_id)).toEqual(['item:2']);
    expect(by.up_next.map((x) => x.task_id)).toEqual(['item:3']);
    expect(by.done_week.map((x) => x.task_id)).toEqual(['item:4']);
    expect(taskSection(tasks[4], now)).toBeNull();
    // A task with no session, marked Done now, counts by its own change (w47-1).
    expect(taskSection(t('item:7', { stage: 'done', last_activity_at: null, updated_at: now - 60 }), now)).toBe('done_week');
    // Claude: only tasks an agent session is on now.
    const claude = tasksBySection(tasks, { mine: false, claude: true }, now);
    expect(Object.values(claude).flat().map((x) => x.task_id)).toEqual(['item:2']);
  });

  it('Start new takes the tasks with no live session; Assign and Done only native items', () => {
    const tasks = [t('item:1'), t('item:2', { counts: { active: 1 } }), t('ref:X-1', { kind: 'ref', item_id: null, key: 'X-1' })];
    expect(startable(tasks).map((x) => x.task_id)).toEqual(['item:1', 'ref:X-1']);
    expect(tasks.filter(isNativeTask).map((x) => x.task_id)).toEqual(['item:1', 'item:2']);
  });
});

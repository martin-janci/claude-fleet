import { render, screen, fireEvent } from '@testing-library/svelte';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { tick } from 'svelte';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));

const { box, focus, enqueue, mission, getMission, decideCard } = vi.hoisted(() => {
  let subs: ((v: unknown) => void)[] = [];
  let value: { msgs: Record<number, unknown[]> } = { msgs: {} };
  return {
    box: {
      set(v: { msgs: Record<number, unknown[]> }) {
        value = v;
        for (const s of subs) s(v);
      },
      subscribe(fn: (v: unknown) => void) {
        subs.push(fn);
        fn(value);
        return () => (subs = subs.filter((s) => s !== fn));
      },
    },
    focus: vi.fn((..._a: unknown[]) => true),
    enqueue: vi.fn((..._a: unknown[]) => 'm1'),
    mission: vi.fn(),
    getMission: vi.fn(),
    decideCard: vi.fn(),
  };
});
vi.mock('./outbox', () => ({ outbox: { store: box, enqueue: (...a: unknown[]) => enqueue(...a) } }));
vi.mock('./missions', () => ({
  getMission: (...a: unknown[]) => getMission(...a),
  decideMissionCard: (...a: unknown[]) => decideCard(...a),
}));
// Thread room: a receipt's session and mission open in Control's right panel.
vi.mock('./control_room', () => ({
  openInControl: (...a: unknown[]) => focus(...a),
  openMissionInControl: (...a: unknown[]) => mission(...a),
}));

import { invoke as mockedInvoke } from '@tauri-apps/api/core';
import ControlRouteReceipts from './ControlRouteReceipts.svelte';
import { resetReceiptsForTests } from './control_route';
import { sessions, type SessionRow } from './sessions';

// Redesign step 9.9 (Jev K2): the receipt under a message sent in Control.

const inv = mockedInvoke as ReturnType<typeof vi.fn>;
const TARGETS = [
  { kind: 'mission', id: 3, name: 'Hub federation v2' },
  { kind: 'session', id: 9, name: 'fed-v2' },
];
let route: unknown;

const msg = (id: string, text: string, state = 'sent') => ({ id, kind: 'prompt', text, state });

async function send(...m: unknown[]) {
  box.set({ msgs: { 1: m } });
  await tick();
  await tick();
  await tick();
}

beforeEach(() => {
  resetReceiptsForTests();
  box.set({ msgs: {} });
  focus.mockClear();
  enqueue.mockClear();
  mission.mockClear();
  getMission.mockReset();
  decideCard.mockReset();
  decideCard.mockResolvedValue({ ok: true, value: {} });
  sessions.set([{ id: 9, tmux_name: 'fed-v2', host_alias: 'mac', lost_at: null } as SessionRow]);
  inv.mockReset();
  route = {
    outcome: 'proposed',
    target: 'm3',
    proposal: { feature: 'control_route', value: 'm3', source: 'jev', confidence_pct: 86, run_id: 41 },
    targets: TARGETS,
    run_id: 41,
  };
  inv.mockImplementation(async (cmd: string) => (cmd === 'control_route_propose' ? route : true));
});

describe('Control routing receipts', () => {
  it('a sent message gets "About <mission> · Proposed by Jev · Change"', async () => {
    render(ControlRouteReceipts, { sessionId: 1 });
    await send(msg('a', 'How far did the federation handshake get?'));
    expect(inv).toHaveBeenCalledWith('control_route_propose', { text: 'How far did the federation handshake get?' });
    expect(screen.getByTestId('control-route-target').textContent).toBe('About Hub federation v2');
    expect(screen.getByTestId('control-route-proposed').textContent).toContain('Proposed by Jev');
    expect(screen.getByTestId('control-route-proposed').textContent).toContain('likely');
  });

  it('only messages sent while Control shows are routed, each once', async () => {
    box.set({ msgs: { 1: [msg('old', 'an earlier message about the federation')] } });
    render(ControlRouteReceipts, { sessionId: 1 });
    await tick();
    await send(msg('old', 'an earlier message about the federation'), msg('b', 'still sending this one', 'sending'));
    expect(inv).not.toHaveBeenCalled();
    await send(msg('b', 'still sending this one'));
    await send(msg('b', 'still sending this one', 'received'));
    expect(inv).toHaveBeenCalledTimes(1);
  });

  it('Change records the pick as the follow-up and shows it', async () => {
    render(ControlRouteReceipts, { sessionId: 1 });
    await send(msg('a', 'How far did the federation handshake get?'));
    await fireEvent.click(screen.getByTestId('control-route-proposed-change'));
    const choices = screen.getAllByTestId('control-route-choice');
    expect(choices.map((c) => c.textContent)).toEqual(['Hub federation v2', 'fed-v2']);
    await fireEvent.click(choices[1]);
    await tick();
    expect(inv).toHaveBeenCalledWith('control_route_follow', { runId: 41, chosen: 's9' });
    expect(screen.getByTestId('control-route-target').textContent).toBe('About fed-v2');
    // A second change updates the receipt but records nothing more.
    await fireEvent.click(screen.getByTestId('control-route-change'));
    await fireEvent.click(screen.getByTestId('control-route-choice-control'));
    await tick();
    expect(screen.getByTestId('control-route-target').textContent).toBe('For Control itself');
    expect(inv.mock.calls.filter((c) => c[0] === 'control_route_follow')).toHaveLength(1);
  });

  it('a short message asks instead, with nothing pre-selected', async () => {
    route = { outcome: 'ask', targets: TARGETS };
    render(ControlRouteReceipts, { sessionId: 1 });
    await send(msg('a', 'yes, that one'));
    expect(screen.getByTestId('control-route-ask').textContent).toBe('Which mission or session is this about?');
    expect(screen.queryByTestId('control-route-proposed')).toBeNull();
    await fireEvent.click(screen.getAllByTestId('control-route-choice')[0]);
    await tick();
    // No run behind a rule's question: nothing to record.
    expect(inv.mock.calls.some((c) => c[0] === 'control_route_follow')).toBe(false);
    expect(screen.getByTestId('control-route-target').textContent).toBe('About Hub federation v2');
  });

  it('many targets stay one row: three chips, Control itself, and All N opening the rest', async () => {
    const many = Array.from({ length: 40 }, (_, i) => ({ kind: i < 2 ? 'mission' : 'session', id: i + 1, name: `target-${i + 1}` }));
    route = { outcome: 'ask', targets: many };
    render(ControlRouteReceipts, { sessionId: 1 });
    await send(msg('a', 'yes, that one'));
    expect(screen.getAllByTestId('control-route-choice').map((c) => c.textContent)).toEqual(['target-1', 'target-2', 'target-3']);
    const more = screen.getByTestId('control-route-more');
    expect(more.textContent).toBe('All 40');
    expect(screen.queryByTestId('control-route-menu')).toBeNull();
    await fireEvent.click(more);
    await tick();
    expect(screen.getAllByTestId('control-route-option')).toHaveLength(40);
    const filter = screen.getByTestId('control-route-filter');
    await fireEvent.input(filter, { target: { value: 'target-37' } });
    await tick();
    expect(screen.getAllByTestId('control-route-option').map((o) => o.textContent?.trim())).toEqual(['target-37']);
    expect(screen.queryByTestId('control-route-option-control')).toBeNull();
    await fireEvent.keyDown(filter, { key: 'Enter' });
    await tick();
    expect(screen.getByTestId('control-route-target').textContent).toBe('About target-37');
    expect(screen.queryByTestId('control-route-menu')).toBeNull();
  });

  it('four targets or fewer are all chips, with no All N', async () => {
    route = { outcome: 'ask', targets: [1, 2, 3, 4].map((id) => ({ kind: 'session', id, name: `s-${id}` })) };
    render(ControlRouteReceipts, { sessionId: 1 });
    await send(msg('a', 'yes, that one'));
    expect(screen.getAllByTestId('control-route-choice')).toHaveLength(4);
    expect(screen.queryByTestId('control-route-more')).toBeNull();
  });

  it('a short list opens without a filter', async () => {
    route = { outcome: 'ask', targets: [1, 2, 3, 4, 5].map((id) => ({ kind: 'session', id, name: `s-${id}` })) };
    render(ControlRouteReceipts, { sessionId: 1 });
    await send(msg('a', 'yes, that one'));
    await fireEvent.click(screen.getByTestId('control-route-more'));
    await tick();
    expect(screen.queryByTestId('control-route-filter')).toBeNull();
    await fireEvent.click(screen.getByTestId('control-route-option-control'));
    await tick();
    expect(screen.getByTestId('control-route-target').textContent).toBe('For Control itself');
  });

  describe('the All N list at the sizes the hub sends (review w25-7)', () => {
    const SIX = [1, 2, 3, 4, 5, 6].map((id) => ({ kind: id < 3 ? 'mission' : 'session', id, name: `t-${id}` }));
    async function openList() {
      route = { outcome: 'ask', targets: SIX };
      render(ControlRouteReceipts, { sessionId: 1 });
      await send(msg('a', 'yes, that one'));
      const more = screen.getByTestId('control-route-more');
      await fireEvent.click(more);
      await tick();
      await tick();
      return more;
    }

    it('opens with focus on the listbox, which names the highlighted row (w25-5)', async () => {
      await openList();
      const list = screen.getByRole('listbox');
      expect(document.activeElement).toBe(list);
      const active = list.getAttribute('aria-activedescendant');
      expect(active).toBeTruthy();
      expect(document.getElementById(active!)?.textContent?.trim()).toBe('t-1');
    });

    it('ArrowDown twice and Enter pick the third row, and focus lands on Change (w25-6)', async () => {
      await openList();
      const list = screen.getByRole('listbox');
      await fireEvent.keyDown(list, { key: 'ArrowDown' });
      await fireEvent.keyDown(list, { key: 'ArrowDown' });
      await tick();
      expect(document.getElementById(list.getAttribute('aria-activedescendant')!)?.textContent?.trim()).toBe('t-3');
      await fireEvent.keyDown(list, { key: 'Enter' });
      await tick();
      await tick();
      expect(screen.getByTestId('control-route-target').textContent).toBe('About t-3');
      expect(document.activeElement).toBe(screen.getByTestId('control-route-change'));
      // Change puts the picker back and focus on its first chip.
      await fireEvent.click(screen.getByTestId('control-route-change'));
      await tick();
      await tick();
      expect(document.activeElement).toBe(screen.getAllByTestId('control-route-choice')[0]);
    });

    it('End and Home move to the ends; Escape closes, focuses All N and stays inside', async () => {
      const more = await openList();
      const list = screen.getByRole('listbox');
      await fireEvent.keyDown(list, { key: 'End' });
      await tick();
      expect(list.getAttribute('aria-activedescendant')).toContain('control');
      await fireEvent.keyDown(list, { key: 'Home' });
      await tick();
      expect(document.getElementById(list.getAttribute('aria-activedescendant')!)?.textContent?.trim()).toBe('t-1');
      const onWindow = vi.fn();
      window.addEventListener('keydown', onWindow);
      await fireEvent.keyDown(list, { key: 'Escape' });
      window.removeEventListener('keydown', onWindow);
      await tick();
      expect(screen.queryByTestId('control-route-menu')).toBeNull();
      expect(document.activeElement).toBe(more);
      expect(onWindow).not.toHaveBeenCalled();
    });

    it('a pointerdown outside closes it', async () => {
      await openList();
      await fireEvent.pointerDown(document.body);
      await tick();
      expect(screen.queryByTestId('control-route-menu')).toBeNull();
    });

    it('Tab out of the list closes it (w25-4)', async () => {
      await openList();
      const list = screen.getByRole('listbox');
      const dismiss = screen.getByTestId('control-route-dismiss');
      await fireEvent.focusOut(list, { relatedTarget: dismiss });
      await tick();
      expect(screen.queryByTestId('control-route-menu')).toBeNull();
    });
  });

  it('a newer question replaces an unanswered older one, and quotes its message', async () => {
    route = { outcome: 'ask', targets: TARGETS };
    render(ControlRouteReceipts, { sessionId: 1 });
    await send(msg('a', 'yes, that one'));
    await send(msg('a', 'yes, that one'), msg('b', 'Zaloz tie meeting tasky'));
    expect(screen.getAllByTestId('control-route-ask')).toHaveLength(1);
    expect(screen.getByTestId('control-route-quote').textContent).toBe('“Zaloz tie meeting tasky”');
  });

  it('an answered question stays when a new one comes', async () => {
    route = { outcome: 'ask', targets: TARGETS };
    render(ControlRouteReceipts, { sessionId: 1 });
    await send(msg('a', 'yes, that one'));
    await fireEvent.click(screen.getAllByTestId('control-route-choice')[0]);
    await tick();
    await send(msg('a', 'yes, that one'), msg('b', 'and this'));
    expect(screen.getAllByTestId('control-route-receipt')).toHaveLength(2);
    expect(screen.getByTestId('control-route-target').textContent).toBe('About Hub federation v2');
    expect(screen.getAllByTestId('control-route-ask')).toHaveLength(1);
  });

  it('a question it asks can be dismissed without answering', async () => {
    route = { outcome: 'ask', targets: TARGETS };
    render(ControlRouteReceipts, { sessionId: 1 });
    await send(msg('a', 'yes, that one'));
    await fireEvent.click(screen.getByTestId('control-route-dismiss'));
    await tick();
    expect(screen.queryByTestId('control-route-receipt')).toBeNull();
    expect(inv.mock.calls.some((c) => c[0] === 'control_route_follow')).toBe(false);
  });

  it('opening a proposed session confirms it', async () => {
    route = { ...(route as object), target: 's9', proposal: { value: 's9', source: 'jev', confidence_pct: 70 } };
    render(ControlRouteReceipts, { sessionId: 1 });
    await send(msg('a', 'what is fed-v2 stuck on right now'));
    await fireEvent.click(screen.getByTestId('control-route-target'));
    await tick();
    expect(focus).toHaveBeenCalledWith(9, 'fed-v2');
    expect(inv).toHaveBeenCalledWith('control_route_follow', { runId: 41, chosen: 's9' });
  });

  it('none shows nothing', async () => {
    route = { outcome: 'none', targets: [] };
    render(ControlRouteReceipts, { sessionId: 1 });
    await send(msg('a', 'please summarise the fleet for me'));
    expect(screen.queryByTestId('control-route-receipts')).toBeNull();
  });

  // Gap plan G3.9: the receipt hands the message on, on the person's press.
  it('a session receipt hands the message on and then says where it went', async () => {
    route = { ...(route as object), target: 's9', proposal: { value: 's9', source: 'jev', confidence_pct: 70 } };
    render(ControlRouteReceipts, { sessionId: 1 });
    await send(msg('a', 'rebase fed-v2 on main'));
    expect(enqueue).not.toHaveBeenCalled();
    expect(screen.getByTestId('control-route-send').textContent).toBe('↳ Send to fed-v2');
    await fireEvent.click(screen.getByTestId('control-route-send'));
    await tick();
    expect(enqueue).toHaveBeenCalledWith(
      { id: 9, host_alias: 'mac', tmux_name: 'fed-v2' },
      { kind: 'prompt', text: 'rebase fed-v2 on main' },
    );
    expect(inv).toHaveBeenCalledWith('control_route_follow', { runId: 41, chosen: 's9' });
    const handed = screen.getByTestId('control-route-handed');
    expect(handed.textContent).toBe('↳ Sent to session fed-v2 ↗');
    expect(screen.queryByTestId('control-route-send')).toBeNull();
    await fireEvent.click(handed);
    expect(focus).toHaveBeenCalledWith(9, 'fed-v2');
  });

  it('a session that is gone takes nothing and says so', async () => {
    sessions.set([]);
    route = { ...(route as object), target: 's9', proposal: { value: 's9', source: 'jev', confidence_pct: 70 } };
    render(ControlRouteReceipts, { sessionId: 1 });
    await send(msg('a', 'rebase fed-v2 on main'));
    await fireEvent.click(screen.getByTestId('control-route-send'));
    await tick();
    expect(enqueue).not.toHaveBeenCalled();
    expect(screen.getByTestId('control-route-send-error').textContent).toBe('fed-v2 is no longer running.');
  });

  it('a mission receipt opens the mission, and Send answers its open question (G7.8)', async () => {
    getMission.mockResolvedValue({
      ok: true,
      value: {
        plan: {
          cards: [
            { id: 70, kind: 'create', state: 'open', created_at: 1 },
            { id: 72, kind: 'ask', state: 'open', created_at: 5 },
            { id: 71, kind: 'ask', state: 'open', created_at: 3 },
          ],
        },
      },
    });
    render(ControlRouteReceipts, { sessionId: 1 });
    await send(msg('a', 'Use the staging hub for the handshake'));
    await fireEvent.click(screen.getByTestId('control-route-target'));
    expect(mission).toHaveBeenCalledWith(3);
    expect(screen.getByTestId('control-route-send').textContent).toBe('↳ Send to Hub federation v2');
    await fireEvent.click(screen.getByTestId('control-route-send'));
    await tick();
    await tick();
    expect(decideCard).toHaveBeenCalledWith(71, true, 'Use the staging hub for the handshake');
    expect(enqueue).not.toHaveBeenCalled();
    expect(screen.getByTestId('control-route-handed').textContent).toBe('↳ Sent to mission Hub federation v2 ↗');
  });

  // Review w27-8: the mission path awaits before it marks the receipt.
  it('a second press while a mission hand-on is on its way sends nothing more', async () => {
    let answer: (v: unknown) => void = () => {};
    getMission.mockReset();
    decideCard.mockReset();
    getMission.mockImplementation(() => new Promise((res) => (answer = res)));
    decideCard.mockResolvedValue({ ok: true, value: null });
    render(ControlRouteReceipts, { sessionId: 1 });
    await send(msg('a', 'Use the staging hub for the handshake'));
    const btn = screen.getByTestId('control-route-send') as HTMLButtonElement;
    await fireEvent.click(btn);
    await tick();
    expect(btn.disabled).toBe(true);
    await fireEvent.click(btn);
    await tick();
    expect(getMission).toHaveBeenCalledTimes(1);
    answer({ ok: true, value: { plan: { cards: [{ id: 71, kind: 'ask', state: 'open', created_at: 3 }] } } });
    await tick();
    await tick();
    await tick();
    expect(decideCard).toHaveBeenCalledTimes(1);
  });

  it('a mission with no open question takes nothing and says so', async () => {
    getMission.mockResolvedValue({ ok: true, value: { plan: { cards: [] } } });
    render(ControlRouteReceipts, { sessionId: 1 });
    await send(msg('a', 'How far did the federation handshake get?'));
    await fireEvent.click(screen.getByTestId('control-route-send'));
    await tick();
    await tick();
    expect(decideCard).not.toHaveBeenCalled();
    expect(screen.getByTestId('control-route-send-error').textContent).toBe(
      'Hub federation v2 has no open question to answer; open it to steer it.',
    );
  });
});

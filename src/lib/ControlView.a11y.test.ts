// Control (redesign step 9.1), as a Thread room (2026-10-14): its threads
// column, the chat and the panel beside it, through the axe and audit checks.
import { render, screen, fireEvent } from '@testing-library/svelte';
import { describe, it, expect, beforeEach, afterEach, vi } from 'vitest';
import { tick } from 'svelte';

const invoke = vi.hoisted(() => vi.fn(async (..._a: unknown[]): Promise<unknown> => { throw { code: 'E_TEST', message: 'no backend' }; }));
vi.mock('@tauri-apps/api/core', () => ({ invoke }));
vi.mock('./ConversationPanel.svelte', () => ({ default: () => ({}) }));

import ControlView from './ControlView.svelte';
import { controlViews, defaultLayout } from './control_views';
import { get } from 'svelte/store';
import { controlTab } from './control';
import { sessions } from './sessions';
import { operatorError, operatorHost, operatorState, operatorSession } from './operator';
import { session } from './hosts_fixture';
import { expectAccessible } from './a11y_check';

const asking = session('mac', 'asking', { claude_status: 'blocked', last_prompt: 'Fix the login bug' });

beforeEach(() => {
  controlViews.set(defaultLayout());
  controlTab.set('chat');
  sessions.set([asking, session('mac', 'busy', { claude_status: 'working' })]);
  operatorState.set('ready');
  operatorSession.set(session('local', 'fleet-operator', { id: 7 }));
});
afterEach(() => {
  sessions.set([]);
  operatorSession.set(null);
});

describe('ControlView', () => {
  it('the Thread room (threads, chat, the panel) and Today on the right are accessible', async () => {
    const { container } = render(ControlView, { isMac: false });
    expect(screen.getByTestId('control-views')).toBeTruthy();
    expect(screen.getByTestId('control-threads')).toBeTruthy();
    await expectAccessible(container);
    await fireEvent.click(screen.getByTestId('control-overview'));
    for (let i = 0; i < 5; i++) await tick();
    await expectAccessible(container);
  });

  it('Overview opens the Today briefing beside the chat, even when the panel was closed (UX audit C3)', async () => {
    controlViews.set({ ...defaultLayout(), open: false, hidden: ['today'] });
    render(ControlView, { isMac: false });
    await fireEvent.click(screen.getByTestId('control-overview'));
    const l = get(controlViews);
    expect(l.open).toBe(true);
    expect(l.active).toBe('today');
    expect(l.hidden).not.toContain('today');
    expect(screen.getByTestId('control-overview').getAttribute('aria-pressed')).toBe('true');
  });

  it('Restart asks once, then restarts the agent’s session (Martin, 2026-12-09)', async () => {
    invoke.mockClear();
    render(ControlView, { isMac: false });
    await fireEvent.click(screen.getByTestId('control-restart'));
    await tick();
    expect(screen.getByTestId('control-restart-ask')).toBeTruthy();
    // Focus follows the swap (review w02-6), and Escape cancels.
    expect(document.activeElement).toBe(screen.getByTestId('control-restart-confirm'));
    expect(invoke.mock.calls.some((c) => c[0] === 'restart_session')).toBe(false);
    await fireEvent.keyDown(screen.getByTestId('control-restart-confirm'), { key: 'Escape' });
    await tick();
    expect(screen.queryByTestId('control-restart-ask')).toBeNull();
    expect(document.activeElement).toBe(screen.getByTestId('control-restart'));
    await fireEvent.click(screen.getByTestId('control-restart'));
    await fireEvent.click(screen.getByTestId('control-restart-cancel'));
    expect(screen.queryByTestId('control-restart-ask')).toBeNull();
    await fireEvent.click(screen.getByTestId('control-restart'));
    await fireEvent.click(screen.getByTestId('control-restart-confirm'));
    for (let i = 0; i < 8; i++) await tick();
    const call = invoke.mock.calls.find((c) => c[0] === 'restart_session');
    expect(call?.[1]).toMatchObject({ args: { host_alias: 'local', name: 'fleet-operator' } });
    // The backend refused: the header says so beside the button (w19-6).
    expect(screen.getByTestId('control-restart-error').textContent).toContain('Restart failed');
    // ...and the line goes once the error is cleared elsewhere: Restart
    // anyway from the toast, a later read (reviews w02-5, w17-5).
    operatorError.set(null);
    await tick();
    expect(screen.queryByTestId('control-restart-error')).toBeNull();
  });

  it('a Restart that works leaves no error and gives the button back (review w19-6)', async () => {
    const live = session('local', 'fleet-operator', { id: 7 });
    invoke.mockImplementation(async (cmd: unknown) => {
      if (cmd === 'restart_session') return null;
      if (cmd === 'operator_status') return { ready: true, session: live, blocked: null, host: 'local' };
      throw { code: 'E_TEST', message: 'no backend' };
    });
    try {
      render(ControlView, { isMac: false });
      await fireEvent.click(screen.getByTestId('control-restart'));
      await fireEvent.click(screen.getByTestId('control-restart-confirm'));
      for (let i = 0; i < 8; i++) await tick();
      expect(invoke.mock.calls.some((c) => c[0] === 'restart_session')).toBe(true);
      expect(screen.queryByTestId('control-restart-error')).toBeNull();
      const b = screen.getByTestId('control-restart');
      expect(b.textContent).toBe('Restart');
      expect(b.hasAttribute('disabled')).toBe(false);
    } finally {
      invoke.mockImplementation(async () => {
        throw { code: 'E_TEST', message: 'no backend' };
      });
    }
  });

  it('the header names the host Control runs on, not its pinned home (reviews w02-4, w17-5)', () => {
    operatorHost.set('htz');
    try {
      render(ControlView, { isMac: false });
      expect(screen.getByTestId('control-chat-title').nextElementSibling?.textContent).toBe('Control on local');
      expect(screen.getByTestId('control-restart').getAttribute('title')).toContain('on local');
    } finally {
      operatorHost.set('local');
    }
  });

  it('before the agent has a session Restart is not offered, the Login chip is (reviews w02-7, w17-7)', () => {
    operatorSession.set(null);
    operatorState.set('absent');
    render(ControlView, { isMac: false });
    expect(screen.queryByTestId('control-restart')).toBeNull();
    expect(screen.getByTestId('control-login')).toBeTruthy();
  });

  it('no Login chip while the Control API is off', () => {
    operatorState.set('no_mcp');
    render(ControlView, { isMac: false });
    expect(screen.queryByTestId('control-login')).toBeNull();
  });
});

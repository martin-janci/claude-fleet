// Control's login chosen by hand (Martin, 2026-12-12): the chip says
// Automatic or the pinned login; the menu lists Automatic, the logins Control
// can take and the ones it cannot; a pick calls `operator_login set`, and
// Automatic `operator_login auto`.
import { render, screen, fireEvent } from '@testing-library/svelte';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { tick } from 'svelte';

const invoke = vi.fn();
vi.mock('@tauri-apps/api/core', () => ({ invoke: (...a: unknown[]) => invoke(...a) }));
import ControlLoginPicker from './ControlLoginPicker.svelte';
import { operatorPinned, sameLogin, loginLabel } from './operator';
import { expectAccessible } from './a11y_check';

const settle = async () => {
  for (let i = 0; i < 4; i++) await tick();
};

const VIEW = {
  pinned: null,
  current: null,
  choices: [
    { host_alias: 'mac', profile: 'work', account_uuid: 'a1', email: 'w@x.io', used_pct: 20 },
    { host_alias: 'htz', profile: null, account_uuid: 'a2', used_pct: 50 },
  ],
  unavailable: [{ host_alias: 'mac', profile: null, host: false, why: 'at its limit' }],
};

beforeEach(() => {
  invoke.mockReset();
  operatorPinned.set(null);
});

describe('ControlLoginPicker', () => {
  it('lists Automatic, the choices and the unavailable logins, and passes axe', async () => {
    invoke.mockResolvedValueOnce(VIEW);
    const { container } = render(ControlLoginPicker);
    expect(screen.getByTestId('control-login').textContent).toContain('Automatic');
    await fireEvent.click(screen.getByTestId('control-login'));
    await settle();
    expect(invoke).toHaveBeenCalledWith('operator_login', { action: 'list' });
    expect(screen.getByTestId('control-login-auto').getAttribute('aria-checked')).toBe('true');
    expect(screen.getAllByTestId('control-login-choice').map((b) => b.textContent)).toEqual([
      expect.stringContaining('mac · work'),
      expect.stringContaining('htz · own login'),
    ]);
    const off = screen.getByTestId('control-login-unavailable');
    expect(off.hasAttribute('disabled')).toBe(true);
    expect(off.textContent).toContain('at its limit');
    await expectAccessible(container);
  });

  it('a pick pins the login and Automatic clears it', async () => {
    invoke.mockImplementation(async (cmd: string, args?: { action?: string }) => {
      if (cmd === 'operator_login' && args?.action === 'list') return VIEW;
      if (cmd === 'operator_login' && args?.action === 'set') return { ...VIEW, pinned: { host_alias: 'mac', profile: 'work' } };
      if (cmd === 'operator_login' && args?.action === 'auto') return VIEW;
      if (cmd === 'operator_status')
        return { ready: true, session: null, blocked: null, pinned: args ? null : null };
      return null;
    });
    render(ControlLoginPicker);
    await fireEvent.click(screen.getByTestId('control-login'));
    await settle();
    await fireEvent.click(screen.getAllByTestId('control-login-choice')[0]);
    await settle();
    expect(invoke).toHaveBeenCalledWith('operator_login', { action: 'set', hostAlias: 'mac', profile: 'work' });
    expect(screen.queryByTestId('control-login-menu')).toBeNull();

    operatorPinned.set({ host_alias: 'mac', profile: 'work' });
    await settle();
    expect(screen.getByTestId('control-login').textContent).toContain('mac · work');
    await fireEvent.click(screen.getByTestId('control-login'));
    await settle();
    await fireEvent.click(screen.getByTestId('control-login-auto'));
    await settle();
    expect(invoke).toHaveBeenCalledWith('operator_login', { action: 'auto' });
  });

  it('a refused pick says why and keeps the menu open', async () => {
    invoke.mockImplementation(async (cmd: string, args?: { action?: string }) => {
      if (args?.action === 'list') return VIEW;
      if (args?.action === 'set') throw { code: 'E_INVALID_STATE', message: 'Control cannot run on htz' };
      if (cmd === 'operator_status') return { ready: true, session: null, blocked: null };
      return null;
    });
    render(ControlLoginPicker);
    await fireEvent.click(screen.getByTestId('control-login'));
    await settle();
    await fireEvent.click(screen.getAllByTestId('control-login-choice')[1]);
    await settle();
    expect(screen.getByTestId('control-login-error').textContent).toContain('htz');
    expect(screen.getByTestId('control-login-menu')).toBeTruthy();
  });

  it('labels and compares logins', () => {
    expect(loginLabel({ host_alias: 'mac', profile: null })).toBe('mac · own login');
    expect(sameLogin({ host_alias: 'a', profile: null }, { host_alias: 'a', profile: null })).toBe(true);
    expect(sameLogin({ host_alias: 'a', profile: 'x' }, { host_alias: 'a', profile: null })).toBe(false);
    expect(sameLogin(null, { host_alias: 'a', profile: null })).toBe(false);
  });
});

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
import { operatorAccount, operatorPinned, sameLogin, loginLabel } from './operator';
import { toasts } from './toasts';
import { get } from 'svelte/store';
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
  operatorAccount.set(null);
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
    // The hub's own state: what `set` stored is what status answers after.
    let pinned: { host_alias: string; profile: string | null } | null = null;
    invoke.mockImplementation(async (cmd: string, args?: { action?: string }) => {
      if (cmd === 'operator_login' && args?.action === 'list') return { ...VIEW, pinned };
      if (cmd === 'operator_login' && args?.action === 'set') {
        pinned = { host_alias: 'mac', profile: 'work' };
        return { ...VIEW, pinned };
      }
      if (cmd === 'operator_login' && args?.action === 'auto') {
        pinned = null;
        return VIEW;
      }
      if (cmd === 'operator_status') return { ready: true, session: null, blocked: null, pinned };
      return null;
    });
    render(ControlLoginPicker);
    await fireEvent.click(screen.getByTestId('control-login'));
    await settle();
    await fireEvent.click(screen.getAllByTestId('control-login-choice')[0]);
    await settle();
    expect(invoke).toHaveBeenCalledWith('operator_login', { action: 'set', hostAlias: 'mac', profile: 'work' });
    expect(screen.queryByTestId('control-login-menu')).toBeNull();

    expect(screen.getByTestId('control-login').textContent).toContain('mac · work');
    await fireEvent.click(screen.getByTestId('control-login'));
    await settle();
    // The checked item takes the focus, not the first one.
    expect(document.activeElement).toBe(screen.getAllByTestId('control-login-choice')[0]);
    await fireEvent.click(screen.getByTestId('control-login-auto'));
    await settle();
    expect(invoke).toHaveBeenCalledWith('operator_login', { action: 'auto' });
    expect(screen.getByTestId('control-login').textContent).toContain('Automatic');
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

  it('a pick that failed can be tried again, also when the hub kept the pin (reviews w02-1, w17-2)', async () => {
    // An older hub stores the pin before the restart, so after the failure
    // the pin IS the chosen login while Control still runs elsewhere.
    const pin = { host_alias: 'mac', profile: 'work' };
    const current = { host_alias: 'htz', profile: null, account_uuid: 'a2', email: null, used_pct: 50, state: 'ok', label: null };
    let sets = 0;
    invoke.mockImplementation(async (cmd: string, args?: { action?: string }) => {
      if (args?.action === 'list') return { ...VIEW, pinned: sets ? pin : null, current };
      if (args?.action === 'set') {
        sets++;
        throw { code: 'E_SSH', message: 'mac did not answer' };
      }
      if (cmd === 'operator_status') return { ready: true, session: null, blocked: null, pinned: sets ? pin : null, account: current };
      return null;
    });
    render(ControlLoginPicker);
    await fireEvent.click(screen.getByTestId('control-login'));
    await settle();
    await fireEvent.click(screen.getAllByTestId('control-login-choice')[0]);
    await settle();
    expect(screen.getByTestId('control-login-error').textContent).toContain('SSH');
    await fireEvent.click(screen.getAllByTestId('control-login-choice')[0]);
    await settle();
    expect(sets).toBe(2);
    expect(screen.getByTestId('control-login-menu')).toBeTruthy();
  });

  it('the menu takes the pin from the list it just read (reviews w02-2, w16-2, w17-3)', async () => {
    // Another device pinned a login: no row changed, the store still says
    // Automatic. Automatic must then send `auto`, not close as "already so".
    invoke.mockImplementation(async (cmd: string, args?: { action?: string }) => {
      if (args?.action === 'list') return { ...VIEW, pinned: { host_alias: 'htz', profile: null } };
      if (args?.action === 'auto') return VIEW;
      if (cmd === 'operator_status') return { ready: true, session: null, blocked: null, pinned: null };
      return null;
    });
    render(ControlLoginPicker);
    expect(screen.getByTestId('control-login').textContent).toContain('Automatic');
    await fireEvent.click(screen.getByTestId('control-login'));
    await settle();
    expect(screen.getByTestId('control-login').textContent).toContain('htz · own login');
    expect(screen.getByTestId('control-login-auto').getAttribute('aria-checked')).toBe('false');
    expect(screen.getAllByTestId('control-login-choice')[1].getAttribute('aria-checked')).toBe('true');
    await fireEvent.click(screen.getByTestId('control-login-auto'));
    await settle();
    expect(invoke).toHaveBeenCalledWith('operator_login', { action: 'auto' });
  });

  it('a list that fails offers no stale choices under its error (review w02-2)', async () => {
    invoke.mockResolvedValueOnce(VIEW);
    render(ControlLoginPicker);
    await fireEvent.click(screen.getByTestId('control-login'));
    await settle();
    await fireEvent.click(screen.getByTestId('control-login'));
    invoke.mockRejectedValueOnce({ code: 'E_HUB_UNREACHABLE', message: 'no hub' });
    await fireEvent.click(screen.getByTestId('control-login'));
    await settle();
    expect(screen.getByTestId('control-login-error')).toBeTruthy();
    expect(screen.queryAllByTestId('control-login-choice')).toEqual([]);
  });

  it('a switch that fails after the menu was closed is still said (reviews w02-3, w17-1)', async () => {
    let fail: (e: unknown) => void = () => {};
    invoke.mockImplementation(async (cmd: string, args?: { action?: string }) => {
      if (args?.action === 'list') return VIEW;
      if (args?.action === 'set') return new Promise((_, rej) => (fail = rej));
      if (cmd === 'operator_status') return { ready: true, session: null, blocked: null };
      return null;
    });
    toasts.set([]);
    render(ControlLoginPicker);
    const chip = screen.getByTestId('control-login');
    await fireEvent.click(chip);
    await settle();
    await fireEvent.click(screen.getAllByTestId('control-login-choice')[0]);
    await settle();
    expect(chip.textContent).toContain('switching');
    // The person clicks into the chat while the move runs.
    const elsewhere = document.createElement('input');
    document.body.appendChild(elsewhere);
    await fireEvent.pointerDown(elsewhere);
    elsewhere.focus();
    expect(screen.queryByTestId('control-login-menu')).toBeNull();
    fail({ code: 'E_SSH', message: 'mac did not answer' });
    await settle();
    await settle();
    expect(get(toasts).some((t) => t.message.includes("Couldn't change Control's login"))).toBe(true);
    // ...and nothing took the focus from where they were typing.
    expect(document.activeElement).toBe(elsewhere);
    elsewhere.remove();
  });

  it('a device that may not choose sees the rows read-only, with why (review w02-8)', async () => {
    invoke.mockResolvedValueOnce({ ...VIEW, can_choose: false });
    render(ControlLoginPicker);
    await fireEvent.click(screen.getByTestId('control-login'));
    await settle();
    expect(screen.getByTestId('control-login-auto').hasAttribute('disabled')).toBe(true);
    for (const b of screen.getAllByTestId('control-login-choice')) expect(b.hasAttribute('disabled')).toBe(true);
    expect(screen.getByTestId('control-login-readonly').textContent).toContain("fleet's admin");
    expect(invoke).toHaveBeenCalledTimes(1);
  });

  it('a device the hub refuses the list to sees the read-only note, not an error (review w24-1)', async () => {
    invoke.mockRejectedValueOnce({ code: 'E_FORBIDDEN', message: "Control's login is Control's and its owner's" });
    render(ControlLoginPicker);
    await fireEvent.click(screen.getByTestId('control-login'));
    await settle();
    expect(screen.queryByTestId('control-login-error')).toBeNull();
    expect(screen.getByTestId('control-login-readonly')).toBeTruthy();
    expect(screen.getByTestId('control-login-auto').hasAttribute('disabled')).toBe(true);
  });

  it('Automatic waits for the list: not known yet is not may-choose (review w24-1)', async () => {
    let answer: (v: unknown) => void = () => {};
    invoke.mockImplementationOnce(() => new Promise((res) => (answer = res)));
    render(ControlLoginPicker);
    await fireEvent.click(screen.getByTestId('control-login'));
    await settle();
    expect(screen.getByTestId('control-login-auto').hasAttribute('disabled')).toBe(true);
    answer(VIEW);
    await settle();
    expect(screen.getByTestId('control-login-auto').hasAttribute('disabled')).toBe(false);
  });

  it('a refused pick reads the list again, so the menu shows what is true now (review w24-4)', async () => {
    let lists = 0;
    invoke.mockImplementation(async (cmd: string, args?: { action?: string }) => {
      if (args?.action === 'list') {
        lists++;
        return lists === 1 ? VIEW : { ...VIEW, choices: [VIEW.choices[1]] };
      }
      if (args?.action === 'set') throw { code: 'E_INVALID_STATE', message: 'mac · work is at its limit' };
      if (cmd === 'operator_status') return { ready: true, session: null, blocked: null };
      return null;
    });
    render(ControlLoginPicker);
    await fireEvent.click(screen.getByTestId('control-login'));
    await settle();
    expect(screen.getAllByTestId('control-login-choice')).toHaveLength(2);
    await fireEvent.click(screen.getAllByTestId('control-login-choice')[0]);
    await settle();
    await settle();
    expect(lists).toBe(2);
    expect(screen.getByTestId('control-login-error').textContent).toContain('at its limit');
    expect(screen.getAllByTestId('control-login-choice').map((b) => b.textContent)).toEqual([expect.stringContaining('htz')]);
  });

  it('the re-list after a refused pick moves the marks and the chip too (review w45-4)', async () => {
    let lists = 0;
    const pinB = { host_alias: 'htz', profile: null };
    invoke.mockImplementation(async (_cmd: string, args?: { action?: string }) => {
      if (args?.action === 'list') {
        lists++;
        return lists === 1 ? VIEW : { ...VIEW, pinned: pinB, current: pinB };
      }
      if (args?.action === 'set') throw { code: 'E_CONFLICT', message: 'Control was moved to htz meanwhile; choose again' };
      return null;
    });
    render(ControlLoginPicker);
    await fireEvent.click(screen.getByTestId('control-login'));
    await settle();
    await fireEvent.click(screen.getAllByTestId('control-login-choice')[0]);
    await settle();
    await settle();
    expect(lists).toBe(2);
    expect(screen.getAllByTestId('control-login-choice')[1].getAttribute('aria-checked')).toBe('true');
    expect(screen.getByTestId('control-login-auto').getAttribute('aria-checked')).toBe('false');
    expect(screen.getByTestId('control-login').textContent).toContain('htz · own login');
  });

  it('a strict start the hub refused shows its own sentence, not "The host is offline" (review w48-3)', async () => {
    invoke.mockImplementation(async (_cmd: string, args?: { action?: string }) => {
      if (args?.action === 'list') return VIEW;
      if (args?.action === 'set') {
        throw {
          code: 'E_HOST_OFFLINE',
          message: 'Control cannot be started on htz now: the host must be reachable, in no org, with claude installed. Nothing was changed',
        };
      }
      return null;
    });
    render(ControlLoginPicker);
    await fireEvent.click(screen.getByTestId('control-login'));
    await settle();
    await fireEvent.click(screen.getAllByTestId('control-login-choice')[1]);
    await settle();
    const text = screen.getByTestId('control-login-error').textContent ?? '';
    expect(text).toContain('Nothing was changed.');
    expect(text).not.toContain('The host is offline');
  });

  it('ArrowDown on the chip enters the menu', async () => {
    invoke.mockResolvedValueOnce(VIEW);
    render(ControlLoginPicker);
    const chip = screen.getByTestId('control-login');
    await fireEvent.click(chip);
    await settle();
    chip.focus();
    await fireEvent.keyDown(chip, { key: 'ArrowDown' });
    expect(document.activeElement).toBe(screen.getByTestId('control-login-auto'));
  });

  it('labels and compares logins', () => {
    expect(loginLabel({ host_alias: 'mac', profile: null })).toBe('mac · own login');
    expect(sameLogin({ host_alias: 'a', profile: null }, { host_alias: 'a', profile: null })).toBe(true);
    expect(sameLogin({ host_alias: 'a', profile: 'x' }, { host_alias: 'a', profile: null })).toBe(false);
    expect(sameLogin(null, { host_alias: 'a', profile: null })).toBe(false);
  });
});

import { describe, expect, it, vi } from 'vitest';
import { invoke } from '@tauri-apps/api/core';
import { get } from 'svelte/store';
import {
  bannerFor,
  checkForUpdate,
  checkedLine,
  dismissUpdate,
  dismissedUpdate,
  nextCheckMs,
  retryCheckMs,
  startUpdateChecks,
  type DesktopUpdate,
} from './updates';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn(async () => () => {}) }));

function u(over: Partial<DesktopUpdate> = {}): DesktopUpdate {
  return {
    status: 'update_available',
    mode: 'notify',
    source: 'hub',
    installed: '0.5.4',
    reason: '0.5.5 is recommended.',
    version: '0.5.5',
    mandatory: false,
    deadline: null,
    install: 'in_place',
    download_url: 'https://github.com/x/claude-fleet_0.5.5_aarch64.app.tar.gz',
    notes_url: null,
    next_check_secs: 21600,
    ...over,
  };
}

describe('bannerFor', () => {
  it('offers an in-place update as a restart, dismissible', () => {
    expect(bannerFor(u(), null)).toEqual({
      tone: 'info',
      text: 'claude-fleet 0.5.5 is available — restart to update.',
      action: 'restart',
      dismissible: true,
    });
  });

  it('stays quiet for a version the person dismissed, and says nothing when up to date', () => {
    expect(bannerFor(u(), '0.5.5')).toBeNull();
    expect(bannerFor(u({ version: '0.5.6' }), '0.5.5')).not.toBeNull();
    expect(bannerFor(u({ status: 'up_to_date', version: null }), null)).toBeNull();
    expect(bannerFor(u({ status: 'hold' }), null)).toBeNull();
    expect(bannerFor(null, null)).toBeNull();
  });

  it('offers a .deb as a download', () => {
    const b = bannerFor(u({ install: 'download' }), null)!;
    expect(b.action).toBe('download');
    expect(b.text).toContain('download it to update');
  });

  it('a mandatory or required update cannot be dismissed', () => {
    const m = bannerFor(u({ mandatory: true, deadline: '2026-10-20T00:00:00Z' }), null)!;
    expect(m).toMatchObject({ tone: 'warn', dismissible: false });
    expect(m.text).toBe('claude-fleet 0.5.5 is required by 2026-10-20 — restart to update.');
    const r = bannerFor(u({ status: 'update_required', reason: 'desktop 0.5.4 can no longer talk to this hub.' }), '0.5.5')!;
    expect(r).toMatchObject({ tone: 'warn', action: 'restart', dismissible: false });
    expect(r.text).toContain('Update required');
  });

  it('a required update with nothing to install says so and offers no button', () => {
    const r = bannerFor(u({ status: 'update_required', version: null, install: 'none' }), null)!;
    expect(r.action).toBeNull();
    expect(r.text).toContain('No release this platform can install fits yet');
  });

  it('newer than the hub names the hub', () => {
    const r = bannerFor(u({ status: 'client_too_new', reason: 'the hub needs updating.', version: null }), null)!;
    expect(r).toEqual({ tone: 'warn', text: 'the hub needs updating.', action: null, dismissible: false });
  });
});

describe('startUpdateChecks (w24-5)', () => {
  it('retries a failed check on a short backoff, then the interval', () => {
    expect([1, 2, 3, 4].map((n) => retryCheckMs(n, null))).toEqual([60_000, 120_000, 300_000, 900_000]);
    expect(retryCheckMs(5, null)).toBe(nextCheckMs(null));
  });

  it('a check that fails at launch is asked again a minute later and may still install', async () => {
    vi.useFakeTimers();
    const calls: string[] = [];
    let fail = true;
    vi.mocked(invoke).mockImplementation(async (cmd: string) => {
      calls.push(cmd);
      if (cmd === 'update_check') {
        if (fail) throw { code: 'E_HUB_UNREACHABLE', message: 'refused' };
        return u({ mode: 'automatic' });
      }
      return undefined;
    });
    const stop = startUpdateChecks(1_000);
    try {
      await vi.advanceTimersByTimeAsync(1_100);
      expect(calls.filter((c) => c === 'update_check')).toHaveLength(1);
      fail = false;
      await vi.advanceTimersByTimeAsync(60_000);
      expect(calls.filter((c) => c === 'update_check')).toHaveLength(2);
      expect(calls).toContain('update_install');
    } finally {
      stop();
      vi.useRealTimers();
      vi.mocked(invoke).mockReset();
    }
  });
});

describe('a hub past this app\'s contract (review w89-2)', () => {
  it('starts one forced check per hub_too_new verdict', async () => {
    const { hubConnection } = await import('./hub_connection');
    const calls: unknown[] = [];
    vi.mocked(invoke).mockImplementation(async (cmd: string, args?: unknown) => {
      if (cmd === 'update_check') calls.push(args);
      return cmd === 'update_check' ? u() : undefined;
    });
    hubConnection.set({ state: 'connected' } as never);
    const stop = startUpdateChecks(10_000_000);
    try {
      const tooNew = { state: 'hub_too_new', hub_contract: 19, max_contract: 18 } as never;
      hubConnection.set(tooNew);
      hubConnection.set({ ...(tooNew as object) } as never);
      await Promise.resolve();
      expect(calls).toEqual([{ force: true }]);
      hubConnection.set({ state: 'connected' } as never);
      hubConnection.set(tooNew);
      await Promise.resolve();
      expect(calls).toHaveLength(2);
    } finally {
      stop();
      hubConnection.set({ state: 'standalone' });
      vi.mocked(invoke).mockReset();
    }
  });
});

describe('nextCheckMs', () => {
  it('follows the decision within an hour and a day', () => {
    expect(nextCheckMs(u({ next_check_secs: 7200 }))).toBe(7_200_000);
    expect(nextCheckMs(u({ next_check_secs: 60 }))).toBe(3_600_000);
    expect(nextCheckMs(u({ next_check_secs: 10_000_000 }))).toBe(86_400_000);
    expect(nextCheckMs(null)).toBe(21_600_000);
  });
});

describe('checkedLine', () => {
  it('says what a person\'s check came back with', () => {
    expect(checkedLine(null)).toBeNull();
    expect(checkedLine(u({ status: 'up_to_date', version: null }))).toBe('Up to date (0.5.4).');
    expect(checkedLine(u())).toBe('claude-fleet 0.5.5 is available.');
    expect(checkedLine(u({ status: 'hold', reason: 'Held: manual mode.' }))).toBe('Held: manual mode.');
  });

  it('never calls a required update available (review w26-10)', () => {
    expect(checkedLine(u({ status: 'update_required', reason: 'This hub no longer serves 0.5.4.' }))).toBe(
      'claude-fleet 0.5.5 is required: This hub no longer serves 0.5.4.',
    );
    expect(checkedLine(u({ mandatory: true }))).toBe('claude-fleet 0.5.5 is required.');
  });
});

describe('dismissUpdate', () => {
  it('remembers the dismissed version for the session, and a check clears it (review w26-9)', () => {
    dismissUpdate('0.5.5');
    expect(get(dismissedUpdate)).toBe('0.5.5');
    expect(sessionStorage.getItem('claude-fleet.update.dismissed')).toBe('0.5.5');
    expect(bannerFor(u(), get(dismissedUpdate))).toBeNull();
    dismissUpdate(null);
    expect(get(dismissedUpdate)).toBeNull();
    expect(sessionStorage.getItem('claude-fleet.update.dismissed')).toBeNull();
    expect(bannerFor(u(), get(dismissedUpdate))?.action).toBe('restart');
  });
});

describe('checkForUpdate', () => {
  it('asks the hub to re-read its channel only when a person asked', async () => {
    const call = vi.mocked(invoke);
    call.mockResolvedValue(u());
    await checkForUpdate();
    expect(call).toHaveBeenLastCalledWith('update_check', undefined);
    await checkForUpdate(true);
    expect(call).toHaveBeenLastCalledWith('update_check', { force: true });
  });
});

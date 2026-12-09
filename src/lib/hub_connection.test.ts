// SF-8: the design says a dropped hub stream reconnects "showing a banner
// while disconnected". This store is that banner's source of truth, and the
// banner component renders it.
import { render, screen, fireEvent } from '@testing-library/svelte';
import { tick } from 'svelte';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { get } from 'svelte/store';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
vi.mock('@tauri-apps/api/event', () => ({ listen: vi.fn() }));

import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import {
  hubConnection,
  startHubConnection,
  connectionBanner,
  setGapHandler,
  lostSince,
  lostLine,
  SIGNAL_LOST_AFTER_MS,
  type HubConnection,
} from './hub_connection';
import HubConnectionBanner from './HubConnectionBanner.svelte';

const inv = () => invoke as ReturnType<typeof vi.fn>;
const lis = () => listen as ReturnType<typeof vi.fn>;

const reconnecting: HubConnection = {
  state: 'reconnecting',
  attempt: 3,
  retry_in_secs: 4,
  reason: 'the hub closed the event stream',
};
const offline: HubConnection = {
  state: 'offline',
  attempt: 2,
  retry_in_secs: 2,
  reason: 'connect fleet.example.com:443: connection refused',
};
const hubTooOld: HubConnection = { state: 'hub_too_old', hub_contract: 0, min_contract: 2 };
const hubTooNew: HubConnection = { state: 'hub_too_new', hub_contract: 5, max_contract: 1 };

beforeEach(() => {
  inv().mockReset();
  lis().mockReset();
  hubConnection.set({ state: 'standalone' });
});

describe('the hub connection store', () => {
  it('asks for the current state, because the first event may predate the window', async () => {
    inv().mockResolvedValue(offline);
    lis().mockResolvedValue(() => {});
    await startHubConnection();
    expect(inv().mock.calls.map((c) => c[0])).toEqual(['hub_connection']);
    expect(get(hubConnection)).toEqual(offline);
  });

  it('follows every hub:connection event after that', async () => {
    inv().mockResolvedValue({ state: 'connecting' });
    let handler: ((e: { payload: HubConnection }) => void) | undefined;
    lis().mockImplementation(async (name: string, h: typeof handler) => {
      if (name === 'hub:connection') handler = h;
      return () => {};
    });
    await startHubConnection();
    handler!({ payload: reconnecting });
    expect(get(hubConnection)).toEqual(reconnecting);
    handler!({ payload: { state: 'connected' } });
    expect(get(hubConnection)).toEqual({ state: 'connected' });
  });

  it('a failed query leaves the store alone rather than inventing a state', async () => {
    inv().mockRejectedValue({ code: 'E_IPC', message: 'no' });
    lis().mockResolvedValue(() => {});
    hubConnection.set({ state: 'connecting' });
    await startHubConnection();
    expect(get(hubConnection)).toEqual({ state: 'connecting' });
  });

  it('a hub:resynced event runs the gap handler the app installed', async () => {
    const handlers = new Map<string, (e: { payload: unknown }) => void>();
    lis().mockImplementation(async (name: string, cb: (e: { payload: unknown }) => void) => {
      handlers.set(name, cb);
      return () => {};
    });
    inv().mockResolvedValue({ state: 'connected' });
    const gap = vi.fn();
    setGapHandler(gap);
    await startHubConnection();
    handlers.get('hub:resynced')?.({ payload: { projects: true, work: true } });
    expect(gap).toHaveBeenCalledTimes(1);
    setGapHandler(null);
    handlers.get('hub:resynced')?.({ payload: { projects: true, work: true } });
    expect(gap).toHaveBeenCalledTimes(1);
  });
});

describe('what the banner says', () => {
  it('says nothing while the link is up, or when there is no hub at all', () => {
    for (const s of ['standalone', 'connecting', 'connected'] as const) {
      expect(connectionBanner({ state: s }, 'https://fleet.example.com'), s).toBeNull();
    }
  });

  it('a dropped stream: which hub, that the view may be stale, the attempt, the wait, the reason', () => {
    const text = connectionBanner(reconnecting, 'https://fleet.example.com')!;
    expect(text).toContain('fleet.example.com');
    expect(text.toLowerCase()).toContain('out of date');
    expect(text).toContain('attempt 3');
    expect(text).toContain('4 s');
    expect(text).toContain('the hub closed the event stream');
  });

  it('an unreachable hub says it cannot be reached', () => {
    const text = connectionBanner(offline, 'https://fleet.example.com')!;
    expect(text.toLowerCase()).toContain('cannot reach');
    expect(text).toContain('connection refused');
    expect(text).toContain('attempt 2');
  });

  it('a too-old hub names both revisions and says to update the hub', () => {
    const text = connectionBanner(hubTooOld, 'https://fleet.example.com')!;
    expect(text).toContain('fleet.example.com');
    expect(text).toContain('0');
    expect(text).toContain('2');
    expect(text.toLowerCase()).toContain('out of date');
    expect(text.toLowerCase()).toContain('update the hub');
  });

  it('a too-new hub names both revisions and says to update this app', () => {
    const text = connectionBanner(hubTooNew, 'https://fleet.example.com')!;
    expect(text).toContain('fleet.example.com');
    expect(text).toContain('5');
    expect(text).toContain('1');
    expect(text.toLowerCase()).toContain('out of date');
    expect(text.toLowerCase()).toContain('update this app');
  });
});

describe('the banner', () => {
  it('is absent while connected', () => {
    hubConnection.set({ state: 'connected' });
    render(HubConnectionBanner, { props: { hubUrl: 'https://fleet.example.com' } });
    expect(screen.queryByTestId('hub-connection-banner')).toBeNull();
  });

  it('shows while disconnected, as an alert', () => {
    hubConnection.set(reconnecting);
    render(HubConnectionBanner, { props: { hubUrl: 'https://fleet.example.com' } });
    const b = screen.getByTestId('hub-connection-banner');
    expect(b.getAttribute('role')).toBe('alert');
    expect(b.textContent).toContain('try 3');
  });

  it('shows the too-old sentence for a hub behind this app', () => {
    hubConnection.set(hubTooOld);
    render(HubConnectionBanner, { props: { hubUrl: 'https://fleet.example.com' } });
    expect(screen.getByTestId('hub-connection-banner').textContent?.toLowerCase()).toContain(
      'update the hub'
    );
  });

  it('shows the too-new sentence for a hub ahead of this app', () => {
    hubConnection.set(hubTooNew);
    render(HubConnectionBanner, { props: { hubUrl: 'https://fleet.example.com' } });
    expect(screen.getByTestId('hub-connection-banner').textContent?.toLowerCase()).toContain(
      'update this app'
    );
  });
});

describe('the banner counts down and offers Retry now (step 10.6)', () => {
  it('counts the wait down live, without the static wait in the sentence', async () => {
    vi.useFakeTimers();
    try {
      hubConnection.set({ state: 'offline', attempt: 2, retry_in_secs: 8, reason: 'connection refused' });
      render(HubConnectionBanner, { props: { hubUrl: 'https://fleet.example.com' } });
      expect(screen.getByTestId('hub-retry-countdown').textContent).toBe('Retrying in 8 s');
      expect(screen.getByTestId('hub-connection-banner').textContent).not.toContain('next try in');
      await vi.advanceTimersByTimeAsync(3000);
      expect(screen.getByTestId('hub-retry-countdown').textContent).toBe('Retrying in 5 s');
      await vi.advanceTimersByTimeAsync(6000);
      expect(screen.getByTestId('hub-retry-countdown').textContent).toBe('Trying now…');
    } finally {
      vi.useRealTimers();
    }
  });

  it('Retry now asks the backend to try at once, and a new state restarts the count', async () => {
    hubConnection.set({ state: 'offline', attempt: 2, retry_in_secs: 30, reason: 'connection refused' });
    render(HubConnectionBanner, { props: { hubUrl: 'https://fleet.example.com' } });
    await fireEvent.click(screen.getByTestId('hub-retry-now'));
    expect(vi.mocked(invoke).mock.calls.some((c) => c[0] === 'hub_retry_now')).toBe(true);
    expect(screen.getByTestId('hub-retry-countdown').textContent).toBe('Trying now…');
    expect((screen.getByTestId('hub-retry-now') as HTMLButtonElement).disabled).toBe(true);
    hubConnection.set({ state: 'offline', attempt: 3, retry_in_secs: 16, reason: 'connection refused' });
    await tick();
    expect(screen.getByTestId('hub-retry-countdown').textContent).toBe('Retrying in 16 s');
    expect((screen.getByTestId('hub-retry-now') as HTMLButtonElement).disabled).toBe(false);
  });

  it('a contract skew has no countdown: retrying does not fix it', () => {
    hubConnection.set(hubTooOld);
    render(HubConnectionBanner, { props: { hubUrl: 'https://fleet.example.com' } });
    expect(screen.queryByTestId('hub-retry-now')).toBeNull();
  });
});

// Redesign step 3.14: the lost link with the kit's loaders and the design's
// line ("Lost … at 14:52 · try 3 · your sessions keep running on their hosts").
describe('when the link was lost (step 3.14)', () => {
  it('is stamped by the first lost state, kept across retries and a skew, cleared by connected', () => {
    vi.useFakeTimers();
    try {
      vi.setSystemTime(2_000);
      hubConnection.set(reconnecting);
      vi.setSystemTime(9_000);
      hubConnection.set({ ...reconnecting, attempt: 4 });
      hubConnection.set(offline);
      hubConnection.set(hubTooOld);
      expect(get(lostSince)).toBe(2_000);
      hubConnection.set({ state: 'connected' });
      expect(get(lostSince)).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it('reads as the design writes it', () => {
    const at = new Date(2026, 9, 8, 14, 52).getTime();
    expect(lostLine(reconnecting, at, 'https://fleet.example.com')).toBe(
      'Lost https://fleet.example.com at 14:52 · try 3 · your sessions keep running on their hosts · showing what was cached at 14:52',
    );
    expect(lostLine(offline, at, null)).toBe(
      'Cannot reach the hub since 14:52 · try 2 · your sessions keep running on their hosts · showing what was cached at 14:52',
    );
    expect(lostLine({ state: 'connected' }, at, null)).toBeNull();
    expect(lostLine(hubTooOld, at, null)).toBeNull();
  });

  it('the banner shows the Gravity well, then Signal lost once the hub has been gone 6 s', async () => {
    vi.useFakeTimers();
    try {
      hubConnection.set(reconnecting);
      render(HubConnectionBanner, { props: { hubUrl: 'https://fleet.example.com' } });
      const b = screen.getByTestId('hub-connection-banner');
      expect(b.dataset.state).toBe('reconnecting');
      expect(b.textContent).toContain('your sessions keep running on their hosts');
      expect(b.textContent).toContain('the hub closed the event stream');
      await vi.advanceTimersByTimeAsync(400);
      expect(screen.getByTestId('hub-lost-loader').dataset.loader).toBe('gravity-well');
      await vi.advanceTimersByTimeAsync(SIGNAL_LOST_AFTER_MS);
      expect(b.dataset.state).toBe('signal-lost');
      expect(screen.getByTestId('hub-lost-loader').dataset.loader).toBe('signal-lost');
      // Retry now and the countdown stay through both.
      expect(screen.getByTestId('hub-retry-now')).toBeInTheDocument();
    } finally {
      vi.useRealTimers();
    }
  });

  it('Check for updates says what it found, a failure included (review w99-8)', async () => {
    const { toasts } = await import('./toasts');
    toasts.set([]);
    hubConnection.set(hubTooNew);
    render(HubConnectionBanner, { props: { hubUrl: null } });
    inv().mockImplementation(async (cmd: string) => {
      if (cmd === 'update_check') throw { code: 'E_NETWORK', message: 'offline' };
      return null;
    });
    await fireEvent.click(screen.getByTestId('hub-update-app'));
    await vi.waitFor(() => expect(get(toasts).some((t) => t.message.includes('Update check failed'))).toBe(true));
    inv().mockImplementation(async (cmd: string) =>
      cmd === 'update_check'
        ? { status: 'up_to_date', installed: '1.2.3', install: 'none', version: null, download_url: null }
        : null,
    );
    await fireEvent.click(screen.getByTestId('hub-update-app'));
    await vi.waitFor(() => expect(get(toasts).some((t) => t.message === 'No newer version of this app yet')).toBe(true));
  });

  it('a skew shows no loader', () => {
    hubConnection.set(hubTooNew);
    render(HubConnectionBanner, { props: { hubUrl: null } });
    expect(screen.queryByTestId('hub-lost-loader')).toBeNull();
  });
});

describe("the hub's clock (review w15-3)", () => {
  it('keeps the difference the connected state names, and none standalone', async () => {
    const { hubClockSkew } = await import('./hub_connection');
    const { nowTick } = await import('./now_tick');
    hubConnection.set({ state: 'connected', clock_skew_secs: -360 });
    expect(get(hubClockSkew)).toBe(-360);
    const local = Math.floor(Date.now() / 1000);
    expect(Math.abs(get(nowTick) - (local - 360))).toBeLessThanOrEqual(1);
    // A reconnect keeps it; a hub that names none clears it.
    hubConnection.set({ state: 'reconnecting', attempt: 1, retry_in_secs: 1, reason: 'x' });
    expect(get(hubClockSkew)).toBe(-360);
    hubConnection.set({ state: 'connected' });
    expect(get(hubClockSkew)).toBe(0);
    hubConnection.set({ state: 'standalone' });
  });
});

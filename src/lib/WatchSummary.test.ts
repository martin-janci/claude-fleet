// Orbit Fleet 11.11: "Since 13:20" runs only when asked, shows what checked
// it, says when the check hid it, and offers nothing without consent.
import { render, screen, fireEvent } from '@testing-library/svelte';
import { describe, it, expect, beforeEach, vi } from 'vitest';
import { tick } from 'svelte';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
import { invoke } from '@tauri-apps/api/core';
import WatchSummary from './WatchSummary.svelte';
import { checkLabel, clock, defaultSince, type WatchSummary as Summary } from './watch_summary';
import { fleetSettings, hubSettingKeys, hubWritingHelp, setHubWritingHelp, SETTING_DEFAULTS } from './fleet_settings';
import { writable } from 'svelte/store';
import { trackViewedSession } from './session_viewed';
import type { SessionRow } from './sessions';

const viewed = new Date(2026, 9, 8, 13, 20).getTime() / 1000;
const session = { id: 7, last_viewed_at: viewed };

const ok: Summary = {
  text: 'Fixed the flaky test; the PR waits on review.',
  check: 'passed',
  since: viewed,
  turns: 3,
  model: 'haiku',
  host_alias: 'mercury',
  at: viewed + 600,
};

async function flush() {
  for (let i = 0; i < 5; i++) await tick();
}

function calls() {
  return vi.mocked(invoke).mock.calls.filter((c) => c[0] === 'session_summary_since');
}

describe('WatchSummary', () => {
  beforeEach(() => {
    fleetSettings.set({ ...SETTING_DEFAULTS, 'work.catch_up_summaries': 'true' });
    vi.mocked(invoke).mockReset();
    vi.useFakeTimers({ toFake: ['Date'] });
    vi.setSystemTime(new Date(2026, 9, 8, 14, 0));
  });

  it('runs nothing on open and summarises since the last look when asked', async () => {
    vi.mocked(invoke).mockResolvedValue(ok);
    render(WatchSummary, { session });
    await flush();
    expect(calls()).toHaveLength(0);
    expect(screen.getByText('Since 13:20')).toBeTruthy();
    await fireEvent.click(screen.getByTestId('watch-summary-run'));
    await flush();
    expect(calls()[0][1]).toEqual({ args: { session_id: 7, since: viewed } });
    expect(screen.getByTestId('watch-summary-text').textContent).toBe(ok.text);
    expect(screen.getByTestId('watch-summary-meta').textContent).toBe(
      'by haiku on mercury · from 3 turns · checked against the transcript by Jev',
    );
    // An LLM draft carries the Drafted pill (design-system/ai.md).
    expect(screen.getByTestId('watch-summary-drafted').textContent).toBe('Drafted');
  });

  // Review r16 (r07 follow-up): a row event re-renders the block with the
  // same session as a new object (selectedSession re-notified on every
  // flush before #721); the summary must stay, only another session clears it.
  it('keeps the summary when the same session comes back as a new object', async () => {
    vi.mocked(invoke).mockResolvedValue(ok);
    const r = render(WatchSummary, { session });
    await fireEvent.click(screen.getByTestId('watch-summary-run'));
    await flush();
    expect(screen.getByTestId('watch-summary-text').textContent).toBe(ok.text);
    await r.rerender({ session: { ...session } });
    await flush();
    expect(screen.getByTestId('watch-summary-text').textContent).toBe(ok.text);
    await r.rerender({ session: { ...session, id: 8 } });
    await flush();
    expect(screen.queryByTestId('watch-summary-text')).toBeNull();
  });

  // Review w14-1: opening an unread session stamps `last_viewed_at` with now;
  // the window stays where the person had last looked before this visit.
  it('keeps the window when a row event moves last_viewed_at', async () => {
    vi.mocked(invoke).mockResolvedValue(ok);
    const r = render(WatchSummary, { session });
    await flush();
    await r.rerender({ session: { ...session, last_viewed_at: viewed + 2400 } });
    await flush();
    expect(screen.getByText('Since 13:20')).toBeTruthy();
    await fireEvent.click(screen.getByTestId('watch-summary-run'));
    await flush();
    expect(calls()[0][1]).toEqual({ args: { session_id: 7, since: viewed } });
  });

  // The visit's own stamp may land before Details is opened: the tracker
  // remembers what the row said when the visit began.
  it('reads the look before this visit from the viewed tracker', async () => {
    const selected = writable<SessionRow | null>(null);
    const stop = trackViewedSession(selected, () => {}, null, writable(true));
    selected.set({ id: 7, kind: 'work', last_viewed_at: viewed, last_stop_at: viewed + 60 } as SessionRow);
    selected.set({ id: 7, kind: 'work', last_viewed_at: viewed + 2400, last_stop_at: viewed + 60 } as SessionRow);
    render(WatchSummary, { session: { id: 7, last_viewed_at: viewed + 2400 } });
    await flush();
    expect(screen.getByText('Since 13:20')).toBeTruthy();
    selected.set(null);
    stop();
  });

  // Review w14-7: the block is one instance for every session.
  it('frees the button when the session changes during a run', async () => {
    let answer: (v: Summary) => void = () => {};
    vi.mocked(invoke).mockImplementation(() => new Promise((res) => (answer = res as (v: Summary) => void)));
    const r = render(WatchSummary, { session });
    await fireEvent.click(screen.getByTestId('watch-summary-run'));
    await flush();
    expect((screen.getByTestId('watch-summary-run') as HTMLButtonElement).disabled).toBe(true);
    await r.rerender({ session: { ...session, id: 8 } });
    await flush();
    expect((screen.getByTestId('watch-summary-run') as HTMLButtonElement).disabled).toBe(false);
    answer(ok);
    await flush();
    // The answer for 7 is not shown under 8.
    expect(screen.queryByTestId('watch-summary-text')).toBeNull();
    expect((screen.getByTestId('watch-summary-run') as HTMLButtonElement).disabled).toBe(false);
  });

  // Review w04-3: a device the hub refuses its settings goes by the hub's list.
  it('shows for a device that reads the toggle from the hub\'s health answer', async () => {
    fleetSettings.set({ ...SETTING_DEFAULTS });
    hubSettingKeys.set(null);
    setHubWritingHelp(['work.catch_up_summaries']);
    render(WatchSummary, { session });
    await flush();
    expect(screen.getByTestId('watch-summary')).toBeTruthy();
    hubWritingHelp.set(null);
  });

  it('says the summary covers only the last turns when the window reaches past them', async () => {
    vi.mocked(invoke).mockResolvedValue({ ...ok, turns: 40, turns_capped: true });
    render(WatchSummary, { session });
    await fireEvent.click(screen.getByTestId('watch-summary-run'));
    await flush();
    expect(screen.getByTestId('watch-summary-meta').textContent).toBe(
      'by haiku on mercury · from the last 40 turns · checked against the transcript by Jev',
    );
  });

  it('marks a summary nobody checked as not checked, beside the Drafted pill', async () => {
    // decide.jev.summary_check is off by default: the text shows, labelled.
    vi.mocked(invoke).mockResolvedValue({ ...ok, check: 'off' });
    render(WatchSummary, { session });
    await fireEvent.click(screen.getByTestId('watch-summary-run'));
    await flush();
    expect(screen.getByTestId('watch-summary-text').textContent).toBe(ok.text);
    expect(screen.getByTestId('watch-summary-drafted').textContent).toBe('Drafted');
    expect(screen.getByTestId('watch-summary-unchecked').textContent).toBe('Not checked');
  });

  it('has no Not checked mark once Jev passed it', async () => {
    vi.mocked(invoke).mockResolvedValue(ok);
    render(WatchSummary, { session });
    await fireEvent.click(screen.getByTestId('watch-summary-run'));
    await flush();
    expect(screen.queryByTestId('watch-summary-unchecked')).toBeNull();
  });

  it('says when the check hid the summary', async () => {
    vi.mocked(invoke).mockResolvedValue({ ...ok, text: null, check: 'failed' });
    render(WatchSummary, { session });
    await fireEvent.click(screen.getByTestId('watch-summary-run'));
    await flush();
    expect(screen.queryByTestId('watch-summary-text')).toBeNull();
    expect(screen.getByTestId('watch-summary-hidden').textContent).toContain('does not match the transcript');
  });

  it('offers nothing when the summary would be hidden', async () => {
    vi.mocked(invoke).mockRejectedValue({
      code: 'E_FORBIDDEN',
      message: 'a summary would be hidden: the summary check is on (decide.jev.summary_check = assist), and Decisions (Jev) is off',
    });
    render(WatchSummary, { session });
    await fireEvent.click(screen.getByTestId('watch-summary-run'));
    await flush();
    expect(screen.getByTestId('watch-summary-refused').textContent).toContain('would be hidden');
    expect(screen.queryByTestId('watch-summary-run')).toBeNull();
  });

  it('says when nothing happened', async () => {
    vi.mocked(invoke).mockResolvedValue({ ...ok, text: null, check: 'off', turns: 0 });
    render(WatchSummary, { session });
    await fireEvent.click(screen.getByTestId('watch-summary-run'));
    await flush();
    expect(screen.getByTestId('watch-summary-empty').textContent).toBe('Nothing happened since 13:20.');
  });
});

describe('watch_summary helpers', () => {
  it('defaults to the last look within a day, else an hour ago', () => {
    expect(defaultSince(900, 1_000)).toBe(900);
    expect(defaultSince(null, 100_000)).toBe(96_400);
    expect(defaultSince(1, 100_000)).toBe(96_400);
  });
  it('formats the clock and the check', () => {
    expect(clock(new Date(2026, 0, 1, 7, 5).getTime() / 1000)).toBe('07:05');
    expect(checkLabel('shadow')).toBe('not checked against the transcript');
  });
});

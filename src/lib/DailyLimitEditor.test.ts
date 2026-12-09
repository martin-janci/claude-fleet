// The daily limit of an API-key account, edited on the Accounts page
// (review w49-1): the refusal of a spent limit sends the person here.
import { render, screen, fireEvent } from '@testing-library/svelte';
import { describe, it, expect, vi, beforeEach } from 'vitest';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
import { invoke as mockedInvoke } from '@tauri-apps/api/core';

import DailyLimitEditor from './DailyLimitEditor.svelte';

const invoke = mockedInvoke as ReturnType<typeof vi.fn>;
const calls = () => invoke.mock.calls.filter((c) => c[0] === 'add_account').map((c) => (c[1] as { args: unknown }).args);

beforeEach(() => {
  invoke.mockReset();
  invoke.mockResolvedValue({ account_uuid: 'apikey-1', daily_limit_usd: 30 });
});

describe('DailyLimitEditor', () => {
  it('sets a new limit through a profile login of the account', async () => {
    render(DailyLimitEditor, { host: 'mac', profile: 'api' });
    const save = screen.getByTestId('account-daily-limit-save') as HTMLButtonElement;
    expect(save.disabled).toBe(true);
    await fireEvent.input(screen.getByTestId('account-daily-limit-input'), { target: { value: '30' } });
    expect(save.disabled).toBe(false);
    await fireEvent.click(save);
    await vi.waitFor(() => expect(calls()).toHaveLength(1));
    expect(calls()[0]).toEqual({ action: 'daily_limit', host_alias: 'mac', profile: 'api', daily_limit_usd: 30 });
  });

  it('Clear removes the limit', async () => {
    render(DailyLimitEditor, { host: 'mac', profile: 'api' });
    await fireEvent.click(screen.getByTestId('account-daily-limit-clear'));
    await vi.waitFor(() => expect(calls()).toHaveLength(1));
    expect(calls()[0]).toMatchObject({ action: 'daily_limit', daily_limit_usd: 0 });
  });

  it('a negative or zero amount is not sent', async () => {
    render(DailyLimitEditor, { host: 'mac', profile: 'api' });
    await fireEvent.input(screen.getByTestId('account-daily-limit-input'), { target: { value: '-5' } });
    expect((screen.getByTestId('account-daily-limit-save') as HTMLButtonElement).disabled).toBe(true);
  });
});

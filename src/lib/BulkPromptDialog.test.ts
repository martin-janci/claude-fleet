// Send prompt in the one dialog pattern (step 5.10): each target goes through
// `queue_prompt`, which types into an idle session now and keeps the prompt
// for a busy one; the dialog says which happened to each.
import { render, screen, fireEvent, waitFor } from '@testing-library/svelte';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import { tick } from 'svelte';

vi.mock('@tauri-apps/api/core', () => ({ invoke: vi.fn() }));
import { invoke } from '@tauri-apps/api/core';
import BulkPromptDialog, { PRESETS } from './BulkPromptDialog.svelte';
import { sessions } from './sessions';
import { session } from './hosts_fixture';

const idle = session('mac', 'dev-a', { id: 1, status: 'running', claude_status: 'idle' });
const busy = session('mac', 'dev-b', { id: 2, status: 'running', claude_status: 'working' });

async function settle() {
  for (let i = 0; i < 6; i++) await tick();
}

beforeEach(() => {
  vi.mocked(invoke).mockReset();
  sessions.set([idle, busy]);
});

describe('BulkPromptDialog', () => {
  it('reads as the dialog pattern: title, one sentence, Cancel and the verb', async () => {
    render(BulkPromptDialog, { props: { targets: [idle, busy], onClose: vi.fn() } });
    await settle();
    expect(screen.getByText('Send prompt to 2 sessions')).toBeTruthy();
    expect(screen.getByText(/Busy sessions get it when they are idle/)).toBeTruthy();
    expect(screen.getByTestId('sheet-cancel')).toHaveTextContent('Cancel');
    expect(screen.getByTestId('bulk-prompt-send')).toHaveTextContent('Send to 2');
  });

  it('a preset fills the text, which stays editable', async () => {
    render(BulkPromptDialog, { props: { targets: [idle], onClose: vi.fn() } });
    await settle();
    await fireEvent.click(screen.getByTestId('bulk-preset-rebase-on-main'));
    const ta = screen.getByTestId('bulk-prompt-textarea') as HTMLTextAreaElement;
    expect(ta.value).toBe(PRESETS.find((p) => p.label === 'Rebase on main')!.text);
    expect(ta.disabled).toBe(false);
  });

  it('says which session got it now and which gets it when idle, and stays open', async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string, a?: unknown) => {
      const id = (a as { args: { session_id: number } }).args.session_id;
      if (cmd === 'queue_prompt') return id === 1 ? { session_id: 1, delivered: true } : { session_id: 2, delivered: false, queued_id: 9 };
      return null;
    });
    const onClose = vi.fn();
    render(BulkPromptDialog, { props: { targets: [idle, busy], onClose } });
    await settle();
    await fireEvent.input(screen.getByTestId('bulk-prompt-textarea'), { target: { value: 'status?' } });
    await fireEvent.click(screen.getByTestId('bulk-prompt-send'));
    await waitFor(() => expect(screen.getByTestId('bulk-queued-2')).toBeTruthy());
    expect(screen.getByTestId('bulk-sent-1')).toHaveTextContent('sent');
    const sent = vi.mocked(invoke).mock.calls.filter((c) => c[0] === 'queue_prompt').map((c) => (c[1] as { args: unknown }).args);
    expect(sent).toEqual([
      { session_id: 1, prompt: 'status?', client_msg_id: expect.any(String) },
      { session_id: 2, prompt: 'status?', client_msg_id: expect.any(String) },
    ]);
    expect(vi.mocked(invoke).mock.calls.some((c) => c[0] === 'send_prompt')).toBe(false);
    expect(screen.getByTestId('bulk-prompt-send')).toHaveTextContent('Done');
    await fireEvent.click(screen.getByTestId('bulk-prompt-send'));
    expect(onClose).toHaveBeenCalled();
  });

  it('closing with a prompt typed asks before throwing it away', async () => {
    const onClose = vi.fn();
    render(BulkPromptDialog, { props: { targets: [idle, busy], onClose } });
    await settle();
    await fireEvent.input(screen.getByTestId('bulk-prompt-textarea'), { target: { value: 'status?' } });
    await fireEvent.click(screen.getByTestId('sheet-cancel'));
    expect(onClose).not.toHaveBeenCalled();
    expect(screen.getByTestId('form-discard-ask')).toBeTruthy();
  });

  it('after a partial failure it retries only the failed session, with the same words', async () => {
    let failB = true;
    vi.mocked(invoke).mockImplementation(async (cmd: string, a?: unknown) => {
      const id = (a as { args: { session_id: number } }).args.session_id;
      if (cmd !== 'queue_prompt') return null;
      if (id === 2 && failB) throw { code: 'E_SSH', message: 'host dropped' };
      return { session_id: id, delivered: true };
    });
    const third = session('nas', 'dev-c', { id: 3, status: 'running', claude_status: 'working' });
    sessions.set([idle, busy, third]);
    vi.mocked(invoke).mockClear();
    const onClose = vi.fn();
    render(BulkPromptDialog, { props: { targets: [idle, busy, third], onClose } });
    await settle();
    const ta = screen.getByTestId('bulk-prompt-textarea') as HTMLTextAreaElement;
    await fireEvent.input(ta, { target: { value: 'rebase' } });
    await fireEvent.click(screen.getByTestId('bulk-prompt-send'));
    await waitFor(() => expect(screen.getByTestId('bulk-err-2')).toBeTruthy());
    expect(screen.getByTestId('bulk-prompt-send')).toHaveTextContent('Retry 1 failed');
    // The words are fixed now: a retry cannot send others to some sessions.
    expect(ta.disabled).toBe(true);
    failB = false;
    await fireEvent.click(screen.getByTestId('bulk-prompt-send'));
    await waitFor(() => expect(screen.getByTestId('bulk-sent-2')).toBeTruthy());
    const sent = vi.mocked(invoke).mock.calls.filter((c) => c[0] === 'queue_prompt').map((c) => (c[1] as { args: { session_id: number } }).args.session_id);
    expect(sent.sort()).toEqual([1, 2, 2, 3]);
    // The first marks stay.
    expect(screen.getByTestId('bulk-sent-1')).toBeTruthy();
    expect(screen.getByTestId('bulk-sent-3')).toBeTruthy();
  });

  it('a send that may have gone in is not in the blanket Retry, only its own Send again (review w35-3)', async () => {
    vi.mocked(invoke).mockImplementation(async (cmd: string, a?: unknown) => {
      const id = (a as { args: { session_id: number } }).args.session_id;
      if (cmd !== 'queue_prompt') return null;
      if (id === 2) throw { code: 'E_SSH_TIMEOUT', message: 'timed out' };
      return { session_id: id, delivered: true };
    });
    render(BulkPromptDialog, { props: { targets: [idle, busy], onClose: vi.fn() } });
    await settle();
    await fireEvent.input(screen.getByTestId('bulk-prompt-textarea'), { target: { value: 'rebase' } });
    await fireEvent.click(screen.getByTestId('bulk-prompt-send'));
    await waitFor(() => expect(screen.getByTestId('bulk-unsure-2')).toBeTruthy());
    expect(screen.getByTestId('bulk-prompt-send')).toHaveTextContent('Done');
    expect(screen.getByTestId('bulk-send-again-2')).toBeTruthy();
  });
});

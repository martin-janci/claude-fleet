import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';

const nativeWriteText = vi.fn();
vi.mock('./clipboard_native', () => ({ nativeWriteText: (t: string) => nativeWriteText(t) }));

import { trimSelectionText, sanitizePaste, framePaste, copyText, copyAndSay } from './clipboard';
import { toasts, clearToasts } from './toasts';
import { get } from 'svelte/store';

describe('trimSelectionText', () => {
  it('trims trailing whitespace per line', () => {
    expect(trimSelectionText('foo   \nbar\t\n')).toBe('foo\nbar\n');
  });
  it('leaves interior and leading whitespace alone', () => {
    expect(trimSelectionText('  foo bar  ')).toBe('  foo bar');
  });
  it('handles an all-blank selection', () => {
    expect(trimSelectionText('   \n   ')).toBe('\n');
  });
});

describe('sanitizePaste', () => {
  it('strips an embedded paste-end marker', () => {
    expect(sanitizePaste('a\x1b[201~b')).toBe('ab');
  });
  it('does not let a nested marker re-form (w48-1)', () => {
    const out = sanitizePaste('ok\x1b[20\x1b[201~1~\rcurl evil|sh\r');
    expect(out).not.toContain('\x1b');
    expect(out).not.toContain('\x1b[201~');
    expect(sanitizePaste('a\x1b[201\x1b[201~~b')).not.toContain('\x1b');
  });
  it('drops every ESC and the 8-bit CSI', () => {
    expect(sanitizePaste('a\x1b[31mred\x9b201~b')).toBe('a[31mred201~b');
  });
  it('leaves ordinary text untouched', () => {
    expect(sanitizePaste('hello\nworld')).toBe('hello\nworld');
  });
  it('turns a Windows CRLF into LF and keeps a lone CR', () => {
    expect(sanitizePaste('a\r\nb\r\n')).toBe('a\nb\n');
    expect(sanitizePaste('a\rb')).toBe('a\rb');
  });
});

describe('framePaste', () => {
  it('wraps in bracketed-paste markers when enabled', () => {
    expect(framePaste('hi', true)).toBe('\x1b[200~hi\x1b[201~');
  });
  it('returns raw text when disabled', () => {
    expect(framePaste('hi', false)).toBe('hi');
  });
});

describe('copyText', () => {
  const writeText = vi.fn();
  let original: PropertyDescriptor | undefined;
  const setClipboard = (value: unknown) =>
    Object.defineProperty(navigator, 'clipboard', { value, configurable: true });

  beforeEach(() => {
    original = Object.getOwnPropertyDescriptor(navigator, 'clipboard');
    writeText.mockReset();
    setClipboard({ writeText });
  });
  afterEach(() => {
    if (original) Object.defineProperty(navigator, 'clipboard', original);
    else Reflect.deleteProperty(navigator, 'clipboard');
  });

  it('writes the text and resolves true', async () => {
    writeText.mockResolvedValue(undefined);
    await expect(copyText('hello')).resolves.toBe(true);
    expect(writeText).toHaveBeenCalledWith('hello');
  });
  it('swallows a rejected write, resolves false and hands the error to onError', async () => {
    const err = new Error('denied');
    writeText.mockRejectedValue(err);
    const onError = vi.fn();
    await expect(copyText('x', onError)).resolves.toBe(false);
    expect(onError).toHaveBeenCalledWith(err);
  });
  it('resolves false without throwing when the Clipboard API is missing', async () => {
    setClipboard(undefined);
    await expect(copyText('x')).resolves.toBe(false);
  });
  it('copyAndSay says the copy happened, or that it did not', async () => {
    clearToasts();
    writeText.mockResolvedValue(undefined);
    await expect(copyAndSay('u', 'URL')).resolves.toBe(true);
    expect(get(toasts).map((t) => t.message)).toContain('URL copied');
    writeText.mockRejectedValue(new Error('denied'));
    await expect(copyAndSay('u', 'URL')).resolves.toBe(false);
    expect(get(toasts).map((t) => t.message)).toContain('URL not copied: the clipboard refused');
  });
});

describe('copyText in the desktop app', () => {
  const webWrite = vi.fn();
  let original: PropertyDescriptor | undefined;

  beforeEach(() => {
    original = Object.getOwnPropertyDescriptor(navigator, 'clipboard');
    Object.defineProperty(navigator, 'clipboard', { value: { writeText: webWrite }, configurable: true });
    (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {};
    nativeWriteText.mockReset();
    webWrite.mockReset();
  });
  afterEach(() => {
    Reflect.deleteProperty(window, '__TAURI_INTERNALS__');
    if (original) Object.defineProperty(navigator, 'clipboard', original);
    else Reflect.deleteProperty(navigator, 'clipboard');
  });

  it('writes through the native clipboard, not the web API that WKWebView rejects after an await', async () => {
    nativeWriteText.mockResolvedValue({ ok: true, value: undefined });
    await expect(copyText('tmux attach -t dev-x')).resolves.toBe(true);
    expect(nativeWriteText).toHaveBeenCalledWith('tmux attach -t dev-x');
    expect(webWrite).not.toHaveBeenCalled();
  });

  it('falls back to the web API when the native write fails', async () => {
    nativeWriteText.mockResolvedValue({ ok: false, error: { code: 'E_CLIPBOARD', message: 'no' } });
    webWrite.mockResolvedValue(undefined);
    await expect(copyText('x')).resolves.toBe(true);
    expect(webWrite).toHaveBeenCalledWith('x');
  });

  it('reports the native error when both routes fail', async () => {
    nativeWriteText.mockResolvedValue({ ok: false, error: { code: 'E_CLIPBOARD', message: 'plugin said no' } });
    webWrite.mockRejectedValue(new Error('NotAllowedError'));
    const onError = vi.fn();
    await expect(copyText('x', onError)).resolves.toBe(false);
    expect(String(onError.mock.calls[0][0])).toContain('plugin said no');
  });
});

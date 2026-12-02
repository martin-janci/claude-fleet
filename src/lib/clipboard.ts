// Clipboard helpers. The terminal copy/paste helpers are pure (no DOM or Tauri
// deps) so they can be unit-tested directly and reused by both the Cmd+V and
// drag-drop paths. `copyText` is what Copy buttons call: the native clipboard
// in the desktop app, the web Clipboard API elsewhere.
import { nativeWriteText } from './clipboard_native';

/** Bracketed-paste markers (DEC mode 2004). */
const PASTE_START = '\x1b[200~';
const PASTE_END = '\x1b[201~';

/** Trim trailing whitespace from each line of a selection. Terminal rows are
 *  space-padded to the full width, so a raw selection carries a block of
 *  trailing spaces; real terminals strip them on copy. Leading/interior
 *  whitespace is preserved. */
export function trimSelectionText(raw: string): string {
  return raw
    .split('\n')
    .map((line) => line.replace(/[ \t]+$/, ''))
    .join('\n');
}

/** Remove any embedded paste-end marker from text about to be pasted, so a
 *  malicious/odd clipboard payload can't prematurely close the bracket, and
 *  turn Windows CRLF line ends into the LF every other clipboard carries — a
 *  CRLF paste reached the pane as Enter followed by Ctrl-J.
 *
 *  Removing the marker alone is not enough: `ESC[20` + marker + `1~` joins
 *  back into a marker once the inner one is gone (review w48-1). So every
 *  ESC and 8-bit CSI left after that goes too: without its introducer no
 *  marker can form, and a pasted escape has no use in a pane. */
export function sanitizePaste(text: string): string {
  return (
    text
      .split(PASTE_END)
      .join('')
      // eslint-disable-next-line no-control-regex
      .replace(/[\x1b\x9b]/g, '')
      .replace(/\r\n/g, '\n')
  );
}

/** Wrap text in bracketed-paste markers when the remote app requested mode
 *  2004; otherwise return it unchanged. */
export function framePaste(text: string, bracketed: boolean): string {
  return bracketed ? `${PASTE_START}${text}${PASTE_END}` : text;
}

/** True inside the desktop app (the Tauri webview), where the native
 *  clipboard plugin is available. */
function inTauri(): boolean {
  return typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
}

/** Copy text to the system clipboard. Never throws: resolves true on
 *  success, or false when every route failed — in which case `onError`, if
 *  given, receives the last error.
 *
 *  In the desktop app the native clipboard plugin goes first: WKWebView
 *  rejects `navigator.clipboard.writeText` once the click's user activation
 *  is spent, and most Copy buttons await a read (a transcript, a backend
 *  call) before they write, so the web API alone failed with "Could not
 *  write to the clipboard". The web API stays the fallback for a browser
 *  client and for a plugin error. */
export async function copyText(text: string, onError?: (e: unknown) => void): Promise<boolean> {
  let lastError: unknown;
  if (inTauri()) {
    const r = await nativeWriteText(text);
    if (r.ok) return true;
    lastError = new Error(r.error.message);
  }
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch (e) {
    onError?.(lastError ?? e);
    return false;
  }
}

/** A Copy button's whole job, said: "URL copied" on success and "URL not
 *  copied" when the clipboard refused, rather than a press that reads as
 *  nothing (UX antipatterns 2026-11-03). `what` names the thing ("URL"). */
export async function copyAndSay(text: string, what: string): Promise<boolean> {
  const { push } = await import('./toasts');
  const ok = await copyText(text);
  push(ok ? { kind: 'success', message: `${what} copied` } : { kind: 'error', message: `${what} not copied: the clipboard refused` });
  return ok;
}

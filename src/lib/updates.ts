// This desktop's own update (update-channel design S7, §11).
//
// The backend decides and verifies (`update_check`: the hub when paired, the
// published channel when standalone) and installs (`update_install`: only
// the target it verified itself, never a URL from here). This module asks
// at start and then on the decision's own interval, and turns the answer
// into the one banner the window shows.
import { writable, get } from 'svelte/store';
import { listen } from '@tauri-apps/api/event';
import { invokeCmd, type Result } from './result';
import { subscribeToRowEvents } from './events';
import { errorText } from './error_copy';
import { hubConnection } from './hub_connection';

/** Mirror of `self_update::DesktopUpdate`. */
export interface DesktopUpdate {
  status: string;
  mode: string;
  source: string;
  installed: string;
  reason: string;
  version: string | null;
  mandatory: boolean;
  deadline: string | null;
  /** `in_place` (Restart to update), `download` (a person installs it), `none`. */
  install: 'in_place' | 'download' | 'none';
  download_url: string | null;
  notes_url: string | null;
  next_check_secs: number;
}

export const desktopUpdate = writable<DesktopUpdate | null>(null);
/** `downloaded / total` bytes while installing, else null. */
export const updateProgress = writable<{ downloaded: number; total: number | null } | null>(null);
export const updateError = writable<string | null>(null);

const DISMISS_KEY = 'claude-fleet.update.dismissed';
function readDismissed(): string | null {
  try {
    return sessionStorage.getItem(DISMISS_KEY);
  } catch {
    return null;
  }
}
/** The version whose banner a person dismissed this session (×), if any. */
export const dismissedUpdate = writable<string | null>(readDismissed());

export function dismissUpdate(version: string | null): void {
  dismissedUpdate.set(version);
  try {
    if (version) sessionStorage.setItem(DISMISS_KEY, version);
    else sessionStorage.removeItem(DISMISS_KEY);
  } catch {
    // Not remembered across reloads; the banner still goes away now.
  }
}

export interface Banner {
  tone: 'info' | 'warn';
  text: string;
  /** `restart` (install in place), `download` (open the link), or none. */
  action: 'restart' | 'download' | null;
  dismissible: boolean;
}

/**
 * PURE: what the window says about an update, or null for nothing.
 *
 * `update_available` is an offer the person may dismiss for the session;
 * `update_required` (this hub refuses this build, or a mandatory release is
 * past its deadline) is not dismissible. `client_too_new` names the hub as
 * the thing to update. Everything else (`up_to_date`, `hold`, `unknown`)
 * says nothing.
 */
export function bannerFor(u: DesktopUpdate | null, dismissed: string | null): Banner | null {
  if (!u) return null;
  const action = u.install === 'in_place' ? 'restart' : u.install === 'download' ? 'download' : null;
  const how = action === 'restart' ? ' — restart to update' : action === 'download' ? ' — download it to update' : '';
  switch (u.status) {
    case 'update_available':
      if (!u.version || dismissed === u.version) return null;
      return {
        tone: u.mandatory ? 'warn' : 'info',
        text: u.mandatory
          ? `claude-fleet ${u.version} is required${u.deadline ? ` by ${u.deadline.slice(0, 10)}` : ''}${how}.`
          : `claude-fleet ${u.version} is available${how}.`,
        action,
        dismissible: !u.mandatory,
      };
    case 'update_required':
      return {
        tone: 'warn',
        text: u.version
          ? `Update required: ${u.reason} claude-fleet ${u.version}${how}.`
          : `Update required: ${u.reason} No release this platform can install fits yet.`,
        action: u.version ? action : null,
        dismissible: false,
      };
    case 'client_too_new':
      return { tone: 'warn', text: u.reason, action: null, dismissible: false };
    default:
      return null;
  }
}

/**
 * Ask now. `force` is a person's "Check for updates": the hub re-reads the
 * published channel before it answers (at most once a minute), so a release
 * cut minutes ago shows up without waiting for the hub's next read.
 */
export async function checkForUpdate(force = false): Promise<Result<DesktopUpdate>> {
  const r = force
    ? await invokeCmd<DesktopUpdate>('update_check', { force })
    : await invokeCmd<DesktopUpdate>('update_check');
  if (r.ok) {
    desktopUpdate.set(r.value);
    updateError.set(null);
  }
  return r;
}

export async function installUpdate(): Promise<Result<void>> {
  updateError.set(null);
  updateProgress.set({ downloaded: 0, total: null });
  const r = await invokeCmd<void>('update_install');
  // On success the app restarts and nothing after this runs.
  if (!r.ok) {
    updateProgress.set(null);
    updateError.set(errorText(r.error));
  }
  return r;
}

/** Between checks: the decision's own interval, within an hour and a day. */
export function nextCheckMs(u: DesktopUpdate | null): number {
  const secs = u?.next_check_secs ?? 21600;
  return Math.min(Math.max(secs, 3600), 86400) * 1000;
}

/** After the n-th failed check in a row: 1, 2, 5, 15 minutes, then the interval. */
export function retryCheckMs(failures: number, u: DesktopUpdate | null): number {
  const steps = [60_000, 120_000, 300_000, 900_000];
  return steps[failures - 1] ?? nextCheckMs(u);
}

/** How long after a launch a first SUCCESSFUL check may still install on its own. */
const AUTO_INSTALL_WINDOW_MS = 5 * 60_000;

/**
 * Check after start-up has settled, then on the decision's interval.
 * `automatic` installs the first available in-place update it finds right
 * after a launch — the quiet point, before the person has started work in
 * this window. Returns a stop function.
 */
export function startUpdateChecks(firstDelayMs = 15_000): () => void {
  let timer: ReturnType<typeof setTimeout> | null = null;
  let stopped = false;
  let first = true;
  const unlisten = listen<{ downloaded: number; total: number | null }>('update:progress', (e) =>
    updateProgress.set(e.payload),
  );
  // The hub says a decision moved (a pin, a new channel, a policy): ask now
  // rather than at the next interval. Which target it was does not matter:
  // a check is cheap, and this window does not know its own client id.
  let nudged: ReturnType<typeof setTimeout> | null = null;
  const unsubscribe = subscribeToRowEvents({
    onUpdateDecision: () => {
      if (nudged || stopped) return;
      nudged = setTimeout(() => {
        nudged = null;
        void checkForUpdate();
      }, 2_000);
    },
  }).catch(() => null);
  // The hub moved past this app's contract: every call is refused, and the
  // stream that would carry `update:decision` stops, so look for the update
  // now rather than at the next interval. Once per verdict (review w89-2).
  let tooNew = false;
  const unwatchHub = hubConnection.subscribe((c) => {
    const now = c.state === 'hub_too_new';
    if (now && !tooNew && !stopped) void checkForUpdate(true);
    tooNew = now;
  });
  const started = Date.now();
  let failures = 0;
  const run = async () => {
    if (stopped) return;
    const r = await checkForUpdate();
    const u = r.ok ? r.value : get(desktopUpdate);
    if (first && r.ok && u && u.mode === 'automatic' && u.status === 'update_available' && u.install === 'in_place') {
      void installUpdate();
    }
    // A failed check (the VPN or Wi-Fi not up yet, a hub that is restarting)
    // is asked again soon, not at the six-hour interval; and it does not use
    // up the one automatic install, as long as the launch is still fresh: a
    // late success must not restart the app under someone who is working.
    if (r.ok) {
      first = false;
      failures = 0;
    } else {
      failures += 1;
      if (Date.now() - started > AUTO_INSTALL_WINDOW_MS) first = false;
    }
    if (!stopped) timer = setTimeout(run, r.ok ? nextCheckMs(u) : retryCheckMs(failures, u));
  };
  timer = setTimeout(run, firstDelayMs);
  return () => {
    stopped = true;
    if (timer) clearTimeout(timer);
    if (nudged) clearTimeout(nudged);
    unwatchHub();
    void unlisten.then((f) => f());
    void unsubscribe.then((u) => (typeof u === 'function' ? u() : undefined));
  };
}

/**
 * PURE: the one line "Check for updates" leaves behind, from the answer it
 * got. Null while nothing was asked yet.
 */
export function checkedLine(u: DesktopUpdate | null): string | null {
  if (!u) return null;
  switch (u.status) {
    case 'up_to_date':
      return `Up to date (${u.installed}).`;
    case 'update_available':
      if (!u.version) return u.reason;
      return u.mandatory ? `claude-fleet ${u.version} is required.` : `claude-fleet ${u.version} is available.`;
    case 'update_required':
      // The banner says "Update required"; this line must not call it an offer (review w26-10).
      return u.version ? `claude-fleet ${u.version} is required: ${u.reason}` : `Update required: ${u.reason}`;
    default:
      return u.reason || `No update (${u.installed}).`;
  }
}

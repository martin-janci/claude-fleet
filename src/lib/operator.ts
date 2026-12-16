// The UX agent's state, as Control's Chat tab (`AgentPanel.svelte`) needs it.
// Follows `app_views.ts`: Control and the panel talk through these stores
// instead of prop-drilling through App.svelte.
import { leftOfUsed } from './account_usage';
import { derived, get, writable, type Readable, type Writable } from 'svelte/store';
import { openControl } from './control';
import { insertIntoComposer } from './conversation';
import { invokeCmd, type IpcError } from './result';
import { killSession, restartSession, sessions, type SessionRow } from './sessions';
import { sessionActionBlocked } from './share';
import { pushError } from './toasts';
import { pushRestartError } from './restart';
import { errorText } from './error_copy';

export type OperatorBlocked =
  | 'absent'
  | 'lost'
  | 'no_mcp'
  | 'token_revoked'
  | 'no_host'
  | 'host_down';

export interface OperatorStatus {
  ready: boolean;
  session: SessionRow | null;
  blocked: OperatorBlocked | null;
  /**
   * The host the operator runs (or would run) on. Absent from a hub older
   * than the field, which only ever homed the operator on `local`.
   */
  host?: string;
  /**
   * Where `ensure_operator` would start the agent instead, when its home
   * cannot be used (`pick_operator_home`): set with `host_down` for a live
   * agent stranded on an unreachable host, and with `absent` when the
   * configured home is down or missing. Absent from a hub older than the
   * field, which never moved the agent.
   */
  fallback?: string | null;
  /**
   * The login Control runs under and how its account stands (control review
   * F7, `operator_account::OperatorAccount`). Absent from a hub older than
   * the field.
   */
  account?: OperatorAccount | null;
  /**
   * The host and login a person chose for Control (`operator_login`); null =
   * Automatic. Absent from a hub older than the field, which always chose.
   */
  pinned?: PinnedLogin | null;
}

/** A host and a login on it; `profile` null = the host's own login. */
export interface PinnedLogin {
  host_alias: string;
  profile: string | null;
}

/** A login Control can be moved to (`placement::Candidate`). */
export interface LoginChoice {
  host_alias: string;
  profile: string | null;
  account_uuid: string;
  email?: string | null;
  used_pct?: number | null;
}

/** A login it cannot take now, and why (`placement::Excluded`). */
export interface LoginUnavailable {
  host_alias: string;
  profile: string | null;
  host: boolean;
  why: string;
}

/** `operator_login`'s answer. */
export interface OperatorLoginView {
  pinned: PinnedLogin | null;
  current: OperatorAccount | null;
  choices: LoginChoice[];
  unavailable: LoginUnavailable[];
  /** Whether this caller may choose (`set` / `auto`). Absent from a hub
   *  older than the field, which is read as true. */
  can_choose?: boolean;
}

/** Control's own account, as `operator_status` reports it. */
export interface OperatorAccount {
  host_alias: string;
  /** The login profile; null = the host's own login. */
  profile: string | null;
  account_uuid: string | null;
  email: string | null;
  used_pct: number | null;
  state: 'ok' | 'near_limit' | 'limit' | 'signed_out' | 'unknown';
  /** "Paused · limit" / "signed out" / "near its limit"; null when fine. */
  label: string | null;
}

/** PURE: the one line the panel shows about Control's account, or null when
 *  there is nothing to say. */
export function operatorAccountLine(
  a: OperatorAccount | null | undefined,
  accountName?: (uuid: string) => string | null,
): string | null {
  if (!a) return null;
  const named = a.account_uuid && accountName ? accountName(a.account_uuid) : null;
  const who = named ?? a.email ?? (a.account_uuid ? a.account_uuid.slice(0, 8) : 'its account');
  const login = a.profile ? `profile ${a.profile}` : `${a.host_alias}'s own login`;
  const used = a.used_pct == null ? '' : ` · ${leftOfUsed(a.used_pct)}% left`;
  if (a.state === 'ok' || a.state === 'unknown') return `Control runs as ${who} (${login})${used}`;
  return `${a.label ?? a.state} · ${who} (${login})${used}`;
}

export const operatorState: Writable<'unknown' | 'waking' | 'ready' | OperatorBlocked> =
  writable('unknown');
/**
 * The operator's row as the last `operator_status` / `ensure_operator` call
 * returned it. This is the IDENTITY anchor — which session the panel is
 * about — not the live status; read `operatorRow` for that.
 */
export const operatorSession: Writable<SessionRow | null> = writable(null);
/**
 * Where the operator is homed, as the last status call said. Only the
 * `no_host` copy reads it: which host is missing decides what the fix is.
 */
export const operatorHost: Writable<string> = writable('local');
/**
 * Where the agent would be started instead of `operatorHost`, as the last
 * status call said; null when its home is usable or nothing else qualifies.
 * The `host_down` copy reads it, and so does `ensureAgent`, which moves a
 * stranded agent without asking.
 */
export const operatorFallback: Writable<string | null> = writable(null);
/** Control's own account as the last status call said (control review F7). */
export const operatorAccount: Writable<OperatorAccount | null> = writable(null);
/** The login a person chose for Control; null = Automatic (fleet chooses). */
export const operatorPinned: Writable<PinnedLogin | null> = writable(null);
/**
 * Why the last press of the panel's `lost` button did nothing, shown under
 * the button; null when it worked or was never pressed. The button used to
 * fail in silence — after mefistos rebooted it answered `E_SELF_TARGET` and
 * then `E_TMUX`, and the panel looked exactly as before the click.
 */
export const operatorError: Writable<string | null> = writable(null);

/**
 * The operator's row as the app currently knows it.
 *
 * Every other panel in the app reads its row out of the `sessions` store,
 * which the row-event bus patches in place (`events.ts` →
 * `subscribeToRowEvents` → `applySessionEvents`). `operatorSession` alone was
 * a snapshot taken when the panel opened, so the composer's "refuse to send
 * while working" gate and the `stuck_kind` line — the spec's two stated
 * mitigations — read a status that could not change: after you sent, the row
 * still said whatever it said at open, and if the gate ever did fire it never
 * cleared.
 *
 * Matched by `(host_alias, tmux_name)` and not by id, for the same reason
 * `OperatorRef` is: ids churn on re-discovery. The anchor is the fallback for
 * the window between a birth and the `session:created` event that follows it,
 * so the panel is never blank for a session that demonstrably exists.
 */
export const operatorRow: Readable<SessionRow | null> = derived(
  [operatorSession, sessions],
  ([$anchor, $rows]) => {
    if (!$anchor) return null;
    return (
      $rows.find(
        (r) => r.host_alias === $anchor.host_alias && r.tmux_name === $anchor.tmux_name,
      ) ?? $anchor
    );
  },
);

/**
 * The next step a blocked state's button takes (redesign step 9.1, the
 * AgentStates board: "the redesign gives each one a next step").
 *  - `wake` / `move`: `ensureAgent` (wakes it, or starts it on the fallback).
 *  - `restart`: `restartOperator`, the `lost` recovery.
 *  - `control_api`: Settings › Control API, where the control API is turned
 *    on. Not `mcp_configure` itself: that command is LocalOnly, and nothing
 *    behind this button may be (a phone client reuses it).
 *  - `replace`: `replaceOperator`, which kills the agent's session (after a
 *    confirm: kills are always confirmed) and starts a new one with a fresh
 *    token. `ensure_operator` alone returns early while the session lives,
 *    which for a revoked token it does.
 *  - `add_host` / `open_host`: the Hosts view, to add a host or see why the
 *    agent's host stopped answering.
 */
export type OperatorNextStep = 'wake' | 'restart' | 'move' | 'control_api' | 'replace' | 'add_host' | 'open_host';

/**
 * PURE: what the panel says for a blocked state, and the button under it.
 * Every state has one (step 9.1); `next` says which function it runs, so
 * the panel never matches on the copy.
 */
export function blockedCopy(
  b: OperatorBlocked,
  host = 'local',
  fallback: string | null = null,
  autoRestore = true,
): { title: string; action: string; next: OperatorNextStep } {
  switch (b) {
    case 'absent':
      return { title: 'The agent is not running.', action: 'Wake the agent', next: 'wake' };
    case 'lost':
      // `recovery.auto_restore` (service::auto_restore): the hub restarts the
      // agent by itself a minute after it was lost and queues it a note, so it
      // reads the end of its conversation and tells you in one line what
      // happened — recovered, not silently. The button stays for when that is
      // off, or the budget (`recovery.max_attempts` a day) is spent.
      return {
        title: autoRestore
          ? "The agent's session was lost. Fleet restarts it by itself within a minute or two and tells it what happened, since it may have stopped mid-sentence. If it stays lost, its daily restore budget is spent: restart it here."
          : "The agent's session was lost. Automatic recovery is off, so it waits for you; it may have stopped mid-sentence, and is told so when restarted.",
        action: 'Restart the agent',
        next: 'restart',
      };
    case 'no_mcp':
      return {
        title: 'The control API is off, so the agent would have no tools. Turn it on in Settings › Control API.',
        action: 'Open Settings › Control API',
        next: 'control_api',
      };
    case 'token_revoked':
      return {
        title:
          "The agent's token was revoked, so it can no longer reach the fleet. Replacing the agent kills its session and starts a new one with a fresh token.",
        action: 'Replace the agent',
        next: 'replace',
      };
    case 'no_host':
      // `absent` here would offer "Wake the agent" for a press that cannot
      // work: the agent's home is a host this fleet does not have. Which
      // host decides the fix — `local` means a hub without a local host,
      // and the flag that homes the agent elsewhere is the way out; any
      // other alias was configured and is simply not in the fleet.
      return {
        title:
          host === 'local'
            ? 'The agent runs on the local host, and this fleet has none (a hub started with hub.local_host=false). Start the hub with --operator-host <alias> to run it on a fleet host.'
            : `The agent is set to run on ${host}, which is not in this fleet, and no other host can run it. Add that host, or point the agent elsewhere with --operator-host <alias>.`,
        action: 'Add a host',
        next: 'add_host',
      };
    case 'host_down':
      // The agent's host stopped answering. With somewhere else to go,
      // `ensureAgent` moves it there without asking — this copy is what shows
      // if that move failed, and its button tries again. With nowhere, the
      // copy says what a host needs to qualify (`pick_operator_home`), and
      // the button opens that host.
      return fallback
        ? {
            title: `${host} is unreachable, so the agent is moving to ${fallback}. Its conversation so far stays on ${host}.`,
            action: `Start the agent on ${fallback}`,
            next: 'move',
          }
        : {
            title: `The agent's host ${host} is unreachable, and no other host can run it (one needs to be reachable, in no org, with claude installed). It is back when ${host} is.`,
            action: `Open ${host}`,
            next: 'open_host',
          };
  }
}

/** Read status without changing anything else. */
export async function refreshOperator(): Promise<void> {
  operatorError.set(null);
  const r = await invokeCmd<OperatorStatus>('operator_status');
  if (!r.ok || !r.value) {
    // A read that failed (the hub link dropped) says nothing about the
    // agent: what was known stands (review w27-1). Only a first read has
    // nothing to keep, and falls to `absent` with its Wake button.
    if (get(operatorState) === 'unknown') operatorState.set('absent');
    return;
  }
  operatorSession.set(r.value.session);
  operatorHost.set(r.value.host ?? 'local');
  operatorFallback.set(r.value.fallback ?? null);
  operatorAccount.set(r.value.account ?? null);
  operatorPinned.set(r.value.pinned ?? null);
  operatorState.set(r.value.ready ? 'ready' : (r.value.blocked ?? 'absent'));
}

/** The in-flight `ensureAgent`, or null. */
let opening: Promise<void> | null = null;

/**
 * Read status again because something says it may have moved (review w27-1):
 * the agent's row changed or left, the hub resynced, or a blocked panel has
 * been up for a while. Stands aside while the agent is being woken, whose
 * own answer is the newer one.
 */
export async function rereadOperator(): Promise<void> {
  if (opening || get(operatorState) === 'waking') return;
  const error = get(operatorError);
  await refreshOperator();
  // Not a press of the button: what it last said stays under it.
  if (error !== null && get(operatorState) !== 'ready') operatorError.set(error);
}

/** PURE: what of the agent's live row a status read depends on; `gone` when
 *  no row is at the anchor. A change is a reason to read status again. */
export function operatorRowKey(anchor: SessionRow | null, rows: readonly SessionRow[]): string {
  if (!anchor) return 'none';
  const r = rows.find((x) => x.host_alias === anchor.host_alias && x.tmux_name === anchor.tmux_name);
  // The login is part of it: a restart under another profile (the switch at
  // the limit, a login chosen on the phone) changes nothing else (w17-3).
  return r ? `${r.id}:${r.status}:${r.lost_at ?? ''}:${r.claude_profile ?? ''}:${r.account_uuid ?? ''}` : 'gone';
}

/**
 * Make sure there is an agent: what Control (redesign step 9.1) runs when it
 * shows.
 *
 * `absent` is the only reason worth acting on here: every other block is
 * either deliberate (the control API turned off, a token revoked) or a
 * death worth seeing, and creating a session under any of them would
 * produce an agent that cannot work. The backend depends on this ordering:
 * `ensure_operator` fails with `E_PROVISION` when the control API has never
 * been enabled, and `operator_status` returns `no_mcp` first precisely so
 * that path is unreachable.
 *
 * Re-entrancy guard: without it a double-click (or ⌘E while the first press
 * is still on the wire) issues two `ensure_operator` calls, and Tauri runs
 * commands concurrently. The backend serialises them too —
 * `operator_birth_lock` in `service/operator.rs` — but this is the layer that
 * should not have asked twice in the first place: the second caller wants the
 * same answer as the first, and joining the in-flight promise IS that answer.
 * Not a boolean flag: a flag would let the second caller return before the
 * agent exists, and Control would render `unknown` over a session that is
 * halfway born.
 */
export function ensureAgent(): Promise<void> {
  if (opening) return opening;
  const p = openAgentOnce().finally(() => {
    if (opening === p) opening = null;
  });
  opening = p;
  return p;
}

async function openAgentOnce(): Promise<void> {
  await refreshOperator();
  // `host_down` with a fallback is acted on too: the agent is stranded on a
  // host that stopped answering, nothing in this panel could reach it, and
  // `ensure_operator` starts it on the fallback (the backend picks the same
  // host the status named). Without a fallback there is nowhere to go.
  const before = get(operatorState);
  if (before !== 'absent' && !(before === 'host_down' && get(operatorFallback))) return;
  operatorState.set('waking');
  const r = await invokeCmd<SessionRow>('ensure_operator');
  if (!r.ok) {
    operatorState.set(before);
    // Say why under the button, as Restart and Replace do (review w44-1).
    operatorError.set(`Couldn't start the agent: ${errorText(r.error)}`);
    return;
  }
  operatorFallback.set(null);
  operatorSession.set(r.value);
  operatorState.set('ready');
}

/**
 * Restart the operator's session (the `lost` recovery) and refresh status
 * afterward. If the session row is not in the store — the panel was never
 * opened, or status has not resolved yet — there is nothing to restart.
 *
 * Every way this stops short says why in `operatorError`, which the panel
 * shows under the button; a failed restart also raises the sticky error
 * toast every other restart does (Sidebar, SessionDetails).
 */
export async function restartOperator(opts: { force?: boolean } = {}): Promise<void> {
  operatorError.set(null);
  const session = get(operatorSession);
  if (!session) {
    operatorError.set("The agent's session is not known yet. Leave Control and open it again.");
    return;
  }
  // The operator's session is an ordinary fleet row with an owner, so a
  // restart of it is `restart_session`, spec §4.3's `own` tier (multi-user M1,
  // F2b). The gate lives HERE rather than on AgentPanel's button because this
  // is the funnel: the panel's `lost` recovery, and anything else that comes
  // to want it, both arrive through this function.
  const blocked = sessionActionBlocked(session, 'restart_session');
  if (blocked !== null) {
    operatorError.set(blocked);
    return;
  }
  const r = await restartSession(session.host_alias, session.tmux_name, undefined, {}, { force: opts.force });
  if (!r.ok) {
    operatorError.set(`Restart failed: ${errorText(r.error)}`);
    // `E_SELF_TARGET` (a hub where the agent was once registered as the
    // fleet controller) offers "Restart anyway": this funnel again, forced.
    pushRestartError(r.error, session.host_alias, session.tmux_name, () => void restartOperator({ force: true }));
    return;
  }
  await refreshOperator();
}

/**
 * Replace the agent (the `token_revoked` recovery, redesign step 9.1): kill
 * its session, then start a new one, which mints a fresh token. The caller
 * confirms first: a kill is always confirmed. Gated like `restartOperator`,
 * on the `own` tier of `kill_session`, and every way it stops short says why
 * in `operatorError`.
 */
export async function replaceOperator(): Promise<void> {
  operatorError.set(null);
  const session = get(operatorSession);
  if (!session) {
    operatorError.set("The agent's session is not known yet. Leave Control and open it again.");
    return;
  }
  const blocked = sessionActionBlocked(session, 'kill_session');
  if (blocked !== null) {
    operatorError.set(blocked);
    return;
  }
  const r = await killSession(session.host_alias, session.tmux_name);
  if (!r.ok) {
    operatorError.set(`Kill failed: ${errorText(r.error)}`);
    pushError(r.error, 'Kill failed');
    return;
  }
  operatorSession.set(null);
  await ensureAgent();
}

/**
 * Hand `text` to the agent (persona design, step 5: "Change with the
 * agent" on a dashboard): wake it when it is absent, put the text in its
 * composer unsent, and open Control's Chat tab on it. The person finishes
 * the ask and presses Enter. False when the agent could not be reached;
 * Control then shows why, as it does on any visit.
 */
export async function askAgent(text: string): Promise<boolean> {
  if (!get(operatorSession)) await ensureAgent();
  const row = get(operatorSession);
  openControl('chat');
  if (!row) return false;
  insertIntoComposer(row.id, text);
  return true;
}

/** PURE: a login in words: "mac · work" or "mac · own login". */
export function loginLabel(l: { host_alias: string; profile: string | null }): string {
  return `${l.host_alias} · ${l.profile ?? 'own login'}`;
}

/** PURE: the same login. */
export function sameLogin(
  a: { host_alias: string; profile: string | null } | null | undefined,
  b: { host_alias: string; profile: string | null } | null | undefined,
): boolean {
  return !!a && !!b && a.host_alias === b.host_alias && (a.profile ?? null) === (b.profile ?? null);
}

/**
 * Control's login, chosen by hand (Martin, 2026-12-12): the choice, where it
 * runs, and the logins it could take. A hub without the tool answers an
 * error, which the picker shows.
 */
export function listOperatorLogins() {
  return invokeCmd<OperatorLoginView>('operator_login', { action: 'list' });
}

/**
 * Pin Control to `login` (restarts it there; same conversation on its own
 * host), or `null` for Automatic (moves nothing). Reads status again after.
 */
/** Why a login choice was refused, in the hub's own words when it wrote
 *  them for people (review w48-3): a strict start Control cannot make comes
 *  back `E_HOST_OFFLINE`, whose fixed sentence ("The host is offline")
 *  hides that nothing was changed and that the cause may be an org or a
 *  missing claude. Every other failure reads as `errorText` words it. */
export function loginChoiceErrorText(e: IpcError): string {
  const msg = (e.message ?? '').trim();
  if (e.code === 'E_HOST_OFFLINE' && /^(Control cannot be started on |the operator's host )/.test(msg)) {
    const said = msg.charAt(0).toUpperCase() + msg.slice(1);
    return /[.!?]$/.test(said) ? said : `${said}.`;
  }
  return errorText(e);
}

export async function chooseOperatorLogin(login: PinnedLogin | null) {
  const r = login
    ? await invokeCmd<OperatorLoginView>('operator_login', {
        action: 'set',
        hostAlias: login.host_alias,
        profile: login.profile ?? '',
      })
    : await invokeCmd<OperatorLoginView>('operator_login', { action: 'auto' });
  if (r.ok) operatorPinned.set(r.value?.pinned ?? null);
  await refreshOperator();
  return r;
}

<script lang="ts">
  // A "Paused · limit" row's two answers (redesign step 4.4), as the Main
  // board draws them: Switch account resumes the conversation under the login
  // on its host with the most headroom, after the person sees which one; Wait
  // folds the buttons into "Waiting until <reset>". Nothing moves without the
  // second press: AI proposes, a person confirms. With automatic switching
  // on (`account_switch.ts`) the row says where the fleet will move it, or
  // that no login has room, so nobody presses Switch for nothing.
  import { restartSession, type SessionRow } from './sessions';
  import { push, pushError } from './toasts';
  import { hubStatus, hubActionBlocked } from './hub';
  import { hubConnection } from './hub_connection';
  import { sessionBlocked } from './share';
  import {
    loginLabel,
    nextReset,
    resetText,
    switchCheck,
    switchTarget,
    usedText,
    unwait,
    waitOf,
    waitingOut,
    waitOut,
    type HostLogin,
  } from './account_limits';
  import { hubNowSecs, nowTick } from './now_tick';
  import { accountUsage } from './account_usage_store';
  import { get } from 'svelte/store';
  import { autoSwitchState, loadAutoSwitch, switchesAutomatically } from './account_switch';
  import { hostByAlias } from './hosts';
  import { isSetupToken } from './control_escalations';
  import SignInAgain from './SignInAgain.svelte';

  let {
    sess,
    resetsAt,
    accountName,
    signedOut = false,
  }: {
    sess: SessionRow;
    /** When the limit resets (unix seconds); `null` when the reading has none. */
    resetsAt: number | null;
    accountName: (uuid: string) => string;
    /** The row is blocked because its login is signed out, not at a limit
     *  (review w03-3): Switch account, to any signed-in login with room,
     *  and Sign in again for the login itself. The row names no automatic
     *  target: that preview reads the limit's rule. */
    signedOut?: boolean;
  } = $props();

  // Switching is a restart, so it takes restart's access answer.
  const restartBlocked = $derived(
    hubActionBlocked('restart_session', $hubStatus, $hubConnection) ??
      $sessionBlocked(sess, 'restart_session'),
  );
  let busy = $state(false);
  let target = $state<HostLogin | null>(null);

  const auto = $derived(!signedOut && switchesAutomatically($autoSwitchState));
  /** Where the automatic switch will take it: `undefined` while unknown,
   *  `null` when no login on the host has room. */
  let autoTarget = $state<HostLogin | null | undefined>(undefined);
  $effect(() => {
    void loadAutoSwitch();
  });
  $effect(() => {
    if (!auto) {
      autoTarget = undefined;
      return;
    }
    let live = true;
    void switchTarget(sess).then((t) => {
      if (live) autoTarget = t;
    });
    return () => {
      live = false;
    };
  });
  // A wait holds for the limit it was chosen for: while its reset is ahead,
  // or it is this limit's reset. A later limit (the row paused again after
  // the reset) asks afresh rather than "Waiting until <past time>".
  const waiting = $derived.by(() => {
    const w = waitOf($waitingOut, sess);
    if (w == null) return undefined;
    void $nowTick;
    const now = hubNowSecs();
    return w > now || (resetsAt != null && w >= resetsAt) ? w : undefined;
  });

  async function propose(e: MouseEvent) {
    e.stopPropagation();
    busy = true;
    const r = await switchCheck(sess, { signedOut });
    busy = false;
    // A check that failed is an error, never "no room" (review w03-9).
    if (!r.ok) {
      pushError(r.error, 'Checking the other logins failed');
      return;
    }
    if (r.value.target) {
      target = r.value.target;
      return;
    }
    // Review 2026-11-03 D15: a signed-out session needs any signed-in
    // login, so "no room" and a reset time would give the wrong reason.
    if (signedOut) {
      push({
        kind: 'info',
        message: `No other signed-in login on ${sess.host_alias}`,
        sub: 'Sign the login in again on the host, or add another account there',
      });
      return;
    }
    const next = r.value.headroom
      ? nextReset(r.value.headroom, get(accountUsage), hubNowSecs(), sess.launch_model)
      : null;
    push({
      kind: 'info',
      message: `No other login on ${sess.host_alias} has room left`,
      sub: next
        ? `Next reset: ${loginLabel(next.login, accountName)} ${resetText(next.at)} · another host may have room`
        : 'Another host may have room',
    });
  }

  async function confirm(e: MouseEvent) {
    e.stopPropagation();
    const t = target;
    if (!t || restartBlocked !== null) return;
    busy = true;
    const r = await restartSession(sess.host_alias, sess.tmux_name, t.profile ?? '');
    busy = false;
    target = null;
    if (!r.ok) pushError(r.error, 'Switching the account failed');
    else push({ kind: 'info', message: `Resumed under ${loginLabel(t, accountName)}` });
  }

  function cancel(e: MouseEvent) {
    e.stopPropagation();
    target = null;
  }

  /** The session's own login, signed in again from its row. */
  let signingIn = $state(false);
  const profile = $derived(sess.claude_profile ?? null);
  const token = $derived.by(() => {
    const h = $hostByAlias.get(sess.host_alias);
    return h ? isSetupToken(h, profile) : false;
  });

  function signInAgain(e: MouseEvent) {
    e.stopPropagation();
    signingIn = true;
  }

  // Like every handler here: the click is not the row's (review w09-5).
  function unwaitRow(e: MouseEvent) {
    e.stopPropagation();
    unwait(sess.id);
  }

  function wait(e: MouseEvent) {
    e.stopPropagation();
    if (resetsAt != null) waitOut(sess.id, resetsAt, sess.account_uuid);
  }
</script>

<div class="limit-actions" data-testid="limit-actions">
  {#if target}
    <span class="ask" data-testid="limit-switch-ask">
      Resume under {loginLabel(target, accountName)} · {usedText(target)}?
    </span>
    <button class="btn btn--chip" data-testid="limit-switch-confirm" disabled={busy} onclick={confirm}>Switch</button>
    <button class="btn btn--quiet" data-testid="limit-switch-cancel" disabled={busy} onclick={cancel}>Cancel</button>
  {:else if waiting != null}
    <span class="waiting" data-testid="limit-waiting">Waiting until {resetText(waiting)}</span>
    <button class="btn btn--quiet" data-testid="limit-unwait" onclick={unwaitRow}>Switch instead</button>
  {:else if auto && autoTarget === null}
    <span class="auto" data-testid="limit-auto-none">No other login on {sess.host_alias} has room</span>
    {#if resetsAt != null}
      <button class="btn btn--quiet" data-testid="limit-wait" onclick={wait}>Wait until {resetText(resetsAt)}</button>
    {/if}
  {:else}
    {#if auto && autoTarget}
      <span class="auto" data-testid="limit-auto">Moves to {loginLabel(autoTarget, accountName)} automatically</span>
    {/if}
    <button
      class="btn btn--chip"
      data-testid="limit-switch"
      disabled={busy || restartBlocked !== null}
      title={restartBlocked ?? 'Resume this conversation under the login on its host with the most headroom'}
      onclick={propose}
    >{auto && autoTarget ? 'Switch now' : 'Switch account'}</button>
    {#if signedOut}
      <button class="btn btn--quiet" data-testid="limit-sign-in-again" onclick={signInAgain}
        >{token ? 'New token…' : 'Sign in again'}</button
      >
    {/if}
    {#if resetsAt != null}
      <button class="btn btn--quiet" data-testid="limit-wait" onclick={wait}>Wait until {resetText(resetsAt)}</button>
    {/if}
  {/if}
</div>

{#if signingIn}
  <SignInAgain host={sess.host_alias} {profile} {token} onclose={() => (signingIn = false)} />
{/if}

<style>
  .limit-actions {
    display: flex;
    align-items: center;
    gap: 0.3rem;
    flex-wrap: wrap;
    padding-left: 0.85rem;
    margin-top: 0.2rem;
    font-size: var(--text-2xs);
  }
  .ask,
  .auto,
  .waiting {
    color: var(--fg-muted);
  }
</style>

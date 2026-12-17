<!--
  Control's login, chosen by hand (Martin, 2026-12-12: "I want to choose by
  hand where the fleet operator signs in, or which account"). A chip in
  Control's header: "Login: Automatic" or the host and login a person
  pinned. Its menu lists Automatic, the logins Control could take (best
  first, with each account's headroom) and the ones it cannot, greyed with
  why. Choosing a login restarts Control under it (the same conversation on
  its own host, a fresh start on another); Automatic moves nothing and lets
  fleet choose again. A pinned Control is not switched at its limit.
-->
<script lang="ts">
  import { tick } from 'svelte';
  import { leftOfUsed } from './account_usage';
  import {
    chooseOperatorLogin,
    listOperatorLogins,
    loginChoiceErrorText,
    loginLabel,
    operatorAccount,
    operatorPinned,
    sameLogin,
    type OperatorLoginView,
    type PinnedLogin,
  } from './operator';
  import { errorText } from './error_copy';
  import { push, pushError } from './toasts';

  const CHANGE_FAILED = "Couldn't change Control's login";
  import type { Result } from './result';

  let open = $state(false);
  let loading = $state(false);
  let busy = $state(false);
  let view = $state<OperatorLoginView | null>(null);
  let error = $state<string | null>(null);
  let root: HTMLElement | undefined = $state();
  let chipEl: HTMLButtonElement | undefined = $state();
  let menuEl: HTMLElement | undefined = $state();

  const chip = $derived($operatorPinned ? loginLabel($operatorPinned) : 'Automatic');
  const runningOn = $derived($operatorAccount ? loginLabel($operatorAccount) : null);
  /** The hub refused the list itself (E_FORBIDDEN): this device may not
   *  choose, and the menu says so rather than showing an error (w24-1). */
  let forbidden = $state(false);
  /** Bumped by each list read and each pick: an answer to an older read is
   *  dropped, so it cannot put back the pin a pick just changed (w24-1). */
  let seq = 0;

  // Whether this caller may choose at all: a hub older than the field lets
  // anyone it lists for (reviews w02-8). Not known yet (the list is loading
  // or failed) is not a yes: Automatic would send before the hub said
  // whether this device may (w24-1).
  const canChoose = $derived(view !== null && view.can_choose !== false);

  const menuItems = () => Array.from(menuEl?.querySelectorAll<HTMLElement>('[role=menuitemradio]:not(:disabled)') ?? []);

  /** Take a list read in: the rows, the pin and where Control runs, and
   *  whether this device may choose. The list is the newest word on the pin
   *  and on where Control runs: another device's choice changes no row, so
   *  no status re-read follows it (reviews w02-2, w16-2, w17-3). Used after
   *  a refused pick too, so the chip and the marks follow the rows (w45-4).
   *  False for a failure that is not a refusal to list. */
  function applyList(r: Result<OperatorLoginView>): boolean {
    forbidden = !r.ok && r.error.code === 'E_FORBIDDEN';
    if (r.ok) {
      view = r.value ?? null;
      if (r.value) {
        operatorPinned.set(r.value.pinned ?? null);
        if (r.value.current) operatorAccount.set(r.value.current);
      }
      return true;
    }
    // No stale choices under the error.
    view = null;
    return forbidden;
  }

  async function toggle() {
    open = !open;
    if (!open) return;
    error = null;
    loading = true;
    const mine = ++seq;
    const r = await listOperatorLogins();
    if (mine !== seq) return;
    loading = false;
    if (!applyList(r) && !r.ok) error = `Could not list logins: ${errorText(r.error)}`;
    await tick();
    if (!open) return;
    const all = menuItems();
    (all.find((el) => el.getAttribute('aria-checked') === 'true') ?? all[0])?.focus();
  }

  function close() {
    open = false;
    chipEl?.focus();
  }

  async function pick(login: PinnedLogin | null) {
    if (busy || !canChoose) return;
    // Nothing to do only when the choice is stored AND Control runs under
    // it: a pick that failed, or a birth that fell back, is sent again (the
    // hub answers a true no-op at no cost; reviews w02-1, w17-2).
    const noop = login
      ? sameLogin(login, $operatorPinned) && sameLogin(login, $operatorAccount)
      : !$operatorPinned;
    if (noop) {
      close();
      return;
    }
    busy = true;
    error = null;
    seq++;
    const r = await chooseOperatorLogin(login);
    busy = false;
    if (!open) {
      // The menu was closed meanwhile (a switch to another host takes a
      // while): a failure is said where it is seen, and a success takes
      // focus from nothing (reviews w02-3, w17-1).
      if (!r.ok) {
        const said = loginChoiceErrorText(r.error);
        if (said === errorText(r.error)) pushError(r.error, CHANGE_FAILED);
        else push({ kind: 'error', code: r.error.code, message: `${CHANGE_FAILED}: ${said}`, sticky: true });
      }
      return;
    }
    if (!r.ok) {
      error = loginChoiceErrorText(r.error);
      // The menu still lists what was true before the pick; the hub may
      // have moved Control or found that login spent meanwhile (w24-4).
      const mine = ++seq;
      const again = await listOperatorLogins();
      if (mine !== seq || !open) return;
      // A failed re-list keeps the rows shown under the pick's error, but
      // a refusal to list means this device may no longer choose (w45-4).
      if (again.ok || again.error.code === 'E_FORBIDDEN') applyList(again);
      return;
    }
    close();
  }

  function left(used: number | null | undefined): string {
    return used == null ? '' : `${leftOfUsed(used)}% left`;
  }

  function onDocDown(e: PointerEvent) {
    if (open && root && !root.contains(e.target as Node)) open = false;
  }
  // Tab out of the menu closes it rather than leaving it open behind the
  // focus. A focus that goes nowhere (an item disabled under it) is not that.
  function onFocusOut(e: FocusEvent) {
    const to = e.relatedTarget as Node | null;
    if (open && to && root && !root.contains(to)) open = false;
  }
  function onKey(e: KeyboardEvent) {
    if (!open) return;
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      close();
      return;
    }
    if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return;
    const all = menuItems();
    if (!all.length) return;
    // From the chip (where focus rests while the list loads) the arrows
    // enter the menu.
    if (e.target === chipEl) {
      e.preventDefault();
      all[e.key === 'ArrowDown' ? 0 : all.length - 1].focus();
      return;
    }
    if (!menuEl?.contains(e.target as Node)) return;
    e.preventDefault();
    const i = all.indexOf(document.activeElement as HTMLElement);
    all[(i + (e.key === 'ArrowDown' ? 1 : all.length - 1)) % all.length].focus();
  }
</script>

<svelte:document onpointerdown={onDocDown} />

<!-- svelte-ignore a11y_no_static_element_interactions -->
<span class="wrap" bind:this={root} onkeydown={onKey} onfocusout={onFocusOut}>
  <button
    type="button"
    bind:this={chipEl}
    class="btn btn--quiet login-chip"
    data-testid="control-login"
    aria-haspopup="menu"
    aria-expanded={open}
    title="Which host and account Control signs in with. Automatic: fleet picks the login with the most headroom and moves Control off a spent one."
    onclick={() => void toggle()}><span class="chip-text">Login: {busy ? 'switching…' : chip}</span></button
  >
  {#if open}
    <div class="pop" data-testid="control-login-menu">
      {#if runningOn}
        <p class="note" data-testid="control-login-current">Runs now as {runningOn}</p>
      {/if}
      <div class="menu" role="menu" aria-label="Control's login" bind:this={menuEl}>
        <button
          type="button"
          role="menuitemradio"
          aria-checked={!$operatorPinned}
          class="item"
          data-testid="control-login-auto"
          disabled={busy || loading || !canChoose}
          onclick={() => void pick(null)}
        >
          <span class="label">Automatic</span>
          <span class="hint">fleet chooses</span>
        </button>
        {#if loading}
          <p class="note">Loading logins…</p>
        {:else if view}
          {#each view.choices as c (`${c.host_alias}/${c.profile ?? ''}`)}
            <button
              type="button"
              role="menuitemradio"
              aria-checked={sameLogin(c, $operatorPinned)}
              class="item"
              data-testid="control-login-choice"
              disabled={busy || !canChoose}
              title={c.email ?? c.account_uuid}
              onclick={() => void pick({ host_alias: c.host_alias, profile: c.profile })}
            >
              <span class="label">{loginLabel(c)}{c.email ? ` (${c.email})` : ''}</span>
              <span class="hint">{left(c.used_pct)}</span>
            </button>
          {/each}
          {#each view.unavailable as u (`${u.host_alias}/${u.profile ?? ''}/${u.host}`)}
            <button
              type="button"
              role="menuitemradio"
              aria-checked="false"
              class="item"
              data-testid="control-login-unavailable"
              disabled
              title={u.why}
            >
              <span class="label">{u.host ? u.host_alias : loginLabel(u)}</span>
              <span class="hint why">{u.why}</span>
            </button>
          {/each}
        {/if}
      </div>
      {#if error}<p class="note err" role="alert" data-testid="control-login-error">{error}</p>{/if}
      {#if canChoose}
        <p class="note">A login you choose restarts Control there and is kept, also at its limit.</p>
      {:else if view || forbidden}
        <p class="note" data-testid="control-login-readonly">Control's login is chosen by the fleet's admin.</p>
      {/if}
    </div>
  {/if}
</span>

<style>
  .wrap {
    position: relative;
    display: inline-flex;
    flex: none;
  }
  /* `.btn` is a centred flex box: text-overflow does nothing on its
     anonymous text, so the text is a child that can shrink (w25-3). */
  .login-chip {
    max-width: 220px;
    justify-content: flex-start;
  }
  .chip-text {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .pop {
    position: absolute;
    right: 0;
    top: calc(100% + 6px);
    z-index: 20;
    width: 340px;
    display: flex;
    flex-direction: column;
    gap: 2px;
    padding: var(--space-2);
    border: 1px solid var(--control-border);
    border-radius: var(--radius-lg);
    background: var(--bg-pane);
    box-shadow: var(--shadow-pop);
    color: var(--fg);
  }
  .menu {
    display: flex;
    flex-direction: column;
    gap: 2px;
    max-height: 320px;
    overflow-y: auto;
  }
  .item {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: var(--space-2);
    padding: 6px var(--space-2);
    border: 0;
    border-radius: var(--radius-md);
    background: transparent;
    color: var(--fg);
    font: inherit;
    font-size: var(--text-sm);
    text-align: left;
    cursor: pointer;
  }
  .item[aria-checked='true'] {
    font-weight: 600;
  }
  .item:disabled {
    color: var(--fg-muted);
    cursor: default;
  }
  .item:hover:not(:disabled) {
    background: var(--bg-hover);
  }
  .item:focus-visible {
    outline: var(--ring-w) solid var(--ring);
    outline-offset: -2px;
  }
  .hint {
    flex: none;
    color: var(--fg-muted);
    font-size: var(--text-xs);
  }
  .why {
    flex: 1 1 auto;
    text-align: right;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .note {
    margin: var(--space-1) var(--space-2) 0;
    color: var(--fg-muted);
    font-size: var(--text-xs);
  }
  .err {
    color: var(--danger);
  }
</style>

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
    loginLabel,
    operatorAccount,
    operatorPinned,
    sameLogin,
    type OperatorLoginView,
    type PinnedLogin,
  } from './operator';
  import { errorText } from './error_copy';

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

  const menuItems = () => Array.from(menuEl?.querySelectorAll<HTMLElement>('[role=menuitemradio]:not(:disabled)') ?? []);

  async function toggle() {
    open = !open;
    if (!open) return;
    error = null;
    loading = true;
    const r = await listOperatorLogins();
    loading = false;
    if (r.ok) view = r.value ?? null;
    else error = `Could not list logins: ${errorText(r.error)}`;
    await tick();
    menuItems()[0]?.focus();
  }

  function close() {
    open = false;
    chipEl?.focus();
  }

  async function pick(login: PinnedLogin | null) {
    if (busy) return;
    if (sameLogin(login, $operatorPinned) || (!login && !$operatorPinned)) {
      close();
      return;
    }
    busy = true;
    error = null;
    const r = await chooseOperatorLogin(login);
    busy = false;
    if (!r.ok) {
      error = errorText(r.error);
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
    if (!all.length || !menuEl?.contains(e.target as Node)) return;
    e.preventDefault();
    const i = all.indexOf(document.activeElement as HTMLElement);
    all[(i + (e.key === 'ArrowDown' ? 1 : all.length - 1)) % all.length].focus();
  }
</script>

<svelte:document onpointerdown={onDocDown} />

<!-- svelte-ignore a11y_no_static_element_interactions -->
<span class="wrap" bind:this={root} onkeydown={onKey}>
  <button
    type="button"
    bind:this={chipEl}
    class="btn btn--quiet login-chip"
    data-testid="control-login"
    aria-haspopup="menu"
    aria-expanded={open}
    title="Which host and account Control signs in with. Automatic: fleet picks the login with the most headroom and moves Control off a spent one."
    onclick={() => void toggle()}>Login: {busy ? 'switching…' : chip}</button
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
          disabled={busy}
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
              disabled={busy}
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
      <p class="note">A login you choose restarts Control there and is kept, also at its limit.</p>
    </div>
  {/if}
</span>

<style>
  .wrap {
    position: relative;
    display: inline-flex;
    flex: none;
  }
  .login-chip {
    max-width: 220px;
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

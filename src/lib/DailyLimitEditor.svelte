<script lang="ts">
  // The daily limit of an API-key account (review w49-1): the hub's
  // E_ACCOUNT_LIMIT refusal says "raise or clear the limit on the Accounts
  // page", so this is where it is changed. The limit is per account; the hub
  // finds it through any profile login on it. The hub does not report the
  // current value to the page, so the field starts empty: a number sets a
  // new limit, Clear removes it.
  import { setDailyLimit } from './add_account';
  import { push, pushError } from './toasts';

  let {
    host,
    profile,
    blocked = null,
  }: {
    /** A profile login on the account: the hub resolves the account from it. */
    host: string;
    profile: string;
    blocked?: string | null;
  } = $props();

  // A number input binds a number, or null when it is empty or not a number.
  let value = $state<number | string | null>('');
  let busy = $state(false);
  const parsed = $derived(value === null || String(value).trim() === '' ? null : Number(value));
  const invalid = $derived(parsed !== null && (!Number.isFinite(parsed) || parsed <= 0));

  async function save(usd: number | null) {
    if (blocked || busy) return;
    busy = true;
    const r = await setDailyLimit(host, profile, usd);
    busy = false;
    if (!r.ok) {
      pushError(r.error, 'Daily limit not saved');
      return;
    }
    value = '';
    push({ kind: 'info', message: usd === null ? 'Daily limit cleared' : `Daily limit set to $${usd}` });
  }
</script>

<div class="daily-limit" data-testid="account-daily-limit">
  <label>
    <span class="sub">Daily limit (USD, UTC day)</span>
    <input
      type="number"
      min="0"
      step="1"
      inputmode="decimal"
      placeholder="e.g. 20"
      bind:value
      disabled={busy || blocked !== null}
      aria-invalid={invalid}
      data-testid="account-daily-limit-input"
    />
  </label>
  <button
    type="button"
    class="btn"
    disabled={busy || blocked !== null || parsed === null || invalid}
    title={blocked ?? ''}
    onclick={() => void save(parsed)}
    data-testid="account-daily-limit-save">Set</button
  >
  <button
    type="button"
    class="btn btn--quiet"
    disabled={busy || blocked !== null}
    title={blocked ?? 'Remove the daily limit'}
    onclick={() => void save(null)}
    data-testid="account-daily-limit-clear">Clear limit</button
  >
</div>

<style>
  .daily-limit {
    display: flex;
    align-items: flex-end;
    gap: var(--space-2);
    flex-wrap: wrap;
    margin-top: var(--space-1);
  }
  .daily-limit label {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }
  .daily-limit input {
    width: 8rem;
  }
</style>

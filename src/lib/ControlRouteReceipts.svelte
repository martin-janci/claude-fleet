<!--
  Redesign step 9.9 (Jev K2): under what the person just sent in Control,
  where it goes: "About Hub federation v2 · Proposed by Jev · Change", or,
  for a message too short or unclear to route, a question with the
  missions and sessions to pick from (one row: ControlRoutePicker). Gap plan G3.9: a receipt about a
  session offers "↳ Send to <session>", which hands the message on (and
  then reads "↳ Sent to session <name> ↗"); G7.8: one about a mission
  offers "↳ Send to <mission>", which answers its open question with the
  message ("↳ Sent to mission <name> ↗"), and its name opens it.
  Mounted beside Control's composer;
  it watches the outbox for this session's prompts once
  they are sent, and routes each one once.
-->
<script lang="ts">
  import { onMount, tick } from 'svelte';
  import ProposedBy from './ProposedBy.svelte';
  import ControlRoutePicker from './ControlRoutePicker.svelte';
  import { outbox, type OutboxMessage } from './outbox';
  import { openInControl, openMissionInControl } from './control_room';
  import { CONTROL, choose, dismissReceipt, handOn, handingOn, optionOf, quoteOf, receipts, routeSent, shownOption, targetOf, type Receipt } from './control_route';

  let { sessionId }: { sessionId: number } = $props();

  /** Prompts already routed (or present before this mounted). */
  const seen = new Set<string>();
  let primed = false;
  let changing = $state<string | null>(null);
  let listEl: HTMLElement | undefined = $state();
  /** Why a hand-on did not happen, per receipt. */
  let handErrors = $state<Record<string, string>>({});

  async function send(r: Receipt) {
    const why = await handOn(r.key);
    const { [r.key]: _drop, ...rest } = handErrors;
    handErrors = why ? { ...rest, [r.key]: why } : rest;
  }

  const DELIVERED: ReadonlySet<OutboxMessage['state']> = new Set(['sent', 'queued', 'received']);

  onMount(() =>
    outbox.store.subscribe((v) => {
      const msgs = v.msgs[sessionId] ?? [];
      for (const m of msgs) {
        if (seen.has(m.id)) continue;
        if (!primed) {
          // Messages from before Control was on screen are not routed.
          seen.add(m.id);
          continue;
        }
        if (m.kind !== 'prompt' || !DELIVERED.has(m.state)) continue;
        seen.add(m.id);
        void routeSent(m.id, m.text);
      }
      primed = true;
    }),
  );

  function label(r: Receipt): string | null {
    const opt = shownOption(r);
    if (opt === CONTROL) return 'For Control itself';
    const t = targetOf(r.route, opt);
    return t ? `About ${t.name}` : null;
  }

  function open(r: Receipt) {
    const t = r.handed ?? targetOf(r.route, shownOption(r));
    if (!t) return;
    if (t.kind === 'mission') {
      openMissionInControl(t.id);
      if (r.chosen === null) void choose(r.key, optionOf(t));
      return;
    }
    if (openInControl(t.id, t.name) && r.chosen === null) void choose(r.key, optionOf(t));
  }

  /** Focus `sel` inside receipt `key` once it is drawn. A pick and Change
   *  each replace the control that had focus; without this it falls to the
   *  page (review w25-6). */
  async function focusIn(key: string, sel: string) {
    await tick();
    const row = Array.from(listEl?.querySelectorAll<HTMLElement>('[data-testid="control-route-receipt"]') ?? []).find(
      (el) => el.dataset.key === key,
    );
    row?.querySelector<HTMLElement>(sel)?.focus();
  }

  function pick(r: Receipt, option: string) {
    changing = null;
    void choose(r.key, option);
    void focusIn(r.key, '[data-testid="control-route-change"]');
  }

  function change(key: string) {
    changing = key;
    void focusIn(key, '[data-testid="control-route-choice"], [data-testid="control-route-choice-control"]');
  }
</script>

{#if $receipts.length > 0}
  <div class="receipts" data-testid="control-route-receipts" bind:this={listEl}>
    {#each $receipts as r (r.key)}
      {@const text = label(r)}
      <div class="receipt" data-testid="control-route-receipt" data-outcome={r.route.outcome} data-key={r.key}>
        {#if r.handed}
          <button type="button" class="target link" data-testid="control-route-handed" onclick={() => open(r)}
            >↳ Sent to {r.handed.kind} {r.handed.name} ↗</button
          >
        {:else if text && changing !== r.key}
          {@const t = targetOf(r.route, shownOption(r))}
          {#if t}
            <button type="button" class="target link" data-testid="control-route-target" onclick={() => open(r)}
              >{text}</button
            >
          {:else}
            <span class="target" data-testid="control-route-target">{text}</span>
          {/if}
          {#if r.chosen === null}
            <ProposedBy
              proposal={r.route.proposal}
              field="control_route"
              testid="control-route-proposed"
              onchange={() => change(r.key)}
            />
          {:else}
            <span aria-hidden="true">·</span>
            <button type="button" class="link" data-testid="control-route-change" onclick={() => change(r.key)}
              >Change</button
            >
          {/if}
          {#if t}
            <button type="button" class="hand" data-testid="control-route-send" disabled={$handingOn.has(r.key)} onclick={() => void send(r)}
              >↳ Send to {t.name}</button
            >
          {/if}
          {#if handErrors[r.key]}
            <span class="hand-error" role="alert" data-testid="control-route-send-error">{handErrors[r.key]}</span>
          {/if}
        {:else}
          <span class="ask" data-testid="control-route-ask">Which mission or session is this about?</span>
          {#if r.text.trim()}
            <span class="quote" data-testid="control-route-quote" title={r.text}>“{quoteOf(r.text)}”</span>
          {/if}
          <ControlRoutePicker targets={r.route.targets} onpick={(option) => pick(r, option)} />
        {/if}
        <button type="button" class="dismiss" data-testid="control-route-dismiss" title="Dismiss" aria-label="Dismiss" onclick={() => dismissReceipt(r.key)}
          >✕</button
        >
      </div>
    {/each}
  </div>
{/if}

<style>
  .dismiss {
    margin-left: auto;
    border: none;
    background: none;
    color: var(--fg-muted);
    cursor: pointer;
    padding: 0 var(--space-1);
  }
  .dismiss:hover { color: var(--fg); }
  .receipts {
    flex-basis: 100%;
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
  }
  .receipt {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px;
    font-size: var(--text-xs);
    color: var(--fg-muted);
  }
  .target {
    color: var(--fg);
  }
  .quote {
    font-style: italic;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    flex: 0 1 auto;
    min-width: 0;
    max-width: 24ch;
  }
  .link {
    background: none;
    border: none;
    padding: 0;
    color: var(--accent);
    cursor: pointer;
    font: inherit;
  }
  .hand {
    font: inherit;
    padding: 1px 8px;
    border-radius: var(--radius-pill);
    border: 1px solid var(--border);
    background: var(--bg-raise);
    color: var(--fg);
    cursor: pointer;
  }
  .hand:hover {
    border-color: var(--accent);
  }
  .hand-error {
    color: var(--usage-crit);
  }
</style>

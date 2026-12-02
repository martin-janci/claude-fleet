<!--
  Confirms as cards in the transcript (Orbit Fleet redesign step 9.2): the
  control-API calls the operator is waiting on — its starts and kills always
  need a person (M9.7) — shown where the conversation is, as the manual's
  QuestionCard, instead of a dialog over the whole window. Mounted inside an
  agent transcript; while one is mounted the dialog
  leaves the operator's requests to it (`confirms.ts`).
  G4.9 (the fleet agent board): two or more waiting at once are one plan,
  one card listing each step with "Confirm N · Cancel". Confirm answers each
  step in the order it was asked; one that fails to answer stays listed.
-->
<script lang="ts">
  import { onMount, untrack } from 'svelte';
  import { get } from 'svelte/store';
  import QuestionCard from './kit/QuestionCard.svelte';
  import ConfirmAbout from './ConfirmAbout.svelte';
  import { answerConfirm, answering, cardConfirms, dismissConfirm, failedConfirms, hostConfirmCards } from './confirms';
  import { shortAge } from './session_status';
  import type { ConfirmRequest } from './mcp';

  let { mac = false }: { mac?: boolean } = $props();

  onMount(() => hostConfirmCards());

  // A ticking clock for "asked 2m ago"; a minute is the finest it says.
  let nowSec = $state(Math.floor(Date.now() / 1000));
  onMount(() => {
    const t = setInterval(() => (nowSec = Math.floor(Date.now() / 1000)), 30_000);
    return () => clearInterval(t);
  });

  /** The operator's call in words, the tool name kept for the exact detail. */
  const WORDS: Record<string, string> = {
    new_session: 'Start a session',
    kill_session: 'Kill a session',
    restart_session: 'Restart a session',
    rewind_conversation: 'Fork or rewind a conversation',
    broadcast_prompt: 'Send a prompt to several sessions',
    delete_worktree: 'Delete a worktree',
    set_clipboard: 'Set the clipboard',
  };

  function question(r: ConfirmRequest): string {
    return `${r.about?.title ?? WORDS[r.tool] ?? `Run ${r.tool}`}?`;
  }

  function detail(r: ConfirmRequest): string {
    return r.summary ? `${r.tool} ${r.summary}` : r.tool;
  }

  const plan = $derived($cardConfirms.length > 1 ? $cardConfirms : null);
  const planBusy = $derived(plan ? plan.some((r) => $answering.has(r.nonce)) : false);

  /** One answer for every step, oldest first: a step is never approved
   *  ahead of one asked before it. */
  async function answerPlan(approved: boolean) {
    if (settling) return;
    for (const r of plan ?? []) {
      const ok = await answerConfirm(r.nonce, approved);
      // An approval that did not reach the hub stops the ones after it
      // (review w27-5): the kill of the old session must not go ahead of the
      // start of its replacement. One the hub no longer holds (expired,
      // answered elsewhere) is no failure and holds nothing back; Cancel
      // goes on, as denying the rest is always safe.
      if (approved && !ok && get(failedConfirms).has(r.nonce)) break;
    }
  }

  // Review w27-6. A card takes the keyboard focus when it arrives over an
  // empty queue, not when it replaces one already on screen (one request
  // becoming a plan of two, a plan shrinking to one): there the focus, and
  // the key about to be pressed, belong to what the person was reading.
  // And when the list grows, the answers hold still for a beat: the button
  // under the pointer has just changed from "Approve" to "Confirm 2".
  const SETTLE_MS = 600;
  let seenCount = 0;
  let arrived = $state(true);
  let settling = $state(false);
  let settleTimer: ReturnType<typeof setTimeout> | undefined;
  $effect.pre(() => {
    const n = $cardConfirms.length;
    untrack(() => {
      if (n > seenCount) {
        arrived = seenCount === 0;
        if (seenCount > 0) {
          settling = true;
          clearTimeout(settleTimer);
          settleTimer = setTimeout(() => (settling = false), SETTLE_MS);
        }
      } else if (n < seenCount && n > 0) {
        arrived = false;
      }
      seenCount = n;
    });
  });
  onMount(() => () => clearTimeout(settleTimer));
  /** A single card's answer; not during the beat either (a key press goes
   *  through the card's number keys, not the button's `disabled`). */
  function answerOne(nonce: string, approved: boolean) {
    if (settling) return;
    return answerConfirm(nonce, approved);
  }

  const planFailed = $derived(plan ? plan.some((r) => $failedConfirms.has(r.nonce)) : false);

  /** A step whose answer failed can be dismissed here, so a request the hub
   *  will not take does not stay up with buttons that only fail again. */
  function dismissPlan() {
    for (const r of plan ?? []) if ($failedConfirms.has(r.nonce)) dismissConfirm(r.nonce);
  }
</script>

{#if plan}
  <div class="confirm-cards" data-testid="confirm-cards">
    <QuestionCard
      question={`${plan.length} steps need your OK`}
      age={plan[0].asked_at > 0 ? `asked ${shortAge(plan[0].asked_at, nowSec)} ago` : undefined}
      label="The agent's plan needs your OK"
      testid="confirm-plan"
      enter={arrived}
      {mac}
      answers={[
        { label: `Confirm ${plan.length}`, onselect: () => void answerPlan(true), disabled: planBusy || settling, testid: 'confirm-plan-approve' },
        { label: 'Cancel', onselect: () => void answerPlan(false), disabled: planBusy || settling, testid: 'confirm-plan-cancel' },
        ...(planFailed ? [{ label: 'Dismiss', onselect: dismissPlan, disabled: planBusy || settling, testid: 'confirm-plan-dismiss' }] : []),
      ]}
    >
      <ol class="steps" data-testid="confirm-plan-steps">
        {#each plan as r (r.nonce)}
          <li data-testid="confirm-plan-step">
            <span>{question(r).replace(/\?$/, '')}</span>
            {#if r.about}<ConfirmAbout about={r.about} tool={r.tool} summary={r.summary} />{:else}<span class="mono">{detail(r)}</span>{/if}
          </li>
        {/each}
      </ol>
      <p class="why">They start, move or kill sessions, so each waits for you. Nothing runs until you confirm.</p>
      {#if planFailed}<p class="failed" role="status" data-testid="confirm-plan-failed">Your answer did not reach the hub. Try again, or dismiss the steps it could not take.</p>{/if}
    </QuestionCard>
  </div>
{:else if $cardConfirms.length > 0}
  <div class="confirm-cards" data-testid="confirm-cards">
    {#each $cardConfirms as r (r.nonce)}
      {@const busy = $answering.has(r.nonce)}
      {@const failed = $failedConfirms.get(r.nonce)}
      <QuestionCard
        question={question(r)}
        age={r.asked_at > 0 ? `asked ${shortAge(r.asked_at, nowSec)} ago` : undefined}
        detail={r.about ? undefined : detail(r)}
        label="The agent needs your OK"
        testid="confirm-card"
        enter={arrived}
        {mac}
        answers={[
          { label: 'Approve', onselect: () => void answerOne(r.nonce, true), disabled: busy || settling, testid: 'confirm-card-approve' },
          { label: 'Deny', onselect: () => void answerOne(r.nonce, false), disabled: busy || settling, testid: 'confirm-card-deny' },
          ...(failed !== undefined ? [{ label: 'Dismiss', onselect: () => dismissConfirm(r.nonce), disabled: busy, testid: 'confirm-card-dismiss' }] : []),
        ]}
      >
        {#if r.about}<ConfirmAbout about={r.about} tool={r.tool} summary={r.summary} />{/if}
        <p class="why">The agent's starts and kills always wait for you. Nothing runs until you approve.</p>
        {#if failed !== undefined}<p class="failed" role="status" data-testid="confirm-card-failed">Your answer did not reach the hub: {failed}. Try again, or dismiss this card.</p>{/if}
      </QuestionCard>
    {/each}
  </div>
{/if}

<style>
  .confirm-cards {
    flex-basis: 100%;
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
  }
  .steps {
    margin: 0;
    padding-left: var(--space-4);
    display: flex;
    flex-direction: column;
    gap: 2px;
    font-size: var(--text-xs);
  }
  .steps .mono {
    color: var(--fg-muted);
    overflow-wrap: anywhere;
  }
  .failed {
    margin: 0;
    color: var(--usage-crit);
    font-size: var(--text-xs);
  }
  .why {
    margin: 0;
    color: var(--fg-muted);
    font-size: var(--text-xs);
  }
</style>

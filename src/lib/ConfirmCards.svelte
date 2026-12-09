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
  import { onMount, tick, untrack } from 'svelte';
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
    // Review w46-3: the rest of what the agent's confirms cover.
    add_project: 'Add a repository (it can create a private GitHub repository)',
    spawn_review: 'Start a review session',
    new_bg_session: 'Start a background session',
    restore_host_sessions: 'Restore lost sessions',
    send_prompt: 'Type a prompt into a session',
    queue_prompt: 'Queue a prompt for a session',
    run_prompt: 'Run a prompt in a session',
    send_message: 'Send a message to a session',
    dispatch_task: 'Hand a task to a session',
    session_share: 'Share a session',
    session_unshare: 'Stop sharing a session',
    session_narrow: "Narrow a session's sharing",
    review_request: 'Ask for a review of a session',
    access_requests: 'Answer an access request',
  };

  const PROMPT_TOOLS = new Set(['send_prompt', 'queue_prompt', 'run_prompt', 'send_message', 'dispatch_task', 'broadcast_prompt']);
  const SHARE_TOOLS = new Set(['session_share', 'session_unshare', 'session_narrow', 'review_request', 'access_requests']);
  /** What approving does, by the tool (review w46-3): not every confirm
   *  starts or kills a session. */
  function why(tool: string): string {
    if (PROMPT_TOOLS.has(tool)) return 'It types into a session you did not write to. Nothing runs until you approve.';
    if (SHARE_TOOLS.has(tool)) return 'It changes who can read or drive a session. Nothing runs until you approve.';
    if (tool === 'add_project') return 'It can create a repository on GitHub. Nothing runs until you approve.';
    return "The agent's starts and kills always wait for you. Nothing runs until you approve.";
  }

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
      // An approval that did not record stops the ones after it (review
      // w27-5, w04-1): the kill of the old session must not go ahead of the
      // start of its replacement, whether that start failed to reach the hub
      // or the hub no longer held it (expired, denied on another device).
      // The rest stay as cards to read. Cancel goes on, as denying the rest
      // is always safe.
      if (approved && !ok) break;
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
  // Approve is never where the focus lands for a request not yet read
  // (review w46-1): the card takes the focus on arrival (or when a resync
  // swaps one request for another), and an Enter meant for what was there
  // before must not approve it. Deny / Cancel takes it, as the confirm
  // dialog does.
  let rootEl = $state<HTMLElement>();
  let seenNonces = '';
  $effect(() => {
    const nonces = $cardConfirms.map((r) => r.nonce).join(' ');
    untrack(() => {
      const changed = nonces !== seenNonces;
      seenNonces = nonces;
      if (!changed || nonces === '') return;
      void tick().then(() => {
        const active = document.activeElement as HTMLElement | null;
        if (!rootEl || !active || !rootEl.contains(active) || !active.dataset.testid?.endsWith('-approve')) return;
        rootEl.querySelector<HTMLElement>('[data-testid="confirm-card-deny"], [data-testid="confirm-plan-cancel"]')?.focus({ preventScroll: true });
      });
    });
  });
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
  <div class="confirm-cards" data-testid="confirm-cards" bind:this={rootEl}>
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
      <p class="why">Each step waits for you. Nothing runs until you confirm.</p>
      {#if planFailed}<p class="failed" role="status" data-testid="confirm-plan-failed">Your answer did not reach the hub. Try again, or dismiss the steps it could not take.</p>{/if}
    </QuestionCard>
  </div>
{:else if $cardConfirms.length > 0}
  <div class="confirm-cards" data-testid="confirm-cards" bind:this={rootEl}>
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
        <p class="why">{why(r.tool)}</p>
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

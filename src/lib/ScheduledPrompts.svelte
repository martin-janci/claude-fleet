<script lang="ts">
  // The session's "Send later" prompts that have not gone out yet, above the
  // composer, each with when it goes and a cancel (review w13-9). Without it
  // a scheduled prompt was invisible on the desktop once the Undo toast went:
  // withdrawing it needed the phone or MCP.
  import { untrack } from 'svelte';
  import { errorText, isOlderHub, mayHaveGoneThrough } from './error_copy';
  import { cancelQueuedPrompt, queuePrompt, queuedPrompts, type QueuedPrompt } from './sessions';
  import { dismissFailed, dismissedFailed, failedPrompts, scheduledWhen, waitingPrompts } from './send_later';
  import { heldPreview } from './composer_hold';
  import { push, pushError } from './toasts';
  import { hubActionBlocked, hubStatus } from './hub';
  import { hubConnection } from './hub_connection';
  import { sessionIdBlocked } from './share';

  let {
    sessionId,
    refreshKey = 0,
  }: {
    sessionId: number;
    /** Bumped by the host when the list may have changed: a prompt was
     *  scheduled, or a turn started (a waiting prompt may have gone). */
    refreshKey?: number;
  } = $props();

  let waiting = $state<QueuedPrompt[]>([]);
  /** Prompts whose typing failed in the last day (review w92-3). */
  let failed = $state<QueuedPrompt[]>([]);
  /** A failed prompt being sent again: one at a time, so a double click
   *  cannot queue its words twice (review w99-2). */
  let resending = $state<number | null>(null);
  // The session `waiting` was read for. One instance serves every session
  // (ConversationPanel is not keyed), so the list is drawn, and a cancel
  // sent, only for the session it belongs to.
  let waitingFor = $state<number | null>(null);
  let stale = $state(false);
  let cancelling = $state<number | null>(null);
  const readBlocked = $derived(
    hubActionBlocked('queued_prompts', $hubStatus, $hubConnection) ?? $sessionIdBlocked(sessionId, 'queued_prompts'),
  );
  const cancelBlocked = $derived(
    hubActionBlocked('cancel_queued_prompt', $hubStatus, $hubConnection) ??
      $sessionIdBlocked(sessionId, 'cancel_queued_prompt'),
  );
  // Send again is a `queue_prompt`, gated like every other one (review w09-2).
  const sendBlocked = $derived(
    hubActionBlocked('queue_prompt', $hubStatus, $hubConnection) ?? $sessionIdBlocked(sessionId, 'queue_prompt'),
  );
  const shown = $derived(waitingFor === sessionId ? waiting : []);
  const shownFailed = $derived(waitingFor === sessionId ? failed : []);

  /** Codes that mean "this hub or share has no such list", not a blip. */
  // No `E_UNKNOWN_COMMAND`: nothing produces it (review w15-8); a desktop
  // older than the command answers `E_UNKNOWN`, which `isOlderHub` knows.
  const NO_LIST = new Set(['E_LOCAL_ONLY', 'E_HUB_PROTOCOL', 'E_FORBIDDEN', 'E_UNSUPPORTED']);

  function clear() {
    // Bumping `seq` drops a read still in flight for another session.
    ++seq;
    waiting = [];
    failed = [];
    waitingFor = null;
    stale = false;
  }

  let seq = 0;
  async function load(id: number) {
    if (readBlocked !== null) {
      clear();
      return;
    }
    const mine = ++seq;
    const r = await queuedPrompts(id);
    if (mine !== seq) return;
    if (r.ok) {
      waiting = waitingPrompts(r.value ?? []);
      const now = Math.floor(Date.now() / 1000);
      failed = failedPrompts(r.value ?? [], now, dismissedFailed(now));
      waitingFor = id;
      stale = false;
    } else if (NO_LIST.has(r.error.code) || isOlderHub(r.error) || waitingFor !== id) {
      // An older hub or no access shows nothing rather than an error
      // above every composer.
      waiting = [];
      failed = [];
      waitingFor = null;
      stale = false;
    } else {
      // A transient failure keeps what was shown: an empty list would read
      // as "cancelled" while the prompts are still due to go.
      stale = true;
    }
  }
  $effect(() => {
    const id = sessionId;
    void refreshKey;
    if (readBlocked !== null) {
      clear();
      return;
    }
    if (untrack(() => waitingFor) !== id) {
      clear();
      cancelling = null;
    }
    void load(id);
  });

  async function cancel(q: QueuedPrompt) {
    const owner = waitingFor;
    if (owner === null || cancelling !== null || cancelBlocked !== null) return;
    cancelling = q.id;
    const r = await cancelQueuedPrompt(owner, q.id);
    cancelling = null;
    if (!r.ok) {
      // The answer was lost: the cancel may have landed. If the list no
      // longer has it, its words are offered back as after a cancel
      // (review w92-4).
      if (mayHaveGoneThrough(r.error)) {
        // Through the component only while it still shows that session: a
        // `load` for a session the person has left would empty the strip of
        // the one they are on (review w09-2).
        let gone: boolean;
        if (sessionId === owner) {
          await load(owner);
          gone = waitingFor === owner && !waiting.some((w) => w.id === q.id);
        } else {
          const again = await queuedPrompts(owner);
          gone = again.ok && !waitingPrompts(again.value ?? []).some((w) => w.id === q.id);
        }
        if (gone) {
          push({
            kind: 'info',
            message: 'The scheduled prompt is no longer waiting',
            sub: `${heldPreview(q.body)} · ${errorText(r.error)}`,
            action: { label: 'Undo', run: () => void restore(owner, q) },
          });
          return;
        }
      }
      pushError(r.error, 'Could not cancel it');
    } else {
      // A cancel throws away words the person wrote: Undo queues them again
      // with the same timing (a time already passed sends when idle).
      push({
        kind: 'info',
        message: 'Scheduled prompt cancelled',
        sub: heldPreview(q.body),
        action: { label: 'Undo', run: () => void restore(owner, q) },
      });
    }
    if (sessionId === owner) await load(owner);
  }

  /** A failed prompt sent again, when the session is next idle. */
  async function sendAgain(q: QueuedPrompt) {
    const owner = waitingFor;
    if (owner === null || resending !== null || sendBlocked !== null) return;
    resending = q.id;
    const r = await queuePrompt(owner, q.body);
    if (!r.ok) {
      resending = null;
      pushError(r.error, 'Could not send it again');
      return;
    }
    dismissFailed(q, Math.floor(Date.now() / 1000));
    failed = failed.filter((f) => f.id !== q.id);
    resending = null;
    if (sessionId === owner) await load(owner);
  }

  function dismiss(q: QueuedPrompt) {
    dismissFailed(q, Math.floor(Date.now() / 1000));
    failed = failed.filter((f) => f.id !== q.id);
  }

  async function restore(owner: number, q: QueuedPrompt) {
    const r = await queuePrompt(owner, q.body, {
      ...(q.not_before != null ? { notBefore: q.not_before } : {}),
      untilLimitReset: !!q.until_limit_reset,
      skipIfArchived: !!q.skip_if_archived,
    });
    if (!r.ok) pushError(r.error, 'Could not schedule it again');
    if (sessionId === owner) await load(owner);
  }
</script>

{#if shown.length > 0 || shownFailed.length > 0}
  <div class="scheduled" data-testid="conv-scheduled">
    {#each shownFailed as q (q.id)}
      <div class="scheduled-chip scheduled-failed" role="status" data-testid="conv-scheduled-failed">
        <span class="scheduled-text" title={q.body}>Not sent: {heldPreview(q.body)}</span>
        {#if q.error}<span class="scheduled-when" title={q.error}>· {q.error}</span>{/if}
        <button
          type="button"
          class="btn btn--quiet scheduled-cancel"
          data-testid="conv-scheduled-send-again"
          disabled={resending !== null || readBlocked !== null || sendBlocked !== null}
          title={sendBlocked ?? undefined}
          onclick={() => void sendAgain(q)}>Send again</button>
        <button
          type="button"
          class="btn btn--quiet scheduled-cancel"
          data-testid="conv-scheduled-dismiss"
          onclick={() => dismiss(q)}>Dismiss</button>
      </div>
    {/each}
    {#if shown.length > 0}<span class="scheduled-head">Scheduled ({shown.length})</span>{/if}
    {#if stale}
      <span class="scheduled-stale" data-testid="conv-scheduled-stale">Couldn't refresh — showing what was loaded</span>
    {/if}
    {#each shown as q (q.id)}
      <div class="scheduled-chip" data-testid="conv-scheduled-item">
        <span class="scheduled-text" title={q.body}>{heldPreview(q.body)}</span>
        <span class="scheduled-when">· {scheduledWhen(q, Date.now())} ·</span>
        <button
          type="button"
          class="btn btn--quiet scheduled-cancel"
          data-testid="conv-scheduled-cancel"
          aria-label={`Cancel scheduled prompt: ${heldPreview(q.body)} (${scheduledWhen(q, Date.now())})`}
          title={cancelBlocked ?? 'Take it back before it goes'}
          disabled={cancelling !== null || cancelBlocked !== null}
          onclick={() => void cancel(q)}>cancel</button>
      </div>
    {/each}
  </div>
{/if}

<style>
  .scheduled {
    display: flex;
    flex-direction: column;
    gap: 4px;
    padding: 4px 12px 0;
    font-size: var(--text-xs);
    color: var(--fg-muted);
  }
  .scheduled-failed {
    color: var(--danger);
  }
  .scheduled-head {
    font-weight: 600;
  }
  .scheduled-stale {
    font-style: italic;
  }
  .scheduled-chip {
    display: flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
  }
  .scheduled-text {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    min-width: 0;
  }
  .scheduled-when {
    flex: none;
  }
  .scheduled-cancel {
    flex: none;
    font-size: var(--text-xs);
    padding: 0 4px;
  }
</style>

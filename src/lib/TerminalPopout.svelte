<script lang="ts">
  /**
   * A pop-out terminal window's whole page (redesign step 5.4): one
   * session's agent pane or shell terminal and nothing else. It loads what
   * the pane reads (the hub status, sessions, hosts and this client's
   * grants), follows their row events, picks the session without touching
   * the main window's remembered selection, and shows the same
   * `TerminalView` the main window does, attached under the window's own
   * label.
   */
  import { onDestroy, onMount } from 'svelte';
  import { get } from 'svelte/store';
  import type { UnlistenFn } from '@tauri-apps/api/event';
  import TerminalView from './TerminalView.svelte';
  import Toasts from './Toasts.svelte';
  import { loadHubStatus, hubStatus } from './hub';
  import { loadSessions, applySessionEvents, sessions, showFriendlyNames } from './sessions';
  import { displayName } from './attention';
  import { errorText } from './error_copy';
  import type { IpcError } from './result';
  import { getCurrentWindow } from '@tauri-apps/api/window';
  import { loadHosts, applyHostEvents } from './hosts';
  import { loadMyGrants, applyGrantChanges } from './access';
  import { subscribeToRowEvents } from './events';
  import { selectSession, selectedSession } from './selection';
  import { popoutTitle, type PopoutTarget } from './terminal_popout';

  let { popout }: { popout: PopoutTarget } = $props();

  /** `loading`, then `ready`; `gone` when the session is not in the fleet
   *  (killed while the window was opening), `unavailable` when no hub
   *  answers. */
  let phase: 'loading' | 'ready' | 'gone' | 'unavailable' | 'failed' = $state('loading');
  /** Why the first session list failed: not a sign the session is gone
   *  (review w50-4). */
  let loadError = $state<IpcError | null>(null);
  let unlisten: UnlistenFn | null = null;
  let destroyed = false;

  onMount(async () => {
    await loadHubStatus();
    if (destroyed) return;
    if (get(hubStatus).unavailable) {
      phase = 'unavailable';
      return;
    }
    // Subscribed before the first list, as App does, so no update is lost.
    const off = await subscribeToRowEvents({
      onSessionEvents: applySessionEvents,
      onHostEvents: applyHostEvents,
      onGrantChanged: applyGrantChanges,
    });
    if (destroyed) {
      off();
      return;
    }
    unlisten = off;
    await firstList();
  });

  async function firstList() {
    phase = 'loading';
    const [sr] = await Promise.all([loadSessions(), loadHosts(), loadMyGrants()]);
    if (destroyed) return;
    if (!sr.ok) {
      loadError = sr.error;
      phase = 'failed';
      return;
    }
    const row = get(sessions).find((s) => s.id === popout.sessionId);
    if (!row) {
      phase = 'gone';
      return;
    }
    selectSession(row, { follow: true, remember: false });
    phase = 'ready';
  }

  // The window's title follows the session: a rename, a friendly name, the
  // Show friendly names switch (review w50-3).
  $effect(() => {
    const sel = $selectedSession;
    if (phase !== 'ready' || !sel) return;
    const title = popoutTitle(displayName(sel, $showFriendlyNames), popout.shell ?? null);
    try {
      void getCurrentWindow()
        .setTitle(title)
        .catch(() => {});
    } catch {
      /* outside Tauri */
    }
  });

  // The session leaving the fleet clears the selection; say so rather than
  // showing the main window's empty-state words.
  $effect(() => {
    if (phase === 'ready' && !$selectedSession) phase = 'gone';
  });

  onDestroy(() => {
    destroyed = true;
    unlisten?.();
  });
</script>

<main class="popout" data-testid="terminal-popout-window">
  {#if phase === 'ready'}
    <TerminalView popout={popout.label} shell={popout.shell ?? undefined} />
  {:else if phase === 'loading'}
    <p class="note" data-testid="terminal-popout-loading">Opening the terminal…</p>
  {:else if phase === 'failed' && loadError}
    <p class="note" data-testid="terminal-popout-failed">
      Couldn't read the sessions: {errorText(loadError, { read: true })}.
      <button type="button" class="btn" data-testid="terminal-popout-retry" onclick={() => void firstList()}>Try again</button>
    </p>
  {:else if phase === 'gone'}
    <p class="note" data-testid="terminal-popout-gone">This session is no longer in the fleet. Close this window.</p>
  {:else}
    <p class="note" data-testid="terminal-popout-unavailable">The hub is not answering. The main window says why.</p>
  {/if}
</main>
<Toasts />

<style>
  .popout {
    display: flex;
    flex-direction: column;
    height: 100vh;
    min-height: 0;
    background: var(--bg);
    color: var(--fg);
  }
  .popout :global(.term-root) {
    flex: 1 1 auto;
    min-height: 0;
  }
  .note {
    margin: auto;
    padding: 1rem;
    color: var(--fg-muted);
    font-size: var(--text-sm);
    text-align: center;
  }
</style>

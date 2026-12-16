<!--
  Control (Orbit Fleet redesign step 9.1, the MissionControl board), as a
  Thread room (direction A, chosen 2026-10-14; parity map
  control-chat-first/2026-10-14/control-parity.md):

  - left, Control's own column (ControlThreads): Main chat and the threads
    Control handed out, grouped Needs you / Working / Done today, with
    filter chips. It takes the sessions list's place only while Control is
    open, folds to an edge button, and the rail's Sessions (or its own
    "All sessions") brings the list back;
  - centre, the chat: the same AgentPanel over the same ConversationPanel
    (one sender), drawn as a chat in a 720 px column;
  - right, the views panel (ControlViewsPanel): tabs Needs you · Session ·
    Pull requests and "+" for the rest, resizable 320–640 px, its width
    remembered; any session the chat names opens in its Session tab.

  ⌘E opens Control and ⌘⇧T puts Today on the right (control.ts). The old
  header's Chat and Today tabs are gone: the chat is the page, Today is a
  view. Overview, Login, Restart and the Control settings stay in the chat
  header. Login (Martin, 2026-12-12) picks the host and account Control signs
  in with (`ControlLoginPicker`); Automatic is the default.

  Restart (Martin, 2026-12-09: "a way to restart Control by hand") is the
  panel's `lost` recovery offered at any time: a Control that still looks
  ready can be wedged. It asks once, inline, then runs `restartOperator()`,
  which keeps the row and the conversation; a failure shows in the chat
  through `operatorError`.
-->
<script lang="ts">
  import AgentPanel from './AgentPanel.svelte';
  import ControlLoginPicker from './ControlLoginPicker.svelte';
  import ControlViewsPanel from './ControlViewsPanel.svelte';
  import ControlThreads from './ControlThreads.svelte';
  import Resizer from './Resizer.svelte';
  import { controlViews, selectView, setViewsOpen } from './control_views';
  import { controlLeftCollapsed, controlLeftPx, controlRightPx, dragLeft, dragRight } from './control_room';
  import { shortcutLabel } from './shortcuts';
  import { openSettingsAt } from './app_views';
  import { operatorError, operatorHost, operatorRow, operatorSession, operatorState, restartOperator } from './operator';
  import { get } from 'svelte/store';
  import { tick } from 'svelte';
  import { controlVersions, loadControlVersions, versionsSummary } from './control_versions';
  import { onMount } from 'svelte';
  import type { AgentContextInput } from './agent_context';

  let { isMac, contextInput = null }: { isMac: boolean; contextInput?: AgentContextInput | null } = $props();

  // The right handle's running width during one drag, unclamped, so a
  // drag past the minimum can hide the panel (control_room.dragRight).
  let rawRight = $state<number | null>(null);
  function onResizeRight(delta: number) {
    rawRight = dragRight(rawRight ?? $controlRightPx, delta);
  }
  function endRight() {
    rawRight = null;
  }
  // A drag that hides the panel unmounts the handle mid-gesture, so its
  // pointerup never ends the drag: the running width (the minimum) stayed,
  // and the next drag snapped the reopened panel to it (review w27-7).
  $effect(() => {
    if (!$controlViews.open) rawRight = null;
  });

  // F0.2: which hub, desktop and phone Control is running against.
  onMount(() => {
    void loadControlVersions();
  });
  const versions = $derived(versionsSummary($controlVersions));

  // Restart asks once, inline, and takes no second press while it runs.
  let confirmingRestart = $state(false);
  let restarting = $state(false);
  // Why the last Restart stopped short. The chat shows `operatorError` only
  // in its blocked state, and a Control that still looks ready has none, so
  // the header says it beside the button.
  let restartError = $state<string | null>(null);
  // It is about the last press: once `operatorError` clears (Restart anyway
  // from the toast went through, a later read found Control ready) the line
  // goes with it (reviews w02-5, w17-5).
  $effect(() => {
    if ($operatorError === null) restartError = null;
  });
  // The swap between Restart and its confirm unmounts the pressed button, so
  // focus is carried across each step instead of falling to the page (w02-6).
  let headEl: HTMLElement | undefined = $state();
  async function focusIn(testid: string) {
    await tick();
    headEl?.querySelector<HTMLElement>(`[data-testid="${testid}"]`)?.focus();
  }
  function askRestart() {
    confirmingRestart = true;
    void focusIn('control-restart-confirm');
  }
  function cancelRestart() {
    confirmingRestart = false;
    void focusIn('control-restart');
  }
  async function restart() {
    confirmingRestart = false;
    if (restarting) return;
    restarting = true;
    restartError = null;
    try {
      await restartOperator();
      restartError = get(operatorError);
    } finally {
      restarting = false;
      // The button was disabled while it ran, so focus is given back now,
      // unless the person has put it somewhere since.
      if (!document.activeElement || document.activeElement === document.body) void focusIn('control-restart');
    }
  }
  // Where Control runs, which is not always its home: `operatorHost` is the
  // pinned or configured home (the `no_host` / `host_down` copy is about
  // that), the live row is where the session is (reviews w02-4, w17-5).
  const runsOn = $derived($operatorRow?.host_alias ?? $operatorSession?.host_alias ?? $operatorHost);

  const leftCol = $derived($controlLeftCollapsed ? '0px' : `${$controlLeftPx}px`);
  const rightCol = $derived($controlViews.open ? `${$controlRightPx}px` : '0px');
  const grid = $derived(
    `${leftCol} ${$controlLeftCollapsed ? '0px' : '4px'} minmax(0, 1fr) ${$controlViews.open ? '4px' : '0px'} ${rightCol}`,
  );
</script>

<section class="control" aria-label="Control" data-testid="control-view" style:grid-template-columns={grid}>
  {#if $controlLeftCollapsed}
    <div></div>
    <div></div>
  {:else}
    <ControlThreads oncollapse={() => controlLeftCollapsed.set(true)} />
    <Resizer id="control-left" onresize={dragLeft} />
  {/if}
  <div class="centre">
    <header class="head" bind:this={headEl}>
      {#if $controlLeftCollapsed}
        <button
          type="button"
          class="btn btn--quiet btn--icon edge"
          data-testid="control-threads-expand"
          title="Show Control's threads"
          aria-label="Show Control's threads"
          onclick={() => controlLeftCollapsed.set(false)}>›</button
        >
      {/if}
      <h2 class="title" data-testid="control-chat-title">Main chat</h2>
      <span class="sub" title="The agent runs as a session on {runsOn}">Control on {runsOn}</span>
      {#if versions}
        <span class="sub versions" class:behind={versions.hubBehind} data-testid="control-versions" title={versions.title}
          >{versions.text}</span
        >
      {/if}
      <span class="grow"></span>
      <!-- UX audit C3 (board MissionControl): Overview opens the fleet's
           summary, the Today briefing view on the right. -->
      <button
        type="button"
        class="btn btn--quiet overview"
        data-testid="control-overview"
        title="The fleet at a glance: the Today briefing on the right ({shortcutLabel('today', isMac)})"
        aria-pressed={$controlViews.open && $controlViews.active === 'today'}
        onclick={() => selectView('today')}>Overview</button
      >
      <!-- The login can be chosen before Control has a session: its next
           birth lands there (reviews w02-7, w17-7). -->
      {#if $operatorState !== 'no_mcp'}
        <ControlLoginPicker />
      {/if}
      {#if $operatorSession}
        {#if confirmingRestart}
          <span class="sub" data-testid="control-restart-ask">Restart Control? Its conversation continues.</span>
          <button
            type="button"
            class="btn btn--primary restart"
            data-testid="control-restart-confirm"
            onkeydown={(e) => e.key === 'Escape' && (e.preventDefault(), cancelRestart())}
            onclick={() => void restart()}>Restart</button
          >
          <button
            type="button"
            class="btn btn--quiet restart"
            data-testid="control-restart-cancel"
            onkeydown={(e) => e.key === 'Escape' && (e.preventDefault(), cancelRestart())}
            onclick={cancelRestart}>Cancel</button
          >
        {:else}
          <button
            type="button"
            class="btn btn--quiet restart"
            data-testid="control-restart"
            disabled={restarting}
            title="Restart the agent's session on {runsOn}: for a Control that is stuck or not answering. Its conversation continues."
            onclick={askRestart}>{restarting ? 'Restarting…' : 'Restart'}</button
          >
          {#if restartError}
            <span class="sub restart-error" role="alert" data-testid="control-restart-error" title={restartError}
              >{restartError}</span
            >
          {/if}
        {/if}
      {/if}
      <button
        type="button"
        class="btn btn--quiet btn--icon settings"
        title="Control settings: the Control API and the agent"
        aria-label="Control settings"
        data-testid="control-settings"
        onclick={() => openSettingsAt('control-api')}
      >
        <svg width="16" height="16" viewBox="0 0 16 16" aria-hidden="true"
          ><circle cx="8" cy="8" r="2.2" /><path
            d="M8 1.8v1.6M8 12.6v1.6M1.8 8h1.6M12.6 8h1.6M3.6 3.6l1.1 1.1M11.3 11.3l1.1 1.1M3.6 12.4l1.1-1.1M11.3 4.7l1.1-1.1"
          /></svg
        >
      </button>
      {#if !$controlViews.open}
        <!-- The panel's way back: it hid with its own edge button or a drag
             to zero. -->
        <button
          type="button"
          class="btn btn--quiet btn--icon edge"
          data-testid="control-views-open"
          title="Show the panel: Needs you, Session, Pull requests"
          aria-label="Show the panel"
          onclick={() => setViewsOpen(true)}>‹</button
        >
      {/if}
    </header>
    <div class="body">
      <AgentPanel {contextInput} />
    </div>
  </div>
  {#if $controlViews.open}
    <!-- svelte-ignore a11y_no_static_element_interactions -->
    <div class="right-handle" onpointerup={endRight} onpointercancel={endRight}>
      <Resizer id="control-right" onresize={onResizeRight} />
    </div>
    <ControlViewsPanel />
  {:else}
    <div></div>
    <div></div>
  {/if}
</section>

<style>
  .control {
    display: grid;
    height: 100%;
    min-height: 0;
    background: var(--bg);
  }
  .control > :global(*) {
    min-width: 0;
    min-height: 0;
  }
  .centre {
    display: flex;
    flex-direction: column;
    min-height: 0;
    min-width: 0;
    background: var(--bg);
  }
  .head {
    display: flex;
    align-items: center;
    gap: var(--space-3);
    padding: 0 var(--space-4);
    min-height: var(--header-h);
    border-bottom: 1px solid var(--border);
    min-width: 0;
  }
  .title {
    margin: 0;
    font-size: var(--text-lg);
    font-weight: 600;
    white-space: nowrap;
  }
  .sub {
    color: var(--fg-muted);
    font-size: var(--text-xs);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    min-width: 0;
  }
  .grow {
    flex: 1 1 auto;
  }
  .settings,
  .overview,
  .restart,
  .edge {
    flex: none;
  }
  .settings svg {
    fill: none;
    stroke: currentColor;
    stroke-width: 1.3;
  }
  .body {
    flex: 1 1 auto;
    min-height: 0;
    overflow: auto;
  }
  .right-handle {
    display: flex;
  }
  .right-handle > :global(.resizer) {
    flex: 1;
  }
  .restart-error {
    color: var(--danger);
  }
  .versions.behind {
    color: var(--usage-warn);
  }
</style>

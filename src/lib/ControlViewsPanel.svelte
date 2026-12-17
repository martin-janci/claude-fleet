<!--
  Control's Views panel (Orbit Fleet redesign step 9.4, boards MissionControl
  and MCViews): the column beside the chat. A strip of views (Needs you, the
  session in focus, Pull requests, Library (step 9.7), Today briefing),
  "+" to turn them on and off and reorder them, ⤢ to open the view where it
  lives, ✕ to close the column. Tasks, Missions, Hosts and usage are links to
  where they live, not copies. A session opened from Needs you shows its
  conversation here (step 9.5, board MCSession): "‹" or Esc goes back, ⤢
  opens the full session.

  Gap plan G3.10: Needs you opens on a fleet line ("4 need you · 6 running
  · 9 idle"), a search, the Inbox's rows with a paused-limit row's Switch
  account and Wait inline, then Running, Idle and Done today folds. Tasks
  (☑) and Routines (◷) join the strip.

  Thread room (2026-10-14): the right panel of Control, always there (its
  edge button or a drag to zero hides it). Tabs Needs you · Session · Pull
  requests by default; "+" lists every view and pins one as a tab. The
  Session tab shows the session any chat reference opened
  (control_room.openInControl), with a strip of its siblings in the same
  thread or mission above it and ↗ to open it in full. Missions shows the
  mission a thread or a chip opened, with its task graph.
-->
<script lang="ts">
  import { errorText } from './error_copy';
  import { tablistKeys } from './tablist_keys';
  import { tabStrip } from './tab_strip';
  import { selectSession, selectSessionExplicitly, selectedSession } from './selection';
  import { sidebarView } from './work_view';
  import { leave } from './destination';
  import ControlMissionView from './ControlMissionView.svelte';
  import ControlHostsView from './ControlHostsView.svelte';
  import { requestHostsView } from './app_views';
  import { sessions } from './sessions';
  import { siblingsLabel, threadSiblings } from './control_threads';
  import { openInControl } from './control_room';
  import { handoffs } from './handoffs';
  import { claudeStatusLabel, displayName } from './attention';
  import { timeAgo, exactTime } from './session_status';
  import type { SessionRow } from './sessions';
  import WorkPrs from './WorkPrs.svelte';
  import TodayView from './TodayView.svelte';
  import LibraryView from './LibraryView.svelte';
  import SessionFocus from './SessionFocus.svelte';
  import ControlMissions from './ControlMissions.svelte';
  import ControlTasksView from './ControlTasksView.svelte';
  import ControlRoutinesView from './ControlRoutinesView.svelte';
  import ControlOrbitView from './ControlOrbitView.svelte';
  import { openRuns } from './automation';
  import LimitActions from './LimitActions.svelte';
  import FixCard from './FixCard.svelte';
  import { findingsError, fixedRecently, fixedWords, hiddenFindings, openFindings, scanFindings, subjectWords, watchFindings } from './autofix';
  import { push } from './toasts';
  import { onMount } from 'svelte';
  import { confirmQueue } from './confirms';
  import { loadMissionList, missionList } from './mission_room';
  import { missionInScope } from './mission_waits';
  import { effectiveScope } from './orgs';
  import { inboxCount } from './inbox';
  import { openMission, WAIT_WORDS } from './missions';
  import { onWorkChangedDebounced } from './work';
  import { classify, limitFor } from './attention';
  import { attentionFacts } from './attention_facts';
  import { accountByUuid, accountLabel } from './accounts';
  import { openRoutines } from './routines';
  import {
    CONTROL_VIEWS,
    ELSEWHERE,
    controlViews,
    fleetFolds,
    fleetLine,
    visibleFleet,
    moveView,
    missionsWaiting,
    needsYouCount,
    openElsewhere,
    selectView,
    setViewsOpen,
    shownViews,
    toggleView,
    type ControlViewId,
  } from './control_views';

  // Problems & fixes (autofix): kept fresh while the panel is up.
  onMount(() => watchFindings());
  const findingsReadFailed = $derived($findingsError != null && $findingsError.code !== 'E_HUB_PROTOCOL');
  // Needs you also counts Control's approvals and the missions waiting on
  // the person (review w04-7), not only session rows.
  onMount(() => {
    void loadMissionList();
    return onWorkChangedDebounced(
      () => void loadMissionList(),
      () => 500,
      () => 3000,
    );
  });
  const approvals = $derived($confirmQueue.filter((r) => r.operator));
  // Under the sidebar's org scope, as the Inbox lists them (review w09-5).
  const waitingMissions = $derived(
    missionsWaiting($missionList.missions).filter((m) => missionInScope(m, $effectiveScope)),
  );
  const needsCount = $derived(needsYouCount($inboxCount, approvals.length));
  /** Check now: the hub re-reads its hosts at once rather than at its next
   *  pass (a login or a hand-fixed ~/.claude.json shows straight away). */
  let checking = $state(false);
  async function checkNow() {
    if (checking) return;
    checking = true;
    const r = await scanFindings();
    checking = false;
    if (!r.ok) push({ kind: 'error', message: `Could not check now: ${errorText(r.error)}` });
  }

  const shown = $derived(shownViews($controlViews));
  const active = $derived($controlViews.active);
  const activeDef = $derived(CONTROL_VIEWS.find((v) => v.id === active)!);
  let menuOpen = $state(false);
  /** The view a session was opened from (9.5): "‹" and Esc go back to it. */
  let from = $state<ControlViewId | null>(null);
  const fromDef = $derived(from ? CONTROL_VIEWS.find((v) => v.id === from) : undefined);

  const landed = CONTROL_VIEWS.filter((v) => v.landed);

  /** The views that live somewhere else too; the Library and Today live
   *  only here. */
  const HAS_PLACE: ReadonlySet<ControlViewId> = new Set(['needs-you', 'session', 'tasks', 'missions', 'hosts', 'routines', 'orbit', 'prs']);

  /** The Session tab's strip: the sessions beside the one in focus. */
  const siblings = $derived($selectedSession ? threadSiblings($selectedSession, $sessions) : []);
  const missionNames = $derived(new Map($handoffs.filter((h) => h.mission_id != null).map((h) => [h.mission_id!, h.mission_name ?? null])));
  const siblingsTitle = $derived($selectedSession ? siblingsLabel($selectedSession, (id) => missionNames.get(id) ?? null) : '');

  let query = $state('');
  const foldScope = $derived({ mine: $visibleFleet.mine, setAside: $visibleFleet.setAside });
  const folds = $derived(fleetFolds($visibleFleet.rows, $visibleFleet.opts, query, undefined, foldScope));
  /** The line counts the whole fleet, not what the search left. */
  const line = $derived(
    fleetLine(query.trim() ? fleetFolds($visibleFleet.rows, $visibleFleet.opts, '', undefined, foldScope) : folds),
  );
  const FOLDS = [
    { key: 'proposed', label: 'Probably waiting' },
    { key: 'running', label: 'Working' },
    { key: 'idle', label: 'Idle' },
    { key: 'doneToday', label: 'Done today' },
    { key: 'done', label: 'Done, unread' },
    { key: 'paused', label: 'Paused' },
    { key: 'others', label: 'Waiting on someone else' },
  ] as const;

  /** ⤢: the view's own place. */
  function expand(id: ControlViewId) {
    if (id === 'needs-you') {
      sidebarView.set('inbox');
      leave('control');
    } else if (id === 'session' && $selectedSession) {
      // The full session, revealed in the list as any deliberate open is.
      selectSessionExplicitly($selectedSession);
      leave('control');
    } else if (id === 'session' || id === 'prs' || id === 'tasks') {
      if (id !== 'session') sidebarView.set('work');
      leave('control');
    } else if (id === 'routines') {
      openRoutines();
    } else if (id === 'orbit') {
      openRuns('orbit');
    } else if (id === 'missions') {
      openElsewhere('missions');
    } else if (id === 'hosts') {
      requestHostsView(null);
    }
  }

  /** A Needs you row puts that session in focus, here in the panel. */
  function openRow(s: SessionRow) {
    from = active;
    // In place: Control stays, the panel shows it (board MCSession).
    selectSession(s, { stay: true });
    selectView('session');
  }

  function goBack() {
    if (!from) return;
    selectView(from);
    from = null;
  }

  // Esc returns to the view the session was opened from, unless something
  // inside (the composer's menus, a card) already took the key.
  function onKeydown(e: KeyboardEvent) {
    if (e.key !== 'Escape' || e.defaultPrevented || active !== 'session' || !from) return;
    e.preventDefault();
    goBack();
  }
</script>

{#snippet row(s: SessionRow, testid: string)}
  <button type="button" class="row" data-testid={testid} onclick={() => openRow(s)}>
    <span class="row-name">{displayName(s, true)}</span>
    <span class="row-why">{claudeStatusLabel(s.claude_status)} · {s.host_alias}</span>
    {#if s.last_activity_at}<span class="row-age" title={exactTime(s.last_activity_at)}>{timeAgo(s.last_activity_at)}</span>{/if}
  </button>
{/snippet}

<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<aside class="views" aria-label="Views" data-testid="control-views" onkeydown={onKeydown}>
  <div class="strip">
    <div class="tabs" role="tablist" aria-label="Views" use:tablistKeys use:tabStrip={[active, shown.length]}>
      {#each shown as v (v.id)}
        <button
          type="button"
          role="tab"
          class="tab"
          aria-selected={v.id === active}
          title={v.label}
          data-testid="control-view-tab-{v.id}"
          onclick={() => {
            from = null;
            selectView(v.id);
          }}
        >
          <span class="name">{v.label}</span>
          {#if v.id === 'needs-you' && needsCount > 0}<span class="count">{needsCount}</span>{/if}
        </button>
      {/each}
    </div>
    <span class="grow"></span>
    <button
      type="button"
      class="icon"
      title="More views"
      aria-label="Choose views"
      aria-expanded={menuOpen}
      data-testid="control-views-add"
      onclick={() => (menuOpen = !menuOpen)}>+</button
    >
    <button
      type="button"
      class="icon"
      title="Open {activeDef.label} where it lives"
      aria-label="Open {activeDef.label} where it lives"
      data-testid="control-views-expand"
      disabled={!HAS_PLACE.has(active)}
      onclick={() => expand(active)}>⤢</button
    >
    <button
      type="button"
      class="icon"
      title="Hide the panel"
      aria-label="Hide the panel"
      data-testid="control-views-close"
      onclick={() => setViewsOpen(false)}>›</button
    >
  </div>

  {#if menuOpen}
    <div class="menu" data-testid="control-views-menu">
      <p class="menu-head">From this chat</p>
      <ul>
        {#each $controlViews.order.map((id) => landed.find((v) => v.id === id)).filter((v) => !!v) as v, i (v.id)}
          <li>
            <label>
              <input
                type="checkbox"
                checked={!$controlViews.hidden.includes(v.id)}
                disabled={!$controlViews.hidden.includes(v.id) && shown.length <= 1}
                data-testid="control-views-toggle-{v.id}"
                onchange={() => toggleView(v.id)}
              />
              {v.label}
            </label>
            <span class="moves">
              <button type="button" class="icon" aria-label="Move {v.label} up" disabled={i === 0} onclick={() => moveView(v.id, -1)}>↑</button>
              <button
                type="button"
                class="icon"
                aria-label="Move {v.label} down"
                disabled={i === $controlViews.order.length - 1}
                onclick={() => moveView(v.id, 1)}>↓</button
              >
            </span>
          </li>
        {/each}
      </ul>
      <p class="menu-head">Open elsewhere</p>
      <ul>
        {#each ELSEWHERE as l (l.id)}
          <li>
            <button type="button" class="link" data-testid="control-views-elsewhere-{l.id}" onclick={() => openElsewhere(l.id)}
              >{l.label} ↗</button
            >
          </li>
        {/each}
      </ul>
    </div>
  {/if}

  <div class="body" role="tabpanel" aria-label={activeDef.label} data-testid="control-view-{active}">
    {#if active === 'needs-you'}
      <div class="fleet">
        <p class="hello" data-testid="control-fleet-line">Welcome back. {line}</p>
        <label class="search">
          <span aria-hidden="true">⌕</span>
          <input type="search" placeholder="Search sessions" aria-label="Search sessions" bind:value={query} data-testid="control-views-search" />
        </label>
      </div>
      <!-- Review r17-9 (r08-9): a failed read says so and keeps what fleet
           last knew, rather than hiding the section or passing an old list
           off as current. A hub without autofix (E_HUB_PROTOCOL) has none. -->
      {#if $openFindings.length > 0 || $hiddenFindings.length > 0 || $fixedRecently.length > 0 || findingsReadFailed}
        <section class="problems" aria-label="Problems & fixes" data-testid="control-problems">
          <h3 class="problems-title">
            Problems &amp; fixes{#if $openFindings.length > 0}{' '}<span class="count">{$openFindings.length}</span>{/if}
            <button type="button" class="link check-now" disabled={checking} data-testid="control-problems-check" onclick={() => void checkNow()}
              >{checking ? 'Checking…' : 'Check now'}</button
            >
          </h3>
          {#if findingsReadFailed && $findingsError}
            <p class="problems-error" role="status" data-testid="control-problems-error">
              Could not read problems from the hub ({errorText($findingsError, { read: true })}); showing what fleet last knew.
            </p>
          {/if}
          {#each $openFindings as f (f.id)}
            <FixCard finding={f} compact={true} />
          {/each}
          {#if $hiddenFindings.length > 0}
            <details class="fold" data-testid="control-problems-hidden">
              <summary>Hidden until later <span class="fold-n">{$hiddenFindings.length}</span></summary>
              {#each $hiddenFindings as f (f.id)}
                <FixCard finding={f} compact={true} />
              {/each}
            </details>
          {/if}
          {#if $fixedRecently.length > 0}
            <details class="fold" data-testid="control-problems-fixed">
              <summary>Fixed in the last day <span class="fold-n">{$fixedRecently.length}</span></summary>
              <ul class="fixed">
                {#each $fixedRecently as f (f.id)}
                  <li data-testid="control-problems-fixed-row">
                    <span class="fixed-title">{f.title ?? f.kind}</span>
                    <span class="fixed-what">{fixedWords(f)} · {subjectWords(f.subject)}</span>
                  </li>
                {/each}
              </ul>
            </details>
          {/if}
        </section>
      {/if}
      {#if !query.trim() && (approvals.length > 0 || waitingMissions.length > 0)}
        <ul class="rows asks" data-testid="control-needs-you-asks">
          {#each approvals as c (c.nonce)}
            <li class="ask" data-testid="control-needs-you-approval">
              Control asks to run <span class="tool">{c.tool}</span> · answer on its card in the chat
            </li>
          {/each}
          {#each waitingMissions as m (m.id)}
            <li>
              <button type="button" class="ask link-row" data-testid="control-needs-you-mission" onclick={() => openMission(m.id)}
                >{m.name} · {WAIT_WORDS[m.waiting_on?.reason ?? ''] ?? 'Waits on you'} ›</button
              >
            </li>
          {/each}
        </ul>
      {/if}
      {#if folds.needs.length === 0}
        {#if query.trim() || (approvals.length === 0 && waitingMissions.length === 0)}
          <p class="empty">{query.trim() ? 'Nothing that needs you matches.' : 'Nothing needs you.'}</p>
        {/if}
      {:else}
        <ul class="rows">
          {#each folds.needs as s (s.id)}
            <li>
              {@render row(s, 'control-needs-you-row')}
              {#if classify(s, $visibleFleet.opts) === 'account_limit'}
                <div class="limit" data-testid="control-needs-you-limit">
                  <LimitActions
                    sess={s}
                    resetsAt={limitFor($attentionFacts, s)?.resets_at ?? null}
                    accountName={(u) => accountLabel($accountByUuid.get(u))}
                  />
                </div>
              {/if}
            </li>
          {/each}
        </ul>
      {/if}
      {#each FOLDS as f (f.key)}
        {#if folds[f.key].length > 0}
          <details class="fold" data-testid="control-fold-{f.key}">
            <summary>{f.label} <span class="fold-n">{folds[f.key].length}</span></summary>
            <ul class="rows">
              {#each folds[f.key] as s (s.id)}
                <li>{@render row(s, 'control-fold-row')}</li>
              {/each}
            </ul>
          </details>
        {/if}
      {/each}
    {:else if active === 'session'}
      {#if $selectedSession}
        <SessionFocus
          session={$selectedSession}
          {siblings}
          {siblingsTitle}
          onpick={(sib) => openInControl(sib.id, displayName(sib, true))}
          onfull={() => expand('session')}
        >
          {#snippet back()}
            {#if fromDef}
              <button type="button" class="icon back" data-testid="control-session-back" title="Back to {fromDef.label} (Esc)" onclick={goBack}
                >‹ {fromDef.label}{#if from === 'needs-you' && needsCount > 0}{' '}<span class="count">{needsCount}</span>{/if}</button
              >
            {/if}
          {/snippet}
        </SessionFocus>
      {:else}
        <p class="empty">No session in focus. Pick one in Needs you, Sessions or the Inbox.</p>
      {/if}
    {:else if active === 'tasks'}
      <ControlTasksView />
    {:else if active === 'missions'}
      <ControlMissionView />
    {:else if active === 'hosts'}
      <ControlHostsView />
    {:else if active === 'routines'}
      <ControlRoutinesView />
    {:else if active === 'orbit'}
      <ControlOrbitView onfocus={openRow} />
    {:else if active === 'prs'}
      <WorkPrs />
    {:else if active === 'library'}
      <LibraryView />
    {:else if active === 'today'}
      <TodayView onopen={openRow} />
    {/if}
  </div>
  <ControlMissions />
</aside>

<style>
  .views {
    display: flex;
    flex-direction: column;
    min-height: 0;
    height: 100%;
    border-left: 1px solid var(--border);
    background: var(--bg-pane);
    position: relative;
  }
  .strip {
    display: flex;
    align-items: center;
    gap: var(--space-1);
    min-height: var(--header-h);
    padding: 0 var(--space-2);
    border-bottom: 1px solid var(--border);
  }
  /* More tabs than width scroll sideways (tab_strip.ts), the scrollbar
     hidden and the edge with more past it faded; "+" lists them all too. */
  .tabs {
    display: flex;
    gap: 2px;
    min-width: 0;
    overflow-x: auto;
    overflow-y: hidden;
    scrollbar-width: none;
    align-self: stretch;
    align-items: flex-end;
    --fade: 24px;
  }
  .tabs::-webkit-scrollbar {
    display: none;
  }
  .strip :global(.tabs[data-more-right]) {
    -webkit-mask-image: linear-gradient(to right, #000 calc(100% - var(--fade)), transparent);
    mask-image: linear-gradient(to right, #000 calc(100% - var(--fade)), transparent);
  }
  .strip :global(.tabs[data-more-left]) {
    -webkit-mask-image: linear-gradient(to right, transparent, #000 var(--fade));
    mask-image: linear-gradient(to right, transparent, #000 var(--fade));
  }
  .strip :global(.tabs[data-more-left][data-more-right]) {
    -webkit-mask-image: linear-gradient(to right, transparent, #000 var(--fade), #000 calc(100% - var(--fade)), transparent);
    mask-image: linear-gradient(to right, transparent, #000 var(--fade), #000 calc(100% - var(--fade)), transparent);
  }
  .tab,
  .icon {
    border: 0;
    background: transparent;
    color: var(--fg-muted);
    font: inherit;
    font-size: var(--text-sm);
    padding: 4px 6px;
    border-radius: var(--radius-md);
    cursor: pointer;
    display: inline-flex;
    align-items: center;
    gap: 4px;
    white-space: nowrap;
  }
  .tab:hover,
  .icon:hover {
    background: var(--bg-hover);
    color: var(--fg);
  }
  .tab {
    flex: none;
    border-radius: 0;
    border-bottom: 2px solid transparent;
    padding: 10px 2px 8px;
    margin: 0 6px;
    font-size: var(--text-xs);
  }
  .tab:hover {
    background: transparent;
  }
  .tab[aria-selected='true'] {
    color: var(--fg);
    border-bottom-color: var(--accent);
  }
  .tab:focus-visible,
  .icon:focus-visible,
  .row:focus-visible,
  .link:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: -2px;
  }
  .icon:disabled {
    opacity: 0.4;
    cursor: default;
  }
  .count {
    font-size: var(--text-xs);
    color: var(--status-waiting);
  }
  .grow {
    flex: 1 1 0;
  }
  .strip > .icon {
    flex: none;
  }
  .menu {
    position: absolute;
    top: 36px;
    right: var(--space-2);
    z-index: 2;
    min-width: 240px;
    padding: var(--space-2);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    background: var(--bg-pane);
    box-shadow: var(--shadow-pop);
    font-size: var(--text-sm);
  }
  .menu-head {
    margin: var(--space-1) 0;
    color: var(--fg-muted);
    font-size: var(--text-xs);
  }
  .menu ul,
  .rows {
    list-style: none;
    margin: 0;
    padding: 0;
  }
  .asks {
    margin-bottom: var(--space-2);
  }
  .ask {
    display: block;
    width: 100%;
    padding: var(--space-1) var(--space-2);
    color: var(--status-waiting);
    font-size: var(--text-xs);
    text-align: left;
  }
  .link-row {
    background: none;
    border: 0;
    cursor: pointer;
  }
  .link-row:hover {
    background: var(--bg-hover);
  }
  .tool {
    font-family: var(--font-mono);
  }
  .menu li {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: var(--space-2);
  }
  .link {
    border: 0;
    background: transparent;
    color: var(--fg);
    font: inherit;
    padding: 2px 0;
    cursor: pointer;
  }
  .body {
    flex: 1 1 auto;
    min-height: 0;
    overflow: auto;
  }
  .row {
    display: grid;
    grid-template-columns: minmax(0, 1fr) auto;
    gap: 2px var(--space-2);
    width: 100%;
    text-align: left;
    border: 0;
    border-bottom: 1px solid var(--border);
    background: transparent;
    color: var(--fg);
    font: inherit;
    font-size: var(--text-sm);
    padding: var(--space-2) var(--space-3);
    cursor: pointer;
  }
  .row:hover {
    background: var(--bg-hover);
  }
  .row-name {
    margin: 0;
    font-weight: 500;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .row-why,
  .row-age,
  .empty {
    color: var(--fg-muted);
    font-size: var(--text-xs);
  }
  .row-why {
    grid-column: 1;
  }
  .row-age {
    grid-column: 2;
    grid-row: 1;
  }
  .problems {
    display: flex;
    flex-direction: column;
    gap: var(--space-2);
    padding: var(--space-2) var(--space-3);
    border-bottom: 1px solid var(--border);
  }
  .problems-error {
    margin: 0;
    font-size: var(--text-xs);
    color: var(--fg-muted);
  }
  .problems-title {
    margin: 0;
    font-size: var(--text-xs);
    font-weight: 600;
    color: var(--fg-2);
  }
  .check-now {
    margin-left: var(--space-2);
    font-weight: 400;
  }
  .fixed {
    margin: var(--space-1) 0 0;
    padding-left: 1.1rem;
    font-size: var(--text-xs);
    color: var(--fg-muted);
  }
  .fixed li {
    display: flex;
    flex-direction: column;
  }
  .fixed-title {
    color: var(--fg-2);
  }
  .fleet {
    padding: var(--space-2) var(--space-3);
    border-bottom: 1px solid var(--border);
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
  }
  .hello {
    margin: 0;
    font-size: var(--text-xs);
    color: var(--fg-muted);
  }
  .search {
    display: flex;
    align-items: center;
    gap: var(--space-1);
    color: var(--fg-muted);
  }
  .search input {
    flex: 1 1 auto;
    min-width: 0;
    font: inherit;
    font-size: var(--text-xs);
    color: var(--fg);
    background: transparent;
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    padding: 2px 6px;
  }
  .limit {
    padding: 0 var(--space-3) var(--space-2);
    border-bottom: 1px solid var(--border);
  }
  .fold summary {
    cursor: pointer;
    padding: var(--space-2) var(--space-3);
    font-size: var(--text-xs);
    color: var(--fg-muted);
    border-bottom: 1px solid var(--border);
  }
  .fold-n {
    margin-left: var(--space-1);
  }
  .back {
    margin: 0 0 var(--space-1) calc(-1 * var(--space-1));
  }
  .empty {
    padding: var(--space-3);
    margin: 0;
  }
</style>

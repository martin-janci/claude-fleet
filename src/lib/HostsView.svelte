<script lang="ts">
  import { hubNowSecs } from './now_tick';
  import Icon from './kit/Icon.svelte';
  import { viewKey } from './shortcuts';
  // The Hosts view: a master–detail screen for every host, grouped by Claude
  // account with each account's usage shown once (spec:
  // docs/superpowers/specs/2026-09-13-hosts-view-and-account-usage-design.md,
  // "The Hosts view", "Keyboard", "Staleness and failure"). This component
  // owns selection, focus, the keyboard table, the clock and the single
  // endpoint-outage banner; `HostsList` and `HostDetail` render.
  //
  // Keyboard: no type-ahead, stray letters do nothing, letters are ignored
  // while an input has focus, and no bound key is destructive — Rotate and
  // Remove are reachable only by Tab or pointer.
  import { isEditable } from './terminal_keys';
  import { onMount, tick, untrack } from 'svelte';
  import { get } from 'svelte/store';
  import { hosts, hostsLoad, loadHosts } from './hosts';
  import ListGate from './states/ListGate.svelte';
  import { accounts, accountByUuid } from './accounts';
  import { sessions } from './sessions';
  import {
    accountUsage,
    refreshAccountUsage,
    type AccountUsageSnapshot,
  } from './account_usage_store';
  import { clock as clockText, refreshCountdown } from './account_usage';
  import { hookHealth } from './hook_health';
  import { hostTokens, hostTokensLoaded, loadHostTokens, reprobeHost } from './host_actions';
  import { copyText } from './clipboard';
  import { pushError } from './toasts';
  import {
    endpointOutage,
    filterGroups,
    groupHostsByAccount,
    hostAttention,
    copiedLogins,
    newestClaudeVersion,
    sessionCounts,
    sharedWith,
    type HostRowInfo,
  } from './hosts_view';
  import AddHostWizard from './AddHostWizard.svelte';
  import FleetHostsSection from './FleetHostsSection.svelte';
  import FleetFilterNote from './FleetFilterNote.svelte';
  import { fleets, multiFleet, showPrimary } from './fleets';
  import HubAddHostDialog from './HubAddHostDialog.svelte';
  import HostsList from './HostsList.svelte';
  import HostDetail from './HostDetail.svelte';
  import HostsTable from './HostsTable.svelte';
  import { hostTidyHint, tableOrder } from './hosts_table';
  import { refreshTidy, requestTidy, tidyReport } from './tidy';
  import { requestCloseHosts } from './app_views';
  import { attentionIdleMinutes } from './notify';
  import { hubStatus, hubBlock, hubActionBlocked, ownsTheFleet } from './hub';
  import { hubConnection, connectionBanner } from './hub_connection';
  import { fleetSettings, SETTING_KEYS, settingInt, settingSecs } from './fleet_settings';
  import { healthCheck } from './ipc';

  let {
    preselect = null,
    onClose,
    onFilterSidebar,
    onNewSession,
    onSelectionChange,
    clock = hubNowSecs,
    locale,
    timeZone,
  }: {
    /** Host alias to select on open. */
    preselect?: string | null;
    /** Esc in the list. */
    onClose: () => void;
    /** `s`: narrow the sidebar to this host. */
    onFilterSidebar: (alias: string) => void;
    /** `n`: start a new session on this host. */
    onNewSession: (alias: string) => void;
    /** The selected host changed (App remembers the last-viewed host). */
    onSelectionChange?: (alias: string) => void;
    /** Unix seconds; injectable for tests. */
    clock?: () => number;
    locale?: string;
    timeZone?: string;
  } = $props();

  const LIST_ID = 'hosts-view-list';
  const TICK_MS = 30_000;

  // One clock for every relative time in the view.
  const readClock = () => clock();
  let now = $state(readClock());
  $effect(() => {
    const t = setInterval(() => (now = readClock()), TICK_MS);
    return () => clearInterval(t);
  });

  let filter = $state('');
  let selectedAlias = $state<string | null>(null);
  let editing = $state<{ uuid: string; where: 'list' | 'detail' } | null>(null);
  let legendOpen = $state(false);
  let showAddPicker = $state(false);
  let probing = $state<string | null>(null);
  /** A floor refusal: `refresh available in m:ss`, counted down from `now`. */
  let refusal = $state<{ alias: string; nextTryAt: number } | null>(null);
  let copied = $state(false);

  // Orbit Fleet 4.6: the view opens on the Hosts table, and Open (or Enter)
  // shows a host in the master–detail below it. A preselected host opens
  // straight in its detail.
  let detailOpen = $state(untrack(() => preselect) !== null);
  const showTable = $derived(!detailOpen);
  let tableEl = $state<HTMLElement>();

  let listEl = $state<HTMLElement>();
  let filterEl = $state<HTMLInputElement>();
  let detailEl = $state<HTMLElement>();

  const allGroups = $derived(groupHostsByAccount($hosts, $accounts));
  const groups = $derived(filterGroups(allGroups, filter));
  const tableHosts = $derived(tableOrder($hosts));
  // The order the keyboard walks: the table's when it shows, else the list's.
  const ordered = $derived(showTable ? tableHosts : groups.flatMap((g) => g.hosts));
  const versionMaxAge = $derived(settingSecs($fleetSettings, SETTING_KEYS.healthVersionMaxAgeSecs));
  const diskLowPct = $derived(settingInt($fleetSettings, SETTING_KEYS.healthDiskLowPct));
  const newestClaude = $derived(newestClaudeVersion($hosts, now, versionMaxAge));
  /** The fleet's version (the hub's when paired): what an agent should match. */
  let hubVersion = $state<string | null>(null);
  async function readHubVersion() {
    const r = await healthCheck();
    if (r.ok && r.value?.version) hubVersion = r.value.version;
  }
  onMount(() => {
    // The Tidy hint (G4.5) reads the last tidy report; read it fresh here.
    void refreshTidy();
    void readHubVersion();
    // The page stays open for days: read the version again each time the
    // link comes back, which is when a hub upgrade shows (review w89-4).
    let was = get(hubConnection).state;
    return hubConnection.subscribe((c) => {
      if (c.state === 'connected' && was !== 'connected') void readHubVersion();
      was = c.state;
    });
  });

  const rowInfo = $derived.by(() => {
    const m = new Map<string, HostRowInfo>();
    const copied = copiedLogins($hosts);
    for (const h of $hosts) {
      const counts = sessionCounts(h.alias, $sessions);
      const attention = hostAttention({
        host: h,
        hasToken: $hostTokens.has(h.alias),
        tokensLoaded: $hostTokensLoaded,
        hook: hookHealth(h.alias, $hostTokens.has(h.alias), $sessions),
        sessionCount: counts.total,
        newestClaude,
        now,
        versionMaxAgeSecs: versionMaxAge,
        diskLowPct,
        hubVersion,
        copied,
      });
      m.set(h.alias, { counts, attention });
    }
    return m;
  });

  /** Accounts at least one host is logged in to: the ones the view shows. */
  const linkedUuids = $derived(allGroups.map((g) => g.accountUuid).filter((u): u is string => !!u));
  const outage = $derived(
    endpointOutage(
      linkedUuids.map((u) => $accountUsage[u]).filter((s): s is AccountUsageSnapshot => !!s),
      now,
      locale,
      timeZone,
    ),
  );

  const selectedHost = $derived($hosts.find((h) => h.alias === selectedAlias) ?? null);
  const selectedAccount = $derived(
    selectedHost?.account_uuid ? ($accountByUuid.get(selectedHost.account_uuid) ?? null) : null,
  );
  const selectedSessions = $derived(
    selectedHost
      ? $sessions
          .filter((s) => s.host_alias === selectedHost.alias)
          .sort((a, b) => a.tmux_name.localeCompare(b.tmux_name))
      : [],
  );
  /** This window's own fleet, named above its table beside other fleets. */
  const ownFleet = $derived($fleets.find((f) => f.primary));
  const onlineCount = $derived($hosts.filter((h) => h.reachable).length);

  function defaultSelection(): string | null {
    if (preselect && ordered.some((h) => h.alias === preselect)) return preselect;
    const attention = ordered.find((h) => !h.reachable || rowInfo.get(h.alias)?.attention);
    return (attention ?? ordered[0])?.alias ?? null;
  }

  // Preselect once hosts are known; re-pick when the selection disappears
  // (removed, or filtered out).
  $effect(() => {
    if (selectedAlias === null || !ordered.some((h) => h.alias === selectedAlias)) {
      selectedAlias = defaultSelection();
    }
  });

  $effect(() => {
    if (selectedAlias !== null) onSelectionChange?.(selectedAlias);
  });

  onMount(() => {
    if (showTable) tableEl?.focus();
    else listEl?.focus();
    // `list_host_tokens` and `refresh_account_usage` are both local-only in
    // remote mode (`host_tokens`, `refresh_account_usage` REASONS) — a hub
    // client must not fire either only to drop an E_LOCAL_ONLY each time.
    // "The Hosts view opening" is a fetch trigger; the backend keeps the
    // usage floor.
    if (ownsTheFleet($hubStatus)) {
      void loadHostTokens();
      for (const uuid of linkedUuids) void refreshAccountUsage(uuid);
    }
  });

  function select(alias: string) {
    selectedAlias = alias;
    refusal = null;
  }

  function move(delta: number | 'home' | 'end') {
    if (ordered.length === 0) return;
    const i = ordered.findIndex((h) => h.alias === selectedAlias);
    let next: number;
    if (delta === 'home') next = 0;
    else if (delta === 'end') next = ordered.length - 1;
    else next = i === -1 ? 0 : Math.min(ordered.length - 1, Math.max(0, i + delta));
    select(ordered[next].alias);
  }

  function moveInDetail(delta: number | 'home' | 'end') {
    const rows = Array.from(detailEl?.querySelectorAll<HTMLElement>('[data-nav-row]') ?? []);
    if (rows.length === 0) return;
    const i = rows.indexOf(document.activeElement as HTMLElement);
    let next: number;
    if (delta === 'home') next = 0;
    else if (delta === 'end') next = rows.length - 1;
    else next = i === -1 ? (delta > 0 ? 0 : rows.length - 1) : Math.min(rows.length - 1, Math.max(0, i + delta));
    rows[next].focus();
  }

  const focusList = () => (showTable ? tableEl : listEl)?.focus();

  /** Table → the host's detail (Open, Enter, double-click). */
  async function openHost(alias: string) {
    select(alias);
    detailOpen = true;
    await tick();
    focusDetail();
  }

  /** Detail → back to the table. */
  async function backToTable() {
    detailOpen = false;
    await tick();
    tableEl?.focus();
  }
  const focusDetail = () => detailEl?.focus();

  // Gated in the handlers, not only on the buttons that call them: a
  // keyboard shortcut (`r` / `u` below) reaches these directly, bypassing
  // whatever a button's `disabled` attribute says.
  async function reprobe(alias: string) {
    if (hubActionBlocked('probe_host', $hubStatus, $hubConnection)) return;
    probing = alias;
    await reprobeHost(alias);
    probing = null;
  }

  async function refreshUsage(alias: string) {
    if (hubActionBlocked('refresh_account_usage', $hubStatus, $hubConnection)) return;
    const host = $hosts.find((h) => h.alias === alias);
    const uuid = host?.account_uuid;
    if (!uuid) return;
    now = readClock();
    const snap = $accountUsage[uuid];
    if (snap && refreshCountdown(snap.next_try_at, now) !== null) {
      refusal = { alias, nextTryAt: snap.next_try_at };
      return;
    }
    refusal = null;
    const r = await refreshAccountUsage(uuid);
    if (!r.ok) pushError(r.error, 'Usage refresh failed');
  }

  async function retryOutage() {
    if (hubActionBlocked('refresh_account_usage', $hubStatus, $hubConnection)) return;
    if (!outage) return;
    const r = await Promise.all(outage.accountUuids.map((u) => refreshAccountUsage(u)));
    const failed = r.find((x) => !x.ok);
    if (failed && !failed.ok) pushError(failed.error, 'Usage retry failed');
  }

  async function copyOutage() {
    if (outage) copied = await copyText(outage.copyDetails);
  }

  function startEdit(where: 'list' | 'detail', uuid: string | null | undefined) {
    // The `e` shortcut (below) reaches this directly, bypassing the
    // nickname button's own `disabled={blocked !== null}` — the same
    // non-button-path gap `r`/`u` had.
    if (hubActionBlocked('set_account_nickname', $hubStatus, $hubConnection)) return;
    if (uuid && $accountByUuid.has(uuid)) editing = { uuid, where };
  }

  function endEdit() {
    const where = editing?.where;
    editing = null;
    if (where === 'detail') focusDetail();
    else focusList();
  }

  function onFilterKeydown(e: KeyboardEvent) {
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      move(e.key === 'ArrowDown' ? 1 : -1);
    } else if (e.key === 'Enter') {
      e.preventDefault();
      focusList();
    } else if (e.key === 'Escape') {
      e.preventDefault();
      if (filter) filter = '';
      else focusList();
    }
  }

  function onKeydown(e: KeyboardEvent) {
    const target = e.target as HTMLElement | null;
    // A dialog (confirm, add-host) owns its own keys.
    if (e.defaultPrevented || target?.closest?.('dialog')) return;
    if (target === filterEl) return onFilterKeydown(e);
    if (isEditable(target)) return;
    // The keys are the registry's `hosts` rows (step 0.1).
    const act = viewKey('hosts', e);
    if (!act) return;

    const inDetail = !!detailEl && !!target && detailEl.contains(target);
    const alias = selectedAlias;
    let handled = true;
    switch (act) {
      case 'hosts.down':
        if (inDetail) moveInDetail(1);
        else move(1);
        break;
      case 'hosts.up':
        if (inDetail) moveInDetail(-1);
        else move(-1);
        break;
      case 'hosts.first':
        if (inDetail) moveInDetail('home');
        else move('home');
        break;
      case 'hosts.last':
        if (inDetail) moveInDetail('end');
        else move('end');
        break;
      case 'hosts.detail':
        // Enter on a detail button activates it natively.
        if (showTable) {
          if (target === tableEl && alias) void openHost(alias);
          else handled = false;
        } else if (inDetail || target !== listEl) handled = false;
        else focusDetail();
        break;
      case 'hosts.list':
        if (inDetail) focusList();
        else handled = false;
        break;
      case 'hosts.close':
        if (legendOpen) legendOpen = false;
        else if (inDetail) focusList();
        else if (detailOpen) void backToTable();
        else onClose();
        break;
      case 'hosts.reprobe':
        if (alias) void reprobe(alias);
        break;
      case 'hosts.usage':
        if (alias) void refreshUsage(alias);
        break;
      case 'hosts.filter-sidebar':
        if (alias) onFilterSidebar(alias);
        break;
      case 'hosts.new-session':
        if (alias) onNewSession(alias);
        break;
      case 'hosts.edit':
        // Review r08: on the New table the legend's `e` and `/` open the
        // list and detail first, then do what they do there.
        if (showTable) {
          if (!alias) {
            handled = false;
            break;
          }
          const uuid = selectedHost?.account_uuid;
          detailOpen = true;
          void tick().then(() => startEdit('detail', uuid));
          break;
        }
        startEdit(inDetail ? 'detail' : 'list', selectedHost?.account_uuid);
        break;
      case 'hosts.search':
        if (inDetail) handled = false;
        else if (showTable) {
          detailOpen = true;
          void tick().then(() => filterEl?.focus());
        } else filterEl?.focus();
        break;
      case 'hosts.legend':
        legendOpen = !legendOpen;
        break;
      default:
        handled = false;
    }
    if (handled) e.preventDefault();
  }

  // Adding a host routes to the hub's add_host on a paired desktop (contract
  // 13: the hub owner's trusted full device), so the button is off only
  // while the hub cannot be reached; the hub's own refusal names the trust
  // step to any other device.
  const addHostBlocked = $derived(hubActionBlocked('add_host', $hubStatus, $hubConnection));
  const usageRefreshBlocked = $derived(hubBlock('refresh_account_usage', $hubStatus));

  // Same honest-empty-state fix as HostsList's own list: while the hub's
  // wire contract is skewed AND `$hosts` never arrived, "No hosts yet — add
  // one" beside HostsList's now-correct message would say the opposite thing
  // in the same view. Gated on `$hosts.length === 0` like HostsList's own
  // message — a skew discovered mid-session, with real hosts still sitting
  // in the list beside this pane, must not bump "Select a host." for a
  // sentence about a load that already happened.
  const hubSkewEmptyMessage = $derived(
    $hosts.length === 0 &&
      ($hubConnection.state === 'hub_too_old' || $hubConnection.state === 'hub_too_new')
      ? connectionBanner($hubConnection, $hubStatus.url)
      : null,
  );

  const LEGEND: [string, string][] = [
    ['↑ ↓  j k  Home End', 'move the selection (in the detail: between sessions)'],
    ['Enter  →', 'open the detail'],
    ['←  Esc', 'back to the list (Esc in the list closes Hosts; under Layout: New it goes back to the table first)'],
    ['r', 're-probe the host'],
    ['u', "refresh the account's usage (at most every 5 min)"],
    ['s', "view this host's sessions (closes Hosts)"],
    ['n', 'new session on this host'],
    ['e', 'edit the account nickname'],
    ['/', 'filter hosts'],
    ['?', 'this legend'],
    ['Tab', 'the only way to reach Hide, Rotate token and Remove'],
  ];
</script>

<!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
<section class="hosts-view" aria-label="Hosts" data-testid="hosts-view" onkeydown={onKeydown}>
  <header class="view-head">
    {#if detailOpen}
      <button type="button" class="head-btn" data-testid="hosts-back-to-table" onclick={() => void backToTable()}>← All hosts</button>
    {/if}
    <h1>Hosts</h1>
    <span class="summary" data-testid="hosts-summary">{$hosts.length} · {onlineCount} online</span>
    <span class="cadence">usage every 5 min</span>
    <span class="grow"></span>
    <!-- Redesign 1.5: the view's one primary. A host's own actions, in the
         detail beside it, are plain; its destructive one is last, behind a
         confirm (HostDetail's Danger section). -->
    <button
      type="button"
      class="btn btn--primary"
      data-testid="hosts-add"
      disabled={addHostBlocked !== null}
      title={addHostBlocked ?? ''}
      onclick={() => (showAddPicker = true)}>+ Add host…</button>
    <button
      type="button"
      class="head-btn"
      aria-expanded={legendOpen}
      aria-label="Keyboard legend"
      data-testid="hosts-legend-toggle"
      onclick={() => (legendOpen = !legendOpen)}>?</button
    >
  </header>

  {#if outage}
    <div class="banner" role="status" data-testid="usage-outage-banner">
      <span class="banner-text"><Icon name="warning" size={12} /> {outage.text}</span>
      <button type="button" class="head-btn" data-testid="outage-copy" onclick={copyOutage}>{copied ? 'Copied' : 'Copy details'}</button>
      <button
        type="button"
        class="head-btn"
        data-testid="outage-retry"
        disabled={usageRefreshBlocked !== null}
        title={usageRefreshBlocked ?? ''}
        onclick={retryOutage}
        >Retry{outage.nextTryAt !== null ? ` ${clockText(outage.nextTryAt, locale, timeZone)}` : ''}</button
      >
    </div>
  {/if}

  {#if legendOpen}
    <div class="legend" data-testid="hosts-legend">
      <dl>
        {#each LEGEND as [keys, what] (keys)}
          <dt><kbd>{keys}</kbd></dt>
          <dd>{what}</dd>
        {/each}
      </dl>
    </div>
  {/if}

  {#if refusal && refreshCountdown(refusal.nextTryAt, now) !== null}
    <p class="notice" role="status" data-testid="hosts-refusal">
      Usage was checked recently — refresh available in {refreshCountdown(refusal.nextTryAt, now)}.
    </p>
  {/if}

  {#snippet ownTable()}
    {#if $hosts.length === 0 && !hubSkewEmptyMessage}
      <!-- Review w44-5: an empty table is "no hosts yet" only once the read
           worked; while it loads, failed or the hub is out, the gate says so. -->
      <ListGate load={$hostsLoad} what="hosts" onretry={() => void loadHosts()} testid="hosts-table">
        {@render hostsTable()}
      </ListGate>
    {:else}
      {@render hostsTable()}
    {/if}
  {/snippet}
  {#snippet hostsTable()}
    <HostsTable
      hosts={tableHosts}
      {rowInfo}
      sessions={$sessions}
      accountByUuid={$accountByUuid}
      {newestClaude}
      {selectedAlias}
      {now}
      idleSecs={$attentionIdleMinutes * 60}
      emptyText={hubSkewEmptyMessage}
      bind:tableEl
      onselect={(a) => {
        select(a);
        tableEl?.focus();
      }}
      onopen={(a) => void openHost(a)}
    />
  {/snippet}
  {#if $multiFleet && (showTable || !$showPrimary)}
    <!-- Multi-hub: this window's own hosts first, under their own badge, then
         each extra fleet the sidebar's fleet filter shows. One scroll for
         all of them: the table used to share the column with the fleets'
         sections and was squeezed to nothing by a fleet with many hosts, so
         only the other fleet's hosts were in view. -->
    <div class="fleets-body" data-testid="hosts-fleets-body">
      {#if $showPrimary}
        <section class="own-fleet" style="--fleet: {ownFleet?.color ?? 'var(--accent)'}" data-testid="hosts-own-fleet">
          <header>
            <span class="badge">{ownFleet?.label ?? 'This fleet'}</span>
            <span class="muted">{$hosts.length} hosts · {onlineCount} online</span>
          </header>
          {@render ownTable()}
        </section>
      {:else}
        <FleetFilterNote testid="hosts-primary-filtered" />
      {/if}
      <FleetHostsSection />
    </div>
    <!-- A filter that hides this fleet names another one, so `$multiFleet`
         holds and the branch above took it. -->
  {:else if showTable}
    {@render ownTable()}
  {:else}
  <div class="panes">
    <div class="list-pane">
      <HostsList
        {groups}
        {rowInfo}
        snapshots={$accountUsage}
        {selectedAlias}
        listId={LIST_ID}
        {now}
        {locale}
        {timeZone}
        editingUuid={editing?.where === 'list' ? editing.uuid : null}
        bind:filter
        bind:listEl
        bind:filterEl
        onselect={(a) => {
          select(a);
          focusList();
        }}
        oneditstart={(uuid) => (editing = { uuid, where: 'list' })}
        oneditdone={endEdit}
        onaddhost={addHostBlocked === null ? () => (showAddPicker = true) : null}
      />
    </div>
    <div class="detail-pane">
      {#if selectedHost}
        {#key selectedHost.alias}
          <HostDetail
            host={selectedHost}
            account={selectedAccount}
            snapshot={selectedHost.account_uuid ? ($accountUsage[selectedHost.account_uuid] ?? null) : null}
            sharedWith={sharedWith(selectedHost, $hosts)}
            hostSessions={selectedSessions}
            token={$hostTokens.get(selectedHost.alias) ?? null}
            tokensLoaded={$hostTokensLoaded}
            hook={hookHealth(selectedHost.alias, $hostTokens.has(selectedHost.alias), $sessions)}
            attention={rowInfo.get(selectedHost.alias)?.attention ?? null}
            {now}
            {locale}
            {timeZone}
            suppressUnavailable={outage !== null}
            editingNickname={editing?.where === 'detail' && editing.uuid === selectedAccount?.uuid}
            probing={probing === selectedHost.alias}
            bind:detailEl
            oneditstart={() => startEdit('detail', selectedAccount?.uuid)}
            oneditdone={endEdit}
            onreprobe={() => void reprobe(selectedHost.alias)}
            onrefreshusage={() => void refreshUsage(selectedHost.alias)}
            onnewsession={() => onNewSession(selectedHost.alias)}
            tidyHint={hostTidyHint($tidyReport.candidates, selectedHost.alias)}
            onreviewtidy={(ids: number[]) => {
              requestTidy(ids);
              requestCloseHosts();
            }}
            {hubVersion}
          />
        {/key}
      {:else}
        <p class="empty" data-testid="hosts-detail-empty">
          {hubSkewEmptyMessage ?? ($hosts.length > 0 ? 'Select a host.' : $hubStatus.unavailable || $hostsLoad.state === 'failed' ? 'Hosts could not be loaded.' : $hostsLoad.state === 'loading' ? '' : 'No hosts yet — add one.')}
        </p>
      {/if}
    </div>
  </div>
  {/if}
</section>

{#if showAddPicker}
  {#if $hubStatus.remote}
    <!-- Paired: the hub discovers, probes and adds (HubAddHostDialog). -->
    <HubAddHostDialog onClose={() => (showAddPicker = false)} {onNewSession} />
  {:else}
    <!-- The add-host wizard (4.9). -->
    <AddHostWizard onClose={() => (showAddPicker = false)} {onNewSession} />
  {/if}
{/if}

<style>
  .hosts-view {
    display: flex;
    flex-direction: column;
    height: 100%;
    min-height: 0;
    background: var(--bg);
    color: var(--fg);
  }
  .view-head {
    display: flex;
    align-items: baseline;
    gap: 0.6rem;
    padding: 0.6rem 1rem;
    border-bottom: 1px solid var(--border);
  }
  h1 { margin: 0; font-size: var(--text-md); }
  .summary { font-variant-numeric: tabular-nums; }
  .cadence { color: var(--fg-muted); font-size: var(--text-2xs); }
  .grow { flex: 1; }
  .head-btn {
    font-size: var(--text-2xs);
    padding: 0.2rem 0.55rem;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: transparent;
    color: var(--fg);
    cursor: pointer;
    white-space: nowrap;
  }
  .head-btn:hover { border-color: var(--accent); }
  .banner {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    padding: 0.45rem 1rem;
    border-bottom: 1px solid var(--border);
    background: color-mix(in srgb, var(--usage-warn) 12%, transparent);
    font-size: var(--text-2xs);
  }
  .banner-text { flex: 1; }
  .legend {
    padding: 0.5rem 1rem;
    border-bottom: 1px solid var(--border);
    font-size: var(--text-2xs);
  }
  .legend dl {
    display: grid;
    grid-template-columns: max-content 1fr;
    column-gap: 0.8rem;
    row-gap: 0.15rem;
    margin: 0;
  }
  .legend dd { margin: 0; color: var(--fg-muted); }
  kbd {
    font-family: var(--font-mono);
    font-size: var(--text-2xs);
    white-space: pre;
  }
  .notice {
    margin: 0;
    padding: 0.3rem 1rem;
    font-size: var(--text-2xs);
    color: var(--fg-muted);
    border-bottom: 1px solid var(--border);
  }
  .fleets-body { flex: 1; min-height: 0; overflow: auto; }
  .own-fleet {
    border-left: 3px solid var(--fleet);
    margin: var(--space-2) 0;
  }
  .own-fleet header {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    padding: var(--space-2) var(--space-3) 0;
  }
  .own-fleet .badge {
    padding: 0 var(--space-2);
    border-radius: var(--radius-xs);
    border: 1px solid var(--fleet);
    background: color-mix(in srgb, var(--fleet) 16%, transparent);
    font-size: var(--text-xs);
    font-weight: 600;
  }
  .own-fleet .muted { color: var(--fg-muted); font-size: var(--text-xs); }
  .panes { display: flex; flex: 1; min-height: 0; }
  .list-pane {
    width: 320px;
    flex-shrink: 0;
    border-right: 1px solid var(--border);
    min-height: 0;
  }
  .detail-pane { flex: 1; min-width: 0; min-height: 0; }
  .empty { margin: 1rem; color: var(--fg-muted); font-size: var(--text-xs); }
</style>

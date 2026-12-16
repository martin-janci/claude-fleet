<script lang="ts">
  // The Accounts page (Orbit Fleet redesign step 4.1, the Accounts board):
  // a list of every Claude account on the left, the picked one's detail on
  // the right — plan, the 5-hour and weekly windows with their reset times
  // and history, the hosts and login profiles signed in to it, and the
  // sessions running on it. Usage comes from the same snapshots the Hosts
  // view shows (`account_usage_store`); history from `account_usage_history`.
  // Each card also says what runs on the account and what it cost today
  // (`account_spend`, the `usage_daily_account` roll-up of step 4.2; local
  // only, so a paired desktop shows no $), and how many sessions its limit
  // paused, with Show and a one-click Switch to the account with headroom.
  import { hubNowSecs } from './now_tick';
  import { accounts, accountsLoad, loadAccounts } from './accounts';
  import ListGate from './states/ListGate.svelte';
  import { hosts } from './hosts';
  import { sessions } from './sessions';
  import { accountUsage, refreshAccountUsage } from './account_usage_store';
  import {
    checkedAgo,
    formatReset,
    formatResetShort,
    freshness,
    leftPct,
    modelBuckets,
    refreshCountdown,
    severityLeft,
    severity,
    severityBadge,
    statusMessage,
    windowOf,
    type UsageWindowKind,
  } from './account_usage';
  import {
    accountSummaries,
    historyPoints,
    HISTORY_SPAN_SECS,
    loadUsageHistory,
    peakUsed,
    sparkPath,
    countLine,
    loadAccountSpend,
    pausedSessions,
    routinesOn,
    routinesRunningAs,
    refreshedLine,
    fallbackRoutinesOn,
    spendByAccount,
    type AccountSummary,
    type UsageSnapshotRow,
  } from './accounts_page';
  import { formatCostMicros, restartSession, type SessionRow } from './sessions';
  import { listRoutines, type RoutineRow } from './routines';
  import { attentionFacts } from './attention_facts';
  import { accountByUuid, accountLabel as labelOf } from './accounts';
  import { hubStatus, hubActionBlocked } from './hub';
  import { hubConnection } from './hub_connection';
  import { bulkTargets, sessionBlocked } from './share';
  import { moveToHeadroom, resetText, switchCheck, waitOut } from './account_limits';
  import LimitActions from './LimitActions.svelte';
  import AccountNickname from './AccountNickname.svelte';
  import AccountProjects from './AccountProjects.svelte';
  import DailyLimitEditor from './DailyLimitEditor.svelte';
  import { dayLabel, loginCardText, loginShellCommand } from './control_escalations';
  import { copyText } from './clipboard';
  import { push } from './toasts';
  import { attentionState, displayName, limitFor } from './attention';
  import { STATE_LABELS } from './row_groups';
  import { attentionIdleMinutes } from './notify';
  import { showFriendlyNames } from './sessions';
  import { selectSessionExplicitly } from './selection';
  import { pushError } from './toasts';
  import { accountsPageRequest, accountsPausedRequest } from './account_pill';
  import { requestHostsView, openSettingsAt } from './app_views';
  import { autoSwitchState, loadAutoSwitch, setAutoSwitch, type AutoSwitchPatch } from './account_switch';
  import AddAccountDialog from './AddAccountDialog.svelte';
  import SignInAgain from './SignInAgain.svelte';
  import RemoveLoginDialog from './RemoveLoginDialog.svelte';
  import { untrack } from 'svelte';
  import { get } from 'svelte/store';

  let {
    clock = hubNowSecs,
    locale,
    timeZone,
  }: {
    clock?: () => number;
    locale?: string;
    timeZone?: string;
  } = $props();

  let now = $state(untrack(() => clock()));
  $effect(() => {
    const t = setInterval(() => (now = clock()), 30_000);
    return () => clearInterval(t);
  });

  const list = $derived(accountSummaries($accounts, $hosts, $sessions, $accountUsage));

  // Today's spend per account. Re-read with the usage snapshots (a usage
  // pass books spend beside them) and every five minutes; a paired desktop
  // has no roll-up of its own, so it shows none rather than asking.
  let spend = $state<Map<string, number> | null>(null);
  let spendTick = $state(0);
  $effect(() => {
    const t = setInterval(() => (spendTick += 1), 5 * 60_000);
    return () => clearInterval(t);
  });
  $effect(() => {
    void $accountUsage;
    void spendTick;
    if ($hubStatus.remote) {
      spend = null;
      return;
    }
    let live = true;
    void loadAccountSpend(untrack(() => now)).then((r) => {
      if (live) spend = r.ok ? spendByAccount(r.value) : null;
    });
    return () => {
      live = false;
    };
  });
  const spendText = (uuid: string): string | null => (spend ? formatCostMicros(spend.get(uuid) ?? 0) : null);

  // Routines run as a login; the card counts the switched-on ones per account.
  let routines = $state<RoutineRow[]>([]);
  $effect(() => {
    let live = true;
    void listRoutines().then((r) => {
      if (live && r.ok && Array.isArray(r.value)) routines = r.value;
    });
    return () => {
      live = false;
    };
  });

  // Automatic switching: this person's own answer, and whether the fleet
  // has it on at all. Hidden until it is read (an older hub has no tool).
  const autoSwitch = $derived($autoSwitchState);
  let autoSwitchBusy = $state(false);
  $effect(() => {
    void loadAutoSwitch(true);
  });
  async function changeAutoSwitch(patch: AutoSwitchPatch, box: HTMLInputElement) {
    autoSwitchBusy = true;
    const r = await setAutoSwitch(patch);
    autoSwitchBusy = false;
    if (r.ok) return;
    pushError(r.error, 'Changing automatic switching failed');
    // Nothing was saved, so the store did not move, and a one-way `checked`
    // whose value did not change is not written again: put the box back by
    // hand, or it shows what the person clicked (review w25-1).
    const kept = $autoSwitchState;
    if (kept) box.checked = 'enabled' in patch ? kept.enabled : kept.continue_after;
  }

  const pausedOf = (a: AccountSummary): SessionRow[] =>
    pausedSessions(a, $attentionFacts?.limited_accounts, now, $attentionFacts?.limited_models);

  // "Show": the detail's Sessions list narrows to the paused ones.
  let pausedOnly = $state<string | null>(null);
  /** + Add account's dialog is open (M15 G2.9). */
  let adding = $state(false);
  /** The signed-out login whose "Sign in again" is open. */
  let signingIn = $state<{ host: string; profile: string | null; token: boolean } | null>(null);
  /** The login profile whose Remove is being confirmed (review w11-7). */
  let removingLogin = $state<{ host: string; profile: string; kind: 'login' | 'setup_token' | 'api_key' } | null>(null);
  function showPaused(uuid: string) {
    picked = uuid;
    pausedOnly = uuid;
  }

  // "Switch to <account>": the login with the most headroom on each paused
  // session's host names the target before anyone presses; the press
  // resumes each paused session this person may restart under the login
  // with the most headroom on its own host (step 4.4's bulk move). Asked
  // again whenever the paused rows or the usage readings change (reviews
  // w02-11, w03-8), never cached for the page's life. The answer per
  // account: the account every host agrees on, `MIXED` when the hosts
  // differ (or some have none), `null` when no host has a login with room,
  // and no entry while unknown or when a check failed.
  const MIXED = '*';
  let switchTo = $state<Record<string, string | null>>({});
  let switching = $state<string | null>(null);
  const restartBlocked = $derived(hubActionBlocked('restart_session', $hubStatus, $hubConnection));
  /** The paused rows per account, one per host, as a key that changes only
   *  when they or the usage readings do (not on the 30 s tick). */
  const switchKey = $derived(
    JSON.stringify([
      list.map((a) => [a.uuid, [...new Set(pausedOf(a).map((s) => `${s.host_alias}/${s.claude_profile ?? ''}/${s.account_uuid ?? ''}`))]]),
      Object.values($accountUsage).map((u) => [u.account_uuid, u.fetched_at]),
    ]),
  );
  $effect(() => {
    void switchKey;
    let live = true;
    const jobs = untrack(() =>
      list
        .map((a) => {
          const perHost = new Map<string, SessionRow>();
          for (const s of pausedOf(a)) if (!perHost.has(s.host_alias)) perHost.set(s.host_alias, s);
          return { uuid: a.uuid, rows: [...perHost.values()] };
        })
        .filter((j) => j.rows.length > 0),
    );
    void Promise.all(
      jobs.map(async (j) => {
        const answers = await Promise.all(j.rows.map((s) => switchCheck(s)));
        if (answers.some((r) => !r.ok)) return [j.uuid, undefined] as const;
        const targets = answers.map((r) => (r.ok ? (r.value.target?.account_uuid ?? null) : null));
        const named = new Set(targets.filter((x): x is string => x !== null));
        const answer = named.size === 0 ? null : named.size === 1 && !targets.includes(null) ? [...named][0] : MIXED;
        return [j.uuid, answer] as const;
      }),
    ).then((pairs) => {
      if (!live) return;
      const next: Record<string, string | null> = {};
      for (const [uuid, answer] of pairs) if (answer !== undefined) next[uuid] = answer;
      switchTo = next;
    });
    return () => {
      live = false;
    };
  });
  async function switchPaused(a: AccountSummary) {
    const rows = bulkTargets(pausedOf(a), 'restart_session', $sessionBlocked);
    if (rows.length === 0) {
      push({ kind: 'info', message: 'None of the paused sessions is yours to restart' });
      return;
    }
    switching = a.uuid;
    const r = await moveToHeadroom(rows, restartSession);
    switching = null;
    const parts = [
      r.moved > 0 ? `Switched ${r.moved} session${r.moved === 1 ? '' : 's'}` : 'Nothing switched',
      r.nowhere > 0 ? `${r.nowhere} with no other login that has room` : '',
      r.failed > 0 ? `${r.failed} failed (${r.failures[0].row.tmux_name}: ${r.failures[0].why})` : '',
    ].filter(Boolean);
    push({ message: parts.join(' · '), kind: r.failed > 0 ? 'error' : r.moved > 0 ? 'success' : 'info' });
  }
  const nicknameBlocked = $derived(hubActionBlocked('set_account_nickname', $hubStatus, $hubConnection));
  const projectsBlocked = $derived(hubActionBlocked('set_account_projects', $hubStatus, $hubConnection));
  // The daily limit is an `add_account` call (review w99-5).
  const dailyLimitBlocked = $derived(hubActionBlocked('add_account', $hubStatus, $hubConnection));
  // Review 2026-11-03 D3: on a paired desktop usage is read by the hub, so
  // Refresh would only raise an error, and this app keeps no history.
  const refreshBlocked = $derived(hubActionBlocked('refresh_account_usage', $hubStatus, $hubConnection));
  const countdownOf = (a: { usage?: { next_try_at: number } | null }): string | null =>
    a.usage ? refreshCountdown(a.usage.next_try_at, now) : null;
  const historyBlocked = $derived(hubActionBlocked('account_usage_history', $hubStatus, $hubConnection));
  let nickEditing = $state<string | null>(null);
  let picked = $state<string | null>(null);
  // A pill elsewhere (step 4.3) asked for one account: show it, then clear
  // the request so a later visit keeps whatever was picked by hand.
  $effect(() => {
    const req = $accountsPageRequest;
    if (req === null) return;
    picked = req;
    // The limit-hit toast's "Show paused sessions" asks for the paused ones.
    pausedOnly = get(accountsPausedRequest) ? req : null;
    accountsPausedRequest.set(false);
    accountsPageRequest.set(null);
  });
  // Nothing picked yet: the first account. A pick that names an account the
  // list does not hold (a pill for an account this fleet has no row for)
  // selects nothing and says so — never a different account (review r05).
  const selected: AccountSummary | null = $derived(
    picked === null ? (list[0] ?? null) : (list.find((a) => a.uuid === picked) ?? null),
  );
  const pickedMissing = $derived(picked !== null && selected === null);
  // A pick that WAS in the list and has left it (its last login removed from
  // its own detail) is no pill naming an unknown account: back to the first
  // account, not "That account is not in this fleet's list." (review w25-9).
  let pickedListed: string | null = null;
  $effect(() => {
    const uuid = picked;
    if (uuid === null) return;
    if (list.some((a) => a.uuid === uuid)) pickedListed = uuid;
    else if (pickedListed === uuid) {
      pickedListed = null;
      picked = null;
    }
  });

  // History for the selected account, re-read when the selection changes or
  // its usage moves (a new snapshot was just written).
  let history = $state<UsageSnapshotRow[]>([]);
  let historyFor = $state<string | null>(null);
  const selUuid = $derived(selected?.uuid ?? null);
  const selFetchedAt = $derived(selected?.usage?.fetched_at ?? null);
  $effect(() => {
    const uuid = selUuid;
    void selFetchedAt;
    if (!uuid) {
      history = [];
      historyFor = null;
      return;
    }
    let live = true;
    const since = clock() - HISTORY_SPAN_SECS.weekly;
    void loadUsageHistory(uuid, since).then((r) => {
      if (!live) return;
      history = r.ok && Array.isArray(r.value) ? r.value : [];
      historyFor = uuid;
    });
    return () => {
      live = false;
    };
  });

  let refreshing = $state(false);
  async function refresh(uuid: string) {
    refreshing = true;
    const r = await refreshAccountUsage(uuid);
    refreshing = false;
    if (!r.ok) pushError(r.error);
  }

  // M15 G7.12: the header's page-wide Refresh reads every account's usage
  // again; one failure is said once, the others still refresh.
  const refreshed = $derived(refreshedLine(list.map((a) => a.usage?.fetched_at), now));
  async function refreshAll() {
    refreshing = true;
    const results = await Promise.all(list.map((a) => refreshAccountUsage(a.uuid)));
    refreshing = false;
    const failed = results.find((r) => !r.ok);
    if (failed && !failed.ok) pushError(failed.error, 'Some usage was not refreshed');
  }

  const limitOf = (uuid: string): number | null => $attentionFacts?.limited_accounts?.[uuid]?.resets_at ?? null;

  /** "Wait until <reset>" on the paused panel: every paused session of the
   *  account waits out its limit, as each row's own Wait does. */
  const pausedAtOf = (a: AccountSummary, s: SessionRow): number | null =>
    limitFor($attentionFacts, { account_uuid: a.uuid, launch_model: s.launch_model })?.resets_at ?? null;
  /** When the last of the account's paused sessions is ready again: what
   *  "Wait until …" waits for, from the paused rows' own limits (a model's
   *  weekly window included, review w03-5). `null` = none has one. */
  function waitAllAt(a: AccountSummary): number | null {
    const ats = pausedOf(a)
      .map((s) => pausedAtOf(a, s))
      .filter((t): t is number => t != null);
    return ats.length === 0 ? null : Math.max(...ats);
  }

  function waitAll(a: AccountSummary) {
    // Each session waits for its own limit: a model's weekly window holds
    // only the sessions on that model (review w10-5).
    const paused = pausedOf(a);
    const atOf = (s: SessionRow) => pausedAtOf(a, s);
    const at = waitAllAt(a);
    if (at == null) return;
    for (const s of paused) {
      const t = atOf(s);
      if (t != null) waitOut(s.id, t, s.account_uuid);
    }
    // Wait sends nothing (review w03-4): the rows read "Waiting until …" and
    // are ready again once the limit resets; a turn the limit cut off stays
    // where it stopped.
    push({
      kind: 'info',
      message: `Waiting until ${resetText(at, { now, locale, timeZone })}`,
      sub: 'Nothing is sent; the paused sessions are ready again once the limit resets.',
    });
  }

  interface WindowView {
    kind: UsageWindowKind;
    title: string;
    left: number | null;
    level: string;
    badge: string | null;
    reset: string;
    resetShort: string;
    /** The reading no longer holds (too old, or past its reset): `? left`. */
    unknown: boolean;
  }

  function windowView(a: AccountSummary, kind: UsageWindowKind): WindowView {
    const w = windowOf(a.usage?.usage ?? null, kind);
    const title = kind === '5h' ? '5-hour window' : 'Week';
    if (!w) {
      return { kind, title, left: null, level: 'none', badge: null, reset: 'no reading yet', resetShort: '', unknown: false };
    }
    // As `compactWindow`: a number past its reset or freshness limit is
    // withheld, never shown as `0% left` with a LIMIT badge.
    if (freshness(kind, a.usage?.fetched_at ?? null, w.resets_at, now, w.utilization) === 'expired') {
      return { kind, title, left: null, level: 'none', badge: null, reset: '', resetShort: '', unknown: true };
    }
    const left = leftPct(w);
    const level = severity(kind, severityLeft(w), w.resets_at, now, a.account.has_extra_usage);
    const b = severityBadge(level, a.account.has_extra_usage);
    return {
      kind,
      title,
      left,
      level,
      badge: b ? `${b.glyph} ${b.word}` : null,
      reset: formatReset(kind, w.resets_at, now, locale, timeZone),
      resetShort: formatResetShort(kind, w.resets_at, now, locale, timeZone),
      unknown: false,
    };
  }

  /** A model's own weekly window (Opus, Sonnet) that holds the account
   *  back: it binds the weekly figure, or is used up. The two meters do not
   *  show it, so an account paused by it read "90% left · 40% left" beside
   *  its paused sessions, with no reason (review w25-2). */
  function modelRows(a: AccountSummary): { model: string; left: number; atLimit: boolean; reset: string; resetShort: string }[] {
    const fetched = a.usage?.fetched_at ?? null;
    return modelBuckets(a.usage?.usage ?? null)
      .filter((b) => freshness('weekly', fetched, b.window.resets_at, now, b.window.utilization) !== 'expired')
      .filter((b) => b.binds || b.left <= 0)
      .map((b) => ({
        model: b.model,
        left: b.left,
        atLimit: b.left <= 0,
        reset: formatReset('weekly', b.window.resets_at, now, locale, timeZone),
        resetShort: formatResetShort('weekly', b.window.resets_at, now, locale, timeZone),
      }));
  }

  const SPARK_W = 240;
  const SPARK_H = 36;

  function onListKeydown(e: KeyboardEvent) {
    // Review 2026-11-03 D14: `e` renames, as the nickname's title says.
    if (e.key === 'e' && !e.metaKey && !e.ctrlKey && !e.altKey && selected && nicknameBlocked === null) {
      e.preventDefault();
      nickEditing = selected.uuid;
      return;
    }
    if (e.key !== 'ArrowDown' && e.key !== 'ArrowUp') return;
    e.preventDefault();
    const i = list.findIndex((a) => a.uuid === selected?.uuid);
    const next = list[Math.min(list.length - 1, Math.max(0, i + (e.key === 'ArrowDown' ? 1 : -1)))];
    if (next) {
      picked = next.uuid;
      (document.querySelector(`[data-account="${next.uuid}"]`) as HTMLElement | null)?.focus();
    }
  }
</script>

<section class="accounts" data-testid="accounts-page" aria-label="Accounts">
  <header class="head">
    <h2>Accounts</h2>
    <span class="sub" data-testid="accounts-count">
      {list.length} {list.length === 1 ? 'account' : 'accounts'}{#if refreshed} · {refreshed}{/if}
    </span>
    {#if list.length > 0}
      <button type="button" class="btn-quiet" data-testid="accounts-refresh-all" disabled={refreshing || refreshBlocked !== null} title={refreshBlocked ?? ''} onclick={() => void refreshAll()}
        >{refreshing ? 'Refreshing…' : 'Refresh'}</button
      >
    {/if}
    <!-- Review r08: the rail item is "Accounts & hosts", and Classic's Hosts
         tab was always in view; the Hosts view is one click from here. -->
    <button type="button" class="btn-quiet hosts-link" data-testid="accounts-all-hosts" onclick={() => requestHostsView()}
      >All hosts ›</button
    >
    <!-- M15 step G2.9: a subscription login or an API key, as a new login
         profile on a host. -->
    <button type="button" class="btn" data-testid="accounts-add" onclick={() => (adding = true)}>+ Add account…</button>
  </header>

  {#if autoSwitch}
    <div class="auto-switch" data-testid="accounts-auto-switch">
      <label>
        <input
          type="checkbox"
          data-testid="accounts-auto-switch-toggle"
          checked={autoSwitch.enabled}
          disabled={autoSwitchBusy}
          onchange={(e) => void changeAutoSwitch({ enabled: e.currentTarget.checked }, e.currentTarget)}
        />
        Switch my sessions automatically when their account runs out
      </label>
      <label class="nested" title="Only a session whose turn the limit cut off; one that had finished is just resumed">
        <input
          type="checkbox"
          data-testid="accounts-auto-switch-continue"
          checked={autoSwitch.continue_after}
          disabled={autoSwitchBusy || !autoSwitch.enabled}
          onchange={(e) => void changeAutoSwitch({ continue_after: e.currentTarget.checked }, e.currentTarget)}
        />
        then tell it to continue where it stopped
      </label>
      {#if !autoSwitch.fleet_enabled}
        <span class="sub" data-testid="accounts-auto-switch-fleet-off">
          Off for this fleet ·
          <button type="button" class="link" onclick={() => openSettingsAt('settings.limits', 'accounts.auto_switch')}
            >Turn on in Settings</button
          >
        </span>
      {:else}
        <span class="sub">
          {autoSwitch.enabled
            ? 'A paused session resumes under the login on its host with the most headroom.'
            : 'Paused sessions wait until you switch them to another account.'}
        </span>
      {/if}
    </div>
  {/if}

  {#if adding}
    <AddAccountDialog onclose={() => (adding = false)} />
  {/if}
  {#if signingIn}
    {@const g = signingIn}
    <SignInAgain host={g.host} profile={g.profile} token={g.token} onclose={() => (signingIn = null)} />
  {/if}
  {#if removingLogin}
    {@const g = removingLogin}
    <RemoveLoginDialog host={g.host} profile={g.profile} kind={g.kind} onclose={() => (removingLogin = null)} />
  {/if}

  {#if list.length === 0}
    <ListGate load={$accountsLoad} what="accounts" onretry={() => void loadAccounts()} testid="accounts">
      <p class="empty" data-testid="accounts-empty">
        No Claude account yet. Add one, or log a host in to it.
      </p>
    </ListGate>
  {:else}
    <div class="split">
      <!-- Review w19-2: a list of cards, each with a pressed-state button
           for the pick and the paused-session actions beside it (an ARIA
           option makes everything inside it presentational). -->
      <ul class="list" aria-label="Claude accounts">
        {#each list as a (a.uuid)}
          {@const five = windowView(a, '5h')}
          {@const week = windowView(a, 'weekly')}
          {@const paused = pausedOf(a)}
          <li class="card" class:active={a.uuid === selected?.uuid}>
            <button
              type="button"
              class="pick"
              aria-pressed={a.uuid === selected?.uuid}
              data-account={a.uuid}
              data-testid="account-card"
              onclick={() => (picked = a.uuid)}
              onkeydown={onListKeydown}
            >
              <span class="card-head">
                <span class="label">{a.label}</span>
                {#if a.plan}<span class="plan">{a.plan}</span>{/if}
              </span>
              {#each [five, week] as w (w.kind)}
                <span class="line" data-level={w.level}>
                  <span class="w-title">{w.title}</span>
                  <span class="w-val">
                    {#if w.unknown}? left{:else if w.left === null}—{:else}{w.left}% left{#if w.resetShort} · {w.resetShort}{/if}{/if}
                  </span>
                </span>
              {/each}
              {#each modelRows(a).filter((m) => m.atLimit) as m (m.model)}
                <span class="line" data-level="limit" data-testid="account-card-model-limit">
                  <span class="w-title">{m.model} week</span>
                  <span class="w-val">{m.left}% left{#if m.resetShort} · {m.resetShort}{/if}</span>
                </span>
              {/each}
              <span class="meta" data-testid="account-counts">
                {countLine(
                  a.sessions.length,
                  routinesOn(a.uuid, routines, $hosts),
                  spendText(a.uuid),
                  fallbackRoutinesOn(a.uuid, routines, $hosts),
                )}
              </span>
              {#each a.logins.filter((l) => l.signedOutSince != null) as l (l.host + '/' + (l.profile ?? ''))}
                <!-- Review 2026-11-03 F10: a signed-out login shows on the card, not only in the detail. -->
                <span class="meta signed-out" data-testid="account-card-signed-out"
                  >signed out on {l.host}{#if l.profile} ({l.profile}){/if}</span
                >
              {/each}
            </button>
            {#if paused.length > 0}
              {@const target = switchTo[a.uuid]}
              {@const waitAt = waitAllAt(a)}
              <div class="paused" data-testid="account-paused">
                <button
                  type="button"
                  class="link"
                  data-testid="account-paused-show"
                  onclick={(e) => {
                    e.stopPropagation();
                    showPaused(a.uuid);
                  }}>{paused.length} paused {paused.length === 1 ? 'session' : 'sessions'} → Show</button
                >
                {#if waitAt != null}
                  <button
                    type="button"
                    class="btn-quiet"
                    data-testid="account-paused-wait"
                    onclick={(e) => {
                      e.stopPropagation();
                      waitAll(a);
                    }}>Wait until {resetText(waitAt, { now, locale, timeZone })}</button
                  >
                {/if}
                {#if target === null}
                  <span class="sub" data-testid="account-paused-noroom">No other login has room</span>
                {:else if target}
                  <button
                    type="button"
                    class="btn"
                    data-testid="account-paused-switch"
                    disabled={switching !== null || restartBlocked !== null}
                    title={restartBlocked ?? 'Resume each paused session under the login with the most headroom on its host'}
                    onclick={(e) => {
                      e.stopPropagation();
                      void switchPaused(a);
                    }}
                    >{switching === a.uuid
                      ? 'Switching…'
                      : target === MIXED
                        ? 'Switch to logins with room'
                        : `Switch to ${$accountByUuid.get(target) ? labelOf($accountByUuid.get(target)) : target.slice(0, 8)}`}</button
                  >
                {/if}
              </div>
            {/if}
          </li>
        {/each}
      </ul>

      {#if selected}
        {@const a = selected}
        {@const onlyPaused = pausedOnly === a.uuid}
        {@const rows = onlyPaused ? pausedOf(a) : a.sessions}
        <div class="detail" data-testid="account-detail">
          <div class="d-head">
            <div>
              <h3>
                <!-- Rename here too (review w03-13), as Hosts does. -->
                <AccountNickname
                  account={a.account}
                  editing={nickEditing === a.uuid}
                  onedit={() => {
                    if (nicknameBlocked === null) nickEditing = a.uuid;
                  }}
                  ondone={() => (nickEditing = null)}
                  testid="account-nickname"
                  blocked={nicknameBlocked}
                />
              </h3>
              <div class="sub">
                {#if a.account.email && a.account.email !== a.label}{a.account.email} · {/if}
                {a.plan ?? 'plan unknown'}
                {#if a.account.organization_name} · {a.account.organization_name}{/if}
              </div>
            </div>
            <!-- Review 2026-11-03 D4: inside the rate floor a refresh returns the
                 same reading, so say when the next one can run. -->
            <button
              class="btn"
              disabled={refreshing || refreshBlocked !== null || countdownOf(a) !== null}
              title={refreshBlocked ?? (countdownOf(a) !== null ? `Usage was just read; the next read can run in ${countdownOf(a)}` : '')}
              onclick={() => refresh(a.uuid)}
              data-testid="account-refresh">{countdownOf(a) !== null && refreshBlocked === null ? `Refresh in ${countdownOf(a)}` : 'Refresh'}</button
            >
          </div>
          {#if a.usage?.fetched_at}
            <div class="sub" data-testid="account-checked">
              {checkedAgo(a.usage.fetched_at, now)}{#if a.usage.source_host} via {a.usage.source_host}{/if}
            </div>
          {/if}
          {#if a.usage && a.usage.status !== 'ok'}
            <!-- Why the usage is missing or old (review w03-1), worded as the Usage page words it. -->
            {#each statusMessage(a.usage, a.account, [], now, locale, timeZone).lines.filter((l) => l.kind !== 'age') as line, i (i)}
              <div class="sub status-line" data-tone={line.tone} data-testid="account-status-line">{line.text}</div>
            {/each}
          {/if}
          {#if spend && (spend.get(a.uuid) ?? 0) > 0}
            <div class="sub" data-testid="account-spend">{spendText(a.uuid)} today (UTC)</div>
          {/if}
          {#if a.uuid.startsWith('apikey-')}
            <!-- The limit a spent-limit refusal sends the person here to change (review w49-1). -->
            {@const keyLogin = a.logins.find((l) => l.profile)}
            {#if keyLogin?.profile}
              <DailyLimitEditor
                host={keyLogin.host}
                profile={keyLogin.profile}
                blocked={dailyLimitBlocked}
              />
            {/if}
          {/if}

          {#each ['5h', 'weekly'] as const as kind (kind)}
            {@const w = windowView(a, kind)}
            {@const pts = historyFor === a.uuid ? historyPoints(history, kind, now) : []}
            {@const path = sparkPath(pts, kind, now, SPARK_W, SPARK_H)}
            {@const peak = peakUsed(pts)}
            <div class="window" data-testid="account-window-{kind}" data-level={w.level}>
              <div class="w-row">
                <span class="w-title">{w.title}</span>
                <span class="w-val">
                  {#if w.unknown}? left{:else if w.left === null}no reading yet{:else}{w.left}% left{/if}
                  {#if w.badge}<span class="badge">{w.badge}</span>{/if}
                </span>
              </div>
              {#if w.left !== null}
                <div
                  class="meter"
                  role="meter"
                  aria-label="{w.title} left"
                  aria-valuemin="0"
                  aria-valuemax="100"
                  aria-valuenow={w.left}
                >
                  <div class="fill" style="width: {w.left}%"></div>
                </div>
                <div class="sub" data-testid="account-reset-{kind}">{w.reset}</div>
              {/if}
              <div class="hist">
                {#if path}
                  <svg
                    width={SPARK_W}
                    height={SPARK_H}
                    viewBox="0 0 {SPARK_W} {SPARK_H}"
                    role="img"
                    aria-label="{w.title} use over the last {kind === '5h' ? 'day' : 'week'}"
                    data-testid="account-history-{kind}"
                  >
                    <path d={path} />
                  </svg>
                  <span class="sub">
                    last {kind === '5h' ? 'day' : 'week'}{#if peak !== null} · peaked at {peak}% used{/if}
                  </span>
                {:else}
                  <span class="sub" data-testid="account-history-empty-{kind}">{historyBlocked !== null ? 'History is kept on the hub' : 'No history yet'}</span>
                {/if}
              </div>
            </div>
          {/each}
          {#each modelRows(a) as m (m.model)}
            <div class="window" data-level={m.atLimit ? 'limit' : 'none'} data-testid="account-model-window">
              <div class="w-head">
                <span class="w-title">{m.model} week</span>
                <span class="w-val">
                  {m.left}% left
                  {#if m.atLimit}<span class="badge">■ {severityBadge('limit', a.account.has_extra_usage)?.word}</span>{/if}
                </span>
              </div>
              <div class="sub">
                {m.reset}{#if m.atLimit} · sessions started on {m.model} wait for it{/if}
              </div>
            </div>
          {/each}

          <h4>Hosts and profiles</h4>
          {#if a.logins.length === 0}
            <p class="sub">No host is logged in to this account right now.</p>
          {:else}
            <ul class="rows" data-testid="account-logins">
              {#each a.logins as l (l.host + '/' + (l.profile ?? ''))}
                <li>
                  <button
                    type="button"
                    class="link mono"
                    title="Open {l.host} in Hosts"
                    data-testid="account-login-host"
                    onclick={() => requestHostsView(l.host)}>{l.host}</button
                  >
                  <span class="sub">{l.profile ? `profile ${l.profile}` : 'host login'}</span>
                  {#if l.signedOutSince != null}
                    {@const card = loginCardText(l.host, { profile: l.profile, since: l.signedOutSince, checked_at: 0 }, l.setupToken)}
                    <span class="signed-out" data-testid="account-login-signed-out">signed out since {dayLabel(l.signedOutSince)}</span>
                    <button
                      type="button"
                      class="link"
                      data-testid="account-login-copy"
                      title={card}
                      onclick={() =>
                        void copyText(loginShellCommand(l.host, l.profile, l.setupToken)).then((ok) =>
                          push(ok ? { kind: 'info', message: 'Sign-in command copied' } : { kind: 'error', message: `Could not copy. Run: ${loginShellCommand(l.host, l.profile, l.setupToken)}` }),
                        )}
                      >{l.setupToken ? 'Copy setup-token command' : 'Copy sign-in command'}</button
                    >
                    <button
                      type="button"
                      class="link"
                      data-testid="account-login-sign-in-again"
                      onclick={() => (signingIn = { host: l.host, profile: l.profile, token: !!l.setupToken })}
                      >{l.setupToken ? 'New token…' : 'Sign in again'}</button
                    >
                  {/if}
                  {#if l.profile}
                    {@const profile = l.profile}
                    <button
                      type="button"
                      class="link"
                      data-testid="account-login-remove"
                      title={`Remove profile ${profile} from ${l.host}: its token or key and ~/.claude-profiles/${profile}`}
                      onclick={() =>
                        (removingLogin = {
                          host: l.host,
                          profile,
                          kind: l.setupToken ? 'setup_token' : a.uuid.startsWith('apikey-') ? 'api_key' : 'login',
                        })}>Remove…</button
                    >
                  {/if}
                </li>
              {/each}
            </ul>
          {/if}

          <AccountProjects account={a.account} blocked={projectsBlocked} />

          <h4>
            {onlyPaused ? 'Paused by its limit' : 'Sessions on it'}
            {#if onlyPaused}<button type="button" class="link" data-testid="account-paused-all" onclick={() => (pausedOnly = null)}>Show all</button>{/if}
          </h4>
          {#if rows.length === 0}
            <p class="sub" data-testid="account-sessions-empty">
              {onlyPaused ? 'Nothing is paused by this limit now.' : 'No session runs on this account.'}
            </p>
          {:else}
            <ul class="rows" data-testid="account-sessions">
              {#each rows as s (s.id)}
                <li>
                  <button class="link" onclick={() => selectSessionExplicitly(s)}>
                    {displayName(s, $showFriendlyNames)}
                  </button>
                  <span class="sub">{s.host_alias} · {onlyPaused
                      ? 'Paused · limit'
                      : STATE_LABELS[attentionState(s, { idleSecs: $attentionIdleMinutes * 60, now, facts: $attentionFacts })]}</span>
                  {#if onlyPaused}
                    <LimitActions sess={s} resetsAt={limitFor($attentionFacts, { account_uuid: a.uuid, launch_model: s.launch_model })?.resets_at ?? null} accountName={(u) => ($accountByUuid.get(u) ? labelOf($accountByUuid.get(u)) : u.slice(0, 8))} />
                  {/if}
                </li>
              {/each}
            </ul>
          {/if}
          {#if onlyPaused && $attentionFacts?.limited_accounts?.[a.uuid] != null}
            <!-- Routines meet only the account's own window, never a model's
                 weekly one: say nothing about them for a model-only pause
                 (review w49-5). -->
            {@const held = routinesRunningAs(a.uuid, routines, $hosts)}
            {#if held.length > 0}
              <ul class="rows" data-testid="account-paused-routines">
                {#each held as r (r.id)}
                  <li>
                    <span>{r.name}</span>
                    <span class="sub"
                      >Routine · its runs meet the limit{#if limitOf(a.uuid) != null} until {resetText(limitOf(a.uuid) ?? 0, { now, locale, timeZone })}, then run again on their own{/if}</span
                    >
                  </li>
                {/each}
              </ul>
            {/if}
          {/if}
        </div>
      {:else if pickedMissing}
        <div class="detail" data-testid="account-missing">
          <p class="empty">That account is not in this fleet’s list. Pick one on the left.</p>
        </div>
      {/if}
    </div>
  {/if}
</section>

<style>
  .signed-out {
    color: var(--danger);
    font-size: var(--text-2xs);
  }
  .status-line[data-tone='alarm'] {
    color: var(--danger);
  }
  .accounts {
    display: flex;
    flex-direction: column;
    height: 100%;
    overflow: hidden;
    background: var(--bg);
    color: var(--fg);
  }
  .head {
    display: flex;
    align-items: baseline;
    gap: var(--space-2);
    padding: var(--space-3) var(--space-4);
    border-bottom: 1px solid var(--border);
  }
  .auto-switch {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: var(--space-1) var(--space-3);
    padding: var(--space-2) var(--space-4);
    border-bottom: 1px solid var(--border);
    font-size: var(--text-sm);
  }
  .auto-switch label.nested {
    color: var(--fg-muted);
  }
  .auto-switch label {
    display: inline-flex;
    align-items: center;
    gap: var(--space-2);
    cursor: pointer;
  }
  .hosts-link {
    margin-left: auto;
    border: 1px solid var(--border);
    background: transparent;
    color: var(--fg);
    border-radius: var(--radius-sm);
    padding: 0 var(--space-2);
    font: inherit;
    font-size: var(--text-sm);
    cursor: pointer;
  }
  .hosts-link:hover {
    border-color: var(--accent);
  }
  h2 {
    margin: 0;
    font-size: var(--text-lg);
    font-weight: 600;
  }
  h3 {
    margin: 0;
    font-size: var(--text-md);
    font-weight: 600;
  }
  h4 {
    margin: var(--space-4) 0 var(--space-2);
    font-size: var(--text-sm);
    font-weight: 600;
  }
  .sub {
    color: var(--fg-muted);
    font-size: var(--text-xs);
  }
  .empty {
    padding: var(--space-4);
    color: var(--fg-muted);
  }
  .split {
    display: grid;
    grid-template-columns: minmax(220px, 300px) 1fr;
    min-height: 0;
    flex: 1 1 auto;
  }
  .list {
    list-style: none;
    margin: 0;
    padding: var(--space-2);
    overflow: auto;
    border-right: 1px solid var(--border);
  }
  .card {
    padding: var(--space-2) var(--space-3);
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    margin-bottom: var(--space-2);
    background: var(--bg-pane);
    cursor: pointer;
  }
  .card.active {
    border-color: var(--accent);
    background: var(--accent-soft);
  }
  .pick {
    display: block;
    width: 100%;
    padding: 0;
    border: 0;
    background: none;
    color: inherit;
    font: inherit;
    text-align: left;
    cursor: pointer;
  }
  .pick:focus-visible {
    outline: var(--ring-w) solid var(--ring);
    outline-offset: var(--ring-offset);
  }
  .card-head {
    display: flex;
    justify-content: space-between;
    gap: var(--space-2);
    margin-bottom: var(--space-1);
  }
  .label {
    font-weight: 600;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .plan {
    font-size: var(--text-xs);
    color: var(--fg-muted);
  }
  .line,
  .w-row {
    display: flex;
    justify-content: space-between;
    gap: var(--space-2);
    font-size: var(--text-xs);
  }
  .w-title {
    color: var(--fg-muted);
  }
  [data-level='low'] .w-val,
  [data-level='limit'] .w-val {
    color: var(--usage-crit);
  }
  [data-level='caution'] .w-val {
    color: var(--usage-warn);
  }
  .meta {
    display: block;
    margin-top: var(--space-1);
    font-size: var(--text-xs);
    color: var(--fg-muted);
  }
  .paused {
    margin-top: var(--space-1);
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-2);
    font-size: var(--text-xs);
  }
  .detail {
    padding: var(--space-3) var(--space-4);
    overflow: auto;
  }
  .d-head {
    display: flex;
    justify-content: space-between;
    align-items: flex-start;
    gap: var(--space-3);
  }
  .btn {
    height: var(--control-h);
    padding: 0 var(--control-px);
    border: 1px solid var(--control-border);
    border-radius: var(--radius-sm);
    background: var(--control-bg);
    color: var(--control-fg);
    font: inherit;
    font-size: var(--control-font-sm);
    cursor: pointer;
  }
  .btn:hover:not(:disabled) {
    background: var(--control-bg-hover);
  }
  .window {
    margin-top: var(--space-3);
    max-width: 420px;
  }
  .w-row {
    font-size: var(--text-sm);
  }
  .badge {
    margin-left: var(--space-1);
    font-size: var(--text-2xs);
  }
  .meter {
    height: 6px;
    margin: var(--space-1) 0;
    border-radius: var(--radius-pill);
    background: var(--control-bg);
    overflow: hidden;
  }
  .fill {
    height: 100%;
    background: var(--usage-ok);
  }
  [data-level='caution'] .fill {
    background: var(--usage-warn);
  }
  [data-level='low'] .fill,
  [data-level='limit'] .fill {
    background: var(--usage-crit);
  }
  .hist {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    margin-top: var(--space-1);
  }
  .hist svg {
    flex: none;
    border-bottom: 1px solid var(--border);
  }
  .hist path {
    fill: none;
    stroke: var(--accent);
    stroke-width: 1.5;
  }
  .rows {
    list-style: none;
    margin: 0;
    padding: 0;
  }
  .rows li {
    display: flex;
    align-items: baseline;
    gap: var(--space-2);
    padding: 2px 0;
  }
  .mono {
    font-family: var(--mono);
    font-size: var(--text-sm);
  }
  .link {
    border: none;
    background: none;
    padding: 0;
    color: var(--accent);
    font: inherit;
    cursor: pointer;
  }
  .link:hover {
    text-decoration: underline;
  }
</style>

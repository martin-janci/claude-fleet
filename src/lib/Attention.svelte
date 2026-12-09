<script lang="ts">
  // Stuck-transition watcher (PROD-3). Mounted once by App, outside the
  // sidebar, which a collapsed rail unmounts (review w04-1):
  // diffs consecutive `sessions` snapshots (the backend records the same
  // transitions as `stuck` session_events, so no extra wire event is needed),
  // and on every newly-stuck row announces it through an `aria-live` region,
  // an in-app toast, and — when enabled and permitted — an OS notification.
  //
  // Rows that were already stuck when the app opened are NOT announced: they
  // are visible in the tree, and a burst of notifications on every launch
  // would train the operator to ignore them. Every snapshot that arrives
  // before `sessionsLoaded` (the empty store at mount, the bootstrap fill)
  // only re-seeds the baseline; announcements start with the first change
  // after the fleet is known.
  //
  // The hub's notifications matrix (11.9) adds the other states: a session
  // that comes to need you, fails or finishes, and a routine run that fails,
  // reach the OS notification (when this desktop has them on) and the chime
  // as the Desktop and Sound columns and quiet hours say. Only while the
  // window is in the background: on screen, the app already shows it.
  //
  // What quiet hours keep off the Desktop column is held (review w11-12):
  // at the first look after they end, one notification says how many
  // still wait ("3 waiting since quiet hours"). One answered meanwhile is
  // not counted, and nothing is replayed one by one.
  //
  // Multi-hub Phase 2: an extra fleet's sessions notify the same way, by
  // the same table, named with their fleet. A fleet's first non-empty list
  // (`FleetRows.loaded`) is its baseline, as the primary's bootstrap fill is.
  // A duplicate fleet never notifies.
  import { onMount } from 'svelte';
  import { get } from 'svelte/store';
  import {
    sessions,
    sessionsLoaded,
    showFriendlyNames,
    type SessionRow,
    type StuckKind,
  } from './sessions';
  import { newlyStuck, stuckMessage, stuckSnapshot } from './attention';
  import {
    attentionIdleMinutes,
    blockCauses,
    causeTitle,
    closeOsNotification,
    coalesceByCause,
    newlyNotifiable,
    notificationAllowed,
    notifyOwnSnapshot,
    notifySnapshot,
    notifyStateOf,
    notifyStuckOs,
    notifyStuckToast,
    playChime,
    QuietHold,
    heldByQuietHours,
    quietSummary,
    showOsNotification,
    type NotifyState,
  } from './notify';
  import { fleetSettings } from './fleet_settings';
  import { attentionFacts, attentionFactsFrom } from './attention_facts';
  import { fleetFilter, filterShows, fleetRows, fleetRowWaitsOnMe, fleets, openFleetSession, PRIMARY } from './fleets';

  /** Open the Inbox on what rang: a fleet filter that hides that fleet is
   *  lifted first, or the click lands on a list without it (review w90-2). */
  function openInboxFor(fid: string | null) {
    const filter = get(fleetFilter);
    if (filter !== 'all' && (fid === null || !filterShows(filter, fid, get(fleets)))) fleetFilter.set('all');
    sidebarView.set('inbox');
  }
  import { hosts } from './hosts';
  import { accountUsage } from './account_usage_store';
  import { accountByUuid, accountLabel } from './accounts';
  import { failing } from './routines';
  import type { AttentionState } from './attention';
  import { push } from './toasts';
  import { selectSessionExplicitly } from './selection';
  import { sidebarView } from './work_view';
  import { waitsOnMeOf } from './access';
  import { settingsOpen } from './app_views';

  /** Open a session of this window's fleet from a toast or a notification:
   *  the live row, if it is still there (review w11-4, w11-12). */
  function openRow(id: number) {
    const row = get(sessions).find((r) => r.id === id);
    if (!row) return;
    // Settings covers the session pane: close it, so the click shows the row (w58-3).
    settingsOpen.set(false);
    selectSessionExplicitly(row);
  }

  /** What quiet hours held back from the Desktop column (review w11-12). */
  const quietHold = new QuietHold();

  /** A held notification: its name in the summary, and how many sessions it
   *  still stands for. */
  type Held = { name: string; waiting: () => number };

  /** Post `title` on the Desktop column, or hold it while quiet hours alone
   *  keep it back. */
  function desktop(state: NotifyState, title: string, body: string, tag: string, onclick?: () => void, held?: Held) {
    if (!get(notifyStuckOs)) return;
    const settings = get(fleetSettings);
    if (notificationAllowed('desktop', state, settings)) showOsNotification(title, body, tag, onclick);
    else if (held && heldByQuietHours('desktop', state, settings)) quietHold.hold(tag, held.name, held.waiting);
  }

  /** At the first look after quiet hours: one summary of what still waits. */
  function releaseQuiet() {
    const out = quietHold.release(get(fleetSettings));
    if (!out || out.count === 0) return;
    // As every other post (`desktop()`): not with OS notifications off (w04-5).
    if (!get(notifyStuckOs)) return;
    if (typeof document !== 'undefined' && document.hasFocus()) return;
    const { title, body } = quietSummary(out.count, out.names);
    showOsNotification(title, body, 'quiet-summary', () => openInboxFor(null));
  }

  /** Latest announcement for the live region (screen readers read changes). */
  let announcement = $state('');
  /** The polite region: a session that comes to need you, fails, finishes
   *  or is blocked, said while the window has focus too (w42-3). */
  let politeNews = $state('');
  /** `text`, changed from `was` when they read the same, so a repeated
   *  sentence is still a DOM change a screen reader speaks (w42-4). */
  function fresh(text: string, was: string): string {
    return text !== '' && text === was.replace(/\u00a0$/, '') && !was.endsWith('\u00a0') ? `${text}\u00a0` : text;
  }
  let prev: Map<number, StuckKind> | null = null;

  function announce(rows: SessionRow[]) {
    const friendly = get(showFriendlyNames);
    const messages = rows.map((r) => stuckMessage(r, friendly));
    announcement = fresh(messages.join('. '), announcement);
    if (get(notifyStuckToast)) {
      rows.forEach((r, i) =>
        push({
          kind: 'error',
          code: 'STUCK',
          message: messages[i],
          sticky: false,
          timeoutMs: 8000,
          action: { label: 'Open', run: () => openRow(r.id) },
        }),
      );
    }
    // A stuck session is Blocked in the hub's notifications matrix (11.9):
    // the desktop column and quiet hours decide the OS notification. Like
    // every other matrix post, only while the window is away (w58-2).
    const away = typeof document !== 'undefined' && !document.hasFocus();
    for (let i = 0; i < rows.length && away; i++) {
      const id = rows[i].id;
      desktop('blocked', 'Orbit Fleet: session stuck', messages[i], `stuck-${id}`, () => openRow(id), {
        name: friendly && rows[i].friendly_name ? rows[i].friendly_name! : rows[i].tmux_name,
        waiting: () => (prev?.has(id) ? 1 : 0),
      });
    }
    if (away && notificationAllowed('sound', 'blocked', get(fleetSettings))) playChime();
  }

  const TITLES: Record<NotifyState, string> = {
    needs_you: 'needs you',
    failed: 'failed',
    blocked: 'is blocked',
    done: 'is done',
    routine_failed: 'failed',
  };

  /** OS notification and chime for one matrix state, by the hub's columns.
   *  Returns whether it chimed, so a batch makes one sound. */
  function notifyMatrix(
    state: NotifyState,
    title: string,
    body: string,
    tag: string,
    mayChime: boolean,
    onclick?: () => void,
    held?: Held,
  ): boolean {
    if (typeof document !== 'undefined' && document.hasFocus()) return false;
    desktop(state, title, body, tag, onclick, held);
    return mayChime && notificationAllowed('sound', state, get(fleetSettings)) && playChime();
  }

  let prevStates: Map<number, AttentionState> | null = null;
  /** The same rows without the fleet's facts (review w11-3). */
  let prevOwn: Map<number, AttentionState> | null = null;
  /** The causes (a down host, a login at its limit) with a notification up. */
  let prevCauses = new Set<string>();
  /** How many rows each of those causes holds, for a held summary. */
  let causeCounts = new Map<string, number>();
  /** Whether usage had answered at the last look (review w11-2). */
  let hostsKnown = false;
  let usageKnown = false;

  function accountName(uuid: string): string {
    const a = get(accountByUuid).get(uuid);
    return a ? accountLabel(a) : uuid.slice(0, 8);
  }

  /** Take down the notifications of rows that left the state they were
   *  announced in (review w11-10): answered from the phone, say. */
  function withdraw(before: ReadonlyMap<number, AttentionState>, now: ReadonlyMap<number, AttentionState>, tagOf: (state: NotifyState, id: number) => string) {
    for (const [id, was] of before) {
      const state = notifyStateOf(was);
      if (state && notifyStateOf(now.get(id) ?? 'idle') !== state) closeOsNotification(tagOf(state, id));
    }
  }
  /** Failed routine runs already announced or known. */
  const seenRuns = new Set<number>();
  /** Runs this window may have posted an OS notification for. */
  const postedRuns = new Set<number>();
  /** Runs that failed before the app opened are in the Inbox, not news. */
  const openedAt = Math.floor(Date.now() / 1000);

  onMount(() => {
    // Review w08-3 (option a): a session shared with this person at Read
    // waits on its owner, so it never notifies here. Nor does a teammate's
    // row seen through team reach (review w11-1).
    const mine = (rows: SessionRow[]) => {
      const waits = get(waitsOnMeOf);
      return rows.filter((r) => waits(r));
    };
    const unsub = sessions.subscribe((all) => {
      const rows = mine(all);
      if (prev === null || !get(sessionsLoaded)) {
        prev = stuckSnapshot(rows);
        return;
      }
      const fresh = newlyStuck(prev, rows);
      const next = stuckSnapshot(rows);
      for (const id of prev.keys()) if (!next.has(id)) closeOsNotification(`stuck-${id}`);
      prev = next;
      if (fresh.length > 0) announce(fresh);
    });
    const unsubStates = sessions.subscribe((all) => {
      const rows = mine(all);
      const opts = { idleSecs: get(attentionIdleMinutes) * 60, now: Math.floor(Date.now() / 1000), facts: get(attentionFacts) };
      const before = prevStates;
      const beforeOwn = prevOwn;
      prevStates = notifySnapshot(rows, opts);
      prevOwn = notifyOwnSnapshot(rows, opts);
      // Review w11-2: the facts arrive after the rows, so a row that was
      // already blocked at launch looks newly blocked at the look where the
      // hosts (or usage) first answer. That look is the baseline for them.
      const hostsWas = hostsKnown;
      hostsKnown = get(hosts).length > 0;
      const usageWas = usageKnown;
      usageKnown = Object.keys(get(accountUsage)).length > 0;
      const causesNow = blockCauses(rows, opts);
      // The causes of the last look: one that still holds is not news when
      // another row joins it (review r5-06-3: sessions on a limited account
      // stop one by one, and each rang).
      const causesBefore = prevCauses;
      for (const key of causesBefore) if (!causesNow.has(key)) closeOsNotification(`blocked-${key}`);
      prevCauses = new Set(causesNow.keys());
      causeCounts = new Map([...causesNow].map(([k, g]) => [k, g.rows.length]));
      if (before === null || !get(sessionsLoaded)) return;
      withdraw(before, prevStates, (state, id) => `${state}-${id}`);
      const friendly = get(showFriendlyNames);
      let chimed = false;
      const spoken: string[] = [];
      const { single, causes } = coalesceByCause(newlyNotifiable(before, rows, opts, beforeOwn ?? undefined), rows, opts);
      for (const { row, state } of single) {
        const name = friendly && row.friendly_name ? row.friendly_name : row.tmux_name;
        const id = row.id;
        const waiting = () => (prevStates && notifyStateOf(prevStates.get(id) ?? 'idle') === state ? 1 : 0);
        spoken.push(`${name} ${TITLES[state]}`);
        chimed =
          notifyMatrix(state, `${name} ${TITLES[state]}`, row.host_alias, `${state}-${id}`, !chimed, () => openRow(id), {
            name,
            waiting,
          }) || chimed;
      }
      for (const { cause, rows: held } of causes) {
        if (causesBefore.has(cause.key)) continue;
        // Only the look at which a store first answered is its baseline. A
        // store that stays empty holds nothing back: a signed-out login is
        // a host fact and needs no usage reading (review r5-06-2).
        const hostsFirst = hostsKnown && !hostsWas;
        const usageFirst = usageKnown && !usageWas;
        // A signed-out login is a host fact too: the look at which usage
        // first answers (minutes after launch) must not swallow one that
        // happened meanwhile (review w02-6).
        if (cause.kind === 'account_limit' ? usageFirst : hostsFirst) continue;
        const names = held.map((r) => (friendly && r.friendly_name ? r.friendly_name : r.tmux_name));
        const body = names.length > 3 ? `${names.slice(0, 3).join(', ')} and ${names.length - 3} more` : names.join(', ');
        const title = causeTitle(cause, held.length, accountName);
        spoken.push(title);
        chimed =
          notifyMatrix('blocked', title, body, `blocked-${cause.key}`, !chimed, () => openInboxFor(PRIMARY), {
            name: title,
            waiting: () => causeCounts.get(cause.key) ?? 0,
          }) || chimed;
      }
      if (spoken.length > 0) politeNews = fresh(spoken.join('. '), politeNews);
    });
    const unsubRuns = failing.subscribe((list) => {
      let chimed = false;
      // A run that left `failing` (retried, fixed, dismissed): take its
      // notification down, as a stuck row's is (w58-4).
      const failingNow = new Set(list.map((f) => f.run.id));
      for (const id of postedRuns) {
        if (failingNow.has(id)) continue;
        postedRuns.delete(id);
        closeOsNotification(`routine-${id}`);
      }
      for (const f of list) {
        if (seenRuns.has(f.run.id)) continue;
        seenRuns.add(f.run.id);
        // A teammate's routine: the Inbox and the badge leave it out, as
        // this person has no Fix or Retry for it (review w11-7).
        if (!f.may_change) continue;
        if ((f.run.finished_at ?? f.run.started_at) < openedAt) continue;
        const title = `Routine ${f.routine.name} failed`;
        // A failed routine is listed in the Inbox, with its Fix and Retry.
        const runId = f.run.id;
        postedRuns.add(runId);
        chimed =
          notifyMatrix('routine_failed', title, f.run.reason ?? '', `routine-${runId}`, !chimed, () => sidebarView.set('inbox'), {
            name: `Routine ${f.routine.name}`,
            waiting: () => (get(failing).some((x) => x.run.id === runId) ? 1 : 0),
          }) || chimed;
      }
    });
    const fleetPrev = new Map<string, Map<number, AttentionState>>();
    const fleetOwnPrev = new Map<string, Map<number, AttentionState>>();
    const fleetStuckPrev = new Map<string, Map<number, StuckKind>>();
    const fleetCauses = new Map<string, Set<string>>();
    const unsubFleets = fleetRows.subscribe((all) => {
      const now = Math.floor(Date.now() / 1000);
      const idleSecs = get(attentionIdleMinutes) * 60;
      const friendly = get(showFriendlyNames);
      let chimed = false;
      const known = get(fleets);
      const watched = new Set<string>();
      for (const [fid, rows] of all) {
        // A duplicate is another fleet's hub twice: its rows notify there
        // (review w01-3). A fleet not yet listed has no baseline: rows an
        // event brought first would make every listed row look new (w01-13).
        if (known.find((f) => f.id === fid)?.duplicate_of || !rows.loaded) continue;
        watched.add(fid);
        // Only the rows that wait on this person there (review w11-1).
        const list = [...rows.sessions.values()].filter((s) => fleetRowWaitsOnMe(rows, s));
        const opts = { idleSecs, now, facts: attentionFactsFrom([...rows.hosts.values()], {}, now) };
        const before = fleetPrev.get(fid);
        const beforeOwn = fleetOwnPrev.get(fid);
        const beforeStuck = fleetStuckPrev.get(fid);
        const states = notifySnapshot(list, opts);
        const stuck = stuckSnapshot(list);
        fleetPrev.set(fid, states);
        fleetOwnPrev.set(fid, notifyOwnSnapshot(list, opts));
        fleetStuckPrev.set(fid, stuck);
        const causesNow = blockCauses(list, opts);
        const up = fleetCauses.get(fid) ?? new Set<string>();
        for (const key of up) if (!causesNow.has(key)) closeOsNotification(`blocked-${fid}-${key}`);
        fleetCauses.set(fid, new Set(causesNow.keys()));
        if (beforeStuck) for (const id of beforeStuck.keys()) if (!stuck.has(id)) closeOsNotification(`stuck-${fid}-${id}`);
        if (!before || before.size === 0) continue;
        withdraw(before, states, (state, id) => `${state}-${fid}-${id}`);
        const label = known.find((f) => f.id === fid)?.label ?? fid;
        const { single, causes } = coalesceByCause(newlyNotifiable(before, list, opts, beforeOwn), list, opts);
        for (const { cause, rows: held } of causes) {
          if (up.has(cause.key)) continue;
          const title = causeTitle(cause, held.length, accountName);
          chimed =
            notifyMatrix('blocked', title, label, `blocked-${fid}-${cause.key}`, !chimed, () => openInboxFor(fid), {
              name: `${title} (${label})`,
              waiting: () => (fleetCauses.get(fid)?.has(cause.key) ? held.length : 0),
            }) || chimed;
        }
        for (const { row, state } of single) {
          const name = friendly && row.friendly_name ? row.friendly_name : row.tmux_name;
          const id = row.id;
          // Review w17-6: a click opens the fleet's session, as the primary's does.
          chimed =
            notifyMatrix(state, `${name} ${TITLES[state]}`, `${label} · ${row.host_alias}`, `${state}-${fid}-${id}`, !chimed, () =>
              openFleetSession(fid, id), {
              name,
              waiting: () => (notifyStateOf(fleetPrev.get(fid)?.get(id) ?? 'idle') === state ? 1 : 0),
            }) || chimed;
        }
        if (beforeStuck) {
          for (const row of newlyStuck(beforeStuck, list)) {
            const name = friendly && row.friendly_name ? row.friendly_name : row.tmux_name;
            const id = row.id;
            chimed =
              notifyMatrix('blocked', `${name} ${TITLES.blocked}`, `${label} · ${stuckMessage(row, friendly)}`, `stuck-${fid}-${id}`, !chimed, () =>
                openFleetSession(fid, id), {
                name,
                waiting: () => (fleetStuckPrev.get(fid)?.has(id) ? 1 : 0),
              }) || chimed;
          }
        }
      }
      // A fleet that is gone (or not watched now) forgets its baseline, and
      // takes its notifications down: nothing would withdraw them later, and
      // a click would open whatever session has that id on the next hub to
      // take the slot (review w90-5).
      for (const fid of [...fleetPrev.keys()]) {
        if (!watched.has(fid)) {
          withdraw(fleetPrev.get(fid)!, new Map(), (st, id) => `${st}-${fid}-${id}`);
          for (const id of fleetStuckPrev.get(fid)?.keys() ?? []) closeOsNotification(`stuck-${fid}-${id}`);
          for (const key of fleetCauses.get(fid) ?? []) closeOsNotification(`blocked-${fid}-${key}`);
          fleetPrev.delete(fid);
          fleetOwnPrev.delete(fid);
          fleetStuckPrev.delete(fid);
          fleetCauses.delete(fid);
        }
      }
    });
    // Quiet hours end on the clock, not on a row event.
    const quietTimer = setInterval(releaseQuiet, 30_000);
    return () => {
      clearInterval(quietTimer);
      unsub();
      unsubStates();
      unsubRuns();
      unsubFleets();
    };
  });
</script>

<!-- Assertive: a stuck session is the one thing the operator must not miss.
     Visually hidden; the sidebar chip + toast carry the visual signal. -->
<div class="sr-only" role="alert" aria-live="assertive" data-testid="stuck-announcer">{announcement}</div>
<div class="sr-only" role="status" aria-live="polite" data-testid="attention-announcer">{politeNews}</div>

<style>
  .sr-only {
    position: absolute;
    width: 1px;
    height: 1px;
    padding: 0;
    margin: -1px;
    overflow: hidden;
    clip: rect(0, 0, 0, 0);
    white-space: nowrap;
    border: 0;
  }
</style>

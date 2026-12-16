<script module lang="ts">
  // Per-instance suffix for the find highlight names, so two panels never
  // paint into (or clear) each other's highlights.
  let panelSeq = 0;
</script>

<script lang="ts">
  // Conversation tab: transcript view backed by `session_conversation`
  // (spec §6). Reuses the Files-overlay mechanism at the call site, so a
  // tmux session's PTY stays mounted underneath while this is shown.
  //
  // A tmux-backed session also gets a composer at the bottom: the prompt
  // goes through the same `send_prompt` as the Send-prompt dialog (tmux
  // send-keys into the REPL), so anything typed here is what the terminal
  // would have received. bg / external rows have no REPL to type into, so
  // they stay read-only.
  import { chipLabel, chipTitle, promptParts, type PromptChip } from './prompt_parts';
  import { errorText } from './error_copy';
  import { conversationFindRequest } from './search_api';
  import { untrack, tick, setContext, onDestroy, type Snippet } from 'svelte';
  import { requestOpenPath, OPEN_PATH_CONTEXT, type OpenPathFn } from './app_views';
  import { sendPrompt, hasNoPane, sessions, sessionAgent, restartSession, type SessionRow } from './sessions';
  import AnswerPrompt from './AnswerPrompt.svelte';
  import PlanReady from './PlanReady.svelte';
  import { planSaid } from './plan_first';
  import { canStop, cancelInto, drop, due, heldPreview, hold, parkHeld, unparkHeld, STOP_KEY, type HeldLine } from './composer_hold';
  import FormCard from './forms/FormCard.svelte';
  import ChatWizards from './forms/ChatWizards.svelte';
  import { answerFingerprint, pendingInputFor } from './pending_input';
  import { hintAnchor } from './hints';
  import { composerPresets, presetSendsNow, type ComposerPreset } from './composer_presets';
  import { chipsThatFit } from './composer_chips';
  import { offeredSuggestion } from './prompt_suggestion';
  import { contextLevel } from './attention';
  import { shortAge } from './session_status';
  import { onTimelineEvent, onConversationsChanged } from './live_events';
  import type { SessionEvent } from './timeline';
  import ConversationHeader from './ConversationHeader.svelte';
  import SessionDevices from './SessionDevices.svelte';
  import ToolLine from './ToolLine.svelte';
  import SubagentBlock from './SubagentBlock.svelte';
  import CopyButton from './CopyButton.svelte';
  import ReplyActions from './ReplyActions.svelte';
  import ForkSheet from './ForkSheet.svelte';
  import SendLaterSheet from './SendLaterSheet.svelte';
  import ScheduledPrompts from './ScheduledPrompts.svelte';
  import ContextHelp from './ContextHelp.svelte';
  import PromptTune from './PromptTune.svelte';
  import { tuneComposerPrompt } from './prompt_tune';
  import { askComposerHelp, commandLine, helpModel } from './context_help';
  import { fleetSettings, SETTING_KEYS, hubGated } from './fleet_settings';
  import Icon from './kit/Icon.svelte';
  import { suggestedForkName } from './reply_actions';
  import {
    findMatches,
    turnIndex,
    rowIdentities,
    rowKey,
    rememberScroll,
    recallScroll,
    forgetScroll,
    anchorAt,
    resolveScroll,
    nearestTurn,
    turnKeyNear,
    adjacentTurn,
  } from './conversation_nav';
  import { detectMac, isEditable } from './terminal_keys';
  import { matchShortcut } from './shortcuts';
  import {
    sessionConversation,
    listConversations,
    switcherEntries,
    buildThread,
    mergeEvents,
    lastEventLabel,
    formatTokens,
    SOURCE_LABELS,
    sameConversation,
    reuseTurns,
    isPinned,
    emptyStateText,
    agentLabel,
    emptyStateHint,
    relativeTime,
    groupItems,
    toolGroupParts,
    notificationTone,
    notificationMark,
    notificationLabel,
    transcriptBackground,
    fleetBackground,
    isLongPrompt,
    PROMPT_CLAMP_LINES,
    turnDuration,
    composerStatus,
    carriedCount,
    lastCarriedAt,
    matchSlashCommands,
    completeSlashCommand,
    newDividerAnchor,
    turnAnchor,
    agentModelProfile,
    slashCommandsFor,
    presetForAgent,
    pickerCommand,
    modelShortLabel,
    sessionActivity,
    splitMarker,
    promptWho,
    indicatorFor,
    doingNow,
    hasPendingCall,
    formatDuration,
    composerDrafts,
    composerTrays,
    rememberTray,
    onTrayTaken,
    composerInsert,
    rememberDraft,
    newItemCount,
    promptHistory,
    CONV_TURNS_STEP,
    CONV_MAX_TURNS,
    PROBE_TTL_MS,
    isQuietStatus,
    daySeparator,
    shouldFetchTranscript,
    CONVERSATION_POLL_MS,
    ACTIVITY_POLL_MS,
    IDLE_PROBE_MS,
    type Conversation,
    type ConversationSummary,
    type SlashCommand,
    type ActivityProbe,
    type BackgroundEntry,
    type ConvGroup,
  } from './conversation';
  import { highlightNames, highlightCss, paintHighlights, clearHighlights } from './conversation_highlight';
  import { invokeCmd } from './result';
  import { addFiles, pastedName, fmtBytes, clearSent, expireTray, type Attachment, type PickedFile } from './attachments';
  import { getCurrentWebview } from '@tauri-apps/api/webview';
  import { pointInRect, dropPoint } from './geometry';
  import Markdown from './MarkdownView.svelte';
  import RichText from './RichText.svelte';
  import { workResult, type TaskResultView } from './task_result';
  import { showTaskInWorkView } from './work_view';
  import BackgroundDetail from './BackgroundDetail.svelte';
  import Loader from './Loader.svelte';
  import Skeleton from './states/Skeleton.svelte';
  import type { LoaderName } from './loader-kit.generated';
  import PulseSteps from './PulseSteps.svelte';
  import { startingSessions } from './session_starting';
  import { sessionPulse, thinkingLabel } from './session_loaders';
  import { selectSessionExplicitly } from './selection';
  import { tasks } from './tasks';
  import { outbox, isHeld, receipt, outboxBody } from './outbox';
  import { hubStatus, hubActionBlocked } from './hub';
  import { hubConnection } from './hub_connection';
  import { sessionBlocked } from './share';
  import { accessOf, myGrantInfo, pairedLocalRefusal } from './access';
  import { orgs as orgList } from './orgs';
  import { isSharedAccess } from './session_scope';
  import { readOnlyAnswerLine, sharerName } from './shared_view';
  import { inboxQueue, nextInInbox } from './inbox';
  import { push as pushToast } from './toasts';
  import ConfirmDialog from './ConfirmDialog.svelte';
  import { projectSkills } from './project_skills';
  import { completeTaskLink, matchTaskLinks, taskLinkQuery, type TaskLink } from './control_task_link';
  import { overflowMark } from './overflow_mark';
  import AutoContinueBar from './AutoContinueBar.svelte';
  import OrbitMark from './kit/OrbitMark.svelte';
  import { hosts as hostRows } from './hosts';
  import { refIndex, refSegments, type ChatRef } from './chat_refs';
  import { fleetLine, parseFleetPrompt } from './fleet_events';
  import {
    fleetAddress,
    fleetBlocked,
    fleetRestartSession,
    fleetRows,
    fleets,
    fleetSessionAt,
    openFleetSession,
    sessionKey,
  } from './fleets';

  let {
    session,
    visible,
    onOpenTerminal,
    // Find is Cmd+F on macOS (Ctrl+F moves the caret there), Ctrl+F elsewhere.
    isMac = detectMac(typeof navigator === 'undefined' ? undefined : navigator),
    // Opt-out for a host that renders its own prompt UI over this same
    // session. Two composers sending independently into one tmux REPL is the
    // interleaved-paste failure this flag exists to prevent — a host that
    // sets this false owns being the only sender, and owns everything that
    // goes with that (see `promptPrefix`).
    showComposer = true,
    // Text prepended to every prompt this composer sends (AgentPanel's
    // context chip). A prefix is a reason to feed THIS composer, not to
    // build a second one: the outbox bubble, `optimistic` and the immediate
    // refetch all follow from `send()` and nothing else, so a host that sends around
    // it gets a sheet that shows nothing until the next quiet tick — 15 s
    // later — with no indicator in between. A slash command is exempt: the
    // REPL reads the line exactly as typed.
    promptPrefix = null,
    // Refuse a prompt while the session is working or stuck, instead of
    // letting it queue behind the running turn. OFF by default, which is the
    // Conversation tab's long-standing behaviour: typing ahead of a turn is
    // a deliberate workflow there, and the note under the box ("queued until
    // the current turn ends") is the honest description of it.
    //
    // The agent sheet asks for it (`AgentPanel.svelte`), because that is what
    // its own composer did before it was deleted: the sheet is a one-shot
    // "ask the agent" surface, not a queue, and two prompts pasted into one
    // REPL mid-turn arrive as one mangled line. Restoring the gate there is
    // the conservative move; extending it to the tab would be a new
    // restriction nobody asked for, so the scope is an explicit prop rather
    // than a rule this component invents for both surfaces.
    //
    // A bare key press is never held by THIS gate — see `sendText`. Access
    // is a different question and bars it with everything else.
    blockWhileBusy = false,
    // Rendered directly above the composer, inside the panel's own layout
    // (AgentPanel's removable context chip). Only shown when there IS a
    // composer to sit above.
    composerAbove,
    composerTools,
    // The working indicator in another voice (redesign step
    // 9.13): Control's chat reads the running turn itself and answers the
    // loader and the line to show instead of the Atom's "Thinking · …".
    thinkingAs,
    // Gap plan G3.9: a host that runs some slash commands itself (Control's
    // /task, /done, /assign, /start — `control_slash.ts`). Asked before a
    // command goes into the outbox; `true` means it took the line, which
    // then leaves the box and never reaches the REPL.
    runCommand,
    // The line under the box and the box's placeholder, in a host's words
    // (Control: "# task · @ host · / command").
    composerHint = '↵ send · ⇧↵ newline · ↑ history',
    placeholder = 'Send a prompt…',
    // Gap plan G7.8: "# link a task". A host that hands its tasks here
    // (Control) gets a menu on `#` that puts a task's key in the box
    // (`control_task_link.ts`). Read once, the first time `#` is typed.
    linkTasks,
    // Gap plan G7.8: a line naming the day ("Today", "Yesterday",
    // "Thu 8 Oct") above the first row of each day (Control's chat).
    daySeparators = false,
    // Control's chat: send a `choices` card's recommended option when
    // nobody answers in time (`auto_continue.ts`).
    autoContinue = false,
    // Thread room (2026-10-14): Control's chat draws the same turns as a
    // chat (the person's bubbles on the right, the agent's prose beside the
    // Orbit mark, each run of tool calls folded to "Worked on N things"),
    // centred in a 720 px column. The data, the sending and every action
    // are this one panel's, whichever look it wears.
    look = 'transcript',
    // A `#TASK` / `@host` / `@session` the person wrote, drawn as a chip in
    // the chat look; the host opens it (Control: the right panel).
    onOpenRef,
    // Review w13-2: an answered card moves the Session view on to the next
    // inbox session (`afterAnswer`). A host that is not the Session view
    // (Control's chat, a thread room's or a mission's Session tab) passes
    // false: jumping there would throw the person out of Control.
    advanceOnAnswer = true,
  }: {
    session: SessionRow;
    visible: boolean;
    onOpenTerminal?: () => void;
    isMac?: boolean;
    showComposer?: boolean;
    promptPrefix?: string | null;
    blockWhileBusy?: boolean;
    composerAbove?: Snippet;
    /** Extra chips that join the quick-prompt row (Control's operator
     *  commands), so one row of chips sits above the box, not two. */
    composerTools?: Snippet;
    thinkingAs?: (conv: Conversation | null) => { loader: LoaderName; label: string } | null;
    runCommand?: (text: string) => boolean;
    composerHint?: string;
    placeholder?: string;
    linkTasks?: () => Promise<TaskLink[]>;
    daySeparators?: boolean;
    autoContinue?: boolean;
    look?: 'transcript' | 'chat';
    onOpenRef?: (ref: ChatRef) => void;
    advanceOnAnswer?: boolean;
  } = $props();

  const chatLook = $derived(look === 'chat');
  // One id space (multi-hub Phase 3): an extra fleet's session carries its
  // fleet, and every call this panel makes goes to that fleet's hub. What
  // the panel keeps per session (draft, outbox, scroll, in-flight reads) is
  // keyed by `sKey`, which never collides with the primary's own ids. Parts
  // that cannot reach another hub yet (attachments, fork and rewind, send
  // later, writing help, forms, devices, task results) stay off for it.
  const sFleet = $derived(session.fleet);
  const away = $derived(sFleet !== undefined);
  const sKey = $derived(sessionKey(session));
  /** Why nothing can be written to this extra fleet's session now (its link). */
  const awayBlocked = $derived(away ? $fleetBlocked(sFleet) : null);
  const AWAY_ONLY = 'Not available for another fleet’s session yet';
  /** What a reference in a sent message may name: only read in the chat
   *  look, and only when a host opens them. */
  // A row flush anywhere in the fleet hands `$sessions` a new array; only a
  // change to what a reference reads (ids, names, host aliases) rebuilds the
  // index, so every prompt bubble does not re-segment on each flush (w63-3).
  const refSig = $derived(
    chatLook && onOpenRef
      ? $sessions.map((s) => `${s.id}\u0001${s.tmux_name}\u0001${s.friendly_name ?? ''}`).join('\u0002') +
          '\u0003' +
          $hostRows.map((h) => h.alias).join('\u0002')
      : '',
  );
  const refs = $derived.by(() => {
    if (!refSig) return null;
    return untrack(() => refIndex($sessions, $hostRows.map((h) => h.alias)));
  });
  const liveIdSig = $derived(onOpenRef ? $sessions.map((s) => s.id).join(',') : '');
  const liveIds = $derived(new Set(liveIdSig ? liveIdSig.split(',').map(Number) : []));
  const workedOn = (n: number) => `Worked on ${n} ${n === 1 ? 'thing' : 'things'}`;

  // Raw: replaced whole on each read and never mutated, so a deep proxy only
  // costs every read of a turn a trap (review r16 D3).
  let conv = $state.raw<Conversation | null>(null);
  // The conversation `conv` was read from (the id the fetch named). Tool
  // details are read from it, not from the row's id at click time: the row
  // can move on (/clear, /resume) before a reload replaces the view.
  let convCid = $state<string | null>(null);
  let errorCode = $state<string | null>(null);
  let errorMsg = $state<string | null>(null);
  let loading = $state(false);
  let scroller: HTMLDivElement | undefined = $state();
  let nowMs = $state(Date.now());
  // Turns whose long prompt the user expanded, keyed by the turn's identity
  // (its timestamp, else its index) so a window that grows or slides does
  // not move the expansion to a different turn.
  let expanded = $state<Set<string>>(new Set());
  const turnKey = (turn: { at: string | null }, i: number) => turn.at ?? `#${i}`;
  // False once the user scrolls away from the bottom; drives "↓ Latest".
  let atBottom = $state(true);
  // Items that landed while the user was scrolled up; shown on the button.
  let unseen = $state(0);
  // True between `resetView()` and the first load that lands on the fresh
  // view. The scroller still holds the OUTGOING conversation's geometry at
  // that point (the reset has not flushed), so measuring it would report
  // "scrolled up" and count the whole incoming transcript as unseen. A view
  // that has just been reset is pinned by definition.
  let justReset = $state(true);
  // Turn window asked of the backend; undefined = its default. "Load older"
  // grows it; polls keep using it so loaded history does not vanish.
  let turnsWanted = $state<number | undefined>(undefined);
  let loadingOlder = $state(false);
  // Composer state. What was sent lives in the outbox (`outbox.ts`): each
  // message is a bubble with its own receipt until a read of the transcript
  // carries it. It is module-level, so a send survives a session switch.
  let draft = $state('');
  // The session the current `draft` was loaded for. The remember effect keys
  // on this, not on the prop, so a session switch can never write the old
  // text into the new session's slot whatever order the effects run in.
  let draftFor = $state<number | null>(null); // a `sKey`
  /** The composer's attachment tray (see "Attachments" below). */
  let attachments = $state<Attachment[]>([]);
  // Only a bare key press (the press_enter chip) is sent directly; its
  // failure is the one the line above the chips reports.
  let sending = $state(false);
  let sendError = $state<string | null>(null);
  const outboxStore = outbox.store;
  const outgoing = $derived($outboxStore.msgs[sKey] ?? []);
  const lastSent = $derived($outboxStore.lastSent[sKey] ?? null);
  let box: HTMLTextAreaElement | undefined = $state();
  // The chip row holds one line; whatever does not fit collapses behind
  // "More". Measured, not computed, since it depends on layout.
  let chipsExpanded = $state(false);
  // Slash-command menu: highlighted row, and the draft the user dismissed
  // the menu for (Escape) so it stays hidden until the text changes.
  let slashIndex = $state(0);
  let slashDismissedFor = $state<string | null>(null);
  // Prompt recall: ArrowUp in an empty box walks earlier prompts newest
  // first, ArrowDown walks back and past the newest empties the box again.
  // Editing, a chip or a slash completion ends the walk. Inside a recalled
  // multi-line prompt the arrows move the caret unless it sits on the first
  // (ArrowUp) or last (ArrowDown) line, shell style.
  let histIndex = $state<number | null>(null);
  // Live indicator. `probe` is the latest on-demand pane read, laid over the
  // row's (tick-fresh) status while it is newer than the row; it is dropped
  // as soon as a row event carries a newer state. `lastSent` marks our own
  // send: until the row's turn counter moves past it, or a probe reports the
  // session idle, the session is treated as working.
  let probe = $state<ActivityProbe | null>(null);
  // A probe outranks the row only while fresh: once the loop stops (the
  // indicator went away) a stale reading must not shadow a row that keeps
  // saying "working"; after the TTL the row wins again and, if it still
  // says so, the loop restarts and takes a new reading.
  let probeFresh = $state(false);
  // Set once the hub has told us it does not serve `session_activity` at all
  // (see `PROBE_UNSUPPORTED_CODES`). It stops the poll loop and replaces the
  // live detail with one quiet line, rather than leaving the user with the
  // silent "no live indicator" state the feature was meant to remove while a
  // failing round-trip goes out every 2 s. Cleared on a session change, so
  // an upgraded hub is re-discovered without restarting the app.
  let probeUnsupported = $state(false);
  let probeTimer: ReturnType<typeof setTimeout> | undefined;
  // When the last probe went out (0 = none for this conversation yet).
  let lastProbeAt = 0;
  function setProbe(next: ActivityProbe | null) {
    probe = next;
    clearTimeout(probeTimer);
    probeFresh = next !== null;
    if (next !== null) probeTimer = setTimeout(() => (probeFresh = false), PROBE_TTL_MS);
  }
  // The `lastSent` stamp a quiet probe has been seen after, and the one a
  // reset put behind us: either ends that send's optimistic window.
  let idleSeenStamp = $state<number | null>(null);
  let optimisticDismissed = $state<number | null>(null);
  let lastFetchAt = 0;
  let lastFetchTurnSeq = $state<number | null>(null);
  let seq = 0;
  // Fetches still pending, per session id. A poll tick never starts a read
  // while one is in flight for the same session (a remote read can take up
  // to its 30 s wall clock); a manual Retry or a session switch still does.
  const inFlight = new Map<number, number>();
  // Keyed on the id, not the row object: a store patch hands a new object
  // for the same session, which must neither reset nor refetch.
  const sessionId = $derived(sKey);

  // Conversations this session has run (header switcher), newest first.
  let conversations = $state<ConversationSummary[]>([]);
  // claude_session_id of an earlier conversation being read; null = current.
  let viewing = $state<string | null>(null);
  // A newer conversation started while an earlier one is being viewed.
  let newerAvailable = $state(false);
  // Shown after the session followed a /clear or /resume on its own. The
  // label is derived from the list, so a list that lands after the notice
  // (or is refreshed by a session:conversations push) still names it.
  let switchNotice = $state<{ cid: string } | null>(null);
  // Timeline events pushed live for the conversation on screen; merged with
  // the ones the last read carried. Reset together with `conv`.
  let pushed = $state<SessionEvent[]>([]);
  let listSeq = 0;

  // The background entry whose detail replaces the thread; null = the thread.
  // Keyed by BackgroundEntry.key, not by index: the list re-derives on every
  // poll and a running entry moves as it finishes.
  let background = $state<string | null>(null);
  let backgroundOpen = $state(false);

  // Two groups, each sorted running-first on its own. Sorting across them
  // would interleave exactly what the headings exist to keep apart.
  const bgTranscript = $derived(conv ? transcriptBackground(conv.turns) : []);
  const bgFleet = $derived(away ? [] : fleetBackground($sessions, $tasks, session.id));
  const bgGroups = $derived(
    [
      { title: 'In this conversation', entries: bgTranscript },
      { title: 'Fleet children', entries: bgFleet },
    ].filter((g) => g.entries.length > 0),
  );
  // The flat list behind the count on the button and every key lookup.
  const bgEntries = $derived([...bgTranscript, ...bgFleet]);
  const bgEntry = $derived(bgEntries.find((e) => e.key === background) ?? null);

  // Paths in reply text open in the Files tab (MarkdownInline reads this).
  // An extra fleet's worktree is not this window's Files tab: no link there.
  setContext<OpenPathFn>(OPEN_PATH_CONTEXT, (path, line) => {
    if (!away) requestOpenPath(sessionId, path, line);
  });

  async function load(opts: { poll?: boolean; older?: boolean } = {}) {
    const id = sKey;
    const hubId = session.id;
    const from = sFleet;
    if (!session.claude_session_id) return;
    if (opts.poll && (inFlight.get(id) ?? 0) > 0) return;
    // Name the conversation explicitly (the current one too): the backend's
    // row may already have moved on to a newer id this row has not seen yet.
    const cid = viewing ?? session.claude_session_id;
    const mine = ++seq;
    loading = conv === null;
    const fetchedTurnSeq = session.turn_seq;
    const fetchedQuiet = isQuietStatus(session.claude_status);
    inFlight.set(id, (inFlight.get(id) ?? 0) + 1);
    let r: Awaited<ReturnType<typeof sessionConversation>>;
    try {
      r = await (from ? sessionConversation(hubId, turnsWanted, cid, from) : sessionConversation(hubId, turnsWanted, cid));
    } finally {
      const left = (inFlight.get(id) ?? 1) - 1;
      if (left > 0) inFlight.set(id, left);
      else inFlight.delete(id);
    }
    // Drop a stale response: either a newer fetch has started, or the
    // session prop moved on while this one was in flight (or went: the panel
    // is torn down when the selection empties, its prop reading null).
    if (mine !== seq || !session || sessionKey(session) !== id) return;
    loading = false;
    if (r.ok) {
      // Stamped on success only: a failed read on a quiet session is retried
      // at the normal cadence, not after the quiet one.
      lastFetchAt = Date.now();
      lastFetchTurnSeq = fetchedTurnSeq;
      const wasReset = justReset;
      justReset = false;
      errorCode = null;
      errorMsg = null;
      convCid = cid;
      // Messages this read carries are shown by the thread from now on. Run
      // on every read, changed or not: the quiet/turn rule can drop one on a
      // read whose content did not move.
      if (viewing === null) outbox.settle(id, r.value, { quiet: fetchedQuiet, turnSeq: fetchedTurnSeq });
      if (!sameConversation(conv, r.value)) {
        // Measured now, not before the read (review r4 w10-8): the reader may
        // have scrolled while it was in flight, and the DOM has not changed yet.
        const pinned = wasReset || !scroller ? true : isPinned(scroller.scrollTop, scroller.clientHeight, scroller.scrollHeight);
        // Older turns prepended by Load older are history, not news.
        if (!pinned && !opts.older) unseen += newItemCount(conv, r.value);
        conv = reuseTurns(conv, r.value);
        // Pushed events the read now carries are the backend's to keep (or
        // age out); holding copies would grow `pushed` without bound.
        const carried = new Set((conv.events ?? []).map((e) => e.id));
        if (pushed.some((e) => carried.has(e.id))) pushed = pushed.filter((e) => !carried.has(e.id));
        if (pinned) {
          await tick();
          scrollToBottom();
        }
      }
    } else {
      errorCode = r.error.code;
      errorMsg = errorText(r.error);
    }
  }

  async function loadConversations() {
    const id = sKey;
    const mine = ++listSeq;
    const r = await (sFleet ? listConversations(session.id, undefined, sFleet) : listConversations(session.id));
    if (mine !== listSeq || !session || sessionKey(session) !== id) return;
    // A failed (or malformed) read keeps the list we had.
    if (r.ok && Array.isArray(r.value)) conversations = r.value;
  }

  /** Drop the conversation on screen: content, live events, errors,
   *  expansions, scroll state and the turn window; a fetch in flight is
   *  made stale. Also the natural place to drop an open background detail —
   *  this runs on every path that changes what the panel shows (a session
   *  switch via resetThread, an automatic /clear or /resume follow via
   *  resetThread, and the header switcher's `select`). */
  function resetView() {
    seq++;
    conv = null;
    convCid = null;
    pushed = [];
    errorCode = null;
    errorMsg = null;
    expanded = new Set();
    atBottom = true;
    unseen = 0;
    justReset = true;
    turnsWanted = undefined;
    loadingOlder = false;
    turnsOpen = false;
    background = null;
    backgroundOpen = false;
    findOpen = false;
    findQuery = '';
    findIndex = 0;
    clearHighlights(hlNames);
  }

  /** resetView plus the send and probe state of the current conversation;
   *  the draft is the caller's business. */
  function resetThread() {
    resetView();
    setProbe(null);
    probeSeq++;
    lastProbeAt = 0;
    // Whether the hub serves `session_activity` is a fact about the hub, not
    // about the session — but re-learning it costs exactly one call per
    // session switch, and it is what lets an upgraded hub start answering
    // again without an app restart.
    probeUnsupported = false;
    optimisticDismissed = lastSent?.stamp ?? null;
  }

  // Reset + immediate fetch on session change. Nothing is snapshotted here:
  // the position is remembered as the user scrolls (`rememberHere`), so an
  // unmount — which this effect never sees — is remembered too.
  $effect(() => {
    void sessionId;
    untrack(() => {
      // The outgoing conversation is still on screen and still scrolled
      // where the reader left it: measure it now, before the reset wipes it.
      flushScroll();
      resetThread();
      viewing = null;
      newerAvailable = false;
      switchNotice = null;
      conversations = [];
      draft = composerDrafts.get(sKey) ?? '';
      draftFor = sKey;
      // What the person had seen before this visit (redesign 5.9): read
      // once, before this visit's own stamp moves `last_viewed_at`.
      seenAt = session.last_viewed_at ?? null;
      // A confirm opened for the session before this one would act on this
      // one: its handler reads `session` at click time (review w31-1).
      relaunchPick = null;
      forkOpen = false;
      dividerAnchor = null;
      dividerSet = false;
      projectCmds = [];
      histIndex = null;
      sendError = null;
      // The tray belongs to the session it was filled for. This panel is ONE
      // instance for every session (App.svelte does not `{#key}` it), and the
      // Rust allow-list authorises a path, not a path plus a destination — a
      // picked path stays valid for four hours. So a tile left here would
      // stage the old session's file into the NEW session's worktree, on the
      // new host, and name it in the new prompt. Nothing downstream can
      // catch that; it has to be dropped here. It is not lost, though: it
      // waits under its own session (`composerTrays`, review w13-6) and
      // comes back with the draft when that session is shown again.
      // A tray kept past the allow-list's four hours comes back marked
      // "attach it again" rather than failing the whole send (w13-6).
      attachments = expireTray(composerTrays.get(sKey) ?? [], Date.now());
      attachErrors = [];
      // The tuner and the help panel answer about the session they were
      // opened on: left open, "Use this" would put the old session's
      // rewrite into this session's draft.
      tuneOpen = false;
      helpOpen = false;
      // Restore where the returning session was left, once its fetch lands —
      // a snapshot only exists when it was scrolled away from the bottom
      // (`rememberScroll` drops an at-bottom one), so recalling one always
      // means "come back here", not "come back to the bottom".
      const id = sessionId;
      void load().then(() => {
        if (sessionId !== id) return;
        const snap = recallScroll(id);
        if (!snap) return;
        void tick().then(() => {
          // `turnAt` names the turn itself; the key it wears in THIS window
          // is whatever the freshly built index says. No match (the turn
          // fell out of the window, or the row is simply not rendered) →
          // leave the pinned-to-bottom state alone rather than showing
          // "↓ Latest" over a view that is, in fact, already at the bottom.
          const key = resolveScroll(turnEntries, snap);
          if (key !== null && scrollToRow(key)) {
            atBottom = false;
            // The count belongs to the load that just filled this view, not
            // to the reader: nothing here has gone unseen.
            unseen = 0;
            currentTurnPos = nearestTurn(turnEntries, key);
          }
        });
      });
      void loadConversations();
    });
  });

  // Follow /clear and /resume: the row's claude_session_id moves while the
  // session id stays. The first id seen for a session (mount, session switch,
  // or an id appearing where there was none) is not a switch.
  const claudeId = $derived(session.claude_session_id);
  let seenClaude: { sid: number; cid: string | null } | null = null;
  $effect(() => {
    const cid = claudeId;
    const sid = sessionId;
    untrack(() => {
      const prev = seenClaude;
      seenClaude = { sid, cid };
      if (prev === null || prev.sid !== sid || prev.cid === cid || cid === null) return;
      if (viewing !== null) {
        newerAvailable = true;
        return;
      }
      // A followed /clear or /resume replaces the transcript wholesale: a
      // position inside the old one would restore into unrelated content.
      forgetScroll(sid);
      resetThread();
      void load();
      void loadConversations();
      if (prev.cid !== null) switchNotice = { cid };
    });
  });

  /** Header switcher / notice / banner: read an earlier conversation
   *  (read-only) or go back to the current one (null). */
  function select(id: string | null) {
    if (id === viewing) return;
    const leavingForNewer = id === null && newerAvailable;
    viewing = id;
    switchNotice = null;
    // Another conversation entirely — the remembered position belonged to
    // the one being left.
    forgetScroll(sessionId);
    resetView();
    if (id === null) {
      newerAvailable = false;
      // A reading taken before we left is not the current state any more.
      setProbe(null);
      probeSeq++;
    }
    // The current conversation moved on while we were away: our last send
    // belonged to the old one.
    if (leavingForNewer) optimisticDismissed = lastSent?.stamp ?? null;
    void load();
  }

  function viewPrevious() {
    const prev = switcherEntries(conversations).find((c) => !c.current);
    if (prev) select(prev.claude_session_id);
  }

  // Live pushes for this session: timeline events for the conversation on
  // screen, and conversation-list changes.
  $effect(() => {
    const id = sessionId;
    const offEvents = onTimelineEvent(id, (e) => {
      if (e.claude_session_id === (viewing ?? session.claude_session_id)) pushed = [...pushed, e];
    });
    const offList = onConversationsChanged(id, () => void loadConversations());
    return () => {
      offEvents();
      offList();
    };
  });

  const events = $derived(mergeEvents(conv?.events ?? [], pushed));
  const lastEvent = $derived(lastEventLabel(events, nowMs));
  // The notice waits for a list that knows the new conversation: before
  // that its source is unknown and "View previous" would pick from a stale
  // list.
  const noticeSource = $derived(
    switchNotice === null
      ? null
      : (conversations.find((c) => c.claude_session_id === switchNotice!.cid)?.start_source ?? null),
  );

  // Poll while shown, and refetch at once when it becomes shown again (not
  // up to a poll interval later). Depends only on `visible` so a `conv`
  // update from `load()` does not tear down and restart the interval.
  let wasVisible = untrack(() => visible);
  $effect(() => {
    if (!visible) {
      wasVisible = false;
      return;
    }
    if (!wasVisible) {
      wasVisible = true;
      void untrack(() => {
        if (viewing === null) void load({ poll: true });
      });
    }
    const t = setInterval(() => {
      if (document.visibilityState !== 'visible') return;
      untrack(() => {
        // An earlier conversation is finished: nothing to poll for.
        if (viewing !== null) return;
        const quiet = isQuietStatus(liveStatus) && outgoing.length === 0 && !optimistic;
        if (
          shouldFetchTranscript({
            quiet,
            sinceLastFetchMs: Date.now() - lastFetchAt,
            turnSeqChanged: session.turn_seq !== lastFetchTurnSeq,
          })
        ) {
          void load({ poll: true });
        }
      });
    }, CONVERSATION_POLL_MS);
    return () => clearInterval(t);
  });

  // A Stop hook bumps the row's turn counter (row event): the transcript has
  // a finished turn to show, so read it now rather than on the next tick.
  $effect(() => {
    const turn = session.turn_seq;
    untrack(() => {
      if (viewing !== null) return;
      if (visible && lastFetchTurnSeq !== null && turn !== lastFetchTurnSeq && session.claude_session_id) void load({ poll: true });
    });
  });

  // A row event with a changed status is newer than any probe. Keyed on the
  // two values, not the row object: every store patch hands a new object.
  const rowStatus = $derived(session.claude_status);
  const rowStuck = $derived(session.stuck_kind);
  $effect(() => {
    void rowStatus;
    void rowStuck;
    untrack(() => setProbe(null));
  });
  $effect(() => () => clearTimeout(probeTimer));

  const liveProbe = $derived(probeFresh ? probe : null);
  const liveStatus = $derived(liveProbe?.claude_status ?? session.claude_status);
  const liveStuck = $derived(liveProbe?.stuck_kind ?? session.stuck_kind);
  const liveActivity = $derived(liveProbe?.current_activity ?? session.current_activity);
  const optimistic = $derived(
    lastSent !== null &&
      lastSent.kind === 'prompt' &&
      lastSent.turnSeq !== null &&
      session.turn_seq === lastSent.turnSeq &&
      idleSeenStamp !== lastSent.stamp &&
      optimisticDismissed !== lastSent.stamp,
  );
  const indicator = $derived(
    indicatorFor({
      status: liveStatus,
      stuckKind: liveStuck,
      waitingFor: liveProbe?.waiting_for ?? null,
      activity: liveActivity,
      spinner: liveProbe?.spinner ?? null,
      // Delivered, not yet taken: the bubble says "Sent", this row says what
      // it is waiting for.
      pending: outgoing.some((m) => m.state === 'sent'),
      optimistic,
    }),
  );

  // The dialog to answer, if the pane is showing one. A fresh probe is the
  // authority, including when it says there is none: the row is written by
  // the 20 s tick, and buttons that outlive their dialog are worse than no
  // buttons. Never while viewing an earlier conversation — that pane is
  // read-only history.
  const shownAnswer = $derived(
    viewing !== null
      ? null
      : pendingInputFor({
          rowStatus: session.claude_status,
          rowStuck: session.stuck_kind,
          rowPending: session.pending_input,
          probe: liveProbe,
        }),
  );
  // A dialog the pane no longer shows, dismissed from its card: the row can
  // keep it for up to a tick, and its buttons would only say "gone" again.
  // A different dialog (another fingerprint) or another session shows.
  let goneAnswer = $state<{ sessionId: number; fp: string } | null>(null);
  const answerView = $derived(
    shownAnswer !== null && goneAnswer !== null && goneAnswer.sessionId === sKey && goneAnswer.fp === answerFingerprint(shownAnswer)
      ? null
      : shownAnswer,
  );
  // Once no dialog shows, the same question asked again is a new one.
  $effect(() => {
    if (shownAnswer === null && untrack(() => goneAnswer) !== null) goneAnswer = null;
  });
  function dismissGoneAnswer() {
    if (shownAnswer !== null) goneAnswer = { sessionId: sKey, fp: answerFingerprint(shownAnswer) };
  }

  // Chat forms: the form this session's agent waits on. `closedForm` keeps
  // the last one for a line saying how it ended, once the row drops it.
  const pendingForm = $derived(viewing === null && !away ? (session.pending_form ?? null) : null);
  let closedForm = $state<string | null>(null);
  // A form the row still lists but its card was dismissed (it could not be
  // read, or it ended and the row has not caught up).
  let hiddenForm = $state<string | null>(null);
  let lastFormId: string | null = null;
  let lastFormSessionId: number | null = null;
  $effect(() => {
    // Forms are read from this window's own hub: none for another fleet's.
    const id = away ? null : (session.pending_form?.form_id ?? null);
    if (sKey !== lastFormSessionId) {
      // This panel is one instance across sessions: a different session is
      // not a form that closed, and its predecessor's line does not follow.
      lastFormSessionId = sKey;
      closedForm = null;
      // A dismissed card hides for this visit only (review w29-7): the
      // dismiss may have been of a read that failed once (a link blip),
      // and the next visit reads it again (FormCard retries) rather than
      // never drawing a form the row still lists.
      hiddenForm = null;
      lastFormId = id;
      return;
    }
    if (lastFormId && id === null) closedForm = lastFormId === untrack(() => hiddenForm) ? null : lastFormId;
    if (id !== null) closedForm = null;
    lastFormId = id;
  });
  const formBlocked = $derived(
    hubActionBlocked('answer_form', $hubStatus, $hubConnection) ?? $sessionBlocked(session, 'answer_form'),
  );

  // What the running turn is doing right now (the current conversation only:
  // an earlier one is read-only and never running).
  const doing = $derived(viewing === null && indicator?.kind === 'working' ? doingNow(conv, true, nowMs) : null);
  const indicatorLabel = $derived(
    indicator?.kind === 'working'
      ? doing
        ? doing.sinceMs !== null
          ? `${doing.label} · ${formatDuration(doing.sinceMs)}`
          : doing.label
        : indicator.label
      : null,
  );
  // The loaders (redesign step 5.13): a session this window
  // just started shows the Pulse sequence until its agent reports a status;
  // a working agent gets the Atom beside what it is doing.
  const starting = $derived(!away && $startingSessions.has(session.id));
  const thinking = $derived(
    indicator?.kind === 'working'
      ? thinkingLabel(doing ? { label: doing.label, since: doing.sinceMs !== null ? formatDuration(doing.sinceMs) : null } : null)
      : null,
  );
  const thinkingOwn = $derived(thinking && thinkingAs ? thinkingAs(viewing === null ? conv : null) : null);
  // In the template, `turnLive` marks the last turn of the current
  // conversation while the indicator shows anything (working, blocked on a
  // prompt in the terminal, or just sent): an unfinished tool call there is
  // pending, not dead, so it keeps its running clock.
  // The conversation tool details are read from: the one on screen.
  const detailCid = $derived(convCid);

  // ─── The "New" divider (redesign 5.9) ──────────────────────────────────────
  // Placed once per visit, on the first load of the current conversation:
  // turns that start while the person is here are not news, so the line does
  // not follow them down.
  let seenAt: number | null = null;
  let dividerAnchor = $state<string | null>(null);
  let dividerSet = false;
  $effect(() => {
    const c = conv;
    if (!c || dividerSet || viewing !== null) return;
    untrack(() => {
      if (convCid !== session.claude_session_id) return;
      dividerSet = true;
      dividerAnchor = newDividerAnchor(c.turns, seenAt);
    });
  });
  const showDivider = $derived(viewing === null && dividerAnchor !== null);

  // ─── After an answer (redesign 5.9) ────────────────────────────────────────
  // An answered card moves you on to the next session that
  // needs you, with Undo to come back. The answer itself has gone to the pane
  // already; Undo takes you back to it, it cannot unsend a key.
  function afterAnswer(label: string) {
    const from = session;
    // The inbox is this window's own fleet: an answer elsewhere stays put.
    if (away) return;
    const next = nextInInbox($inboxQueue, from.id);
    if (!next) return;
    const verb = /^(yes|approve|allow)\b/i.test(label.trim()) ? 'Approved' : `Answered “${label}”`;
    selectSessionExplicitly(next);
    pushToast({
      kind: 'success',
      message: `✓ ${verb} · moved to next: ${next.friendly_name ?? next.tmux_name}`,
      action: { label: 'Undo', run: () => selectSessionExplicitly(from) },
    });
  }

  // Primitives, so a probe's new `indicator` object (a new spinner, every
  // 2 s while a turn runs) does not rebuild the whole thread (w63-2).
  const liveBlocked = $derived(viewing === null && indicator?.kind === 'blocked');
  const indicatorKind = $derived(viewing === null ? (indicator?.kind ?? null) : null);
  const thread = $derived(conv ? buildThread(conv.turns, events, { blocked: liveBlocked }, conv.truncated) : []);
  /** `groupItems` per items array: a reused turn hands its rows the same
   *  groups, so its ToolLines keep their `line` (w63-2). */
  const groupsMemo = new WeakMap<object, ReturnType<typeof groupItems>>();
  function groupsOf(items: Parameters<typeof groupItems>[0]): ReturnType<typeof groupItems> {
    let g = groupsMemo.get(items);
    if (!g) {
      g = groupItems(items);
      groupsMemo.set(items, g);
    }
    return g;
  }

  // The `{#each}` key of each row: the turn itself, not its place (w10-6).
  const threadKeys = $derived(rowIdentities(thread));

  // ─── Find in conversation / turn index ────────────────────────────────────
  let root: HTMLDivElement | undefined = $state();
  let findOpen = $state(false);
  let findQuery = $state('');
  let findIndex = $state(0);
  let turnsOpen = $state(false);
  /** The header renders the find box and the turn index; ⌘F needs its input. */
  let header: ConversationHeader | undefined = $state();

  const matches = $derived(findOpen ? findMatches(thread, findQuery) : []);
  const matchKeys = $derived(new Set(matches.map((m) => m.rowKey)));
  const currentMatch = $derived(matches.length > 0 ? matches[Math.min(findIndex, matches.length - 1)].rowKey : null);
  const findCount = $derived(
    matches.length > 0 ? `${Math.min(findIndex, matches.length - 1) + 1} / ${matches.length}` : findQuery.trim() ? '0 / 0' : '',
  );
  const turnEntries = $derived(turnIndex(thread));

  function rowEl(key: string): HTMLElement | null {
    return scroller?.querySelector<HTMLElement>(`[data-row-key="${key}"]`) ?? null;
  }
  /** Scrolls to the row and reports whether one was found: false means the
   *  key names a row outside the currently loaded window (or an empty
   *  thread), so the caller must not act as though the scroll happened. */
  function scrollToRow(key: string): boolean {
    const el = rowEl(key);
    if (!el || typeof el.scrollIntoView !== 'function') return false;
    el.scrollIntoView({ block: 'center' });
    return true;
  }

  /** The row nearest the top of the visible scroller area: the first row (in
   *  document order) whose bottom edge is below the scroller's own top edge.
   *  `el.getBoundingClientRect().bottom > scroller.getBoundingClientRect().top`
   *  is the scroll-position-independent form of "row bottom below
   *  scroller.scrollTop" (the scrollTop term cancels between the two rects).
   *  Backs the per-session scroll memory (`rememberScroll`) and the `[`/`]`
   *  turn stepper's "where am I" when no turn is otherwise current. */
  function topVisibleRowKey(): string | null {
    if (!scroller) return null;
    const top = scroller.getBoundingClientRect().top;
    for (const el of Array.from(scroller.querySelectorAll<HTMLElement>('[data-row-key]'))) {
      if (el.getBoundingClientRect().bottom > top) return el.dataset.rowKey ?? null;
    }
    return null;
  }

  /** Every rendered row key in document order — what `turnKeyNear` walks to
   *  turn an inline event's key into the turn it should resolve to. */
  function rowKeys(): string[] {
    if (!scroller) return [];
    return Array.from(scroller.querySelectorAll<HTMLElement>('[data-row-key]')).map((el) => el.dataset.rowKey ?? '');
  }

  // Position in `turnEntries` nearest the current read position, kept in
  // sync with actual scrolling (see the `onScroll`/`scrollToBottom` calls
  // below) rather than recomputed on every render: `topVisibleRowKey` reads
  // live layout, which is not itself a Svelte reactive dependency. Backs
  // both the `[`/`]` step target and the stepper buttons' disabled state.
  let currentTurnPos = $state(0);
  function refreshCurrentTurnPos() {
    // An inline event is not a turn: resolve it FORWARD to the turn below it
    // rather than letting `nearestTurn` fall back to 0, which sent `]` to
    // the top of the conversation.
    currentTurnPos = nearestTurn(turnEntries, turnKeyNear(rowKeys(), topVisibleRowKey(), 1));
  }

  /** Remember the current read position for this session (see `rememberScroll`).
   *  Anchored on the turn's `at`, so the window may slide or grow before the
   *  reader comes back. */
  function rememberHere(id: number) {
    if (!scroller) return;
    const key = topVisibleRowKey();
    if (atBottom || key === null) {
      // At the bottom there is nothing to come back TO: the default view is
      // already the latest turn, so drop any earlier snapshot.
      forgetScroll(id);
      return;
    }
    rememberScroll(id, {
      turnAt: anchorAt(turnEntries, turnKeyNear(rowKeys(), key, -1)),
      rowKey: key,
      atBottom,
    });
  }
  const prevTurn = $derived(adjacentTurn(turnEntries, currentTurnPos, -1));
  const nextTurn = $derived(adjacentTurn(turnEntries, currentTurnPos, 1));

  /** `[` / `]` and the turn-stepper buttons: jump to the turn adjacent to
   *  the one nearest the current read position. */
  function stepTurn(delta: 1 | -1) {
    if (turnEntries.length === 0) return;
    refreshCurrentTurnPos();
    const next = adjacentTurn(turnEntries, currentTurnPos, delta);
    if (next && scrollToRow(next.rowKey)) currentTurnPos += delta;
  }

  // ⌘K found this session by what was said in it: Find opens on the query.
  $effect(() => {
    const req = $conversationFindRequest;
    if (!req || req.sessionId !== sKey || !visible || !threadShown) return;
    conversationFindRequest.set(null);
    findQuery = req.query;
    findIndex = 0;
    void openFind();
  });
  async function openFind() {
    // Nothing to search while the thread is loading or empty. The shortcut
    // checks this too (it also owns preventDefault); the header's ⌕ button
    // is always on screen now, so the guard has to live here as well.
    if (!threadShown) return;
    turnsOpen = false;
    findOpen = true;
    await tick();
    header?.focusFindInput();
  }
  function closeFind() {
    findOpen = false;
    findIndex = 0;
    // Hand focus back to the thread so the shortcut keeps working.
    scroller?.focus({ preventScroll: true });
  }
  function stepFind(dir: 1 | -1) {
    if (matches.length === 0) return;
    const cur = Math.min(findIndex, matches.length - 1);
    findIndex = (cur + dir + matches.length) % matches.length;
  }
  function onFindKey(e: KeyboardEvent) {
    if (e.isComposing || e.keyCode === 229) return;
    if (e.key === 'Enter') {
      e.preventDefault();
      stepFind(e.shiftKey ? -1 : 1);
    } else if (e.key === 'Escape') {
      e.preventDefault();
      closeFind();
    }
  }

  // Cmd/Ctrl+F while focus is inside the panel; the listener sits on the
  // panel root, so focus elsewhere in the app keeps its own behaviour.
  $effect(() => {
    const el = root;
    if (!el) return;
    function onKey(e: KeyboardEvent) {
      // Escape dismisses find wherever focus sits in the panel — clicking a
      // match moves focus into the thread, and the bar must not strand
      // there. An open menu owns the key first, so one Escape closes one
      // thing. The open menus are checked directly rather than through
      // `defaultPrevented`: Svelte delegates `onkeydown` to the document, so
      // this listener runs before the handler that would mark it handled.
      if (e.key === 'Escape') {
        if (findOpen && !slashOpen && !turnsOpen && !backgroundOpen && !header?.switcherOpen()) {
          e.preventDefault();
          closeFind();
        }
        return;
      }
      // `[` / `]` step the turn stepper — only away from any text entry
      // (the composer, the find box), same guard the terminal uses for its
      // own global shortcuts.
      // The keys are the registry's `conversation` rows (step 0.1).
      const act = matchShortcut('conversation', e, isMac);
      if (
        (act === 'conversation.prev-turn' || act === 'conversation.next-turn') &&
        !isEditable(e.target as HTMLElement | null)
      ) {
        if (!threadShown) return;
        e.preventDefault();
        stepTurn(act === 'conversation.prev-turn' ? -1 : 1);
        return;
      }
      if (act !== 'conversation.find') return;
      // Nothing to search while the thread is loading or empty.
      if (!threadShown) return;
      e.preventDefault();
      void openFind();
    }
    el.addEventListener('keydown', onKey);
    return () => el.removeEventListener('keydown', onKey);
  });

  // Bring the current match on screen whenever it changes.
  $effect(() => {
    const key = currentMatch;
    if (key === null) return;
    untrack(() => scrollToRow(key));
  });

  // Paint the query inside the matching rows with the CSS Custom Highlight
  // API where it exists; elsewhere (jsdom, older engines) the row outline
  // is the only highlight.
  const hlSuffix = ++panelSeq;
  const hlNames = highlightNames(hlSuffix);
  // `::highlight()` names cannot be dynamic in the component's stylesheet:
  // each panel adds (and on unmount removes) the two rules for its own names.
  $effect(() => {
    const el = document.createElement('style');
    el.dataset.convFind = String(hlSuffix);
    el.textContent = highlightCss(hlNames);
    document.head.appendChild(el);
    return () => el.remove();
  });
  $effect(() => {
    paintHighlights(scroller, hlNames, { keys: matchKeys, current: currentMatch, query: findQuery });
  });
  $effect(() => () => clearHighlights(hlNames));

  /** Turn index: jump to a turn and close the list. */
  function pickTurn(key: string) {
    turnsOpen = false;
    scrollToRow(key);
  }

  /** Open a background entry. A fleet session is a place, not a report: it
   *  has its own transcript, terminal and composer, so it takes the whole
   *  app rather than this pane. */
  function openBackground(e: BackgroundEntry): void {
    backgroundOpen = false;
    if (e.source === 'fleet_session' && e.sessionId !== null) {
      goToSession(e.sessionId);
      return;
    }
    background = e.key;
  }

  /** Switch the whole app to a fleet session by id, when the store has it.
   *  Shared by `openBackground` and the detail's worker-session link. */
  function goToSession(id: number): void {
    const row = $sessions.find((s) => s.id === id);
    if (row) selectSessionExplicitly(row);
  }

  /** The entry a notification row belongs to: the call it named, which is
   *  exactly how `transcriptBackground` keys one. A task id is deliberately
   *  not tried — two calls can report the same one. */
  function entryForNotification(n: { tool_use_id: string | null }): BackgroundEntry | null {
    if (n.tool_use_id === null) return null;
    return bgEntries.find((e) => e.key === `tool:${n.tool_use_id}`) ?? null;
  }

  /** The switcher entry for a subagent block, so the block can offer a way
   *  into its detail. Null while the switcher does not list it (a finished
   *  foreground call), and the block then shows no control. */
  function entryForSubagent(id: string | null): BackgroundEntry | null {
    if (id === null) return null;
    return bgEntries.find((e) => e.key === `tool:${id}`) ?? null;
  }

  /** Probe failures that mean *this hub will never answer this call*, as
   *  opposed to "not right now". Matched by CODE, never by message text.
   *
   *  `session_activity` is new in this release and the desktop routes it to
   *  the hub, so a desktop paired with a hub pinned to an older tag calls a
   *  tool that hub's router does not know:
   *
   *  - `E_HUB_PROTOCOL` is the JSON-RPC `error` the router answers with for
   *    an unknown tool. `src-tauri/src/backend/remote.rs` gives it its own
   *    code for exactly this purpose — "so a caller built on a tool an older
   *    hub does not serve can degrade to what it did before that tool
   *    existed".
   *  - `E_FORBIDDEN` is the same fact seen through the hub's client gate.
   *    `session_activity` is `Access::Client` + readonly in the policy table
   *    of every hub that serves it (`mcp/guard.rs`), so neither gate can
   *    refuse a paired client for it — and both fail closed on the tool NAME,
   *    so a hub with no row for it refuses with "not a client-callable tool"
   *    rather than "no such tool". A policy refusal for THIS tool therefore
   *    means the name is unknown there. (Same reasoning, same pair of codes,
   *    as `NewSessionDialog.svelte`'s `HUB_CANNOT_SCAN`.)
   *
   *  Everything else keeps retrying, because it can clear without this panel
   *  being remounted: `E_HUB_UNREACHABLE` / `E_HUB_TIMEOUT` (the hub or the
   *  host is having a moment), `E_HUB_CONTRACT` (refused before the transport
   *  is touched — no round-trip, no hub log line — and cleared by the next
   *  in-range `ready` frame), `E_UNAUTHORIZED` (cleared by re-pairing) and
   *  every per-session backend error such as `E_INVALID_STATE`. */
  const PROBE_UNSUPPORTED_CODES = ['E_HUB_PROTOCOL', 'E_FORBIDDEN'];

  // One probe in flight at a time (a wedged host must not stack ssh
  // processes every 2 s), and a slow one never overwrites a newer result.
  let probing = false;
  let probeSeq = 0;
  async function probeNow() {
    if (probing) return;
    probing = true;
    lastProbeAt = Date.now();
    const id = sKey;
    const mine = ++probeSeq;
    let r: Awaited<ReturnType<typeof sessionActivity>>;
    try {
      r = await (sFleet ? sessionActivity(session.id, sFleet) : sessionActivity(session.id));
    } finally {
      probing = false;
    }
    if (!session || sessionKey(session) !== id || mine !== probeSeq) return;
    if (!r.ok) {
      // A permanent refusal stops the loop instead of being repeated every
      // 2 s per open panel for as long as the panel is open. A transient one
      // is swallowed as before: the next tick is the retry.
      if (PROBE_UNSUPPORTED_CODES.includes(r.error.code)) probeUnsupported = true;
      return;
    }
    setProbe(r.value);
    if (lastSent !== null && isQuietStatus(r.value.claude_status)) idleSeenStamp = lastSent.stamp;
  }

  // Probe the pane every couple of seconds while something is live: once at
  // once, then on the interval. `probeLive` is a boolean derived, so a fresh
  // probe (which yields a new `indicator` object) never restarts the timer.
  // bg / external rows have no pane: the backend would reject every probe.
  //
  // A hub client probes too. It used to be excluded — `session_activity` was
  // local-only, so the call could only ever have returned E_LOCAL_ONLY — and
  // the cost was that a remote desktop had NO live signal at all between one
  // row status change and the next: no spinner, no activity line, nothing
  // moving for the length of a turn. The command routes to the hub's own
  // tool now, which reads the pane over the ssh connection that can actually
  // reach the host.
  //
  // With no indicator the pane is still read, every `IDLE_PROBE_MS`: the row
  // is not the whole truth (a turn a background task or a wakeup started
  // fires no prompt hook, and the tick is 20 s apart), and the probe is
  // what turns the indicator on for a turn the row has not caught up with.
  const probeOn = $derived(visible && !hasNoPane(session) && viewing === null && !probeUnsupported);
  const probeLive = $derived(probeOn && indicator !== null);
  $effect(() => {
    if (!probeOn) return;
    const every = probeLive ? ACTIVITY_POLL_MS : IDLE_PROBE_MS;
    // A change of cadence because a probe just answered needs no second
    // read straight away.
    if (document.visibilityState === 'visible' && Date.now() - lastProbeAt >= ACTIVITY_POLL_MS) void untrack(probeNow);
    const t = setInterval(() => {
      if (document.visibilityState === 'visible') void untrack(probeNow);
    }, every);
    return () => clearInterval(t);
  });

  // Independent clock for the relative-time labels, decoupled from content
  // changes: an unchanged conversation (the common case between polls) must
  // still see "just now" age into "1m ago" etc. (same pattern as
  // SessionDetails.svelte's `nowSec` ticker).
  $effect(() => {
    const t = setInterval(() => (nowMs = Date.now()), 30_000);
    return () => clearInterval(t);
  });

  // A running tool's timer needs a finer clock: tick every second while
  // something is running, and stop as soon as nothing is. Keyed on a boolean
  // so each tick (which yields a new `doing`) does not restart the interval.
  // That covers a call pending while Claude waits on the terminal (blocked)
  // or a prompt was just sent, not only while the doing-now label shows.
  // A send in flight needs it too: "Sending…" turns into "Still sending…".
  const doingSomething = $derived(
    doing !== null ||
      (viewing === null && indicator !== null && hasPendingCall(conv)) ||
      outgoing.some((m) => m.state === 'sending'),
  );
  $effect(() => {
    if (!doingSomething) return;
    untrack(() => (nowMs = Date.now()));
    const t = setInterval(() => (nowMs = Date.now()), 1_000);
    return () => clearInterval(t);
  });

  // The row's agent, named in the panel's copy ("Codex is working").
  const agent = $derived(sessionAgent(session));
  const agentName = $derived(agentLabel(agent));
  const gone = $derived(viewing !== null && errorCode === 'E_NO_TRANSCRIPT');
  const empty = $derived(gone ? 'Transcript no longer on host' : emptyStateText(errorCode, !!session.claude_session_id, agent));
  const canPrompt = $derived(!hasNoPane(session));
  // A reply's cards (rich_blocks.ts) act by filling this composer, so they
  // act only where it is drawn and holds the conversation on screen.
  const cardsAct = $derived(showComposer && canPrompt && bgEntry === null && viewing === null && !away);

  // The result of the task this session works on (design 2026-10-13, D6):
  // the reply whose done marker it was read from draws as the result panel.
  // Re-read when the session's row says a turn ended (the Stop hook settles
  // a wrap-up) or its work link moved; nothing is read for unlinked work.
  let taskResult = $state<TaskResultView | null>(null);
  let resultSeq = 0;
  async function loadTaskResult(id: number, linked: boolean) {
    const mine = ++resultSeq;
    if (!linked) {
      taskResult = null;
      return;
    }
    const r = await workResult({ sessionId: id });
    if (mine !== resultSeq) return;
    taskResult = r.ok ? r.value : null;
  }
  // A work link is this window's own fleet's (Work view): none for another's.
  const workLinkId = $derived(away ? null : (session.work?.link_id ?? null));
  $effect(() => {
    const id = session.id;
    const linked = workLinkId !== null;
    void session.turn_seq;
    untrack(() => void loadTaskResult(id, linked));
  });
  const emptyHint = $derived(
    gone
      ? 'The host no longer keeps this conversation’s transcript file.'
      : emptyStateHint(errorCode, !!session.claude_session_id, canPrompt, agent),
  );
  // The scroller (and so the thread) is on screen: find has something to search.
  const threadShown = $derived(!(empty && !(outgoing.length > 0 && viewing === null)) && !loading);

  // Keep the unsent text across tab switches (the panel unmounts).
  $effect(() => {
    if (draftFor !== null) rememberDraft(draftFor, draft);
  });

  // "Insert into composer" from the ticket card (work graph M9.2): adopt the
  // new draft when it is for the session shown, and put the cursor at its
  // end. It is never sent from here.
  $effect(() => {
    const ins = $composerInsert;
    if (!ins || ins.sessionId !== sKey) return;
    untrack(() => {
      // The store keeps the last insert: on a later mount it must not undo
      // what was typed since — only a draft still equal to it is adopted.
      if (composerDrafts.get(sKey) !== ins.draft) return;
      draft = ins.draft;
      draftFor = sKey;
      void tick().then(() => {
        box?.focus();
        box?.setSelectionRange(draft.length, draft.length);
      });
    });
  });

  // Put the cursor in the composer when the tab shows a promptable session,
  // and again when the selection moves to another one.
  $effect(() => {
    void sessionId;
    if (!visible || !canPrompt) return;
    void tick().then(() => box?.focus());
  });
  // ONE signal, two uses: the sentence under the box, and — only where the
  // host asked for it — the gate that refuses the send. Both read this same
  // `$derived`, so they cannot disagree about whether the session is busy.
  // (The pre-refactor code claimed exactly that in a comment while the two
  // composers shared only the note; that is how the gate was lost. The
  // comment is true now because there is one expression, not two.)
  const busyNote = $derived(composerStatus({ claude_status: liveStatus, stuck_kind: liveStuck }, agent));
  // A gated composer also waits for its own last message to be taken: the
  // sheet is one-shot, and a second paste behind a first that Claude has not
  // read yet is the mangled line the gate exists to prevent.
  const outboxBusy = $derived(outgoing.some((m) => m.state === 'waiting' || m.state === 'sending' || m.state === 'sent'));
  const busyBlocked = $derived(blockWhileBusy && (busyNote !== null || outboxBusy));
  // The next prompt Claude Code proposes (the dim text in its own empty
  // box): ghost text here too, taken with → (Tab moves focus on a page), and
  // a chip that fills the box or, with Shift, sends it. Hidden while our own
  // send is in flight: the row still reads idle with the old proposal until
  // the prompt's hook lands, and offering it then would send it twice.
  const suggestion = $derived(offeredSuggestion(session, liveStatus, draft, optimistic || outboxBusy));
  // Said to a screen reader when → fills the box with the suggestion.
  let suggestionTaken = $state('');
  // F4 (review 2026-10-17): what the gate holds instead of refusing. A line
  // typed while busy waits here as a "queued · cancel" chip and goes out,
  // one per turn, when the gate opens (`composer_hold.ts`).
  // Review w04-6: they outlive the panel. Leaving Control unmounts it and a
  // move gives Control a new row; either way the lines are parked and come
  // back with the next gated panel (`parkHeld`), never dropped unseen.
  let held = $state<HeldLine[]>(untrack(() => blockWhileBusy) ? unparkHeld() : []);
  onDestroy(() => {
    if (held.length > 0) parkHeld(held);
  });
  $effect(() => {
    const next = due(held, busyBlocked, writeBlocked !== null || viewing !== null);
    if (!next) return;
    held = drop(held, next.id);
    void sendText(next.text);
  });
  /** "Ask for changes…" on the Plan ready card: the composer starts with
   *  the plan file named, and whatever was typed stays after it. */
  function planChanges(prefix: string) {
    if (!draft.startsWith(prefix)) draft = prefix + draft;
    void tick().then(() => box?.focus());
  }
  function cancelHeld(line: HeldLine) {
    held = drop(held, line.id);
    draft = cancelInto(draft, line);
    box?.focus();
  }
  const showStop = $derived(canStop(liveStatus, liveStuck));
  let stopping = $state(false);
  /** Interrupt the running turn: the REPL's own Escape. */
  async function stopTurn() {
    if (stopping || writeBlocked !== null) return;
    stopping = true;
    const r = await sendPrompt(session.host_alias, session.tmux_name, '', { keys: STOP_KEY, ...(sFleet ? { fleet: sFleet } : {}) });
    stopping = false;
    if (!r.ok) sendError = errorText(r.error);
  }

  // ── May this client write into this session at all? (multi-user M1) ─────
  //
  // Two questions, deliberately kept apart, because they gate different
  // controls:
  //
  //  - `shareBlocked` — this client's ACCESS to this row (`share.ts`): own,
  //    drive, watch, or nothing. A `watch` grantee may not write to the
  //    owner's REPL at all, and a paired desktop that does not yet know who
  //    it is fails closed. Null for an owned row and null on a standalone
  //    desktop (`access.ts::sessionAccess` rule 1), so a single-user install
  //    is untouched.
  //  - `writeBlocked` — that, plus what the hub refuses a client outright and
  //    whether the link is even up, composed with `??` in the precedence
  //    `share.ts` documents (refusal over "this session is not yours").
  //
  // The split matters for the attachment tray. Staging a file reads THIS
  // machine's disk (`pick_attachments`, `attachment_describe`): pairing with
  // a hub hands the hub the fleet's database and hosts, not this disk, so a
  // blinking hub link must not take the tray away. Access must, and for a
  // sharper reason than tidiness: the composer's second wire call is
  // `upload_attachments` (`outbox.ts`), which `hub_verdicts.generated.json`
  // lists under `same_in_both` — this desktop's own scp onto the OWNER's
  // host with no hub in the path, the same unrevocable channel as
  // TerminalView's drop handler and `pty_open` (spec §4.3 invariant 4). The
  // outbox uploads BEFORE it calls the routed `send_prompt`, so a composer
  // left open to a watcher would land the file in the owner's worktree and
  // only then be refused the prompt. Hence every attach origin is gated
  // below, not just Send.
  //
  // `send_prompt` is the action to ask about: it is `drive` in
  // `share.ts::SESSION_TIER`, so a `drive` grantee keeps the whole composer
  // and a `watch` grantee loses it.
  // An extra fleet's session: no access gate here (that hub answers each
  // write itself), and no tray: an upload is this machine's own copy onto a
  // host only that fleet's hub reaches.
  const shareBlocked = $derived(away ? null : $sessionBlocked(session, 'send_prompt'));
  // A paired desktop and the hub's own-machine row: an attachment is staged
  // through this machine's tmux and disk, which `local` would mean here.
  const attachBlocked = $derived(away ? AWAY_ONLY : (shareBlocked ?? pairedLocalRefusal(session, $hubStatus)));
  /** The grant level this person holds on someone else's session, or null
   *  for their own (gap plan G4.2: the answer card shows to a recipient). */
  const recipientLevel = $derived.by(() => {
    if (away) return null;
    const a = $accessOf(session);
    return isSharedAccess(a) ? a : null;
  });
  const writeBlocked = $derived(
    away ? awayBlocked : (hubActionBlocked('send_prompt', $hubStatus, $hubConnection) ?? shareBlocked),
  );
  /**
   * The reply actions' own question, which is a DIFFERENT one: Fork, Rewind
   * and Retry are `rewind_conversation`, which `share.ts::SESSION_TIER` puts
   * in the `own` tier — each leaves a permanent verbatim copy of the owner's
   * transcript behind, and a copy outlives the grant that allowed it. So they
   * are barred for a `drive` grantee as well, not only a watcher, and asking
   * `writeBlocked` (a `drive` question) would have let a driver through.
   *
   * `ReplyActions` composes the hub half itself; the access half has to be
   * handed down, because it needs the session ROW and that component is given
   * only an id, a host and a tmux name.
   */
  const rewindShareBlocked = $derived(away ? AWAY_ONLY : $sessionBlocked(session, 'rewind_conversation'));
  const rewindBlocked = $derived(
    hubActionBlocked('rewind_conversation', $hubStatus, $hubConnection) ?? rewindShareBlocked,
  );
  // Review w13-3: while a permission or question dialog is up, a typed line
  // and its Enter land in the dialog's menu (standalone) or are refused by
  // the hub with copy meant for MCP callers (paired). An ungated composer
  // keeps the line in the box until the dialog is answered; the note under
  // the box (`composerStatus`) says so. A gated one holds it (F4) as it does
  // any line typed while busy, and it goes once the dialog is gone.
  const dialogUp = $derived(liveStatus === 'blocked');
  // Review w13-7: files alone are a message too ("see the attached log").
  // A held line is text only, so a tray with no text waits for the turn.
  const filesOnly = $derived(draft.trim().length === 0 && attachments.some((a) => a.path !== '' && a.state === 'ready'));
  const canSend = $derived(
    // A gated composer that is busy still takes the line: it is held (F4).
    (draft.trim().length > 0 || (filesOnly && !busyBlocked)) &&
      viewing === null &&
      writeBlocked === null &&
      (busyBlocked || !dialogUp),
  );
  // A one-gesture chip send is held while the session is waiting on an
  // answer: a permission or choice prompt (`blocked`) or any stuck screen.
  // What a chip types there lands in the prompt's menu, not in the REPL, and
  // its Enter can pick an option nobody chose. The typed composer is not held
  // (typing ahead is that surface's deliberate workflow); a chip is one click
  // with no chance to look first, so it only fills the box and says why.
  const chipHold = $derived(liveStatus === 'blocked' || !!liveStuck);
  let chipHeld = $state(false);
  $effect(() => {
    if (!chipHold) chipHeld = false;
  });

  // Model / effort pickers, per agent (`agentModelProfile`). Claude Code's
  // send `/model <v>` or `/effort <v>` through the same outbox as a typed
  // slash command. Codex's `/model` takes no argument, so its pickers list
  // Codex's own models and relaunch it on the same conversation under the
  // pick, after a confirm (a turn in progress is lost). The model shows from
  // the row (the transcript's); effort is in no Claude transcript, so the
  // picker remembers what it last sent to each session and otherwise shows
  // the row's, if any — a relaunch stores it on the row.
  const modelProfile = $derived(agentModelProfile(agent));
  /** A relaunch pick waiting on its confirm. */
  let relaunchPick = $state<{ cmd: 'model' | 'effort'; value: string; label: string } | null>(null);
  let relaunching = $state(false);
  let effortSent = $state<Record<number, string>>({});
  const currentModel = $derived(modelShortLabel(session.model));
  const currentEffort = $derived(
    (modelProfile.mode === 'command' ? effortSent[sKey] : undefined) ?? session.effort_level ?? '',
  );
  // Each picker sends `/model` or `/effort` through the outbox, or restarts
  // the pane, so it is a write like any other.
  const pickersDisabled = $derived(viewing !== null || busyBlocked || writeBlocked !== null || relaunching);
  const pickVerb = $derived(
    modelProfile.mode === 'relaunch' ? `relaunch ${agentName} on it` : null,
  );
  function pickSetting(cmd: 'model' | 'effort', e: Event) {
    const el = e.currentTarget as HTMLSelectElement;
    const value = el.value;
    if (modelProfile.mode === 'relaunch') {
      // The select snaps back to what the session runs; the confirm decides.
      el.value = cmd === 'model' ? '' : currentEffort;
      const opts = cmd === 'model' ? modelProfile.models : modelProfile.efforts;
      const label = opts.find((o) => o.value === value)?.label ?? value;
      if (value.trim()) relaunchPick = { cmd, value, label };
      return;
    }
    const line = pickerCommand(cmd, value);
    if (cmd === 'model') el.value = '';
    if (!line) return;
    if (cmd === 'effort') effortSent = { ...effortSent, [sKey]: value };
    void sendText(line);
  }
  async function confirmRelaunch() {
    const pick = relaunchPick;
    relaunchPick = null;
    if (!pick || relaunching) return;
    // A relaunch is `restart_session` (the `own` tier), not the
    // `send_prompt` a `/model` line is, so it has its own gate.
    const blocked = away
      ? awayBlocked
      : (hubActionBlocked('restart_session', $hubStatus, $hubConnection) ?? $sessionBlocked(session, 'restart_session'));
    if (blocked !== null) {
      pushToast({ kind: 'error', message: blocked });
      return;
    }
    relaunching = true;
    const launch = { [pick.cmd]: pick.value };
    const r = sFleet
      ? await fleetRestartSession(sFleet, session, launch)
      : await restartSession(session.host_alias, session.tmux_name, undefined, launch);
    relaunching = false;
    if (!r.ok) {
      pushToast({ kind: 'error', message: `Could not relaunch ${agentName}: ${errorText(r.error)}` });
      return;
    }
    {
      pushToast({
        kind: 'info',
        message: `${agentName} relaunched on ${pick.cmd === 'model' ? pick.label : `${pick.label.toLowerCase()} effort`}`,
      });
    }
  }
  const statusNote = $derived(
    // First: a composer that cannot send at all owes that sentence before any
    // sentence about the turn in progress.
    writeBlocked !== null
      ? writeBlocked
      : viewing !== null
        ? 'Viewing an earlier conversation — go back to current to send.'
        : chipHeld && chipHold
          ? 'The session is waiting on an answer, so the chip filled the box instead of sending. Answer it in the terminal, then press Send.'
          : busyNote,
  );
  // The context meter lives in the header; at warn/crit the Compact chip is
  // suggested, since that is the one-click remedy.
  const ctxLevel = $derived(contextLevel(session.context_pct));
  const suggestCompact = $derived(ctxLevel === 'warn' || ctxLevel === 'crit');
  const isCompactPreset = (p: ComposerPreset) => /^\/compact\b/.test(p.text.trim());
  // The composer shows the quick prompts that fit on one line and puts the
  // rest under ⋯ (redesign 5.9); a suggested Compact stays out in front.
  // Three until the row has been measured (and always under jsdom, which
  // lays nothing out).
  const CHIPS_SHOWN = 3;
  // Each chip as this agent takes it: a Codex session drops a chip for a
  // Claude-only command and spells `/clear` as `/new` (`presetForAgent`).
  const validPresets = $derived(
    $composerPresets
      .map((p) => presetForAgent(p, agent))
      .filter((p): p is ComposerPreset => p !== null && !!p.label.trim() && !!p.text.trim()),
  );
  let chipsRow: HTMLDivElement | undefined = $state();
  let chipsMeasure: HTMLSpanElement | undefined = $state();
  let chipsSep: HTMLSpanElement | undefined = $state();
  /** The indices of `validPresets` that fit on the collapsed row; null
   *  until measured. */
  let chipsFit = $state<number[] | null>(null);
  const outerWidth = (el: Element) => {
    const cs = getComputedStyle(el);
    return el.getBoundingClientRect().width + (parseFloat(cs.marginLeft) || 0) + (parseFloat(cs.marginRight) || 0);
  };
  function measureChips() {
    const row = chipsRow;
    const m = chipsMeasure;
    if (!row || !m) return;
    const width = row.clientWidth;
    const kids = Array.from(m.children);
    let next: number[] | null = null;
    if (width > 0 && kids.length === validPresets.length + 1) {
      const gap = parseFloat(getComputedStyle(row).columnGap) || 0;
      // The host's chips (Control's operator commands) share the line.
      let tools = 0;
      for (let el: Element | null = chipsSep ?? null; el; el = el.nextElementSibling) tools += gap + outerWidth(el);
      const pinned = suggestCompact ? validPresets.flatMap((p, i) => (isCompactPreset(p) ? [i] : [])) : [];
      next = chipsThatFit(
        kids.slice(0, -1).map(outerWidth),
        width - tools,
        outerWidth(kids[kids.length - 1]),
        gap,
        pinned,
      );
    }
    if (next?.join() !== chipsFit?.join()) chipsFit = next;
  }
  $effect(() => {
    const row = chipsRow;
    const m = chipsMeasure;
    if (!row || !m) return;
    const ro = new ResizeObserver(() => measureChips());
    ro.observe(row);
    ro.observe(m);
    // A host chip coming or going changes the room left, not the row's size.
    const mo = new MutationObserver(() => measureChips());
    mo.observe(row, { childList: true });
    return () => {
      ro.disconnect();
      mo.disconnect();
    };
  });
  $effect(() => {
    // Re-measure when the presets or the suggestion change.
    void validPresets;
    void suggestCompact;
    untrack(measureChips);
  });
  const chipList = $derived(
    chipsExpanded
      ? validPresets
      : chipsFit
        ? validPresets.filter((_, i) => chipsFit!.includes(i))
        : validPresets.filter((p, i) => i < CHIPS_SHOWN || (suggestCompact && isCompactPreset(p))),
  );
  const chipsHidden = $derived(!chipsExpanded ? validPresets.length - chipList.length : 0);
  const chipsToggle = $derived(chipsExpanded || chipsHidden > 0);
  /** ⋯ / Less. The toggle rides with the last chip, so expanding or
   *  collapsing re-creates it: hand focus to the new one. */
  async function toggleChips(e: MouseEvent) {
    const hadFocus = document.activeElement === e.currentTarget;
    preserveThread(() => (chipsExpanded = !chipsExpanded));
    if (!hadFocus) return;
    await tick();
    chipsRow?.querySelector<HTMLButtonElement>('[data-testid="conv-chips-more"]')?.focus();
  }
  // The project's own skills and commands join the built-ins in the New
  // layout (redesign 5.9), read once the draft starts a slash command.
  let projectCmds = $state<SlashCommand[]>([]);
  const slashDraft = $derived(draft.startsWith('/') && !/\s/.test(draft));
  // A Codex or Hermes session reads no `.claude/` commands (Codex runs a
  // skill as `$name`, not `/name`), so only its built-ins are offered.
  const builtinCmds = $derived(slashCommandsFor(agent));
  $effect(() => {
    // Another fleet's project is not read from here: its built-ins only.
    if (!slashDraft || agent === 'codex' || agent === 'hermes' || away) return;
    const id = session.id;
    void projectSkills(id).then((list) => {
      if (session.id === id && !session.fleet) projectCmds = list;
    });
  });
  const slashMatches = $derived(
    slashDismissedFor === draft ? [] : matchSlashCommands(draft, agent === 'codex' || agent === 'hermes' ? [] : projectCmds, builtinCmds),
  );
  // Ids for the combobox wiring, per panel instance so two panels never hand
  // the same id to assistive tech.
  const SLASH_LIST_ID = `conv-slash-list-${hlSuffix}`;
  const slashOptionId = (i: number) => `conv-slash-opt-${hlSuffix}-${i}`;
  const COMPOSER_HINT_ID = `conv-composer-hint-${hlSuffix}`;
  const history = $derived(
    promptHistory(
      conv,
      outgoing.filter((m) => m.kind === 'prompt').map((m) => m.text),
    ),
  );

  /** ArrowUp / ArrowDown recall. Returns true when the key was consumed. */
  function caretOnEdgeLine(dir: -1 | 1): boolean {
    if (!box) return true;
    return dir === -1
      ? box.value.lastIndexOf('\n', box.selectionStart - 1) === -1
      : box.value.indexOf('\n', box.selectionEnd) === -1;
  }

  function recall(dir: -1 | 1): boolean {
    if (histIndex === null) {
      if (dir === 1 || draft !== '' || history.length === 0) return false;
      histIndex = history.length - 1;
    } else {
      if (!caretOnEdgeLine(dir)) return false;
      const next = histIndex + dir;
      if (next < 0) return true;
      if (next >= history.length) {
        histIndex = null;
        draft = '';
        return true;
      }
      histIndex = next;
    }
    draft = history[histIndex];
    return true;
  }

  /** Edits the person made in the box (AutoContinueBar cancels on one). */
  let composerEdits = $state(0);
  function onComposerInput() {
    histIndex = null;
    suggestionTaken = '';
    composerEdits++;
  }
  const slashOpen = $derived(slashMatches.length > 0);

  // ── # link a task (G7.8) ──
  let taskLinks = $state.raw<TaskLink[] | null>(null);
  let taskIndex = $state(0);
  let taskDismissedFor = $state<string | null>(null);
  const taskQuery = $derived(linkTasks && !slashOpen ? taskLinkQuery(draft) : null);
  $effect(() => {
    if (taskQuery === null || taskLinks !== null || !linkTasks) return;
    taskLinks = [];
    void linkTasks().then((list) => (taskLinks = list));
  });
  const taskMatches = $derived(
    taskQuery === null || taskDismissedFor === draft ? [] : matchTaskLinks(taskQuery, taskLinks ?? []),
  );
  const taskOpen = $derived(taskMatches.length > 0);
  $effect(() => {
    if (taskIndex >= taskMatches.length) taskIndex = 0;
  });
  const TASK_LIST_ID = `conv-task-list-${hlSuffix}`;
  const taskOptionId = (i: number) => `conv-task-opt-${hlSuffix}-${i}`;

  function acceptTask(t: TaskLink) {
    draft = completeTaskLink(draft, t);
    taskDismissedFor = draft;
    histIndex = null;
    box?.focus();
  }
  // Keep the highlight inside the list as the prefix narrows it.
  $effect(() => {
    if (slashIndex >= slashMatches.length) slashIndex = 0;
  });

  /** A chip fills the box, or sends at once when it is an auto-send chip;
   *  Shift+click does the other one. A filled command does not pop the slash
   *  menu: the user picked it already. */
  function usePreset(p: ComposerPreset, sendNow: boolean) {
    // A gated composer (see `blockWhileBusy`) degrades Shift+click to a
    // plain click rather than swallowing it: the chip still fills the box,
    // the note under the box says why it did not go, and one press of Send
    // finishes the job once the turn ends. A disabled chip would take the
    // fill away too, and a silent no-op would say nothing at all.
    //
    // The same degrade applies while the session waits on an answer (see
    // `chipHold`), on every composer: an auto-send chip must not type into a
    // permission prompt.
    if (sendNow && !busyBlocked && !chipHold && writeBlocked === null) {
      void sendText(p.text.trim() || p.text);
      return;
    }
    chipHeld = sendNow && chipHold;
    draft = p.text;
    slashDismissedFor = draft;
    histIndex = null;
    box?.focus();
  }

  function acceptSlash(c: SlashCommand) {
    draft = completeSlashCommand(c);
    slashDismissedFor = draft;
    histIndex = null;
    box?.focus();
  }

  async function send() {
    const text = draft.trim();
    if (text) {
      await sendText(text, { fromDraft: true });
      return;
    }
    // Files with no text: a prompt of the attachment block alone. Never the
    // `key` kind an empty string would derive (a bare Enter).
    if (filesOnly && !busyBlocked) await sendText('', { fromDraft: true, kind: 'prompt' });
  }

  /** What a send IS, which is what decides the prefix, the attachments, the
   *  busy gate and whether a pending turn is recorded. Derived once, here,
   *  rather than re-tested as `startsWith('/')` at each of those four places
   *  — the accident that let a context paragraph ride in on a bare Enter.
   *
   *  - `key`     — a bare key press (the press_enter chip's `''`). Not a
   *                prompt at all: no prefix, no attachments, nothing pending,
   *                and never held by the BUSY gate, because it is the
   *                recovery path OUT of the stuck state that gate would be
   *                reading. Access is not a busy state: a key press is a pane
   *                write, so `writeBlocked` bars it like everything else.
   *  - `command` — a slash command. The REPL reads the line exactly as
   *                typed, so nothing may be glued to its nose.
   *  - `prompt`  — text Claude reads. The only kind the context prefix rides
   *                in front of, deliberately including a preset chip sent
   *                with Shift+click: the chip above the composer promises
   *                that everything this composer sends carries the context
   *                until it is dismissed, and "continue" needs that context
   *                more than a long typed prompt does. */
  type SendKind = 'key' | 'command' | 'prompt';
  const sendKind = (text: string): SendKind =>
    text === '' ? 'key' : text.startsWith('/') ? 'command' : 'prompt';

  /** Send `text` as-is. Empty text is a bare Enter (the press_enter chip):
   *  it lands in the REPL but is not a prompt, so it goes out directly and
   *  nothing is shown for it. Anything else goes into the outbox, which
   *  shows it at once and sends it in line — the box is free again the
   *  moment Enter is pressed. */
  async function sendText(text: string, opts: { fromDraft?: boolean; kind?: SendKind } = {}) {
    if (viewing !== null) return;
    // Before the key branch, not after it: every kind here ends in a pane
    // write, and the outbox's upload runs ahead of the routed send.
    if (writeBlocked !== null) return;
    const kind = opts.kind ?? sendKind(text);
    if (kind === 'key') {
      await sendKey();
      return;
    }
    if (kind === 'command' && runCommand?.(text)) {
      if (opts.fromDraft) draft = '';
      histIndex = null;
      box?.focus();
      return;
    }
    if (dialogUp && !busyBlocked) {
      // w13-3: never typed into a dialog. A draft stays in the box; a chip
      // or picker line fills it, the way a held chip does.
      if (!opts.fromDraft) {
        draft = text;
        slashDismissedFor = draft;
      }
      histIndex = null;
      box?.focus();
      return;
    }
    if (busyBlocked) {
      // F4: held, not refused; it goes when the turn ends.
      held = hold(held, text);
      if (opts.fromDraft) draft = '';
      histIndex = null;
      box?.focus();
      return;
    }
    chipHeld = false;
    // A pasted tile has an empty `path` (see attachments.ts): nothing ever
    // authorised it for the Rust allow-list, so it is never uploaded. It
    // stays in the tray with its own honest error rather than being spent
    // by a send it was never part of; the rest travel with the message.
    // Same for any other `error` tile — above all one Edit brought back from
    // a failed send (`NEEDS_REATTACH`): its allow-list entry is spent, so
    // uploading it again can only fail with "not attached by the user", and
    // that refusal would sink the whole message. It stays in the tray,
    // saying why it did not go, until the user attaches the file again.
    const going = attachments.filter((a) => a.path !== '' && a.state !== 'error');
    // The prefix rides in front of a `prompt` ONLY. Not a `command` —
    // `/clear` with a paragraph glued to its nose is not a command the REPL
    // runs (the outbox applies the same rule when it builds the body).
    const prefix = kind === 'prompt' ? promptPrefix : null;
    outbox.enqueue(
      { id: sKey, host_alias: session.host_alias, tmux_name: session.tmux_name, ...(sFleet ? { fleet: sFleet } : {}) },
      {
        kind,
        text,
        prefix,
        attachments: going,
        // How many turns already carry this exact text, so a repeat of an
        // earlier prompt ("continue") is not mistaken for the transcript
        // catching up. The outbox adds identical prompts still in line, and
        // zeroes it for a body with files (uploaded paths make it new).
        seen: carriedCount(conv, outboxBody({ kind, text, prefix })),
        // When the newest of those began: a lost send is settled only by
        // a turn after it, not by a repeat sent a moment before (w45-5).
        seenAt: lastCarriedAt(conv, outboxBody({ kind, text, prefix })),
      },
    );
    attachments = clearSent(
      attachments,
      new Set(going.map((a) => a.id)),
    );
    // The notes were about the tray that just went; they do not carry over.
    attachErrors = [];
    switchNotice = null;
    sendError = null;
    // Only the box's own text is spent by a send; a chip sent with
    // Shift+click leaves whatever the user was typing.
    if (opts.fromDraft) draft = '';
    histIndex = null;
    // The user's own message: show it, wherever the thread was scrolled.
    await tick();
    scrollToBottom();
    box?.focus();
  }

  /** The bare Enter the press_enter chip sends: straight into the pane, no
   *  bubble, never gated — it is the way out of the stuck state a gate
   *  would be reading. */
  async function sendKey() {
    // `writeBlocked` is composed of the hub's half and the access half; the
    // chip that calls this is disabled by it, and the keyboard path checks it
    // too — but the write itself is here, so the re-ask is here (multi-user
    // M1, F2b). A bare Enter into the pane is `send_prompt`, `drive`.
    if (sending || writeBlocked !== null) return;
    sending = true;
    sendError = null;
    const id = sKey;
    const r = await (sFleet
      ? sendPrompt(session.host_alias, session.tmux_name, '', { fleet: sFleet })
      : sendPrompt(session.host_alias, session.tmux_name, ''));
    sending = false;
    if (!session || sessionKey(session) !== id) return;
    if (!r.ok) sendError = errorText(r.error);
  }

  /** Take a failed message back into the box to change it. Text the user
   *  had started meanwhile is kept, after it. */
  function editOutgoing(id: string) {
    const back = outbox.edit(sKey, id);
    if (!back) return;
    draft = draft.trim() ? `${back.text}\n\n${draft}` : back.text;
    attachments = [...attachments, ...back.attachments];
    histIndex = null;
    box?.focus();
  }

  // Each delivered send is worth a read now rather than up to a poll
  // interval later: the transcript may already carry it, and a slash
  // command shows only through the read. Keyed on the outbox's stamp, so a
  // switch to a session with an older stamp is not a send.
  const sentStamp = $derived(lastSent?.stamp ?? null);
  let seenStamp: { sid: number; stamp: number | null } | null = null;
  $effect(() => {
    const stamp = sentStamp;
    const sid = sessionId;
    untrack(() => {
      const prev = seenStamp;
      seenStamp = { sid, stamp };
      if (prev === null || prev.sid !== sid || stamp === null || prev.stamp === stamp) return;
      if (viewing === null) void load();
    });
  });

  // A bubble that changes state (a failure grows a row of buttons) keeps the
  // thread pinned when it was.
  $effect(() => {
    void outgoing;
    untrack(() => {
      if (!atBottom) return;
      void tick().then(() => {
        if (atBottom) scrollToBottom();
      });
    });
  });

  function onComposerKey(e: KeyboardEvent) {
    // WebKit fires the composition-confirming Enter with isComposing false
    // and keyCode 229; treat it as composition too.
    if (e.isComposing || e.keyCode === 229) return;
    if (taskOpen) {
      const highlighted = taskMatches[taskIndex] ?? taskMatches[0];
      if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
        e.preventDefault();
        const n = taskMatches.length;
        taskIndex = (taskIndex + (e.key === 'ArrowDown' ? 1 : n - 1)) % n;
        return;
      }
      if (e.key === 'Tab' || (e.key === 'Enter' && !e.shiftKey && !e.altKey)) {
        e.preventDefault();
        acceptTask(highlighted);
        return;
      }
      if (e.key === 'Escape') {
        e.preventDefault();
        taskDismissedFor = draft;
        return;
      }
    }
    if (slashOpen) {
      const highlighted = slashMatches[slashIndex] ?? slashMatches[0];
      if (e.key === 'ArrowDown') {
        e.preventDefault();
        slashIndex = (slashIndex + 1) % slashMatches.length;
        return;
      }
      if (e.key === 'ArrowUp') {
        e.preventDefault();
        slashIndex = (slashIndex - 1 + slashMatches.length) % slashMatches.length;
        return;
      }
      if (e.key === 'Tab') {
        e.preventDefault();
        acceptSlash(highlighted);
        return;
      }
      if (e.key === 'Escape') {
        e.preventDefault();
        slashDismissedFor = draft;
        return;
      }
      // Enter on a partial name completes it; on the exact name it sends.
      if (e.key === 'Enter' && !e.shiftKey && !e.altKey && draft !== `/${highlighted.name}`) {
        e.preventDefault();
        acceptSlash(highlighted);
        return;
      }
    }
    // Recall only consumes an arrow it acted on; the slash menu's own arrow
    // handling ran above, and an unconsumed arrow keeps its caret movement.
    if ((e.key === 'ArrowUp' || e.key === 'ArrowDown') && !e.shiftKey && !e.altKey && !e.metaKey && !e.ctrlKey) {
      if (recall(e.key === 'ArrowUp' ? -1 : 1)) {
        e.preventDefault();
        return;
      }
    }
    if (e.key === 'ArrowRight' && !e.shiftKey && !e.altKey && !e.metaKey && !e.ctrlKey && suggestion) {
      e.preventDefault();
      suggestionTaken = `Filled with Claude's suggestion: ${suggestion}`;
      draft = suggestion;
      // As a chip click does: a suggestion that starts with `/` is text to
      // send, not a command being typed, so no slash menu opens over it.
      slashDismissedFor = draft;
      histIndex = null;
      return;
    }
    if (e.key !== 'Enter' || e.shiftKey || e.altKey) return;
    e.preventDefault();
    void send();
  }

  /** Ask for another window of turns and keep the view where it is: the
   *  older turns render above, so the scroll offset is corrected by the
   *  height they added. */
  async function loadOlder() {
    if (loadingOlder) return;
    loadingOlder = true;
    turnsWanted = (turnsWanted ?? CONV_TURNS_STEP) + CONV_TURNS_STEP;
    const before = scroller ? scroller.scrollHeight - scroller.scrollTop : 0;
    try {
      await load({ older: true });
    } finally {
      loadingOlder = false;
    }
    await tick();
    if (scroller) scroller.scrollTop = scroller.scrollHeight - before;
  }

  function scrollToBottom() {
    if (!scroller) return;
    scroller.scrollTop = scroller.scrollHeight;
    atBottom = true;
    unseen = 0;
    refreshCurrentTurnPos();
  }

  // Reading every row's rect is a forced layout, and a scroll fires dozens
  // of events per gesture: one pending frame collapses a flick into a single
  // measurement. `scrollFrameFor` is the session the pending frame measured,
  // so a switch that flushes it still writes the snapshot under the OUTGOING
  // session's id (`sessionId` is the incoming one by then).
  let scrollFrame: number | null = null;
  let scrollFrameFor: number | null = null;
  function afterScroll() {
    const id = scrollFrameFor;
    scrollFrame = null;
    scrollFrameFor = null;
    if (id === null || !scroller) return;
    if (id === sessionId) refreshCurrentTurnPos();
    rememberHere(id);
  }
  /** Run a pending measurement now — a session switch or an unmount, either
   *  of which would drop the frame and lose the last scroll. */
  function flushScroll() {
    if (scrollFrame === null) return;
    cancelAnimationFrame(scrollFrame);
    afterScroll();
  }
  function onScroll() {
    if (!scroller) return;
    atBottom = isPinned(scroller.scrollTop, scroller.clientHeight, scroller.scrollHeight);
    if (atBottom) unseen = 0;
    if (scrollFrame === null) {
      scrollFrameFor = sessionId;
      scrollFrame = requestAnimationFrame(afterScroll);
    }
  }
  // The panel is ONE instance for every session, so an unmount is the only
  // place a pending frame is lost for good.
  $effect(() => () => flushScroll());

  /** Run a mutation that changes the composer's height without moving the
   *  transcript under the reader. The composer is flex: 0 0 auto at the
   *  bottom of a column flex, so it grows by taking from the scroller. */
  export function preserveThread(mutate: () => void): void {
    const el = scroller;
    if (!el) {
      mutate();
      return;
    }
    const wasAtBottom = atBottom;
    const before = el.clientHeight;
    mutate();
    requestAnimationFrame(() => {
      if (wasAtBottom) {
        el.scrollTop = el.scrollHeight;
        return;
      }
      el.scrollTop += before - el.clientHeight;
    });
  }

  // ---- attachments -------------------------------------------------------
  //
  // The composer holds the list; the limits, the naming and every rejection
  // sentence live in `attachments.ts`. Only two origins can ever produce a
  // path the Rust side will read or upload: the OS picker
  // (`pick_attachments` authorises its own result) and an OS drop (the Tauri
  // window event puts the paths on the allow-list before the webview sees
  // anything). A pasted file has neither, and `addFiles` says so.

  // (`attachments` is declared beside `draft`, above: Send reads both.)
  // Keep the tray across tab switches and session switches, beside the
  // draft (review w13-6): the panel unmounts on the Terminal tab.
  $effect(() => {
    if (draftFor !== null) rememberTray(draftFor, attachments);
  });
  // A move carried the shown session's tray to its new row (`takeTray`):
  // the tiles leave this box too, or a kept source would still send them
  // (spending the picked paths' one-use allow-list entries) and the effect
  // above would write them back under the source.
  $effect(() =>
    onTrayTaken((id) => {
      if (id === draftFor) attachments = [];
    }),
  );
  // Send later (gap plan G2.7, the FormsSession board's "composer › Send
  // later"): the draft goes into the session's prompt queue with a time
  // (G1.8). Its own question: `queue_prompt`, `drive` like a send. Text
  // only, so a tray with files keeps them for a send now.
  let sendLaterOpen = $state(false);
  /** Bumped when a prompt is scheduled, so the Scheduled row reads again. */
  let scheduledKey = $state(0);
  // Context help (`context_help.ts`): ask Haiku about the draft, with the
  // earlier prompts (the ↑ recall list) and the commands the box accepts as
  // context. `session_context_help` runs it on the hub when paired, so a
  // session shared at `answer` or `drive` has it too; a watcher does not.
  let helpOpen = $state(false);
  /** Writing help's "Context help" toggle, off by default. */
  const helpOn = $derived(!away && $hubGated(SETTING_KEYS.workContextHelp));
  let helpCommands = $state<string[]>([]);
  const helpBlocked = $derived(
    hubActionBlocked('session_context_help', $hubStatus, $hubConnection) ??
      $sessionBlocked(session, 'session_context_help'),
  );
  function openHelp() {
    helpOpen = true;
    tuneOpen = false;
    const id = session.id;
    void projectSkills(id).then((list) => {
      if (session.id === id) helpCommands = matchSlashCommands('/', list).map(commandLine);
    });
  }
  // The prompt tuner (`prompt_tune.ts`): a model rewrites the draft for the
  // agent, with the same context as help; the rewrite goes in the box only
  // on the person's "Use this", never sent. `session_prompt_tune`, routed.
  let tuneOpen = $state(false);
  /** Writing help's "Prompt tuner" toggle, off by default. */
  const tuneOn = $derived(!away && $hubGated(SETTING_KEYS.workPromptTune));
  const tuneBlocked = $derived(
    hubActionBlocked('session_prompt_tune', $hubStatus, $hubConnection) ??
      $sessionBlocked(session, 'session_prompt_tune') ??
      // Review w30-8: nothing to tune yet (the phone hides Tune too). An open
      // tuner keeps its button, so it can still be closed.
      (!tuneOpen && draft.trim() === '' ? 'Type a draft to tune first' : null),
  );
  function openTune() {
    tuneOpen = true;
    helpOpen = false;
    const id = session.id;
    void projectSkills(id).then((list) => {
      if (session.id === id) helpCommands = matchSlashCommands('/', list).map(commandLine);
    });
  }
  function runTune(ask: string, from: string = draft) {
    const blocked = $sessionBlocked(session, 'session_prompt_tune');
    if (blocked) return Promise.resolve({ ok: false as const, error: { code: 'E_FORBIDDEN', message: blocked } });
    return tuneComposerPrompt(session.id, { draft: from, history, commands: helpCommands }, ask);
  }
  function askHelp(question: string) {
    // The grant can narrow while the panel is open: ask again at the call.
    const blocked = $sessionBlocked(session, 'session_context_help');
    if (blocked) return Promise.resolve({ ok: false as const, error: { code: 'E_FORBIDDEN', message: blocked } });
    return askComposerHelp(session.id, { line: draft, history, commands: helpCommands }, question);
  }
  const sendLaterBlocked = $derived(
    viewing !== null
      ? 'Viewing an earlier conversation — go back to current to send.'
      : away
        ? AWAY_ONLY
        : (hubActionBlocked('queue_prompt', $hubStatus, $hubConnection) ?? $sessionBlocked(session, 'queue_prompt')),
  );
  const sendLaterWhy = $derived(
    sendLaterBlocked ??
      (attachments.length > 0 ? 'Send later carries text only: send the files now, or remove them first' : null),
  );
  let attachErrors = $state<string[]>([]);
  /** dragleave fires for every child, so DOM nesting is counted, not flagged. */
  let dragDepth = $state(0);
  /** The veil's other source: Tauri's drag-drop event, hit-tested against the
   *  shell. Kept apart from `dragDepth` because the two arrive independently
   *  and neither can clear the other's state. */
  let dragOverShell = $state(false);
  let shellEl = $state<HTMLDivElement | null>(null);
  // `attachBlocked` (access, and no tray for another fleet's session), not
  // `writeBlocked`: staging a file is local, and an offline hub link is no
  // reason to refuse the drop (see the gate above).
  const dragging = $derived(attachBlocked === null && (dragDepth > 0 || dragOverShell));

  /**
   * Every sentence the composer owes the user about attaching: the
   * rejections `addFiles` returned, plus the per-tile errors — a pasted
   * file's above all, which would otherwise live only in a tooltip and read
   * as a bare red square. Deduped: the same sentence twice says nothing
   * twice (and `{#each}` needs the key to be unique).
   */
  const attachNotes = $derived([
    ...new Set([
      ...attachErrors,
      ...attachments.flatMap((a) => (a.state === 'error' && a.error ? [a.error] : [])),
    ]),
  ]);

  function hasFiles(dt: DataTransfer | null): boolean {
    return !!dt && Array.from(dt.types).includes('Files');
  }

  async function attach(picked: PickedFile[]) {
    // The one place the access gate has to hold for attachments: the OS
    // picker, Tauri's drop and a paste all funnel through here. A file
    // accepted into the tray is a file `outbox.ts` scps onto the owner's host
    // with `upload_attachments` — no hub in the path — the moment anything is
    // sent, so this is the gate, not the Send button (see `writeBlocked`).
    if (attachBlocked !== null) return;
    const { next, rejected } = addFiles(attachments, picked);
    // Appended, not replaced: two gestures that each rejected a file owe the
    // user two sentences. `attachNotes` dedupes, so a repeat says it once,
    // and a send clears the lot.
    attachErrors = [...attachErrors, ...rejected];
    preserveThread(() => (attachments = next));
    // `pasted` is belt and braces: addFiles already lands a pasted entry as
    // `error`, never `reading`. Previewing one would come back E_FORBIDDEN
    // (no path was ever authorised) and replace an honest sentence with a
    // permission error.
    // The tray's session: by the time a preview lands the person may be on
    // another session, or on the Terminal tab (this panel gone), and the
    // tile then waits in `composerTrays` — it must not stay "reading".
    const owner = draftFor;
    for (const a of next.filter((x) => !x.pasted && x.state === 'reading')) {
      const r = await invokeCmd<string | null>('attachment_preview', { path: a.path });
      const withPreview = (list: Attachment[]) =>
        list.map((x) =>
          x.id !== a.id
            ? x
            : r.ok
              ? // null is an ordinary answer: not an inlineable image, or over
                // 2 MiB. The tile falls back to its extension, not to an error.
                { ...x, thumb: r.value, state: 'ready' as const }
              : { ...x, state: 'error' as const, error: errorText(r.error) },
        );
      if (owner !== null) rememberTray(owner, withPreview(composerTrays.get(owner) ?? []));
      if (owner === draftFor) attachments = withPreview(attachments);
    }
  }

  /** The tile is the 44px control; the 18px × on it is a pointer shortcut.
   *  Backspace and Delete are what a composer's attachment chip does
   *  everywhere else, and without them the only way to remove one is that
   *  sub-24px button. */
  function onTileKey(e: KeyboardEvent, id: string) {
    if (e.key !== 'Backspace' && e.key !== 'Delete') return;
    e.preventDefault();
    removeAttachment(id);
  }

  function removeAttachment(id: string) {
    preserveThread(() => (attachments = attachments.filter((a) => a.id !== id)));
  }

  async function pickFiles() {
    // The button is disabled; this is the keyboard/programmatic path, kept
    // from opening a native dialog whose result `attach` would then drop.
    if (attachBlocked !== null) return;
    const r = await invokeCmd<PickedFile[]>('pick_attachments', {});
    if (r.ok) await attach(r.value ?? []);
    else attachErrors = [errorText(r.error)];
  }

  function onShellDragEnter(e: DragEvent) {
    if (!hasFiles(e.dataTransfer)) return;
    e.preventDefault();
    e.stopPropagation();
    dragDepth++;
  }
  function onShellDragOver(e: DragEvent) {
    if (!hasFiles(e.dataTransfer)) return;
    e.preventDefault();
    e.stopPropagation();
    if (e.dataTransfer) e.dataTransfer.dropEffect = 'copy';
  }
  function onShellDragLeave() {
    dragDepth = Math.max(0, dragDepth - 1);
  }
  /**
   * The DOM drop carries NO usable file: in a WKWebView a dropped `File` has
   * no filesystem path, and a path is the only thing the Rust allow-list
   * matches on. So this handler exists for one reason — to stop the event
   * reaching App.svelte's window-level guard, which would otherwise let the
   * webview navigate to `file://` and take the whole app state with it. The
   * paths arrive on Tauri's own drag-drop event instead (see below).
   */
  function onShellDrop(e: DragEvent) {
    e.preventDefault();
    e.stopPropagation();
    dragDepth = 0;
  }

  function pointInShell(position: { x: number; y: number }): boolean {
    // `.view-slot` is `position: absolute; inset: 0`, so App.svelte's Hosts
    // and Assets overlays cover a panel that is still mounted and still laid
    // out at these very coordinates. Without this, a drop while one of them
    // is open attaches a file under an opaque overlay — the veil drawn
    // beneath it, the user seeing nothing happen.
    if (!visible || !shellEl) return false;
    // In logical pixels through `dropPoint`: as delivered on macOS and Linux,
    // divided by the scale factor on Windows (see geometry.ts).
    const { x, y } = dropPoint(position);
    return pointInRect(x, y, shellEl.getBoundingClientRect());
  }

  /**
   * Measures dropped paths in Rust (`attachment_describe`) before attaching
   * them — Tauri's drag-drop event carries paths only, with no size, so
   * without this round trip a dropped file would sail past `addFiles`'s
   * `MAX_BYTES`/`MAX_TOTAL` the way a picked one never can. A failure (an
   * expired allow-list entry, most likely) is shown the same way a failed
   * pick is, rather than falling back to an unmeasured attachment.
   */
  // `attachment_describe` leaves out a folder, a file that is gone or cannot
  // be read, and a name with a line break in it, and does not say which
  // (review r4 w04-4): the note names them all, never only the folder.
  const leftOutNote = (n: number) =>
    `Left out ${n === 1 ? '1 item' : `${n} items`} that can't be attached: a folder (zip it first), or a file that is gone, unreadable or has a line break in its name.`;

  async function describeDroppedPaths(paths: string[]) {
    // The tray these paths were dropped on: the person may be on another
    // session by the time an answer lands, and its composer owes them no
    // note about this drop.
    const owner = draftFor;
    const r = await invokeCmd<PickedFile[]>('attachment_describe', { paths });
    if (owner !== draftFor) return;
    if (!r.ok) {
      attachErrors = [errorText(r.error)];
      return;
    }
    const got = r.value ?? [];
    await attach(got);
    if (got.length < paths.length && owner === draftFor) attachErrors = [...attachErrors, leftOutNote(paths.length - got.length)];
  }

  function onDroppedPaths(paths: string[]) {
    if (paths.length === 0) return;
    // Ahead of `attachment_describe`: no veil was drawn for this drop (see
    // `dragging`), so nothing should measure the files either.
    if (attachBlocked !== null) return;
    // These paths are already on the Rust allow-list — `lib.rs` recorded them
    // from this very event before the webview heard about it.
    const real = paths.filter((p) => p !== '');
    if (real.length === 0) return;
    void describeDroppedPaths(real);
  }

  /**
   * Tauri's drag-drop event: the only place the webview learns a dropped
   * file's path, and the same event the backend authorises those paths from.
   * Hit-tested against the shell, the way TerminalView hit-tests its grid, so
   * a drop anywhere else in the window does nothing at all.
   */
  $effect(() => {
    let unlisten: (() => void) | null = null;
    let disposed = false;
    void getCurrentWebview()
      .onDragDropEvent((event) => {
        const p = event.payload;
        if (p.type === 'enter' || p.type === 'over') {
          dragOverShell = pointInShell(p.position);
        } else if (p.type === 'leave') {
          dragOverShell = false;
        } else if (p.type === 'drop') {
          const over = pointInShell(p.position);
          dragOverShell = false;
          dragDepth = 0;
          if (over) onDroppedPaths(p.paths ?? []);
        }
      })
      .then((fn) => {
        if (disposed) fn();
        else unlisten = fn;
      })
      // Subscribing can reject (no Tauri host, a webview torn down
      // mid-call). Dropping the drag-drop feed costs the drop target, not
      // the panel — so it must not surface as an unhandled rejection.
      .catch(() => {});
    return () => {
      disposed = true;
      unlisten?.();
    };
  });

  function onComposerPaste(e: ClipboardEvent) {
    const dt = e.clipboardData;
    if (!dt || dt.files.length === 0) return;
    // A file paste is an attach by another gesture. Returning before
    // `preventDefault` leaves the event alone, which is right: the box is
    // disabled in this state and a file paste puts no text in it anyway.
    if (attachBlocked !== null) return;
    // A rich-text paste carries both; the text half wins.
    if (dt.getData('text/plain').trim().length > 0) return;
    e.preventDefault();
    void attach(
      Array.from(dt.files).map((f) => ({
        // Deliberately empty: clipboard bytes have no filesystem path, and
        // `addFiles` keys the "not supported yet" tile off exactly that.
        path: '',
        name: f.name === 'image.png' ? pastedName(new Date()) : f.name,
        size: f.size,
        kind: f.type.startsWith('image/') ? ('image' as const) : ('binary' as const),
      })),
    );
  }

  /** Open a tool group when it becomes the running turn's last group; never
   *  close one, and never re-open one the user closed while it stays the
   *  running group, so manual toggles survive transcript refreshes. */
  function autoOpen(node: HTMLDetailsElement, arg: { on: boolean; single: boolean }) {
    // A lone call has no group to fold: always open. When a second call
    // joins, the group stays open (the user was looking at that line).
    if (arg.on || arg.single) node.open = true;
    let prev = arg.on;
    return {
      update(next: { on: boolean; single: boolean }) {
        if ((next.on && !prev) || next.single) node.open = true;
        prev = next.on;
      },
    };
  }

  const CMD_CLAMP_LINES = 8;
  const isLongOutput = (out: string) => out.split('\n').length > CMD_CLAMP_LINES;

  /** Grow the box with its content, chat-composer style, so a long prompt
   *  stays visible while it is typed. The CSS min/max-height are the floor
   *  and the ceiling; past the ceiling the box scrolls. */
  function autoGrow(node: HTMLTextAreaElement, _value: string) {
    const fit = () => {
      node.style.height = 'auto';
      const h = node.scrollHeight;
      // 0 means nothing measurable (jsdom, a detached or hidden node): an
      // explicit 0px would collapse the composer, so leave the CSS alone.
      if (h > 0) node.style.height = `${h}px`;
      else node.style.removeProperty('height');
    };
    fit();
    return { update: fit };
  }

  function togglePrompt(key: string) {
    const next = new Set(expanded);
    if (next.has(key)) next.delete(key);
    else next.add(key);
    expanded = next;
  }

  // The fork worktree sheet (Task 7): records the anchor and opens
  // <ForkSheet>, which calls the backend itself. `anchor` is the fork's
  // truncation anchor: `null` keeps the whole transcript.
  let forkAnchor = $state<string | null>(null);
  let forkOpen = $state(false);

  function openForkSheet(anchor: string | null) {
    // The sheet itself calls `rewind_conversation` (mode `fork`), so the gate
    // belongs in front of it too and not only on the button that opens it: a
    // sheet left open across a revoke would still have a live Fork in it.
    if (rewindBlocked !== null) return;
    forkAnchor = anchor;
    forkOpen = true;
  }

</script>

{#snippet promptChips(chips: PromptChip[])}{#if chips.length}<div class="prompt-chips" data-testid="conv-prompt-chips"
      >{#each chips as c, k (k)}<span class="prompt-chip" data-kind={c.kind} title={chipTitle(c)}>{chipLabel(c)}</span>{/each}</div
    >{/if}{/snippet}

{#snippet promptBody(text: string)}{#if refs}{#each refSegments(text, refs) as seg, k (k)}{#if seg.ref}<button
          type="button"
          class="ref-chip"
          data-testid="conv-ref"
          data-kind={seg.ref.kind}
          title={seg.ref.kind === 'host' ? `Open host ${seg.ref.alias}` : seg.ref.kind === 'task' ? `Open ${seg.ref.key}` : `Open ${seg.ref.label}`}
          onclick={() => onOpenRef?.(seg.ref!)}>{seg.text}</button
        >{:else}{seg.text}{/if}{/each}{:else}{text}{/if}{/snippet}

<div class="conversation-panel" class:chat-look={chatLook} data-testid="conversation-panel" bind:this={root}>
  <ConversationHeader
    {session}
    {conversations}
    {viewing}
    {lastEvent}
    {newerAvailable}
    onSelect={select}
    bind:this={header}
    {findOpen}
    findDisabled={!threadShown}
    {findQuery}
    {findCount}
    matchCount={matches.length}
    {turnEntries}
    {turnsOpen}
    {nowMs}
    onFindOpen={() => void openFind()}
    onFindClose={closeFind}
    onFindInput={(q) => {
      findQuery = q;
      findIndex = 0;
    }}
    {onFindKey}
    onFindStep={stepFind}
    onTurnsToggle={() => (turnsOpen = !turnsOpen)}
    onPickTurn={pickTurn}
    {bgGroups}
    {backgroundOpen}
    onBackgroundToggle={() => (backgroundOpen = !backgroundOpen)}
    onPickBackground={openBackground}
  />
  {#if viewing !== null}
    <div class="viewing" data-testid="conv-viewing-banner">
      Viewing an earlier conversation · <button type="button" class="linkish" data-testid="conv-back-current" onclick={() => select(null)}>Back to current</button>
    </div>
  {:else if switchNotice && noticeSource}
    <div class="switch-notice" data-testid="conv-switch-notice" role="status">
      New conversation{#if noticeSource !== 'unknown'}{` (${SOURCE_LABELS[noticeSource]})`}{/if} ·
      <button type="button" class="linkish" data-testid="conv-view-previous" onclick={viewPrevious}>View previous</button>
      <button type="button" class="dismiss" aria-label="Dismiss" data-testid="conv-switch-dismiss" onclick={() => (switchNotice = null)}>×</button>
    </div>
  {/if}
  <!-- The debug devices this session holds or waits for; nothing when none. -->
  {#if !away}<SessionDevices {session} />{/if}
  <div class="thread-area">
  {#if bgEntry}
    <BackgroundDetail entry={bgEntry} onBack={() => (background = null)} onOpenSession={goToSession} />
  {:else if starting && empty && !(outgoing.length > 0 && viewing === null)}
    <div class="empty-state" data-testid="conv-starting">
      <PulseSteps
        pulse={sessionPulse(session)}
        title="Starting {session.friendly_name ?? session.tmux_name} on {session.host_alias}"
      />
    </div>
  {:else if empty && !(outgoing.length > 0 && viewing === null)}
    <div class="empty-state" data-testid="conv-empty-state">
      <p class="empty-title" data-testid="conv-empty">{empty}</p>
      {#if emptyHint}<p class="empty-hint">{emptyHint}</p>{/if}
    </div>
  {:else if loading}
    <!-- Review r13 (step 10.6, MobileStates' conversation skeleton): nothing
         for the first 400 ms, then a skeleton; the text no longer flashes on
         every session switch. -->
    <div class="conv-loading" data-testid="conv-loading">
      <Skeleton rows={4} label="Loading conversation" />
    </div>
  {:else}
    <!-- A scrollable region has to be in the tab order, or the transcript
         can only be scrolled with a pointer; being focusable is also what
         lets Cmd/Ctrl+F find from inside the thread. The rule below does
         not know about scroll containers, which are the documented
         exception: a region that scrolls must be focusable. -->
    <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
    <div
      class="scroller"
      data-testid="conv-scroller"
      role="region"
      aria-label="Conversation transcript"
      tabindex="0"
      bind:this={scroller}
      onscroll={onScroll}
    >
      <div class="thread">
        {#if errorMsg && !empty}
          <div class="error-row">
            <span class="err" data-testid="conv-error">{errorMsg}</span>
            <button type="button" class="btn btn--quiet is-bounded" data-testid="conv-retry" onclick={() => void load()}>Retry</button>
          </div>
        {/if}
        {#if conv?.truncated}
          <p class="muted truncated">
            Older turns not shown{#if (turnsWanted ?? CONV_TURNS_STEP) < CONV_MAX_TURNS}
              ·
              <button type="button" class="linkish" data-testid="conv-load-older" disabled={loadingOlder} onclick={() => void loadOlder()}
                >{#if loadingOlder}<Loader name="comet" size={12} class="inline-loader" />Loading…{:else}Load older{/if}</button
              >{/if}
          </p>
        {/if}
        {#if conv}
          {#each thread as row, ri (threadKeys[ri])}
            {@const key = rowKey(row)}
            {@const day = daySeparators ? daySeparator(thread, ri, nowMs) : null}
            {#if day}<div class="day-sep" data-testid="conv-day-separator" role="separator" aria-label={day}><span>{day}</span></div>{/if}
            {#if row.kind === 'event'}
              <div
                class="event"
                data-testid="conv-event"
                data-tone={row.event.tone}
                data-row-key={key}
                data-match={matchKeys.has(key) || undefined}
                data-current-match={currentMatch === key || undefined}
              >
                <span class="label">{row.event.label}</span>{#if row.event.detail}<span class="detail">{row.event.detail}</span>{/if}<time datetime={new Date(row.event.at * 1000).toISOString()}>{shortAge(row.event.at, Math.floor(nowMs / 1000))}</time>
              </div>
            {:else}
            {@const turn = row.turn}
            {@const i = row.index}
            {@const isLast = i === conv.turns.length - 1}
            {@const turnRunning = isLast && indicatorKind === 'working'}
            {@const turnLive = isLast && indicatorKind !== null}
            {@const groups = groupsOf(turn.items)}
            {@const replyText = groups.flatMap((x) => (x.kind === 'text' ? [x.text] : [])).join('\n\n')}
            {@const duration = turnRunning ? null : turnDuration(turn.at, turn.ended_at)}
            {@const fleet = chatLook ? parseFleetPrompt(turn.prompt) : null}
            {#if showDivider && turnAnchor(turn) === dividerAnchor}
              <div class="new-divider" data-testid="conv-new-divider" role="separator" aria-label="New since you last looked"><span>New</span></div>
            {/if}
            <section
              class="turn"
              data-row-key={key}
              data-match={matchKeys.has(key) || undefined}
              data-current-match={currentMatch === key || undefined}
            >
              {#if fleet}
                <!-- Thread room: fleet's own prompt (`[fleet events]` /
                     `[fleet]`, fleet_events.ts) is not the person talking:
                     one folded line that opens into the events. -->
                <details class="fleet-events" data-testid="conv-fleet-events">
                  <summary
                    ><span class="fe-rule" aria-hidden="true"></span><span class="fe-line">{fleetLine(fleet)}</span
                    >{#if turn.at}<time datetime={turn.at}>{relativeTime(turn.at, nowMs)}</time>{/if}<span class="fe-rule" aria-hidden="true"
                    ></span></summary
                  >
                  <ul class="fe-list">
                    {#each fleet.events as e, k (k)}
                      {@const sid = e.sessionId}
                      <li data-testid="conv-fleet-event">
                        {#if sid != null && onOpenRef && liveIds.has(sid)}
                          <button
                            type="button"
                            class="fe-open"
                            data-testid="conv-fleet-event-open"
                            title="Open this session beside the chat"
                            onclick={() => onOpenRef?.({ kind: 'session', id: sid, label: e.text })}>{e.text}</button
                          >
                        {:else}{e.text}{/if}
                      </li>
                    {/each}
                    {#if fleet.more > 0}<li class="fe-more">… and {fleet.more} more</li>{/if}
                  </ul>
                </details>
              {:else if turn.prompt !== null}
                <!-- The hub's untrusted-sender line names who wrote it: a
                     federation address reads by the fleet this window knows
                     it as, and opens there when that fleet shows it. -->
                {@const marked = splitMarker(turn.prompt)}
                <!-- The person's own words, with what the app put in front
                     of them (context, mission, a dashboard to change) as
                     chips: prompt_parts.ts. -->
                {@const parts = marked.from ? { chips: [], text: marked.text } : promptParts(marked.text)}
                {@const long = isLongPrompt(parts.text)}
                <div class="prompt" data-testid="conv-prompt">
                  <div class="prompt-head">
                    {#if marked.from}
                      {@const sender = fleetAddress(marked.from, $fleets)}
                      {@const at = fleetSessionAt(marked.from, $fleets, $fleetRows)}
                      <span class="who" data-testid="conv-prompt-from"
                        >from {#if at}<button type="button" class="linkish" onclick={() => openFleetSession(at.fleet, at.id)}
                            >{sender.text}</button
                          >{:else}{sender.text}{/if} · untrusted</span
                      >
                    {:else}
                      <span class="who" class:other={turn.author && !turn.author.mine} data-testid="conv-prompt-who"
                        >{promptWho(turn.author)}</span
                      >
                    {/if}
                    <span class="head-right">
                      <span class="copy-slot"><CopyButton text={turn.prompt} label="Copy prompt" /></span>
                      {#if turn.at}
                        <time datetime={turn.at} title={new Date(turn.at).toLocaleString()}
                          >{relativeTime(turn.at, nowMs)}</time
                        >
                      {/if}
                    </span>
                  </div>
                  {#if !marked.from && turn.author && !turn.author.mine}
                    <!-- The chat look hides the head until hover: a colleague's
                         name is said inside the bubble instead. -->
                    <span class="who other in-bubble" data-testid="conv-prompt-colleague">{promptWho(turn.author)}</span>
                  {/if}
                  {@render promptChips(parts.chips)}
                  <div
                    class="prompt-text"
                    class:clamped={long && !expanded.has(turnKey(turn, i))}
                    style:--clamp-lines={PROMPT_CLAMP_LINES}
                  >{@render promptBody(parts.text)}</div>
                  {#if long}
                    <button type="button" class="linkish" data-testid="conv-prompt-toggle" onclick={() => togglePrompt(turnKey(turn, i))}
                      >{expanded.has(turnKey(turn, i)) ? 'Show less' : 'Show more'}</button
                    >
                  {/if}
                </div>
              {/if}
              {#if turn.reminders?.length}
                <details class="reminders" data-testid="conv-reminders">
                  <summary
                    >{turn.reminders.length === 1
                      ? 'system reminder'
                      : `${turn.reminders.length} system reminders`}</summary
                  >
                  {#each turn.reminders as r, k (k)}
                    <pre class="reminder-body" data-testid="conv-reminder-body">{r}</pre>
                  {/each}
                </details>
              {/if}
              <div class="reply" class:has-mark={chatLook && groups.length > 0}>
                {#if chatLook && groups.length > 0}<span class="reply-mark" aria-hidden="true"><OrbitMark size={22} label={null} /></span>{/if}
                {#each groups as g, j (j)}
                  {#if g.kind === 'text'}
                    <div class="text" data-testid="conv-text">
                      <RichText
                        source={g.text}
                        sessionId={cardsAct ? session.id : null}
                        fleet={sFleet ?? null}
                        answered={!isLast}
                        result={taskResult}
                        resultTitle={session.work?.title ?? ''}
                        onOpenTask={(id) => showTaskInWorkView(`item:${id}`)}
                        onResultChanged={() => void loadTaskResult(session.id, workLinkId !== null)}
                      />
                    </div>
                  {:else if g.kind === 'tools'}
                    <!-- One structure for a lone call and a folded group, so a
                         line keeps its component (open detail, cache) when a
                         second call joins it. A lone call's group is always
                         open with its summary hidden. -->
                    {@const single = !chatLook && g.tools.length === 1}
                    {@const parts = toolGroupParts(g.tools)}
                    <details
                      class="tools"
                      class:single
                      class:has-err={g.tools.some((t) => t.error)}
                      use:autoOpen={{ on: !chatLook && turnRunning && j === groups.length - 1, single }}
                      data-testid={single ? undefined : 'conv-tools'}
                    >
                      <summary aria-hidden={single || undefined} tabindex={single ? -1 : undefined} title={chatLook ? parts.main : undefined}
                        >{chatLook ? workedOn(g.tools.length) : parts.main}{#if parts.failed}<span class="failed-count"> · <span class="pill">{parts.failed}</span></span>{/if}</summary
                      >
                      <div class="tools-body">
                        {#each g.tools as line, k (k)}
                          <ToolLine {line} sessionId={session.id} fleet={sFleet} claudeSessionId={detailCid} {nowMs} live={turnLive} />
                        {/each}
                      </div>
                    </details>
                  {:else if g.kind === 'compact'}
                    <details class="compact" data-testid="conv-compact">
                      <summary>Compacted ({g.trigger ?? 'unknown'}){#if g.pre_tokens}{` · was ${formatTokens(g.pre_tokens)} tokens`}{/if}</summary>
                      {#if g.summary}<Markdown source={g.summary} />{:else}<p class="muted">Summary not in the loaded tail.</p>{/if}
                    </details>
                  {:else if g.kind === 'command'}
                    {@const cmdKey = `cmd:${turnKey(turn, i)}:${j}`}
                    {@const longOut = g.output !== null && isLongOutput(g.output)}
                    <div class="command" data-testid="conv-command">
                      <code>{g.name}{g.args ? ` ${g.args}` : ''}</code>
                      {#if g.output}
                        <pre
                          class="command-out"
                          class:clamped={longOut && !expanded.has(cmdKey)}
                          style:--clamp-lines={CMD_CLAMP_LINES}>{g.output}</pre>
                        {#if longOut}
                          <button type="button" class="linkish" data-testid="conv-command-toggle" onclick={() => togglePrompt(cmdKey)}
                            >{expanded.has(cmdKey) ? 'Show less' : 'Show more'}</button
                          >
                        {/if}
                      {/if}
                    </div>
                  {:else if g.kind === 'bash'}
                    {@const bashKey = `bash:${turnKey(turn, i)}:${j}`}
                    {@const out = [g.stdout, g.stderr].filter((o) => o !== null).join('\n')}
                    {@const longOut = out !== '' && isLongOutput(out)}
                    <div class="command" data-testid="conv-bash">
                      <code><span class="bang">!</span>{g.command}</code>
                      {#if out !== ''}
                        <pre
                          class="command-out"
                          class:err={g.stdout === null && g.stderr !== null}
                          class:clamped={longOut && !expanded.has(bashKey)}
                          style:--clamp-lines={CMD_CLAMP_LINES}>{out}</pre>
                        {#if longOut}
                          <button type="button" class="linkish" data-testid="conv-bash-toggle" onclick={() => togglePrompt(bashKey)}
                            >{expanded.has(bashKey) ? 'Show less' : 'Show more'}</button
                          >
                        {/if}
                      {/if}
                    </div>
                  {:else if g.kind === 'harness'}
                    <details class="harness" data-testid="conv-harness">
                      <summary>{g.tag}</summary>
                      <pre class="harness-body">{g.body}</pre>
                    </details>
                  {:else if g.kind === 'interrupt'}
                    <div class="interrupt" data-testid="conv-interrupt">Interrupted{g.during_tool ? ' during a tool call' : ''}</div>
                  {:else if g.kind === 'notification'}
                    {@const target = entryForNotification(g)}
                    {#snippet noteBody(n: Extract<ConvGroup, { kind: 'notification' }>)}
                      <span class="note-mark" aria-hidden="true">{notificationMark(n.status)}</span>
                      <span class="note-label">{notificationLabel(n)}</span>
                      {#if n.at}<time class="note-time" datetime={n.at}>{relativeTime(n.at, nowMs)}</time>{/if}
                    {/snippet}
                    {#if target}
                      <button
                        type="button"
                        class="notification clickable"
                        data-testid="conv-notification"
                        data-tone={notificationTone(g.status)}
                        onclick={() => openBackground(target)}
                      >
                        {@render noteBody(g)}
                      </button>
                    {:else}
                      <div class="notification" data-testid="conv-notification" data-tone={notificationTone(g.status)}>
                        {@render noteBody(g)}
                      </div>
                    {/if}
                  {:else if g.kind === 'subagent'}
                    {@const bg = entryForSubagent(g.id)}
                    <SubagentBlock item={g} {nowMs} live={turnLive} onOpen={bg ? () => openBackground(bg) : undefined} />
                  {/if}
                {/each}
                {#if duration || replyText}
                  <!-- One footer per turn, in the flow: the duration and the
                       reply's actions. Copy takes every text block of the
                       reply, in order. -->
                  <div class="reply-footer" data-testid="conv-reply-footer">
                    {#if duration}
                      <div class="duration" data-testid="conv-duration" title="From the prompt to the reply's last entry">{duration}</div>
                    {/if}
                    {#if replyText}
                      <div class="footer-actions">
                        <!-- Fork / Rewind / Retry always act on the session's
                             CURRENT conversation, but `conv` here is the one
                             being viewed (`viewing ?? session.claude_session_id`).
                             While an earlier conversation is on screen the
                             anchors are read off the wrong transcript — Fork
                             would fork the current one in full, Rewind would
                             either miss the anchor or find the same uuid in the
                             current transcript and rewind it at a point read
                             off another conversation. So the three backend
                             actions are unsupported here, exactly as the
                             composer is disabled; `replyActionsFor` leaves Copy
                             and Quote, which are about the text on screen. -->
                        <ReplyActions
                          turns={conv.turns}
                          index={i}
                          truncated={conv.truncated}
                          text={replyText}
                          sessionId={sKey}
                          hostAlias={session.host_alias}
                          tmuxName={session.tmux_name}
                          supported={viewing === null && !away}
                          accessBlocked={rewindShareBlocked}
                          onFork={(anchor) => openForkSheet(anchor)}
                        />
                      </div>
                    {/if}
                  </div>
                {/if}
              </div>
            </section>
            {/if}
          {/each}
        {/if}
        {#if viewing === null}
          {#each outgoing as m (m.id)}
            {@const held = isHeld(outgoing, m.id)}
            {@const r = receipt(m, held, nowMs)}
            {@const parts = promptParts(m.prefix && m.kind === 'prompt' ? `${m.prefix}\n\n${m.text}` : m.text)}
            <!-- The bubble is the same prompt block the thread draws, so the
                 swap to the transcript's own turn does not move a pixel. -->
            <section class="turn outgoing" data-testid="conv-outgoing" data-state={held ? 'held' : m.state}>
              <div class="prompt" class:is-failed={m.state === 'failed'} class:is-early={m.state === 'waiting' || m.state === 'sending'}>
                <div class="prompt-head">
                  <span class="who">You</span>
                  <time datetime={m.at}>{relativeTime(m.at, nowMs)}</time>
                </div>
                {@render promptChips(parts.chips)}
                <div class="prompt-text">{@render promptBody(parts.text)}</div>
                {#if m.attachments.length}
                  <div class="outgoing-files" data-testid="conv-outgoing-files">
                    {m.attachments.length === 1 ? m.attachments[0].name : `${m.attachments.length} files`}
                  </div>
                {/if}
              </div>
              <div class="receipt" data-tone={r.tone} data-testid="conv-receipt" role="status" aria-live="polite">
                {#if m.state === 'sending'}
                  <Loader name="comet" size={12} class="receipt-mark" />
                {:else}
                  <span class="receipt-mark" aria-hidden="true"
                    >{m.state === 'received' ? '✓✓' : m.state === 'sent' || m.state === 'queued' ? '✓' : m.state === 'failed' ? '!' : '·'}</span
                  >
                {/if}
                <span class="receipt-label">{r.label}</span>
                {#if m.state === 'failed'}
                  <span class="receipt-actions">
                    {#if m.retryable}
                      <!-- Retry re-sends through the outbox, which is
                           `send_prompt`, so it needs the same gate as the
                           composer (multi-user M1, F2a): a drive→watch narrow
                           with a failed message still in the outbox is exactly
                           the state that reaches this button. Edit and Discard
                           are local-only — one puts the text back in this
                           client's composer, the other drops this client's own
                           queue entry — so they stay live. -->
                      <button
                        type="button"
                        class="linkish"
                        data-testid="conv-outgoing-retry"
                        disabled={writeBlocked !== null}
                        title={writeBlocked ?? ''}
                        onclick={() => writeBlocked === null && outbox.retry(sKey, m.id)}
                        >Retry</button>
                    {/if}
                    <button type="button" class="linkish" data-testid="conv-outgoing-edit" onclick={() => editOutgoing(m.id)}>Edit</button>
                    <button type="button" class="linkish" data-testid="conv-outgoing-discard" onclick={() => outbox.discard(sKey, m.id)}>Discard</button>
                  </span>
                {/if}
              </div>
            </section>
          {/each}
        {/if}
        {#if viewing === null}
        {#if !away}
          <!-- Plan first (docs/plan-first.md): the agent said "Plan ready",
               the file is there, and it waits for a yes. -->
          <PlanReady
            {session}
            {sKey}
            status={liveStatus}
            said={conv ? planSaid(conv.turns) : null}
            onAskChanges={showComposer && writeBlocked === null ? planChanges : undefined}
          />
        {/if}
        {#if pendingForm && pendingForm.form_id !== hiddenForm}
          <FormCard
            formId={pendingForm.form_id}
            sessionName={session.friendly_name ?? session.tmux_name}
            blocked={formBlocked}
            ondismiss={() => (hiddenForm = pendingForm.form_id)} />
        {:else if answerView && (writeBlocked === null || recipientLevel !== null)}
          <!-- Hidden rather than disabled when this client may not write to
               the session (multi-user M1), the same shape `SessionRowItem`
               uses for the same card: it is a set of answer BUTTONS, each one
               a pane write, and a watcher pressing one would only earn an
               E_FORBIDDEN. The two surfaces rendered the same card with
               different gating until this; the `blocked` notice below (and the
               row's status chip) still says the session is waiting. -->
          <!-- Gap plan G4.2: someone the session is shared with sees the
               question too. At Answer its choices work (the card's own gate
               is `answer_dialog`); at Read they are disabled and a line says
               whose question it is. Typing an answer stays drive. -->
          <AnswerPrompt
            {session}
            view={answerView}
            keys={visible}
            onOpenTerminal={writeBlocked === null ? onOpenTerminal : undefined}
            onAnswered={advanceOnAnswer ? afterAnswer : undefined}
            onGone={dismissGoneAnswer}
            onOwnWords={showComposer && writeBlocked === null ? () => void tick().then(() => box?.focus()) : undefined}
            readOnlyNote={recipientLevel === 'watch' ? readOnlyAnswerLine(sharerName(session, $myGrantInfo.get(session.id), $orgList)) : undefined}
          />
        {:else if indicator?.kind === 'blocked'}
          <div class="blocked" data-testid="conv-blocked" role="status">
            <div class="blocked-text">
              <strong>{agentName} is waiting for you in the terminal{indicator.waiting === 'permission' ? ' (permission)' : indicator.waiting === 'input' ? ' (input)' : ''}.</strong>
              {#if indicator.detail}<div class="blocked-detail">{indicator.detail}</div>{/if}
            </div>
            {#if onOpenTerminal}
              <button type="button" class="blocked-btn" data-testid="conv-open-terminal" onclick={onOpenTerminal}>Open terminal</button>
            {/if}
          </div>
        {:else}
          <!-- Always mounted, faded out when idle: the row keeps its height so
               the thread does not jump each time a turn starts or ends. -->
          <div
            class="indicator"
            class:is-idle={!indicator}
            data-testid={indicator ? 'conv-indicator' : undefined}
            data-kind={indicator?.kind ?? 'idle'}
            role={indicator ? 'status' : undefined}
            aria-hidden={indicator ? undefined : 'true'}
          >
            {#if thinkingOwn}
              <Loader name={thinkingOwn.loader} size={20} stage={false} class="indicator-loader" testid="conv-{thinkingOwn.loader}" />
            {:else if thinking}
              <Loader name="atom" size={20} stage={false} class="indicator-loader" testid="conv-atom" />
            {:else}
              <Loader size={16} paused={!indicator} class="indicator-loader" />
            {/if}
            <!-- With nothing running in the transcript, "Thinking" keeps the
                 pane's own spinner line ("Cooking… 3s") as its tooltip. -->
            <span class="indicator-label" title={thinking && !doing && indicator?.kind === 'working' ? indicator.label : undefined}
              >{!indicator ? '\u00a0' : indicator.kind === 'sent' ? `Waiting for ${agentName}…` : (thinkingOwn?.label ?? thinking ?? indicatorLabel)}</span
            >
          </div>
        {/if}
        {#if probeUnsupported}
          <!-- Said once, quietly, and then left alone: the loop has stopped,
               so this is not a state that can repeat. A toast would fire
               every poll (or need its own dedup) for a fact that is a
               property of the pairing, and the missing live detail belongs
               where the live detail would have been. -->
          <p class="probe-off" data-testid="conv-probe-unsupported" role="status">
            Live pane detail is off: this hub is older than this app and does not answer
            <code>session_activity</code>. The status above still follows the session row. Update the hub to get it back.
          </p>
        {/if}
        {/if}
        {#if closedForm && !pendingForm}
          <FormCard formId={closedForm} sessionName={session.friendly_name ?? session.tmux_name} blocked={null} closed ondismiss={() => (closedForm = null)} />
        {/if}
        {#if !away}<ChatWizards {session} {agentName} live={viewing === null} />{/if}
      </div>
    </div>
    {#if turnEntries.length > 1 || !atBottom}
      <div class="scroll-actions">
        {#if turnEntries.length > 1}
          <div class="turn-nav" role="group" aria-label="Step turns">
            <button
              type="button"
              class="turn-step"
              data-testid="conv-turn-prev"
              aria-label="Previous turn"
              title="Previous turn ([)"
              disabled={prevTurn === null}
              onclick={() => prevTurn && stepTurn(-1)}
              >‹ Prev turn</button
            >
            <button
              type="button"
              class="turn-step"
              data-testid="conv-turn-next"
              aria-label="Next turn"
              title="Next turn (])"
              disabled={nextTurn === null}
              onclick={() => nextTurn && stepTurn(1)}
              >Next turn ›</button
            >
          </div>
        {/if}
        {#if !atBottom}
          <button type="button" class="latest" class:fresh={unseen > 0} data-testid="conv-latest" aria-live="polite" onclick={scrollToBottom}
            >↓ {unseen > 0 ? `${unseen} new` : 'Latest'}</button
          >
        {/if}
      </div>
    {/if}
  {/if}
  </div>
  {#if composerAbove && showComposer && canPrompt && bgEntry === null}
    <!-- Capped and scrolled on its own (Control chat UX, 2026-10-10): a
         stack of task cards here used to take the whole pane and leave the
         transcript with no height and nothing to scroll. -->
    <div
      class="composer-above"
      role="region"
      aria-label="Activity above the box"
      tabindex="-1"
      data-testid="conv-composer-above"
      use:overflowMark
    >
      {@render composerAbove()}
    </div>
  {/if}
  {#if autoContinue && showComposer && canPrompt && bgEntry === null}
    <AutoContinueBar
      sessionId={session.id}
      turnSeq={session.turn_seq}
      edits={composerEdits}
      onSend={(text) => void sendText(text)}
    />
  {/if}
  {#if showComposer && canPrompt && bgEntry === null && viewing === null && !away}
    <!-- Review w13-9: Send later's waiting prompts, with a cancel each. A new
         turn may be one of them going out, so it reads again on each. Not for
         another fleet's session: queued_prompts / cancel_queued_prompt /
         queue_prompt are not fleet-scoped, so they would read and cancel the
         primary's session with the same id (send later is off there too). -->
    <ScheduledPrompts sessionId={session.id} refreshKey={scheduledKey + (session.turn_seq ?? 0)} />
  {/if}
  {#if held.length > 0 && showComposer && canPrompt && bgEntry === null}
    <div class="held-lines" data-testid="conv-held-lines">
      {#each held as line (line.id)}
        <div class="held-chip" data-testid="conv-held">
          <span class="held-text" title={line.text}>{heldPreview(line.text)}</span>
          <span class="held-state">queued ·</span>
          <button type="button" class="btn btn--quiet held-cancel" data-testid="conv-held-cancel" onclick={() => cancelHeld(line)}>cancel</button>
        </div>
      {/each}
    </div>
  {/if}
  {#if showComposer && canPrompt && bgEntry === null}
    <form
      class="composer"
      data-testid="conv-composer"
      use:hintAnchor={{ id: 'conversation-composer', when: canPrompt }}
      onsubmit={(e) => {
        e.preventDefault();
        void send();
      }}
    >
      {#if slashOpen}
        <ul class="slash-menu" role="listbox" id={SLASH_LIST_ID} aria-label="{agentName} commands" data-testid="conv-slash-menu">
          {#each slashMatches as c, i (c.name)}
            <li role="presentation" class:active={i === slashIndex} data-testid="conv-slash-item">
              <!-- The button IS the option: role="option" must not wrap an
                   interactive element, and the box points at this id through
                   aria-activedescendant. Keyboard handling lives on the
                   textarea (arrows / Tab / Enter); the button only takes the
                   mouse, and mousedown is swallowed so the box keeps focus. -->
              <button
                type="button"
                role="option"
                id={slashOptionId(i)}
                aria-selected={i === slashIndex}
                tabindex="-1"
                onmousedown={(e) => e.preventDefault()}
                onclick={() => acceptSlash(c)}>
                <span class="slash-name">/{c.name}</span>
                {#if c.usage}<span class="slash-usage" data-testid="conv-slash-usage">{c.usage}</span>{/if}
                <span class="slash-desc">{c.description}</span>
                {#if c.source}<span class="slash-source" data-testid="conv-slash-source">{c.source === 'skill' ? 'Skill' : 'Command'}</span>{/if}
              </button>
            </li>
          {/each}
        </ul>
      {/if}
      {#if taskOpen}
        <ul class="slash-menu" role="listbox" id={TASK_LIST_ID} aria-label="Link a task" data-testid="conv-task-menu">
          {#each taskMatches as t, i (t.key)}
            <li role="presentation" class:active={i === taskIndex} data-testid="conv-task-item">
              <button
                type="button"
                role="option"
                id={taskOptionId(i)}
                aria-selected={i === taskIndex}
                tabindex="-1"
                onmousedown={(e) => e.preventDefault()}
                onclick={() => acceptTask(t)}>
                <span class="slash-name">#{t.key}</span>
                <span class="slash-desc">{t.title}</span>
                {#if t.status}<span class="slash-source">{t.status}</span>{/if}
              </button>
            </li>
          {/each}
        </ul>
      {/if}
      {#if tuneOn && tuneOpen}
        <PromptTune
          model={helpModel($fleetSettings)}
          {draft}
          tune={runTune}
          testid="conv-tune"
          onaccept={(p) => {
            draft = p;
            histIndex = null;
          }}
          onclose={() => {
            tuneOpen = false;
            box?.focus();
          }}
        />
      {/if}
      {#if helpOn && helpOpen}
        <ContextHelp
          model={helpModel($fleetSettings)}
          line={draft}
          what="your earlier prompts"
          ask={askHelp}
          insertLabel="Put in the box"
          replaces
          testid="conv-help"
          oninsert={(c) => {
            draft = c;
            histIndex = null;
          }}
          onclose={() => {
            helpOpen = false;
            box?.focus();
          }}
        />
      {/if}
      {#if sendError}
        <div class="composer-error" data-testid="conv-composer-error">{sendError}</div>
      {/if}
      {#if liveStuck === 'press_enter'}
        <div class="stuck-row">
          <button
            type="button"
            class="btn btn--chip btn--warn"
            data-testid="conv-chip-enter"
            title={writeBlocked ?? 'The session is waiting on a key press. Sends a bare Enter.'}
            disabled={sending || viewing !== null || writeBlocked !== null}
            onclick={() => void sendText('')}>⏎ Press Enter</button>
        </div>
      {/if}
      {#if suggestion}
        <div class="stuck-row">
          <button
            type="button"
            class="btn btn--chip suggest-chip"
            data-testid="conv-chip-suggestion"
            title={`Claude suggests: ${suggestion}\n\nClick fills the box; Shift+click sends now. → in the empty box fills it too.`}
            disabled={viewing !== null || shareBlocked !== null}
            onclick={(e) => usePreset({ label: suggestion, text: suggestion }, e.shiftKey)}
            ><span class="suggest-mark" aria-hidden="true">✦</span><span class="suggest-text">{suggestion}</span></button
          >
        </div>
      {/if}
      <div class="chips" data-testid="conv-chips" bind:this={chipsRow}>
        <!-- Every chip at its natural width, out of the flow, so the
             collapsed row can tell how many fit (measureChips). -->
        <span class="chips-measure" aria-hidden="true" bind:this={chipsMeasure}>
          {#each validPresets as p, i (i)}
            <span class="btn btn--chip"
              >{p.label}{#if p.auto_send}<span class="chip-send">&nbsp;↵</span>{/if}</span
            >
          {/each}
          <span class="btn btn--chip">⋯</span>
        </span>
        {#snippet chipButton(p: ComposerPreset)}
          {@const suggested = suggestCompact && isCompactPreset(p)}
          <button
            type="button"
            class="btn btn--chip"
            class:btn--warn={suggested}
            data-testid="conv-chip"
            data-suggested={suggested || undefined}
            data-auto-send={p.auto_send || undefined}
            title={`${suggested
              ? `Context window is ${Math.round(session.context_pct ?? 0)}% used. Compacting frees space.`
              : p.text}\n\n${p.auto_send
              ? 'Click sends now; Shift+click fills the box.'
              : 'Click fills the box; Shift+click sends now.'}`}
            aria-label={p.auto_send ? `${p.label}, sends immediately` : undefined}
            disabled={viewing !== null || shareBlocked !== null}
            onclick={(e) => usePreset(p, presetSendsNow(p, e.shiftKey))}
            >{p.label}{#if p.auto_send}<span class="chip-send" aria-hidden="true">&nbsp;↵</span>{/if}</button
          >
        {/snippet}
        {#snippet moreToggle()}
          <!-- Redesign 5.9: the chips that fit, the rest under ⋯. -->
          <button
            type="button"
            class="btn btn--chip chips-more"
            data-testid="conv-chips-more"
            aria-expanded={chipsExpanded}
            aria-label={chipsExpanded ? 'Fewer quick prompts' : `${chipsHidden} more quick prompts`}
            title={chipsExpanded ? 'Fewer quick prompts' : `${chipsHidden} more quick prompts`}
            onclick={toggleChips}>{chipsExpanded ? 'Less' : '⋯'}</button>
        {/snippet}
        {#each chipList as p, i (i)}
          {#if chipsToggle && i === chipList.length - 1}
            <!-- The toggle never wraps onto a line by itself: it rides with
                 the last chip. -->
            <span class="chips-tail">{@render chipButton(p)}{@render moreToggle()}</span>
          {:else}
            {@render chipButton(p)}
          {/if}
        {/each}
        {#if chipsToggle && chipList.length === 0}
          {@render moreToggle()}
        {/if}
        {#if composerTools}
          <span class="chips-sep" aria-hidden="true" bind:this={chipsSep}></span>
          {@render composerTools()}
        {/if}
      </div>
      <!-- svelte-ignore a11y_no_static_element_interactions -->
      <div
        class="composer-shell"
        bind:this={shellEl}
        class:is-dragging={dragging}
        ondragenter={onShellDragEnter}
        ondragover={onShellDragOver}
        ondragleave={onShellDragLeave}
        ondrop={onShellDrop}
      >
        {#if attachments.length}
          <ul class="attach-strip" data-testid="conv-attachments" aria-label="Attachments">
            {#each attachments as a (a.id)}
              <!-- The tile is deliberately focusable: it is the 44px control,
                   and Backspace/Delete on it is the keyboard path the 18px ×
                   is too small to be on its own. A role would be a lie (the
                   tile is a list item that CONTAINS a button, not a button),
                   so the two rules are suppressed rather than papered over
                   with role="button". The accessible name says what the key
                   does. -->
              <!-- svelte-ignore a11y_no_noninteractive_element_interactions -->
              <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
              <li class="attach" data-testid="conv-attachment" data-state={a.state}
                tabindex="0" onkeydown={(e) => onTileKey(e, a.id)}
                aria-label="{a.name}, press Backspace to remove"
                title="{a.name}{a.size > 0 ? ` · ${fmtBytes(a.size)}` : ''}{a.error ? ` · ${a.error}` : ''}">
                {#if a.thumb}
                  <!-- A preview can be an SVG data URL (classify maps .svg to
                       an image). Inside <img> it cannot run script; inlined as
                       markup it would, in this app's origin. Never an html tag. -->
                  <img class="attach-img" src={a.thumb} alt="" />
                {:else}
                  <span class="attach-ext">{a.name.split('.').pop() ?? 'file'}</span>
                {/if}
                <button type="button" class="btn btn--icon btn--quiet attach-x" data-testid="conv-attachment-remove"
                  aria-label="Remove {a.name}" title="Remove {a.name}" onclick={() => removeAttachment(a.id)}>×</button>
              </li>
            {/each}
          </ul>
        {/if}
        {#each attachNotes as msg (msg)}
          <p class="attach-error" role="status" data-testid="conv-attach-error">{msg}</p>
        {/each}
        <textarea
          class="composer-input"
          data-testid="conv-composer-input"
          aria-label="Prompt"
          aria-controls={slashOpen ? SLASH_LIST_ID : taskOpen ? TASK_LIST_ID : undefined}
          aria-activedescendant={slashOpen
            ? slashOptionId(Math.min(slashIndex, slashMatches.length - 1))
            : taskOpen
              ? taskOptionId(Math.min(taskIndex, taskMatches.length - 1))
              : undefined}
          aria-describedby={COMPOSER_HINT_ID}
          bind:this={box}
          bind:value={draft}
          oninput={onComposerInput}
          onkeydown={onComposerKey}
          rows="2"
          use:autoGrow={draft}
          onpaste={onComposerPaste}
          placeholder={suggestion ? `${suggestion}   → fills` : placeholder}
          title={shareBlocked ?? undefined}
          disabled={viewing !== null || shareBlocked !== null}
        ></textarea>
        <div class="composer-actions">
          <button
            type="button"
            class="btn btn--icon btn--quiet"
            data-testid="conv-attach-button"
            aria-label="Attach files"
            title={attachBlocked ?? 'Attach files'}
            disabled={attachBlocked !== null}
            onclick={pickFiles}>⌾</button>
          <select
            class="composer-pick"
            data-testid="conv-model-pick"
            aria-label="Model"
            title={currentModel
              ? `Model: ${currentModel}. Pick one to ${pickVerb ?? 'send /model'}.`
              : `Pick a model to ${pickVerb ?? 'send /model'}.`}
            value=""
            disabled={pickersDisabled}
            onchange={(e) => pickSetting('model', e)}>
            <option value="" disabled>{currentModel ?? 'Model'}</option>
            {#each modelProfile.models as o (o.value)}
              <option value={o.value}>{o.label}</option>
            {/each}
          </select>
          {#if modelProfile.efforts.length > 0}
            <select
              class="composer-pick"
              data-testid="conv-effort-pick"
              aria-label="Effort"
              title={currentEffort
                ? `Effort: ${currentEffort}. Pick one to ${pickVerb ?? 'send /effort'}.`
                : `Pick an effort level to ${pickVerb ?? 'send /effort'}.`}
              value={currentEffort}
              disabled={pickersDisabled}
              onchange={(e) => pickSetting('effort', e)}>
              {#if !modelProfile.efforts.some((o) => o.value === currentEffort)}
                <option value={currentEffort} disabled>{currentEffort || 'Effort'}</option>
              {/if}
              {#each modelProfile.efforts as o (o.value)}
                <option value={o.value}>{o.label}</option>
              {/each}
            </select>
          {/if}
          <span class="composer-hint" id={COMPOSER_HINT_ID} data-testid="conv-composer-hint">{composerHint}</span>
          <span class="sr-only" role="status" aria-live="polite" data-testid="conv-suggestion-taken">{suggestionTaken}</span>
          {#if tuneOn}
            <button
              type="button"
              class="btn btn--icon btn--quiet"
              data-testid="conv-tune-button"
              aria-label="Tune this prompt with {helpModel($fleetSettings)}"
              aria-expanded={tuneOpen}
              title={tuneBlocked ?? `Tune: ${helpModel($fleetSettings)} rewrites your draft into a clearer prompt. You choose whether to use it.`}
              disabled={tuneBlocked !== null}
              onclick={() => (tuneOpen ? (tuneOpen = false) : openTune())}>✦</button>
          {/if}
          {#if helpOn}
            <button
              type="button"
              class="btn btn--icon btn--quiet"
              data-testid="conv-help-button"
              aria-label="Ask {helpModel($fleetSettings)} about this prompt"
              aria-expanded={helpOpen}
              title={helpBlocked ?? `Ask ${helpModel($fleetSettings)} about this prompt, with your earlier prompts as context`}
              disabled={helpBlocked !== null}
              onclick={() => (helpOpen ? (helpOpen = false) : openHelp())}>?</button>
          {/if}
          <button
            type="button"
            class="btn btn--icon btn--quiet"
            data-testid="conv-send-later"
            aria-label="Send later…"
            title={sendLaterWhy ?? 'Send later…'}
            disabled={sendLaterWhy !== null}
            onclick={() => (sendLaterOpen = true)}><Icon name="clock" size={14} /></button>
          {#if showStop}
            <button
              type="button"
              class="btn btn--quiet composer-stop"
              data-testid="conv-composer-stop"
              aria-label="Stop the turn"
              title="Stop the turn (Escape in the session)"
              disabled={stopping || writeBlocked !== null}
              onclick={() => void stopTurn()}>Stop</button>
          {/if}
          <button
            type="submit"
            class="btn btn--icon btn--primary composer-send"
            data-testid="conv-composer-send"
            aria-label={busyBlocked ? 'Queue prompt' : 'Send prompt'}
            title={writeBlocked ?? (busyBlocked ? 'Queue it: it goes when the turn ends (Enter)' : 'Send (Enter)')}
            aria-keyshortcuts="Enter"
            disabled={!canSend}>↑</button>
        </div>
        {#if dragging}
          <div class="drop-veil" aria-hidden="true">Drop to attach</div>
        {/if}
      </div>
      <!-- Always mounted (one line reserved) so the composer does not grow
           and shrink as the session flips between working and idle. -->
      <div
        class="composer-status"
        class:is-idle={!statusNote}
        data-testid={statusNote ? 'conv-composer-status' : undefined}
        aria-hidden={statusNote ? undefined : 'true'}
      >{statusNote ?? '\u00a0'}</div>
    </form>
  {:else if showComposer && !canPrompt}
    <p class="muted readonly" data-testid="conv-readonly">Read-only: this agent runs outside tmux, so there is no terminal to prompt.</p>
  {/if}
</div>

{#if sendLaterOpen}
  <SendLaterSheet
    sessionId={session.id}
    initial={draft}
    blocked={sendLaterBlocked}
    onscheduled={(m) => {
      if (draft.trim() === m) draft = '';
      scheduledKey++;
    }}
    onclose={() => {
      sendLaterOpen = false;
      box?.focus();
    }}
  />
{/if}

{#if relaunchPick}
  {@const pick = relaunchPick}
  <ConfirmDialog
    title={pick.cmd === 'model' ? `Switch ${agentName} to ${pick.label}?` : `Set ${agentName}'s effort to ${pick.label}?`}
    confirmLabel="Relaunch"
    onconfirm={confirmRelaunch}
    oncancel={() => (relaunchPick = null)}
    confirmTestId="conv-relaunch-confirm"
  >
    {agentName} picks its {pick.cmd === 'model' ? 'model' : 'reasoning effort'} when it starts, so this
    relaunches <code>{session.tmux_name}</code> on the same conversation with
    {pick.cmd === 'model' ? 'the new model' : 'the new effort'}. A turn in progress is lost.
  </ConfirmDialog>
{/if}

{#if forkOpen}
  <ForkSheet
    sessionId={session.id}
    anchor={forkAnchor}
    suggestedName={suggestedForkName(session)}
    onclose={() => (forkOpen = false)}
  />
{/if}

<style>
  .composer-above {
    /* Its own cap sizes it, with a floor that fits a header, a receipt and
       a row. It shrinks only once the transcript is down to its floor
       (`.thread-area` has basis 0), so on a pane too short for everything
       it yields before the composer is pushed out. It used to lose to the
       transcript's content height and sit at two lines, so an expanded
       task group opened out of sight. */
    flex: 0 1 auto;
    min-height: 0;
    /* The transcript keeps the rest; the tray scrolls. */
    max-height: clamp(min(6.5rem, 30%), 40%, 22rem);
    overflow-y: auto;
    overscroll-behavior: contain;
    scrollbar-gutter: stable;
    display: flex;
    flex-wrap: wrap;
    align-content: flex-start;
    gap: 0.35rem;
    padding: var(--space-1) var(--chat-inset);
  }
  /* An open task group is the person asking for room, and a card waiting
     on a decision (a start or kill to confirm, a question) must show its
     buttons: the tray grows, the transcript still keeps its floor
     (`.thread-area`). So does Control's open "All N" list, drawn in the
     tray's flow (review w25-1). */
  .composer-above:has(:global([data-testid='handoff-task-toggle'][aria-expanded='true'])),
  .composer-above:has(:global([data-testid='confirm-cards'])),
  .composer-above:has(:global(.of-question)),
  .composer-above:has(:global([data-testid='control-route-menu'])) {
    max-height: clamp(min(10rem, 45%), 60%, 28rem);
  }
  /* Says there is more below while the tray overflows; short, so it hints
     without hiding a whole row. */
  .composer-above:global([data-overflow='true']) {
    -webkit-mask-image: linear-gradient(to bottom, #000 calc(100% - 0.75rem), transparent);
    mask-image: linear-gradient(to bottom, #000 calc(100% - 0.75rem), transparent);
  }
  .composer-above:global([data-overflow='true'][data-at-end='true']) {
    -webkit-mask-image: none;
    mask-image: none;
  }
  .composer-above:focus {
    outline: none;
  }
  .composer-above:focus-visible {
    outline: var(--ring-w) solid var(--ring);
    outline-offset: calc(-1 * var(--ring-w));
  }
  .conversation-panel {
    /* The reading column every part of the thread lines up with: the turns,
       the sticky header, the chips, the slash menu and the composer. */
    --chat-col: 80ch;
    /* The one horizontal inset: the header, the turns and the composer all
       start on this edge. Before this existed, the textarea sat 15px left
       of the bubbles it produced. */
    --chat-inset: max(1.1rem, calc((100% - var(--chat-col)) / 2 + 1.1rem));
    /* The tab is a resizable pane, not the window: what adapts below has to
       ask this element's width, so the whole chat is one query container. */
    container-type: inline-size;
    container-name: chat;
    position: relative;
    height: 100%;
    display: flex;
    flex-direction: column;
    min-height: 0;
    background: var(--bg);
  }
  /* Thread room (2026-10-14): the chat look. One 720 px column (the
     manual's --prose-max) for the turns, the header and the composer. */
  .conversation-panel.chat-look {
    --chat-col: var(--prose-max);
  }
  .chat-look .turn + .turn {
    border-top: 0;
    padding-top: 0.4rem;
  }
  .chat-look .prompt {
    position: relative;
    width: fit-content;
    max-width: min(520px, 85%);
    margin: 0 0 1rem auto;
    padding: 10px 14px;
    border: 0;
    border-radius: var(--radius-phone-card) var(--radius-phone-card) var(--radius-sm) var(--radius-phone-card);
    background: var(--bg-raise);
  }
  .chat-look .who {
    display: none;
  }
  /* A colleague's prompt names them even in the chat look: inside the
     bubble, since the head shows only on hover. */
  .chat-look .who.in-bubble {
    display: block;
    margin-bottom: 0.2rem;
  }
  /* The bubble's time and Copy sit beside it, shown on hover or focus. */
  .chat-look .prompt-head {
    position: absolute;
    right: 100%;
    top: 8px;
    margin: 0 var(--space-2) 0 0;
    opacity: 0;
    transition: opacity var(--dur-fast) ease;
  }
  .chat-look .prompt:hover .prompt-head,
  .chat-look .prompt:focus-within .prompt-head {
    opacity: 1;
  }
  .chat-look .outgoing .prompt.is-early {
    border: 1px dashed var(--control-border);
    background: var(--bg-raise);
  }
  .chat-look .outgoing .prompt.is-failed {
    background: var(--failed-soft);
  }
  .chat-look .outgoing .receipt {
    justify-content: flex-end;
  }
  .chat-look .reply.has-mark {
    position: relative;
    padding-left: 34px;
  }
  .reply-mark {
    position: absolute;
    left: 0;
    top: 0.45rem;
    line-height: 0;
  }
  .chat-look .tools.single summary {
    display: revert;
  }
  /* Reply actions on hover over the message, and for the keyboard. */
  .chat-look .footer-actions {
    opacity: 0;
    transition: opacity var(--dur-fast) ease;
  }
  .chat-look .turn:hover .footer-actions,
  .chat-look .footer-actions:focus-within {
    opacity: 1;
  }
  .fleet-events {
    margin: 0 0 0.8rem;
    padding-left: 34px;
  }
  .fleet-events summary {
    display: flex;
    align-items: center;
    gap: 10px;
    list-style: none;
    cursor: pointer;
    color: var(--fg-muted);
    font-size: var(--text-xs);
  }
  .fleet-events summary::-webkit-details-marker {
    display: none;
  }
  .fleet-events summary:hover .fe-line {
    color: var(--fg);
  }
  .fleet-events summary:focus-visible {
    outline: var(--ring-w) solid var(--ring);
    outline-offset: 2px;
  }
  .fe-rule {
    flex: 1 1 auto;
    height: 1px;
    background: var(--border);
  }
  .fe-line::after {
    content: ' ▸';
  }
  .fleet-events[open] .fe-line::after {
    content: ' ▾';
  }
  .fe-list {
    margin: var(--space-2) 0 0;
    padding: var(--space-2) var(--space-3);
    list-style: none;
    border: 1px solid var(--border);
    border-radius: var(--radius-lg);
    background: var(--bg-pane);
    font-size: var(--text-xs);
    line-height: var(--text-xs-lh);
    color: var(--fg-2);
    display: flex;
    flex-direction: column;
    gap: 6px;
  }
  .fe-more {
    color: var(--fg-muted);
  }
  .fe-open {
    border: 0;
    padding: 0;
    background: none;
    color: inherit;
    font: inherit;
    text-align: left;
    cursor: pointer;
  }
  .fe-open:hover {
    color: var(--fg);
    text-decoration: underline;
  }
  .fe-open:focus-visible {
    outline: var(--ring-w) solid var(--ring);
    outline-offset: 1px;
  }
  .prompt-chips {
    display: flex;
    flex-wrap: wrap;
    gap: 4px;
    margin: 2px 0 4px;
  }
  .prompt-chip {
    display: inline-block;
    max-width: 100%;
    padding: 0 6px;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--bg-pane);
    color: var(--fg-muted);
    font-size: var(--text-2xs);
    line-height: 1.6;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .ref-chip {
    display: inline;
    padding: 0 4px;
    border: 0;
    border-radius: var(--radius-sm);
    background: var(--accent-soft);
    color: var(--fg);
    font: inherit;
    cursor: pointer;
  }
  .ref-chip:hover {
    text-decoration: underline;
  }
  .ref-chip:focus-visible {
    outline: var(--ring-w) solid var(--ring);
    outline-offset: 1px;
  }
  .thread-area {
    position: relative;
    /* Basis 0: the transcript takes what is left, however long it is, and
       never less than a few lines. */
    flex: 1 1 0;
    min-height: clamp(2.5rem, 25% - 1rem, 5rem);
    display: flex;
    flex-direction: column;
  }
  .scroller {
    flex: 1 1 auto;
    min-height: 0;
    overflow: auto;
    /* The end of the transcript is the end of the scroll: do not hand the
       rest of the gesture to whatever is behind the pane. */
    overscroll-behavior: contain;
  }
  .scroller:focus {
    outline: none;
  }
  /* A mouse click focuses the transcript with no ring; the keyboard gets
     one (review r11). Drawn inward, as the scroller clips an outset ring. */
  .scroller:focus-visible {
    outline: var(--ring-w) solid var(--ring);
    outline-offset: calc(-1 * var(--ring-w));
  }
  [data-match] {
    outline: 1px dashed color-mix(in srgb, var(--accent) 55%, transparent);
    outline-offset: 3px;
    border-radius: var(--radius-sm);
  }
  [data-current-match] {
    outline: 2px solid var(--accent);
  }
  .head-right {
    display: inline-flex;
    align-items: baseline;
    gap: 0.45rem;
  }
  .readonly {
    flex: 0 0 auto;
    border-top: 1px solid var(--border);
    margin: 0;
    padding: 0.5rem 1.1rem;
  }
  .composer {
    flex: 0 0 auto;
    border-top: 1px solid var(--border);
    background: var(--bg-pane);
    padding: 0.55rem var(--chat-inset) 0.6rem;
  }
  .stuck-row {
    display: flex;
    margin: 0 0 6px;
  }
  .stuck-row .btn {
    width: 100%;
    justify-content: flex-start;
  }
  .chips {
    position: relative;
    display: flex;
    align-items: center;
    gap: var(--control-gap);
    margin: 0 0 6px;
    flex-wrap: wrap;
  }
  /* Zero-sized and clipped, so it adds no scroll overflow; its chips keep
     their natural width inside it (flex: none). */
  .chips-measure {
    position: absolute;
    top: 0;
    left: 0;
    display: flex;
    width: 0;
    height: 0;
    overflow: hidden;
    visibility: hidden;
    pointer-events: none;
  }
  .chips-measure > :global(*) {
    flex: none;
  }
  .chips-tail {
    display: inline-flex;
    align-items: center;
    gap: var(--control-gap);
  }
  /* Between the quick prompts and the chips a host adds (Control's
     operator commands). */
  .chips-sep {
    align-self: stretch;
    width: 1px;
    margin: 2px var(--space-1);
    background: var(--border);
  }
  /* Marks an auto-send chip: a click sends rather than fills. */
  .chip-send {
    opacity: 0.6;
  }
  /* `.btn` is a flex box, where text-overflow does nothing: the ellipsis
     lives on the text's own block, which may shrink below its width. */
  .suggest-chip {
    min-width: 0;
    max-width: 100%;
    gap: 0.4em;
  }
  .suggest-mark {
    flex: none;
    opacity: 0.6;
  }
  .sr-only {
    position: absolute;
    width: 1px;
    height: 1px;
    padding: 0;
    margin: -1px;
    border: 0;
    overflow: hidden;
    clip-path: inset(50%);
    white-space: nowrap;
  }
  .suggest-text {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .composer-shell {
    position: relative;
    display: flex;
    flex-direction: column;
    gap: 4px;
    padding: 6px 6px 4px;
    border: 1px solid var(--control-border);
    border-radius: var(--radius-md);
    background: var(--control-bg);
  }
  .composer-shell:focus-within {
    border-color: var(--accent);
  }
  .attach-strip {
    display: flex;
    flex-wrap: wrap;
    gap: var(--control-gap);
    margin: 0 0 2px;
    padding: 0 2px;
    list-style: none;
    /* Exactly two rows, then scroll: growth is quantised to 50px so
       preserveThread corrects by a clean integer. */
    max-height: 94px;
    overflow-y: auto;
    overscroll-behavior: contain;
  }
  .attach {
    position: relative;
    flex: 0 0 auto;
    display: grid;
    place-items: center;
    width: 44px;
    height: 44px;
    border: 1px solid var(--control-border);
    border-radius: var(--radius-sm);
    background: var(--bg-pane);
    overflow: hidden;
  }
  .attach:focus-visible {
    outline: var(--ring-w) solid var(--accent);
    outline-offset: 1px;
  }
  .attach-img { width: 100%; height: 100%; object-fit: cover; display: block; }
  .attach-ext {
    font-family: var(--mono);
    font-size: var(--text-2xs);
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--control-fg-quiet);
  }
  /* 18px, below the 24px target floor, and bounded to this one case. What
     makes that survivable is the tile itself: 44px, focusable, and removing
     on Backspace/Delete (`onTileKey`), so the × is a pointer shortcut rather
     than the only way out. On a coarse pointer it is also always visible
     instead of hover-revealed. */
  .attach-x {
    position: absolute;
    top: 2px;
    right: 2px;
    width: 18px;
    height: 18px;
    padding: 0;
    background: color-mix(in srgb, var(--bg) 78%, transparent);
    color: var(--fg);
    font-size: var(--text-sm);
    opacity: 0;
  }
  .attach:hover .attach-x,
  .attach:focus-within .attach-x,
  .attach-x:focus-visible { opacity: 1; }
  @media (hover: none) { .attach-x { opacity: 1; } }
  .attach[data-state='reading'] { opacity: 0.6; }
  .attach[data-state='error'] {
    border-color: var(--usage-crit);
    box-shadow: inset 0 0 0 1px var(--usage-crit);
  }
  .attach-error {
    margin: 0 0 2px;
    padding: 0 2px;
    color: var(--usage-crit);
    font-size: var(--control-font-sm);
  }
  .composer-shell.is-dragging {
    border-color: var(--accent);
    background: var(--accent-soft);
  }
  .drop-veil {
    position: absolute;
    inset: 0;
    display: grid;
    place-items: center;
    border-radius: var(--radius-md);
    background: color-mix(in srgb, var(--bg) 82%, transparent);
    color: var(--accent);
    font-size: var(--control-font);
    font-weight: 600;
    /* Must not eat the drop event. */
    pointer-events: none;
  }
  .composer-input {
    min-height: 40px;
    max-height: 168px;
    /* The box sizes itself to the draft (see autoGrow); a manual drag would
       only be overwritten on the next keystroke. */
    resize: none;
    padding: 2px 4px;
    border: 0;
    background: none;
    color: var(--fg);
    font: inherit;
    font-size: var(--text-sm);
    line-height: 1.45;
  }
  .composer-input:focus {
    outline: none;
  }
  .composer-actions {
    display: flex;
    align-items: center;
    gap: var(--control-gap);
    min-height: var(--control-h-lg);
  }
  /* Send sits on the right edge by itself. The hint's flex-grow used to be
     what pushed it there, so where the hint hides (a narrow chat: the agent
     sheet, a phone) Send slid left beside the attach button. */
  .composer-send {
    margin-left: auto;
  }
  .composer-pick {
    flex: 0 1 auto;
    min-width: 0;
    max-width: 9rem;
    height: var(--control-h);
    padding: 0 0.3rem;
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    background: var(--bg);
    color: var(--control-fg-quiet);
    font-size: var(--control-font-sm);
  }
  .composer-pick:disabled {
    opacity: 0.5;
  }
  .day-sep {
    display: flex;
    align-items: center;
    gap: var(--space-2);
    margin: var(--space-2) 0;
    font-size: var(--text-2xs);
    color: var(--fg-muted);
  }
  .day-sep::before,
  .day-sep::after {
    content: '';
    flex: 1;
    border-top: 1px solid var(--border);
  }
  .composer-hint {
    flex: 1 1 auto;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    color: var(--control-fg-quiet);
    font-size: var(--control-font-sm);
  }
  @container chat (max-width: 26rem) {
    .composer-hint { display: none; }
  }
  .slash-menu {
    list-style: none;
    max-height: 14rem;
    overflow: auto;
    overscroll-behavior: contain;
    margin: 0 0 0.4rem;
    padding: 0.25rem 0;
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    background: var(--bg);
    font-size: var(--text-2xs);
  }
  .slash-menu li.active,
  .slash-menu li:hover {
    background: color-mix(in srgb, var(--accent) 12%, var(--bg));
  }
  .slash-menu button {
    display: flex;
    width: 100%;
    gap: 0.75rem;
    align-items: baseline;
    padding: 0.3rem 0.65rem;
    border: none;
    background: none;
    color: inherit;
    font: inherit;
    text-align: left;
    cursor: pointer;
  }
  .slash-name {
    flex: 0 0 9ch;
    font-family: var(--mono, ui-monospace, SFMono-Regular, Menlo, monospace);
    color: var(--accent);
  }
  .slash-source {
    flex: none;
    margin-left: auto;
    padding: 0 6px;
    border-radius: var(--radius-sm);
    background: var(--chip-bg, color-mix(in srgb, currentColor 10%, transparent));
    font-size: var(--text-2xs);
    opacity: 0.85;
  }
  .new-divider {
    display: flex;
    align-items: center;
    gap: 8px;
    margin: 4px 0 8px;
    color: var(--accent);
    font-size: var(--text-2xs);
    font-weight: 500;
  }
  .new-divider::before,
  .new-divider::after {
    content: '';
    flex: 1 1 auto;
    height: 1px;
    background: color-mix(in srgb, var(--accent) 45%, transparent);
  }
  .slash-usage {
    color: var(--fg-muted);
    font-family: var(--mono, ui-monospace, SFMono-Regular, Menlo, monospace);
    font-size: var(--text-2xs);
    white-space: nowrap;
  }
  .slash-desc {
    flex: 1 1 auto;
    color: var(--fg-muted);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .composer-error {
    margin: 0 0 0.35rem;
    color: var(--usage-crit);
    font-size: var(--text-2xs);
  }
  .composer-status {
    margin: 0.35rem 0 0;
    color: var(--fg-muted);
    font-size: var(--text-2xs);
    transition: opacity var(--dur-base) ease;
  }
  .composer-status.is-idle {
    opacity: 0;
  }
  .indicator {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    padding: 0.35rem 0 0.6rem;
    color: var(--fg-muted);
    font-size: var(--text-2xs);
    transition: opacity var(--dur-base) ease;
  }
  .indicator.is-idle {
    opacity: 0;
    pointer-events: none;
  }
  .indicator[data-kind='sent'] {
    font-style: italic;
  }
  .probe-off {
    margin: 0;
    padding: 0.35rem 0 0.6rem;
    color: var(--fg-muted);
    font-size: var(--text-2xs);
  }
  .probe-off code {
    font-size: inherit;
  }
    .conv-loading {
    /* Fills the thread area where the transcript will be; the skeleton's
       bars take the thread's width (review r13). */
    flex: 1 1 auto;
    margin: 0;
    padding: 1.5rem 1.1rem;
  }
  .linkish :global(.inline-loader) {
    margin-right: 0.3em;
    vertical-align: -1px;
  }
  @media (prefers-reduced-motion: reduce) {
    .tools summary::before {
      transition: none;
    }
  }
  .blocked {
    display: flex;
    align-items: center;
    gap: 0.75rem;
    margin: 0.35rem 0 0.6rem;
    padding: 0.5rem 0.75rem;
    border: 1px solid var(--usage-warn);
    border-left-width: 3px;
    border-radius: var(--radius-md);
    background: color-mix(in srgb, var(--usage-warn) 10%, var(--bg-pane));
    font-size: var(--text-2xs);
  }
  .blocked-text {
    flex: 1 1 auto;
    min-width: 0;
  }
  .blocked-detail {
    margin-top: 0.2rem;
    color: var(--fg-muted);
    font-family: var(--mono, ui-monospace, SFMono-Regular, Menlo, monospace);
    font-size: var(--text-2xs);
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .blocked-btn {
    flex: 0 0 auto;
    padding: 0.3rem 0.7rem;
    border: 1px solid var(--usage-warn);
    border-radius: var(--radius-md);
    background: transparent;
    color: var(--fg);
    font-size: var(--text-2xs);
    cursor: pointer;
  }
  .blocked-btn:hover {
    background: color-mix(in srgb, var(--usage-warn) 20%, var(--bg-pane));
  }
  .thread {
    /* No max-width/margin centering here: a centered chat-col box plus a
       --chat-inset padding would double-count the outer margin on wide
       panes. A full-width box with only the inset padding gives the same
       effective column (chat-col minus the gutters) and, critically, the
       same left edge as the header and the composer, which use the same
       recipe. */
    padding: 1rem var(--chat-inset) 2.5rem;
  }
  .muted { color: var(--fg-muted); font-style: italic; font-size: var(--text-2xs); margin: 0.6rem; }
  .empty-state {
    flex: 1 1 auto;
    display: flex;
    flex-direction: column;
    align-items: center;
    justify-content: center;
    gap: 0.3rem;
    padding: 1.5rem 1.1rem;
    text-align: center;
  }
  .empty-title {
    margin: 0;
    color: var(--fg);
    font-size: var(--text-sm);
  }
  .empty-hint {
    margin: 0;
    max-width: 44ch;
    color: var(--fg-muted);
    font-size: var(--text-2xs);
    line-height: 1.5;
  }
  .truncated { text-align: center; margin: 0 0 1rem; }
  .error-row {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    margin-bottom: 0.75rem;
  }
  .err { color: var(--usage-crit); font-size: var(--text-2xs); }
  .turn {
    padding: 0.2rem 0 1.1rem;
  }
  .turn + .turn {
    border-top: 1px solid var(--border);
    padding-top: 1.1rem;
  }
  .prompt {
    margin: 0 0 0.8rem;
    padding: 0.5rem 0.75rem 0.55rem;
    border: 1px solid var(--border);
    border-left: 3px solid var(--accent);
    border-radius: var(--radius-md);
    background: color-mix(in srgb, var(--accent) 6%, var(--bg-pane));
  }
  .prompt-head {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 0.6rem;
    margin-bottom: 0.2rem;
  }
  .who {
    font-size: var(--text-2xs);
    font-weight: 600;
    letter-spacing: 0.02em;
    text-transform: uppercase;
    color: var(--accent);
  }
  /* The in-bubble name is the chat look's (`.chat-look .who.in-bubble`);
     the plain look names the colleague in the head. */
  .who.in-bubble {
    display: none;
  }
  time {
    flex: 0 0 auto;
    color: var(--fg-muted);
    font-size: var(--text-2xs);
    white-space: nowrap;
  }
  .prompt-text {
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    /* The prompt is read like the reply, so it takes the same step. */
    font-size: var(--text-md);
    line-height: 1.55;
    color: var(--fg);
  }
  /* Outgoing: the prompt block while it is on its way, and its receipt. */
  .outgoing .prompt {
    margin-bottom: 0.3rem;
  }
  .outgoing .prompt.is-early {
    border-style: dashed;
    border-left-style: solid;
    background: color-mix(in srgb, var(--accent) 3%, var(--bg-pane));
  }
  .outgoing .prompt.is-early .prompt-text {
    color: var(--fg-muted);
  }
  .outgoing .prompt.is-failed {
    border-left-color: var(--usage-crit);
    background: color-mix(in srgb, var(--usage-crit) 6%, var(--bg-pane));
  }
  .outgoing-files {
    margin-top: 0.25rem;
    color: var(--fg-muted);
    font-size: var(--text-2xs);
  }
  .receipt {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 0.35rem;
    padding-left: 0.2rem;
    color: var(--fg-muted);
    font-size: var(--text-2xs);
  }
  .receipt[data-tone='ok'] {
    color: var(--usage-ok);
  }
  .receipt[data-tone='warn'] {
    color: var(--usage-warn);
  }
  .receipt[data-tone='crit'] {
    color: var(--usage-crit);
  }
  .receipt-mark {
    flex: 0 0 auto;
    letter-spacing: -0.15em;
  }
  .receipt-actions {
    display: inline-flex;
    gap: 0.6rem;
    margin-left: 0.3rem;
  }
  .receipt-actions .linkish {
    margin-top: 0;
  }
  .prompt-text.clamped {
    display: -webkit-box;
    -webkit-box-orient: vertical;
    /* --clamp-lines comes from PROMPT_CLAMP_LINES, the same constant
       isLongPrompt decides on: a copy here drifts into a "Show more" over
       text nothing clipped. */
    -webkit-line-clamp: var(--clamp-lines);
    line-clamp: var(--clamp-lines);
    overflow: hidden;
  }
  .linkish {
    margin-top: 0.25rem;
    padding: 0;
    background: none;
    border: none;
    color: var(--accent);
    font-size: var(--text-2xs);
    cursor: pointer;
  }
  .reply {
    /* The manual's step for the conversation and long prose (text-md,
       tokens.json): the agent's words are what the pane is read for, so
       they sit a step above the tool rows, receipts and footers around
       them, which stay at text-2xs/xs. 1.6 rather than the token's 1.5:
       a reply runs to many lines, and the extra lead keeps the eye on the
       right one across the reading column (WCAG 1.4.12 asks for at least 1.5). */
    font-size: var(--text-md);
    line-height: 1.6;
    color: var(--fg);
    overflow-wrap: break-word;
  }
  .text {
    margin: 0.4rem 0 0.75rem;
  }
  .reply-footer {
    display: flex;
    align-items: center;
    gap: 0.5rem;
    min-height: 26px;
    margin-top: 0.3rem;
  }
  .footer-actions {
    margin-left: auto;
  }
  .duration {
    color: var(--fg-muted);
    font-size: var(--text-2xs);
  }
  .failed-count .pill {
    color: var(--usage-crit);
    background: color-mix(in srgb, var(--usage-crit) 14%, transparent);
    border-radius: var(--radius-lg);
    padding: 0 6px;
    font-size: var(--text-2xs);
  }
  .tools {
    margin: 0.3rem 0 0.5rem;
  }
  .tools summary {
    cursor: pointer;
    font-size: var(--text-2xs);
    color: var(--fg-muted);
    list-style: none;
    user-select: none;
  }
  .tools summary::-webkit-details-marker {
    display: none;
  }
  .tools summary::before {
    content: '›';
    display: inline-block;
    width: 0.7rem;
    margin-right: 0.4rem;
    text-align: center;
    font-size: var(--text-md);
    line-height: 1;
    transition: transform var(--dur-fast) ease;
  }
  .tools[open] summary::before {
    transform: rotate(90deg);
  }
  .tools summary:hover {
    color: var(--fg);
  }
  .tools-body {
    margin-left: 1.1rem;
  }
  .tools.single {
    margin: 0;
  }
  .tools.single summary {
    display: none;
  }
  .tools.single .tools-body {
    margin-left: 0;
  }
  .viewing,
  .switch-notice {
    flex: 0 0 auto;
    display: flex;
    align-items: baseline;
    justify-content: center;
    gap: 0.35rem;
    padding: 0.3rem 1.1rem;
    border-bottom: 1px solid var(--border);
    background: color-mix(in srgb, var(--accent) 8%, var(--bg-pane));
    color: var(--fg-muted);
    font-size: var(--text-2xs);
  }
  .viewing .linkish,
  .switch-notice .linkish {
    margin-top: 0;
  }
  .dismiss {
    margin-left: 0.4rem;
    padding: 0 0.3rem;
    border: none;
    background: none;
    color: var(--fg-muted);
    font-size: var(--text-sm);
    line-height: 1;
    cursor: pointer;
  }
  .dismiss:hover {
    color: var(--fg);
  }
  .event {
    display: flex;
    align-items: baseline;
    justify-content: center;
    flex-wrap: wrap;
    gap: 0.45rem;
    margin: 0.2rem 0 0.9rem;
    color: var(--fg-muted);
    font-size: var(--text-2xs);
    text-align: center;
  }
  .event .detail {
    overflow-wrap: anywhere;
  }
  .event[data-tone='warn'] {
    color: var(--usage-warn);
  }
  .event[data-tone='error'] {
    color: var(--usage-crit);
  }
  .compact {
    margin: 0.4rem 0 0.6rem;
    padding: 0.3rem 0.6rem;
    border: 1px dashed var(--border);
    border-radius: var(--radius-md);
  }
  .compact summary {
    cursor: pointer;
    color: var(--fg-muted);
    font-size: var(--text-2xs);
    user-select: none;
  }
  .command {
    margin: 0.35rem 0 0.5rem;
  }
  .command code {
    font-family: var(--mono, ui-monospace, SFMono-Regular, Menlo, monospace);
    font-size: var(--text-2xs);
    color: var(--accent);
  }
  .command-out {
    margin: 0.25rem 0 0;
    padding: 0.35rem 0.55rem;
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    background: var(--bg-pane);
    color: var(--fg-muted);
    font-family: var(--mono, ui-monospace, SFMono-Regular, Menlo, monospace);
    font-size: var(--text-2xs);
    line-height: 1.45;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .command-out.clamped {
    /* --clamp-lines comes from CMD_CLAMP_LINES; 1.45em is this block's own
       line-height and 0.7rem its vertical padding. */
    max-height: calc(var(--clamp-lines) * 1.45em + 0.7rem);
    overflow: hidden;
  }
  .command-out.err {
    color: var(--usage-crit);
  }
  .command .bang {
    opacity: 0.6;
    margin-right: 0.15rem;
  }
  /* A system reminder and an unrecognised harness block are both noise the
     harness added, not the human's words: folded to one quiet line, opened
     only when someone wants to see what was in it. */
  .reminders,
  .harness {
    margin: 0.25rem 0 0.4rem;
    font-size: var(--text-2xs);
  }
  .reminders > summary,
  .harness > summary {
    cursor: pointer;
    display: inline-block;
    padding: 0.05rem 0.4rem;
    border: 1px solid var(--border);
    border-radius: var(--radius-pill);
    color: var(--fg-muted);
    background: var(--bg-pane);
    font-family: var(--mono, ui-monospace, SFMono-Regular, Menlo, monospace);
  }
  .reminder-body,
  .harness-body {
    margin: 0.3rem 0 0;
    padding: 0.35rem 0.55rem;
    border: 1px solid var(--border);
    border-radius: var(--radius-md);
    background: var(--bg-pane);
    color: var(--fg-muted);
    font-family: var(--mono, ui-monospace, SFMono-Regular, Menlo, monospace);
    line-height: 1.45;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
  }
  .held-lines {
    display: flex;
    flex-direction: column;
    gap: 4px;
    padding: 4px 12px 0;
  }
  .held-chip {
    display: flex;
    align-items: center;
    gap: 6px;
    font-size: var(--text-xs);
    color: var(--fg-muted);
    min-width: 0;
  }
  .held-text {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    min-width: 0;
  }
  .held-state {
    flex: none;
  }
  .held-cancel {
    flex: none;
    font-size: var(--text-xs);
    padding: 0 4px;
  }
  .interrupt {
    margin: 0.3rem 0 0.5rem;
    color: var(--usage-warn);
    font-size: var(--text-2xs);
    font-style: italic;
  }
  .notification {
    display: flex;
    align-items: baseline;
    gap: 0.4rem;
    margin: 0.3rem 0;
    padding: 0.2rem 0.5rem;
    border-left: 3px solid var(--border);
    border-radius: var(--radius-sm);
    font-size: var(--text-2xs);
    color: var(--fg-muted);
    background: var(--bg-pane);
  }
  .notification[data-tone='warn'] {
    border-left-color: var(--usage-warn);
  }
  .notification[data-tone='error'] {
    border-left-color: var(--usage-crit);
  }
  .notification.clickable {
    width: 100%;
    text-align: left;
    font: inherit;
    cursor: pointer;
  }
  .notification.clickable:hover {
    border-left-color: var(--accent);
  }
  .note-mark {
    flex: 0 0 auto;
  }
  .note-label {
    min-width: 0;
    overflow-wrap: anywhere;
  }
  .note-time {
    flex: 0 0 auto;
    margin-left: auto;
    padding-left: 0.4rem;
    font-size: var(--text-2xs);
  }
  .scroll-actions {
    position: absolute;
    right: 1rem;
    bottom: 1rem;
    display: flex;
    align-items: center;
    gap: 0.5rem;
  }
  .turn-nav {
    display: flex;
    gap: 0.35rem;
  }
  .turn-step,
  .latest {
    padding: 0.3rem 0.7rem;
    border: 1px solid var(--border);
    border-radius: var(--radius-pill);
    background: var(--bg-pane);
    color: var(--fg);
    font-size: var(--text-2xs);
    cursor: pointer;
    box-shadow: 0 2px 8px color-mix(in srgb, var(--fg) 15%, transparent);
  }
  .turn-step:hover,
  .latest:hover {
    border-color: var(--accent);
  }
  .turn-step:disabled {
    opacity: 0.4;
    cursor: default;
  }
  .turn-step:disabled:hover {
    border-color: var(--border);
  }
  .latest.fresh {
    border-color: var(--accent);
    color: var(--accent);
    font-weight: 600;
  }

  /* A pane narrow enough that the 1.1rem gutters cost more than they give,
     and the blocked notice can no longer hold its text and button on one
     line. */
  @container chat (max-width: 34rem) {
    .thread,
    .composer,
    .readonly,
    .viewing,
    .switch-notice {
      padding-inline: 0.6rem;
    }
    .blocked {
      flex-direction: column;
      align-items: stretch;
      gap: 0.45rem;
    }
    .scroll-actions {
      right: 0.5rem;
      bottom: 0.5rem;
    }
  }
</style>

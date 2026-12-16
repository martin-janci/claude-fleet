// Extra fleets: further hubs this window shows beside the one it resolved to
// at launch (multi-hub design, docs/superpowers/specs/2026-10-17-desktop-multi-hub-design.md).
//
// The primary fleet's rows stay in the stores they always lived in
// (sessions.ts, hosts.ts, projects.ts). An extra fleet's rows live HERE, one
// map per fleet, because ids collide across hubs: both hubs have a session 1
// and a host `mac`. Its events arrive on their own channel, `fleet:event`
// (`{fleet, name, payload}`, `backend/fleets.rs` `TaggedSink`), so no row
// from another hub can ever be merged into a primary store by mistake.
//
// Every action on an extra fleet's row passes `fleet`, and the backend routes
// it to that fleet's hub with the same argument mapping the primary uses
// (`Fleets::select`, design D6). Only the commands in the backend's
// `FLEET_SCOPED` list accept it; `FLEET_SCOPED` below mirrors that list and
// `fleets.test.ts` holds the two together.
import { derived, get, writable, type Readable } from 'svelte/store';
import { listen } from '@tauri-apps/api/event';
import { invokeCmd, type IpcError, type Result } from './result';
import type { HubConnection } from './hub_connection';
import { sessionIdentity, sessionIsStale, type SessionRow } from './sessions';
import { applyPing, type HostPing, type HostRow } from './hosts';
import type { ProjectRow, ProjectTreeRow } from './projects';
import { readPref, writePref } from './prefs';
import { attentionState, byTriage, countsTowardBadge } from './attention';
import { attentionFactsFrom } from './attention_facts';
import { attentionIdleMinutes } from './notify';
import type { PrFilter, PrList } from './prs';
import type { OrgDetail } from './orgs';
import { createListRace, type ListRace } from './row_store';
import { rowWaitsOnMe, type MyGrantsAnswer, type SessionAccess } from './access';
import { shq } from './shell';

/** The slot id of the launch-time fleet (`backend::fleets::PRIMARY`). */
export const PRIMARY = 'primary';

/** The commands that take a `fleet` argument (`backend::fleets::FLEET_SCOPED`). */
export const FLEET_SCOPED = [
  'list_sessions',
  'new_session',
  'kill_session',
  'send_prompt',
  'set_session_friendly_name',
  'pin_session',
  'list_hosts',
  'list_projects',
  // Phase 2: an extra fleet's session opens in its own view.
  'session_conversation',
  'session_tool_detail',
  'capture_session',
  'touch_session_viewed',
  // Phase 2: the PRs page per fleet.
  'list_pull_requests',
  // Settings › Environment per fleet: a person's own variables on each hub,
  // and the two reads that say what this device may change there.
  'env_vars',
  'env_vars_list',
  'env_var_set',
  'env_var_unset',
  'my_grants',
  'setting_proposals',
  // Settings › Company per fleet: the org_admin / realm_admin pages
  // (Organisations, Devices, People, Groups) on each hub, judged by that
  // hub, and the lists their option selects read.
  'list_orgs',
  'add_org',
  'update_org',
  'remove_org',
  'add_org_rule',
  'remove_org_rule',
  'org_rule_preview',
  'set_org_setting',
  'add_org_project',
  'remove_org_project',
  'assign_host_org',
  'assign_tracker_org',
  'set_org_member',
  'remove_org_member',
  'org_member_grants',
  'revoke_org_member_grants',
  'revoke_org_share',
  'narrow_org_share',
  'list_devices',
  'pair_device',
  'update_device',
  'revoke_device',
  'bind_device_org',
  'grant_device_catalog',
  'list_people',
  'add_person',
  'rename_person',
  'disable_person',
  'enable_person',
  'list_groups',
  'list_trackers',
  'catalog_list_catalogs',
  // Phase 3b: who this device is on each fleet.
  'my_profile',
  // Phase 3: an extra fleet's session in the full conversation panel.
  'session_conversations',
  'session_activity',
  'restart_session',
  // New session on an extra fleet that lacks the repository: clone it
  // there first.
  'add_project',
] as const;
export type FleetScopedCommand = (typeof FLEET_SCOPED)[number];

/**
 * The envelope that sends `command` to `fleet`: nothing extra for the
 * primary, `{ fleet }` for an extra fleet — and a refusal when the command
 * is not fleet-scoped, since the backend would ignore an argument it does
 * not take and act on the PRIMARY fleet instead (multi-hub design D6).
 */
export function fleetArgs(command: string, fleet: string | null | undefined): Result<Record<string, unknown>> {
  if (!fleet || fleet === PRIMARY) return { ok: true, value: {} };
  if (!(FLEET_SCOPED as readonly string[]).includes(command))
    return {
      ok: false,
      error: { code: 'E_INVALID', message: `${command} cannot be sent to another fleet from this window` },
    };
  return { ok: true, value: { fleet } };
}

/**
 * `invokeCmd` on `fleet` (the primary when null): `payload` plus the
 * envelope `fleetArgs` gives, or its refusal. A call with nothing to send
 * passes no payload at all, as the primary's callers always have.
 */
export function invokeOnFleet<T>(command: string, payload: Record<string, unknown>, fleet?: string | null): Promise<Result<T>> {
  const f = fleetArgs(command, fleet);
  if (!f.ok) return Promise.resolve(f);
  const all = { ...payload, ...f.value };
  return Object.keys(all).length ? invokeCmd<T>(command, all) : invokeCmd<T>(command);
}

/** One fleet, as `fleets_list` answers it. Carries no token. */
export interface FleetInfo {
  id: string;
  label: string;
  url: string | null;
  color: string;
  primary: boolean;
  /** A standalone primary: this app's own fleet. */
  local: boolean;
  client_name: string | null;
  /** The live link; null for a fleet that is not connected at all. */
  connection: HubConnection | null;
  /** Why a configured fleet is not in use. */
  unavailable: string | null;
  /** The fleet id the hub's `ready` frame named (Phase 2); null until it
   *  has, or from a hub older than the field. */
  fleet_id?: string | null;
  /** The fleet this one is the same hub as (Phase 2, by `fleet_id`): its
   *  rows are not shown and its calls are refused. */
  duplicate_of?: string | null;
}

/** One extra fleet's rows, keyed within that fleet only. */
export interface FleetRows {
  sessions: Map<number, SessionRow>;
  hosts: Map<string, HostRow>;
  projects: ProjectTreeRow[];
  /** Its orgs as that hub lists them to this device (Phase 3a: the
   *  sidebar's Organisation filter). Absent until read; a hub that will not
   *  list them leaves it absent, which is not an error. */
  orgs?: OrgDetail[];
  /** A list call failed; shown on the fleet's header. */
  error: string | null;
  /** Its sessions have been listed once. Until then the rows hold only what
   *  events brought, so they are no baseline for notifications (review
   *  w01-13; the primary's `sessionsLoaded`). */
  loaded?: boolean;
  /** Who this device is on that hub, and the levels granted to that person
   *  there (`my_grants`, review w11-1): which rows' waits are theirs. Absent
   *  until read, and on a hub that will not say; every row then counts. */
  me?: number | null;
  grants?: ReadonlyMap<number, string>;
}

/** The envelope of `fleet:event`. */
export interface FleetEvent {
  fleet: string;
  name: string;
  payload: unknown;
}

const fleetsStore = writable<FleetInfo[]>([]);
/** Every fleet this window shows, the primary first. */
export const fleets: Readable<FleetInfo[]> = { subscribe: fleetsStore.subscribe };

const rowsStore = writable<Map<string, FleetRows>>(new Map());
/** Each extra fleet's rows, by slot id. */
export const fleetRows: Readable<Map<string, FleetRows>> = { subscribe: rowsStore.subscribe };

/** The extra fleets only. */
export const extraFleets = derived(fleetsStore, ($f) => $f.filter((f) => !f.primary));

/** Whether this window shows more than one fleet — the switcher, badges and
 *  extra groups appear only then. */
export const multiFleet = derived(extraFleets, ($x) => $x.length > 0);

/** The fleets a per-fleet Settings page (Environment, Company) offers in its
 *  Fleet picker: every one but a duplicate, whose calls are refused. */
export function fleetChoices(list: readonly FleetInfo[]): FleetInfo[] {
  return list.filter((f) => !f.duplicate_of);
}

/**
 * How a per-fleet Settings page names the fleet `id` picked in its Fleet
 * picker: `where` for its sentences ("https://hub" or "Company
 * (https://hub)"), the name this device is paired under there (for the
 * operator's `fleet-hub client trust <name>`), and the extra fleet's row
 * (null for the primary, or a fleet that is gone).
 */
export function fleetPlace(
  id: string,
  list: readonly FleetInfo[],
  primary: { url: string | null; client_name: string | null },
): { where: string; clientName: string | null; current: FleetInfo | null } {
  if (id === PRIMARY) return { where: primary.url ?? 'the hub', clientName: primary.client_name, current: null };
  const current = fleetChoices(list).find((f) => f.id === id) ?? null;
  return {
    where: current ? `${current.label} (${current.url ?? 'its hub'})` : 'that hub',
    clientName: current?.client_name ?? null,
    current,
  };
}

/** A key unique across fleets, for any flat collection that has to hold rows
 *  from more than one hub (`company\u0000 12`). */
export function fleetKey(fleet: string, id: number | string): string {
  return `${fleet}\u0000${id}`;
}

// ── the filter ──────────────────────────────────────────────────────────

const FILTER_PREF = 'ui.fleetFilter';
const isFilter = (v: unknown): v is string => typeof v === 'string' && v.length > 0 && v.length <= 32;

/** `all`, or one fleet's slot id. A per-viewer convenience, kept in prefs. */
export const fleetFilter = writable<string>(readPref<string>(FILTER_PREF, 'all', isFilter));
fleetFilter.subscribe((v) => writePref(FILTER_PREF, v));

/** Whether the filter shows fleet `id`. A filter naming a fleet that is gone
 *  shows everything rather than nothing. */
export function filterShows(filter: string, id: string, known: FleetInfo[]): boolean {
  if (filter === 'all' || !known.some((f) => f.id === filter)) return true;
  return filter === id;
}

/** Whether the primary's own lists are shown under the current filter. */
export const showPrimary = derived([fleetFilter, fleetsStore], ([$filter, $fleets]) =>
  filterShows($filter, PRIMARY, $fleets),
);

/** The extra fleets the filter shows, with their rows. */
export const visibleExtraFleets = derived(
  [fleetFilter, fleetsStore, rowsStore],
  ([$filter, $fleets, $rows]) =>
    $fleets
      .filter((f) => !f.primary && filterShows($filter, f.id, $fleets))
      // A duplicate's rows are the other fleet's twice over: never shown.
      .map((f) => ({ fleet: f, rows: f.duplicate_of ? emptyRows() : ($rows.get(f.id) ?? emptyRows()) })),
);

// ── applying events ─────────────────────────────────────────────────────

export function emptyRows(): FleetRows {
  return { sessions: new Map(), hosts: new Map(), projects: [], error: null, loaded: false };
}

function isObj(v: unknown): v is Record<string, unknown> {
  return typeof v === 'object' && v !== null;
}

/** One extra fleet's re-list rule (review r07, as `projects.ts` keeps it):
 *  every frame touches the key it changed, so a list answer in flight loses
 *  to it, and an older list never lands over a newer one — a reconnect asks
 *  twice (`connected`, then `hub:resynced`) and the two can answer out of
 *  order. */
export interface FleetRaces {
  sessions: ListRace<number>;
  hosts: ListRace<string>;
  projects: ListRace<number>;
}

const races = new Map<string, FleetRaces>();

function racesFor(fleet: string): FleetRaces {
  let r = races.get(fleet);
  if (!r) {
    r = { sessions: createListRace(), hosts: createListRace(), projects: createListRace() };
    races.set(fleet, r);
  }
  return r;
}

/** The collections of one fleet's rows. */
type RowPart = keyof FleetRaces;

// ── one id space (Phase 3) ──────────────────────────────────────────────
//
// An extra fleet's session row carries its fleet (`SessionRow.fleet`), so
// whatever holds the row can send each call to the right hub. And every
// store keyed by session id keys it by `sessionKey`: the id itself for a
// primary row, as it always was, and a negative number for an extra fleet's
// (fleet, id) pair. Hubs number sessions from 1, so the two never collide,
// and a store written for the primary needs no other change to hold both.

function withFleet(row: SessionRow, fleet: string): SessionRow {
  return fleet === PRIMARY || row.fleet === fleet ? row : { ...row, fleet };
}

const keyOfPair = new Map<string, number>();
const pairOfKey = new Map<number, { fleet: string; id: number }>();
// The last key handed out. A key is never handed out twice: a removed
// fleet's pairs are forgotten, and the same (fleet, id) added again takes a
// fresh key, so nothing keyed by the old one follows it (review w08-4).
let lastKey = 0;

/** The key a session is stored under in this window (see above). Stable
 *  for the life of the window; never sent to a hub. */
export function sessionKey(s: Pick<SessionRow, 'id' | 'fleet'>): number {
  const fleet = s.fleet;
  if (!fleet || fleet === PRIMARY) return s.id;
  const pair = `${fleet}\u0000${s.id}`;
  let key = keyOfPair.get(pair);
  if (key === undefined) {
    key = -++lastKey;
    keyOfPair.set(pair, key);
    pairOfKey.set(key, { fleet, id: s.id });
  }
  return key;
}

/** The fleet and hub id a `sessionKey` stands for: the primary's own id for
 *  a non-negative key, null for a negative key this window never handed out. */
export function keyTarget(key: number): { fleet: string; id: number } | null {
  return key >= 0 ? { fleet: PRIMARY, id: key } : (pairOfKey.get(key) ?? null);
}

/** The live row behind a key: the extra fleet's row, or undefined. The
 *  primary's rows live in `sessions.ts`, which the caller reads itself. */
export function awayRow(key: number): SessionRow | undefined {
  const t = keyTarget(key);
  if (!t || t.fleet === PRIMARY) return undefined;
  return get(rowsStore).get(t.fleet)?.sessions.get(t.id);
}

// ── the guards the primary's session store has (`sessions.ts`) ──────────
//
// An extra fleet's rows race the same way the primary's do: a command's
// returned snapshot can land after a newer `session:updated`, a
// `session:updated` already queued can land after the kill ("ghost
// session"), and a list answer can land after events that are newer than
// it. So, per fleet: a known older `row_version` of the same session is
// dropped, a killed id keeps a short tombstone, and a list merges through the
// fleet's race (`FleetRaces`) with what changed while it was out.

/** How long a killed session's id refuses a late `session:updated`. */
export const FLEET_TOMBSTONE_MS = 5000;

/** Per fleet, per killed id: until when, and which session it was (null when
 *  the kill named only the id of a row this window never held). */
const tombstones = new Map<string, Map<number, { until: number; identity: string | null }>>();

function liveTombstone(fleet: string | undefined, id: number): { identity: string | null } | null {
  if (fleet === undefined) return null;
  const t = tombstones.get(fleet)?.get(id);
  if (!t) return null;
  if (t.until > Date.now()) return t;
  tombstones.get(fleet)?.delete(id);
  return null;
}

/** Whether `row` may be written over what `rows` holds for its id. `how`:
 *  `updated` (an event about a row we may have killed), `created` or
 *  `command` (a row that is new, or the answer to the person's own request:
 *  passes a tombstone unless it is the very session that was killed). */
function admitSession(
  fleet: string | undefined,
  rows: FleetRows,
  row: SessionRow,
  how: 'updated' | 'created' | 'command',
): boolean {
  const tomb = liveTombstone(fleet, row.id);
  if (tomb) {
    if (how === 'updated') return false;
    if (tomb.identity === null || tomb.identity === sessionIdentity(row)) return false;
    tombstones.get(fleet!)?.delete(row.id);
  }
  const current = rows.sessions.get(row.id);
  return !(current && sessionIsStale(row, current));
}

function putSession(fleet: string | undefined, rows: FleetRows, row: SessionRow, how: 'updated' | 'created' | 'command'): void {
  if (!admitSession(fleet, rows, row, how)) return;
  rows.sessions.set(row.id, fleet === undefined ? row : withFleet(row, fleet));
  if (fleet !== undefined) racesFor(fleet).sessions.touch(row.id);
}

function dropSession(fleet: string | undefined, rows: FleetRows, id: number): void {
  const current = rows.sessions.get(id);
  rows.sessions.delete(id);
  if (fleet === undefined) return;
  racesFor(fleet).sessions.touch(id);
  let m = tombstones.get(fleet);
  if (!m) tombstones.set(fleet, (m = new Map()));
  // A second drop of a row already gone (the kill's own answer, then its
  // `session:killed` frame) keeps the identity the first one recorded: a
  // null one would refuse a new session that reuses the id.
  const identity = current ? sessionIdentity(current) : (liveTombstone(fleet, id)?.identity ?? null);
  m.set(id, { until: Date.now() + FLEET_TOMBSTONE_MS, identity });
}

/** The event names that change an extra fleet's rows, and which of its
 *  collections each one writes. */
const ROW_EVENTS = new Map<string, RowPart>([
  ['session:created', 'sessions'],
  ['session:updated', 'sessions'],
  ['session:killed', 'sessions'],
  ['host:added', 'hosts'],
  ['host:probed', 'hosts'],
  ['host:pinged', 'hosts'],
  ['host:removed', 'hosts'],
  ['project:updated', 'projects'],
]);

/** Apply one row event (`ROW_EVENTS`) to that fleet's rows, in place.
 *  Unknown names are ignored — this fleet's view keeps sessions, hosts and
 *  projects only (Phase 1); `onFleetEvent` handles the `hub:*` frames.
 *  With `fleet`, that fleet's stale-row and tombstone guards apply and each
 *  frame touches the key it changed in the fleet's race. */
export function applyFleetEvent(
  rows: FleetRows,
  e: Pick<FleetEvent, 'name' | 'payload'>,
  fleet?: string,
): void {
  const race = fleet === undefined ? undefined : racesFor(fleet);
  const p = e.payload;
  switch (e.name) {
    case 'session:created':
    case 'session:updated':
      if (isObj(p) && typeof p.id === 'number')
        putSession(fleet, rows, p as unknown as SessionRow, e.name === 'session:created' ? 'created' : 'updated');
      break;
    case 'session:killed':
      if (isObj(p) && typeof p.id === 'number') dropSession(fleet, rows, p.id);
      break;
    case 'host:added':
    case 'host:probed':
      if (isObj(p) && typeof p.alias === 'string') {
        rows.hosts.set(p.alias, p as unknown as HostRow);
        race?.hosts.touch(p.alias);
      }
      break;
    case 'host:pinged':
      if (isObj(p) && typeof p.alias === 'string') {
        const old = rows.hosts.get(p.alias);
        // Flattened as the primary's hosts store does: the row keeps the
        // health sample at top level, never under `health`.
        if (old) {
          rows.hosts.set(p.alias, applyPing(old, p as unknown as HostPing));
          race?.hosts.touch(p.alias);
        }
      }
      break;
    case 'host:removed':
      if (isObj(p) && typeof p.alias === 'string') {
        rows.hosts.delete(p.alias);
        race?.hosts.touch(p.alias);
      }
      break;
    case 'project:updated':
      if (isObj(p) && typeof p.id === 'number') {
        const row = p as unknown as ProjectRow;
        race?.projects.touch(row.id);
        const at = rows.projects.findIndex((t) => t.project.id === row.id);
        if (at >= 0) rows.projects[at] = { ...rows.projects[at], project: row };
        else rows.projects.push({ project: row, worktrees: [] });
      }
      break;
  }
}

/** Change one fleet's rows. A fresh `FleetRows` so `$fleetRows` subscribers
 *  see a change; only the collections named in `parts` are copied (and only
 *  those may be mutated by `fn`), so a resync's burst of session events does
 *  not copy the hosts and projects once per event. */
function patchRows(fleet: string, fn: (rows: FleetRows) => void, parts: readonly RowPart[] = ['sessions', 'hosts', 'projects']): void {
  rowsStore.update((m) => {
    const next = new Map(m);
    const rows = next.get(fleet) ?? emptyRows();
    const copy: FleetRows = {
      sessions: parts.includes('sessions') ? new Map(rows.sessions) : rows.sessions,
      hosts: parts.includes('hosts') ? new Map(rows.hosts) : rows.hosts,
      projects: parts.includes('projects') ? [...rows.projects] : rows.projects,
      orgs: rows.orgs,
      error: rows.error,
      loaded: rows.loaded,
      me: rows.me,
      grants: rows.grants,
    };
    fn(copy);
    next.set(fleet, copy);
    return next;
  });
}

function isDuplicate(fleet: string): boolean {
  return !!get(fleetsStore).find((f) => f.id === fleet)?.duplicate_of;
}

function setConnection(fleet: string, c: HubConnection): void {
  fleetsStore.update((list) => list.map((f) => (f.id === fleet ? { ...f, connection: c } : f)));
}

/** Handle one `fleet:event` (exported for the tests). */
export function onFleetEvent(e: FleetEvent): void {
  if (!e || typeof e.fleet !== 'string' || e.fleet === PRIMARY) return;
  const fleet = e.fleet;
  const part = ROW_EVENTS.get(e.name);
  if (part) {
    // A duplicate's rows are another fleet's twice over: never kept, so they
    // never notify twice (review w01-3).
    if (isDuplicate(fleet)) return;
    patchRows(fleet, (rows) => applyFleetEvent(rows, e, fleet), [part]);
  } else if (e.name === 'fleets:changed') {
    // The backend added this fleet after the window listed them (its load
    // runs on its own thread): list again, or an unusable or offline fleet
    // never shows (review w08-1).
    void loadFleets();
  } else if (e.name === 'hub:connection' && isObj(e.payload)) {
    const known = get(fleetsStore).some((f) => f.id === fleet);
    setConnection(fleet, e.payload as unknown as HubConnection);
    if (!known) void loadFleets();
    if ((e.payload as { state?: string }).state === 'connected') {
      // The ready frame that connected it also named its fleet id, which
      // only the list carries (and with it whether it is a duplicate). The
      // race keeps the re-list here and the `hub:resynced` one in order.
      void loadFleets();
      void loadFleetRows(fleet);
    }
  } else if (e.name === 'hub:resynced') {
    void loadFleetRows(fleet);
  } else if (e.name === 'grant:changed') {
    // A share to (or taken from) this person there changes which rows wait
    // on them (review w11-1).
    if (!isDuplicate(fleet)) void loadFleetAccess(fleet);
  }
  // Anything else (tasks, accounts, `work:changed`) is not kept here.
}

/** The primary's own link moved. When it comes up its `ready` frame names
 *  the primary's fleet id, which decides whether an extra fleet is the same
 *  hub twice (`duplicate_of`): an extra fleet that connected first was
 *  listed before that was known, so the list is read again (exported for
 *  the tests). */
export function onPrimaryConnection(c: unknown): void {
  if (isObj(c) && c.state === 'connected') void loadFleets();
}

// ── loading ─────────────────────────────────────────────────────────────

/** Re-read the list of fleets. */
export async function loadFleets(): Promise<Result<FleetInfo[]>> {
  const r = await invokeCmd<FleetInfo[]>('fleets_list');
  // A shape this build does not expect (an older backend, a test double)
  // keeps what we had rather than breaking every derived store.
  if (r.ok && !Array.isArray(r.value)) return { ok: false, error: { code: 'E_PARSE', message: 'fleets_list answered no list' } };
  if (r.ok) {
    fleetsStore.set(r.value);
    // Drop the rows of a fleet that is gone, and of one that turned out to
    // be a duplicate (it may have listed before the primary named its id).
    const ids = new Set(r.value.filter((f) => !f.duplicate_of).map((f) => f.id));
    rowsStore.update((m) => new Map([...m].filter(([id]) => ids.has(id))));
  }
  return r;
}

/** List one extra fleet's sessions, hosts and projects from its hub. Each
 *  list merges through the fleet's race (`FleetRaces`) rather than replacing
 *  what a frame applied while it was in flight. */
export async function loadFleetRows(fleet: string): Promise<void> {
  if (fleet === PRIMARY || isDuplicate(fleet)) return;
  const race = racesFor(fleet);
  const ts = race.sessions.begin();
  const th = race.hosts.begin();
  const tp = race.projects.begin();
  const [s, h, p, o] = await Promise.all([
    invokeCmd<SessionRow[]>('list_sessions', { fleet }),
    invokeCmd<HostRow[]>('list_hosts', { fleet }),
    invokeCmd<ProjectTreeRow[]>('list_projects', { fleet }),
    invokeCmd<OrgDetail[]>('list_orgs', { fleet }),
  ]);
  // The list of fleets may have named it a duplicate while these were out,
  // or it was forgotten (`forgetFleet` drops its race): an answer for a slot
  // that a new fleet of the same label may now hold is dropped (review w40-2).
  if (isDuplicate(fleet) || races.get(fleet) !== race) return;
  void loadFleetAccess(fleet);
  patchRows(fleet, (rows) => {
    if (s.ok && Array.isArray(s.value)) {
      // Killed (tombstoned) or older than the row held: the list never
      // brings it back or rolls it back.
      // (An older one stays listed so `keepCurrent` keeps the held row.)
      const listed = s.value.filter((r) => admitSession(fleet, rows, r, 'command') || rows.sessions.has(r.id));
      const out = race.sessions.mergeList(
        [...rows.sessions.values()],
        listed.map((r) => withFleet(r, fleet)),
        ts,
        (r) => r.id,
        sessionIsStale,
      );
      if (out) rows.sessions = new Map(out.map((r) => [r.id, r]));
      rows.loaded = true;
    }
    if (h.ok && Array.isArray(h.value)) {
      const out = race.hosts.mergeList([...rows.hosts.values()], h.value, th, (r) => r.alias);
      if (out) rows.hosts = new Map(out.map((r) => [r.alias, r]));
    }
    if (p.ok && Array.isArray(p.value)) {
      rows.projects = race.projects.mergeList(rows.projects, p.value, tp, (t) => t.project.id) ?? rows.projects;
    }
    // Orgs only name the Organisation filter's chips: a hub that will not
    // list them to this device keeps the last answer and raises nothing.
    if (o.ok && Array.isArray(o.value)) rows.orgs = o.value;
    const failed = [s, h, p].find((r) => !r.ok) as { ok: false; error: IpcError } | undefined;
    rows.error = failed ? failed.error.message : null;
  });
}

/** Read who this device is on an extra fleet and what is shared with that
 *  person there (review w11-1). Best effort: a failure keeps the last answer. */
export async function loadFleetAccess(fleet: string): Promise<void> {
  const race = racesFor(fleet);
  const r = await invokeCmd<MyGrantsAnswer>('my_grants', { fleet });
  // Dropped when the slot was forgotten meanwhile (review w40-2).
  if (!r.ok || !r.value || isDuplicate(fleet) || races.get(fleet) !== race) return;
  const me = typeof r.value.person_id === 'number' ? r.value.person_id : null;
  const grants = new Map<number, string>();
  for (const g of r.value.grants ?? []) if (typeof g?.session_id === 'number') grants.set(g.session_id, g.level);
  patchRows(fleet, (rows) => {
    rows.me = me;
    rows.grants = grants;
  }, []);
}

/** Whether a row of an extra fleet waits on this person (`rowWaitsOnMe`,
 *  by that fleet's own answer to `my_grants`). */
export function fleetRowWaitsOnMe(rows: Pick<FleetRows, 'me' | 'grants'>, s: Pick<SessionRow, 'id' | 'owner_person_id'>): boolean {
  const me = rows.me ?? null;
  if (me === null) return true;
  if (s.owner_person_id != null && s.owner_person_id === me) return true;
  const level = rows.grants?.get(s.id);
  const access: SessionAccess = level === 'watch' || level === 'answer' || level === 'drive' ? level : null;
  return rowWaitsOnMe(s, access, me);
}

let started = false;

/** Start following every extra fleet: listen first, then list, so an event
 *  landing between the two is applied on top of the answer. */
export async function startFleets(): Promise<void> {
  if (started) return;
  started = true;
  await listen<FleetEvent>('fleet:event', (e) => onFleetEvent(e.payload));
  await listen<unknown>('hub:connection', (e) => onPrimaryConnection(e.payload));
  const r = await loadFleets();
  if (!r.ok) return;
  for (const f of r.value) if (!f.primary && !f.unavailable) void loadFleetRows(f.id);
}

// ── managing ────────────────────────────────────────────────────────────

export interface FleetAdd {
  url: string;
  code: string;
  label?: string;
  color?: string;
  allow_plaintext?: boolean;
}

/** Pair with another hub and start showing it (Settings → Hub & sync). */
export async function addFleet(args: FleetAdd): Promise<Result<FleetInfo>> {
  const r = await invokeCmd<FleetInfo>('fleet_add', { args });
  if (r.ok) {
    await loadFleets();
    void loadFleetRows(r.value.id);
  }
  return r;
}

/** Stop showing an extra fleet and forget its token here. Revokes nothing. */
export async function removeFleet(id: string): Promise<Result<null>> {
  const r = await invokeCmd<null>('fleet_remove', { args: { id } });
  if (r.ok) forgetFleet(id);
  // A remove that did not finish has still stopped the fleet's link (the
  // backend keeps it as unusable): the list says so, the held "live" does
  // not (review w08-2).
  await loadFleets();
  return r;
}

/** Forget what this window keeps about a removed fleet's slot. Slot ids are
 *  reused by label, so a fleet added again as "company" (or another hub that
 *  takes the label) must not inherit the open session, the races, the
 *  tombstones or the remembered repositories of the old one (review w01-12). */
function forgetFleet(id: string): void {
  if (get(fleetFilter) === id) fleetFilter.set('all');
  if (get(fleetSelection)?.fleet === id) closeFleetSession();
  races.delete(id);
  tombstones.delete(id);
  const map = readPref<Record<string, string>>(FLEET_BY_REPO_PREF, {}, isRepoMap);
  const kept = Object.fromEntries(Object.entries(map).filter(([, f]) => f !== id));
  if (Object.keys(kept).length !== Object.keys(map).length) writePref(FLEET_BY_REPO_PREF, kept);
  const keys = [...pairOfKey].filter(([, p]) => p.fleet === id).map(([k]) => k);
  for (const fn of forgetHooks) fn(id, keys);
  for (const k of keys) {
    const p = pairOfKey.get(k)!;
    pairOfKey.delete(k);
    keyOfPair.delete(`${p.fleet}\u0000${p.id}`);
  }
}

/** What other modules keep per fleet slot (the sidebar's Machine / Org
 *  picks and folds, `fleet_filters.ts`) forgets it here too. A hook rather
 *  than an import: those modules import this one. */
/** `keys` are the `sessionKey`s the fleet's sessions had in this window,
 *  still resolvable by `keyTarget` while the hook runs. */
const forgetHooks: ((id: string, keys: number[]) => void)[] = [];
export function onFleetForgotten(fn: (id: string, keys: number[]) => void): void {
  forgetHooks.push(fn);
}

/** An extra fleet's Retry. */
export async function retryFleet(id: string): Promise<Result<null>> {
  const r = await invokeCmd<null>('fleet_retry_now', { args: { id } });
  await loadFleets();
  return r;
}

// ── acting on an extra fleet's rows ─────────────────────────────────────

/** Apply a row a command returned, under the same guards as an event: it
 *  never overwrites a newer version of that session, and never brings back
 *  the session a kill just removed (`sessions.ts::acceptCommandRow`). */
function acceptFleetRow(fleet: string, row: unknown): void {
  if (!isObj(row) || typeof row.id !== 'number') return;
  patchRows(fleet, (rows) => putSession(fleet, rows, row as unknown as SessionRow, 'command'), ['sessions']);
}

/** Call a fleet-scoped command on `fleet`'s hub. */
export function fleetCmd<T>(cmd: FleetScopedCommand, fleet: string, args: Record<string, unknown> = {}): Promise<Result<T>> {
  return invokeCmd<T>(cmd, { ...args, fleet });
}

export function fleetSendPrompt(fleet: string, s: SessionRow, prompt: string): Promise<Result<null>> {
  return fleetCmd('send_prompt', fleet, {
    args: { host_alias: s.host_alias, tmux_name: s.tmux_name, prompt, submit: true },
  });
}

/** Press one key in an extra fleet's session instead of typing: answer or
 *  dismiss a dialog, interrupt a turn. */
export function fleetSendKey(fleet: string, s: SessionRow, key: 'Enter' | 'Escape' | 'C-c'): Promise<Result<null>> {
  return fleetCmd('send_prompt', fleet, {
    args: { host_alias: s.host_alias, tmux_name: s.tmux_name, prompt: '', submit: false, keys: key },
  });
}

/** Relaunch an extra fleet's session under another model or effort (the
 *  conversation panel's picker), on its own hub. */
export async function fleetRestartSession(
  fleet: string,
  s: Pick<SessionRow, 'host_alias' | 'tmux_name'>,
  launch: { model?: string; effort?: string },
): Promise<Result<SessionRow>> {
  const r = await fleetCmd<SessionRow>('restart_session', fleet, {
    args: { host_alias: s.host_alias, name: s.tmux_name, ...launch },
  });
  if (r.ok) acceptFleetRow(fleet, r.value);
  return r;
}

/** Why nothing can be written to `fleet`'s sessions right now (its link is
 *  down or it is not in use), or null. Only the link: what a person may do
 *  on that hub is that hub's call, and it answers each write itself. */
export const fleetBlocked = derived(fleetsStore, ($fleets) => (fleet: string | null | undefined): string | null => {
  if (!fleet || fleet === PRIMARY) return null;
  const f = $fleets.find((x) => x.id === fleet);
  if (!f) return 'That fleet is no longer connected to this window.';
  if (f.unavailable) return f.unavailable;
  if (f.duplicate_of) return `${f.label} is the same hub as ${f.duplicate_of}.`;
  const cw = connectionWord(f);
  return cw.tone === 'ok' ? null : `${f.label} is ${cw.word}, so nothing can be sent there right now.`;
});

export async function fleetKillSession(fleet: string, s: SessionRow): Promise<Result<number>> {
  const r = await fleetCmd<number>('kill_session', fleet, { args: { host_alias: s.host_alias, name: s.tmux_name } });
  // The kill went through and only the hub's reconcile after it failed: the
  // session is gone, as the primary's `killSession` reads it (review w90-6).
  const landed = !r.ok && (r.error.details as { kill_landed?: unknown } | null | undefined)?.kill_landed === true;
  if (r.ok || landed) patchRows(fleet, (rows) => dropSession(fleet, rows, s.id), ['sessions']);
  return landed ? { ok: true, value: s.id } : r;
}

export async function fleetRenameSession(fleet: string, s: SessionRow, name: string): Promise<Result<SessionRow>> {
  const r = await fleetCmd<SessionRow>('set_session_friendly_name', fleet, {
    args: { host_alias: s.host_alias, tmux_name: s.tmux_name, friendly_name: name },
  });
  if (r.ok) acceptFleetRow(fleet, r.value);
  return r;
}

export async function fleetPinSession(fleet: string, s: SessionRow, pinned: boolean): Promise<Result<SessionRow>> {
  const r = await fleetCmd<SessionRow>('pin_session', fleet, { args: { session_id: s.id, pinned } });
  if (r.ok) acceptFleetRow(fleet, r.value);
  return r;
}

export interface FleetNewSession {
  host_alias: string;
  project_id: number;
  /** Phase 2: `work` (the default) or `shell`. */
  kind?: 'work' | 'shell';
  /** The tmux name. */
  name: string;
  friendly_name?: string | null;
  /** A branch for a fresh worktree; null works in the project's checkout. */
  new_worktree?: string | null;
  /** A shell session's command run on start. */
  start_command?: string | null;
  /** The launch choices `new_session` takes on every hub (review w01-2):
   *  null is that host's default, and Claude Code for `agent`. */
  model?: string | null;
  effort?: string | null;
  agent?: string | null;
}

export async function fleetNewSession(fleet: string, a: FleetNewSession): Promise<Result<SessionRow>> {
  const r = await fleetCmd<SessionRow>('new_session', fleet, {
    args: {
      host_alias: a.host_alias,
      project_id: a.project_id,
      worktree_id: null,
      name: a.name,
      new_worktree: a.new_worktree ?? null,
      base_branch: null,
      kind: a.kind ?? 'work',
      start_command: a.start_command ?? null,
      friendly_name: a.friendly_name ?? null,
      model: a.model ?? null,
      effort: a.effort ?? null,
      agent: a.agent ?? null,
    },
  });
  if (r.ok) acceptFleetRow(fleet, r.value);
  return r;
}

/** The GitHub `owner/repo` a GitHub remote URL names (`git@github.com:o/r.git`,
 *  `https://github.com/o/r`, `ssh://git@github.com/o/r`), or null. */
export function githubRepoOf(url: string): { owner: string; repo: string } | null {
  const m = /^(?:git@github\.com:|ssh:\/\/git@github\.com\/|https?:\/\/github\.com\/)([^/\s]+)\/([^/\s]+?)(?:\.git)?\/?$/.exec(
    url.trim(),
  );
  return m ? { owner: m[1], repo: m[2] } : null;
}

/** Add a repository to an extra fleet by cloning `url` — the window's
 *  project's own GitHub origin (`ProjectRow::github_origin`), never a URL
 *  made up from its owner/repo, which need not name it on GitHub — onto
 *  `host_alias` there, for a New session on a fleet that does not have the
 *  repository yet. A fleet that has it after all (its list was stale) is
 *  re-listed and its row answered. */
export async function fleetCloneProject(
  fleet: string,
  host_alias: string,
  url: string,
): Promise<Result<ProjectTreeRow>> {
  const r = await fleetCmd<ProjectTreeRow>('add_project', fleet, {
    args: { host_alias, source: { kind: 'clone', url } },
  });
  if (r.ok || r.error.code !== 'E_EXISTS') return r;
  const named = githubRepoOf(url);
  if (!named) return r;
  await loadFleetRows(fleet);
  const p = repoProject(get(fleetRows).get(fleet)?.projects, named.owner, named.repo);
  return p ? { ok: true, value: p } : r;
}

// ── an extra fleet's session, opened (Phase 2) ──────────────────────────

/** The extra fleet's session on screen, by its fleet and its id there. Null
 *  while the primary's own selection (`selectedSession`) is what is shown.
 *  Kept apart from that selection on purpose: every primary module reads it
 *  as an id in the primary's space, where this id means another session. */
export const fleetSelection = writable<{ fleet: string; id: number } | null>(null);

/** The opened session's fleet and live row, or null when none is open or it
 *  has gone (killed, its fleet removed). */
export const selectedFleetSession = derived([fleetSelection, fleetsStore, rowsStore], ([$sel, $fleets, $rows]) => {
  if (!$sel) return null;
  const fleet = $fleets.find((f) => f.id === $sel.fleet && !f.primary);
  const row = $rows.get($sel.fleet)?.sessions.get($sel.id);
  return fleet && row ? { fleet, row } : null;
});

/** Open an extra fleet's session in the main view. */
export function openFleetSession(fleet: string, id: number): void {
  if (fleet === PRIMARY) return;
  fleetSelection.set({ fleet, id });
}

/** Go back to the primary's own selection. */
export function closeFleetSession(): void {
  fleetSelection.set(null);
}

/** Its finished turns read as seen, on its own hub. */
export async function fleetTouchViewed(fleet: string, s: Pick<SessionRow, 'id'>): Promise<void> {
  const r = await fleetCmd<SessionRow>('touch_session_viewed', fleet, { args: { session_id: s.id } });
  if (r.ok) acceptFleetRow(fleet, r.value);
}

/** A read-only snapshot of its pane, from its own hub. */
export function fleetCaptureSession(fleet: string, s: SessionRow, scrollback = 200): Promise<Result<string>> {
  return fleetCmd<string>('capture_session', fleet, { args: { session_id: s.id, scrollback_lines: scrollback } });
}

/** The pty id an extra fleet's terminal attaches under: never one the
 *  primary's panes use (`agent`, `shell-N`, a pop-out's label). `view`
 *  names the terminal view that owns it: the backend opens and closes by id
 *  alone, so a view remounted while the last one's open is still in flight
 *  must not share its id, or that view's late close ends the new attach. */
export function fleetPtyId(fleet: string, s: Pick<SessionRow, 'id'>, view?: number): string {
  return view === undefined ? `fleet-${fleet}-${s.id}` : `fleet-${fleet}-${s.id}.${view}`;
}

// ── New session: which fleet (Phase 2) ──────────────────────────────────

/** An extra fleet that can start a session in a repository: its project row
 *  for it, by the id that fleet's hub knows it under, or null while that hub
 *  does not have the repository yet — then `cloneUrl` is the GitHub origin
 *  the start clones there first. */
export interface FleetChoice {
  fleet: FleetInfo;
  projectId: number | null;
  /** Set exactly when `projectId` is null. */
  cloneUrl: string | null;
}

const sameText = (a: string, b: string) => a.toLowerCase() === b.toLowerCase();

/** A fleet's (non-system) project for `owner/repo`, matched case-blind. */
const repoProject = (projects: ProjectTreeRow[] | undefined, owner: string, repo: string) =>
  projects?.find((t) => !t.project.system && sameText(t.project.owner, owner) && sameText(t.project.repo, repo));

/** Lower-case letters and digits only: `PapayaPOS` and `papayapos` agree. */
const squash = (s: string) => s.toLowerCase().replace(/[^a-z0-9]/g, '');

/** The connection states in which a fleet cannot start a session now. */
const DOWN_STATES = new Set(['offline', 'hub_too_old', 'hub_too_new']);

/** Whether a fleet's link is down (offline, or a hub this app cannot talk to). */
export function fleetIsDown(f: Pick<FleetInfo, 'connection'>): boolean {
  return DOWN_STATES.has(f.connection?.state ?? '');
}

/** The extra fleets that can be used now (connected or connecting, not a
 *  duplicate, not unavailable), each with its project for `owner/repo` when
 *  it has one. A fleet without the repository is offered too when the
 *  window's project has a GitHub origin (`githubOrigin`), cloned from that
 *  very URL: a company's machines must not vanish from New session because
 *  its hub has not added the project yet. Without one there is nothing
 *  safe to clone (`owner/repo` need not name a GitHub repository), so only
 *  fleets that have the project are offered. A `local/*` project (adopted
 *  with no GitHub origin) is offered no other fleet at all: another fleet's
 *  `local/<dir>` is some other machine's checkout that only shares a folder
 *  name. A fleet that has the project under its origin's own owner/repo
 *  (where cloning that origin registers it) counts as having it. The
 *  projects of a fleet that went offline stay cached, so its link decides
 *  (review w01-5). */
export function fleetChoicesFor(
  owner: string,
  repo: string,
  known: readonly FleetInfo[],
  rows: ReadonlyMap<string, FleetRows>,
  githubOrigin: string | null = null,
): FleetChoice[] {
  if (sameText(owner, 'local')) return [];
  const named = githubOrigin ? githubRepoOf(githubOrigin) : null;
  const cloneUrl = named && githubOrigin ? githubOrigin.trim() : null;
  const out: FleetChoice[] = [];
  for (const f of known) {
    if (f.primary || f.unavailable || f.duplicate_of || fleetIsDown(f)) continue;
    const projects = rows.get(f.id)?.projects;
    // A project named after its directories (`acme/web`) whose origin is
    // `other/site` is registered as `other/site` where a clone of it put it:
    // look for that too, or the fleet the clone went to is offered another
    // clone every time.
    const p = repoProject(projects, owner, repo) ?? (named ? repoProject(projects, named.owner, named.repo) : undefined);
    if (p) out.push({ fleet: f, projectId: p.project.id, cloneUrl: null });
    else if (cloneUrl) out.push({ fleet: f, projectId: null, cloneUrl });
  }
  return out;
}

/** Whether a fleet reads as the one that owns `owner`'s work: its label, or
 *  a label of its hub's host name, is the owner's name (`PapayaPOS` →
 *  the fleet at `fleet.papayapos.dev`, or one labelled "papayapos"). */
export function fleetOwnsOwner(f: Pick<FleetInfo, 'label' | 'url'>, owner: string): boolean {
  const o = squash(owner);
  if (!o) return false;
  if (squash(f.label) === o) return true;
  let host = '';
  try {
    host = f.url ? new URL(f.url).hostname : '';
  } catch {
    host = '';
  }
  return host.split('.').some((part) => squash(part) === o);
}

const FLEET_BY_REPO_PREF = 'newSession.fleetByRepo';
const isRepoMap = (v: unknown): v is Record<string, string> =>
  isObj(v) && Object.values(v).every((x) => typeof x === 'string');

/** The fleet a person last started `owner/repo` on, if any. */
export function rememberedFleetFor(owner: string, repo: string): string | null {
  return readPref<Record<string, string>>(FLEET_BY_REPO_PREF, {}, isRepoMap)[`${owner}/${repo}`.toLowerCase()] ?? null;
}

/** Remember where `owner/repo` was last started — the primary too, so a
 *  start here outranks the owner-matched fleet next time. */
export function rememberFleetFor(owner: string, repo: string, fleet: string): void {
  const map = { ...readPref<Record<string, string>>(FLEET_BY_REPO_PREF, {}, isRepoMap) };
  map[`${owner}/${repo}`.toLowerCase()] = fleet;
  writePref(FLEET_BY_REPO_PREF, map);
}

/** Where New session starts `owner/repo` unless the person picks: the fleet
 *  they last started it on (the primary included), else the extra fleet that
 *  owns the owner's work (design: "PapayaPOS → company") if it already has
 *  the repository, else the primary. A fleet that would first need a clone
 *  is never the default: that clone onto another machine happens only when
 *  the person picks the fleet (or started this repository there before).
 *  Only ever one of `choices` or the primary. */
export function defaultFleetFor(owner: string, choices: readonly FleetChoice[], remembered: string | null): string {
  if (remembered && (remembered === PRIMARY || choices.some((c) => c.fleet.id === remembered))) return remembered;
  return choices.find((c) => c.projectId !== null && fleetOwnsOwner(c.fleet, owner))?.fleet.id ?? PRIMARY;
}

// ── attention per fleet (Phase 2) ───────────────────────────────────────

/** An extra fleet's sessions that need you, worst first, by the same table
 *  the primary's Inbox asks (`inbox.ts::inboxRows`, spelled out here so the
 *  Inbox's badge can count these without an import cycle), with that
 *  fleet's own host facts. Usage facts are the primary's alone, so none. */
export function fleetNeedsYou(rows: FleetRows, idleSecs: number, now: number): SessionRow[] {
  const opts = { idleSecs, now, facts: attentionFactsFrom([...rows.hosts.values()], {}, now) };
  return byTriage(
    // Not a teammate's row seen through team reach, nor a Read share: its
    // waits are its owner's (review w11-1).
    [...rows.sessions.values()].filter((s) => fleetRowWaitsOnMe(rows, s) && countsTowardBadge(attentionState(s, opts))),
    opts,
  );
}

/** Per extra fleet the filter shows: its sessions that need you. Duplicates
 *  and fleets with nothing waiting are left out. */
export const fleetInbox = derived(
  [visibleExtraFleets, attentionIdleMinutes],
  ([$visible, $idle]) => {
    const now = Math.floor(Date.now() / 1000);
    return $visible
      .map(({ fleet, rows }) => ({ fleet, rows: fleetNeedsYou(rows, $idle * 60, now) }))
      .filter((g) => g.rows.length > 0);
  },
);

/** Per extra fleet, filter or not: how many of its sessions need you — the
 *  fleet switcher's chip count. */
export const fleetNeedsCount = derived(
  [fleetsStore, rowsStore, attentionIdleMinutes],
  ([$fleets, $rows, $idle]) => {
    const now = Math.floor(Date.now() / 1000);
    const out = new Map<string, number>();
    for (const f of $fleets) {
      if (f.primary || f.duplicate_of) continue;
      const rows = $rows.get(f.id);
      if (rows) out.set(f.id, fleetNeedsYou(rows, $idle * 60, now).length);
    }
    return out;
  },
);

/** How many sessions need you across the extra fleets the filter shows. */
export const fleetInboxCount = derived(fleetInbox, ($g) => $g.reduce((n, g) => n + g.rows.length, 0));

// ── the PRs page per fleet (Phase 2) ────────────────────────────────────

/** An extra fleet's pull requests, from its own hub. */
export function fleetListPullRequests(
  fleet: string,
  q: { state?: PrFilter; limit?: number } = {},
): Promise<Result<PrList>> {
  const args: { state?: PrFilter; limit?: number } = {};
  if (q.state) args.state = q.state;
  if (q.limit) args.limit = q.limit;
  return fleetCmd<PrList>('list_pull_requests', fleet, { args });
}

// ── federation addresses (Phase 2) ──────────────────────────────────────

/** A federation address (`<fleet-uuid>/session/<host>/<name>`) as this
 *  window names it: `company › mac/dev-x` when the uuid is one of the fleets
 *  it shows, with that fleet. Anything else comes back as it was, fleet null. */
export function fleetAddress(addr: string, known: readonly FleetInfo[]): { text: string; fleet: FleetInfo | null; host: string | null; name: string | null } {
  const m = /^([0-9a-fA-F-]{8,64})\/session\/([^/]+)\/(.+)$/.exec(addr.trim());
  if (!m) return { text: addr, fleet: null, host: null, name: null };
  const fleet = known.find((f) => f.fleet_id && f.fleet_id.toLowerCase() === m[1].toLowerCase()) ?? null;
  if (!fleet) return { text: addr, fleet: null, host: m[2], name: m[3] };
  return { text: `${fleet.label} › ${m[2]}/${m[3]}`, fleet, host: m[2], name: m[3] };
}

/** The extra fleet's session an address names, when that fleet is shown and
 *  has it: what a click on a federation address opens. */
export function fleetSessionAt(
  addr: string,
  known: readonly FleetInfo[],
  rows: ReadonlyMap<string, FleetRows>,
): { fleet: string; id: number } | null {
  const a = fleetAddress(addr, known);
  if (!a.fleet || a.fleet.primary) return null;
  const hit = [...(rows.get(a.fleet.id)?.sessions.values() ?? [])].find(
    (s) => s.host_alias === a.host && s.tmux_name === a.name,
  );
  return hit ? { fleet: a.fleet.id, id: hit.id } : null;
}

export { shq };

/** The hub's own host-alias rule (`validate::host_alias_syntax`): letters,
 *  digits, `.`, `_` and `-`, never a leading `-`. */
export function isHostAliasSyntax(alias: string): boolean {
  return alias.length > 0 && alias.length <= 255 && /^[A-Za-z0-9._][A-Za-z0-9._-]*$/.test(alias);
}

/** The command that attaches to an extra fleet's session from this machine.
 *  Works where this machine's ssh knows the host alias (design: Risks). The
 *  remote command is one quoted word: ssh hands it to the remote shell,
 *  which parses it again, and must still see `=name` quoted. */
export function fleetAttachCommand(s: Pick<SessionRow, 'host_alias' | 'tmux_name'>): string {
  return `ssh -t ${shq(s.host_alias)} ${shq(`tmux attach -t ${shq(`=${s.tmux_name}`)}`)}`;
}

/** Why this machine must not attach to an extra fleet's session, or null
 *  when it may try. `local` is the name a hub gives its OWN machine: from
 *  here it would mean this desktop, so `pty_open` would attach to this
 *  machine's tmux (a different session that may share the name, typed into
 *  blind) and the copied `ssh -t local …` reaches nothing. */
export function fleetAttachRefusal(s: Pick<SessionRow, 'host_alias'>): string | null {
  // Another operator's hub names the alias: one that is not a plain alias
  // (`-oProxyCommand=…`) would be an option to this machine's ssh when the
  // copied command is pasted (review w12-2). `validate::host_alias_syntax`.
  if (!isHostAliasSyntax(s.host_alias))
    return `That hub names this session's host "${s.host_alias}", which is not a host alias this machine's ssh can be given, so it cannot be attached from here: use the Conversation and Snapshot tabs.`;
  // `wsl-<distro>` is the same hazard: `pty_open` resolves it to THIS
  // desktop's WSL distribution when it has one by that name (review w01-9).
  if (/^wsl-/.test(s.host_alias))
    return `This session runs in that hub's own WSL ("${s.host_alias}"). From here that name would mean this machine's WSL, so it cannot be attached from here: use the Conversation and Snapshot tabs, or attach on that machine.`;
  if (s.host_alias !== 'local') return null;
  return "This session runs on that hub's own machine, which it calls \"local\". From here \"local\" would mean this machine, so it cannot be attached from here: use the Conversation and Snapshot tabs, or attach on that machine.";
}

/** The hosts an extra fleet's New… form offers: the visible ones. */
export function fleetHostChoices(rows: Pick<FleetRows, 'hosts'>): HostRow[] {
  return [...rows.hosts.values()].filter((h) => !h.hidden);
}

/** The host that form starts on: the first offered one that is reachable,
 *  else the first offered one — never a hidden host the picker cannot show. */
export function defaultFleetHost(rows: Pick<FleetRows, 'hosts'>): string {
  const list = fleetHostChoices(rows);
  return list.find((h) => h.reachable)?.alias ?? list[0]?.alias ?? '';
}

/** Per extra fleet the filter shows, the ids of its sessions that need you
 *  (`fleetInbox`, as a lookup for the sidebar's rows). */
export const fleetNeedsIds = derived(fleetInbox, ($g) => new Map($g.map((g) => [g.fleet.id, new Set(g.rows.map((s) => s.id))])));

/** A fleet's connection, as one short word for its header and chip. */
export function connectionWord(f: Pick<FleetInfo, 'connection' | 'unavailable' | 'local' | 'duplicate_of'>): {
  word: string;
  tone: 'ok' | 'warn' | 'bad' | 'idle';
} {
  if (f.unavailable) return { word: 'unavailable', tone: 'bad' };
  // Live, but the same hub as another fleet: not shown, so not "live".
  if (f.duplicate_of) return { word: 'duplicate', tone: 'warn' };
  if (f.local) return { word: 'this machine', tone: 'ok' };
  switch (f.connection?.state) {
    case 'connected':
      return { word: 'live', tone: 'ok' };
    case 'connecting':
      return { word: 'connecting', tone: 'idle' };
    case 'reconnecting':
      return { word: 'reconnecting', tone: 'warn' };
    case 'offline':
      return { word: 'offline', tone: 'bad' };
    case 'hub_too_old':
      return { word: 'hub too old', tone: 'bad' };
    case 'hub_too_new':
      return { word: 'update this app', tone: 'bad' };
    default:
      return { word: 'not connected', tone: 'idle' };
  }
}

/** The line under a fleet's row or header that says why it is not live, or
 *  null when there is nothing to say. The reason arrives redacted, on one
 *  line and capped (`hub_connection.ts`); it is capped again here. A 401 is
 *  a revoked pairing, which Retry cannot mend: an extra fleet is paired
 *  again only by removing it and adding it with a fresh code (review w01-4). */
export function fleetTrouble(f: Pick<FleetInfo, 'connection' | 'unavailable' | 'url' | 'duplicate_of'>): string | null {
  if (f.unavailable || f.duplicate_of) return null;
  const c = f.connection;
  if (!c || (c.state !== 'offline' && c.state !== 'reconnecting')) return null;
  const reason = (c.reason ?? '').trim();
  if (/\b401\b/.test(reason))
    return `This desktop's pairing was revoked on ${f.url ?? 'that hub'}. Remove it and add it again with a fresh code.`;
  if (!reason) return null;
  return reason.length > 200 ? `${reason.slice(0, 199)}…` : reason;
}

/** The fleet colours, mirroring `backend::fleets::PALETTE` (`fleets.test.ts`
 *  holds the two together). The first is the primary's. */
export const FLEET_PALETTE = ['#5b8def', '#e8833a', '#3fb27f', '#c95fd1', '#d4b13c', '#e05a6d'] as const;

/** Text for a label filled with a fleet's colour: white or dark ink, by
 *  which reads better on it (WCAG ratio). `--accent-fg` is solved against
 *  the accent, not the fleet colour, and was 2:1 on some (review w60-5). */
export function fleetInk(color: string): string {
  const y = hexLuminance(color);
  if (y == null) return 'var(--fg)';
  const inkY = hexLuminance(FLEET_INK) ?? 0;
  return 1.05 / (y + 0.05) >= (y + 0.05) / (inkY + 0.05) ? '#ffffff' : FLEET_INK;
}
export const FLEET_INK = '#0b0f17';

/** WCAG relative luminance of a `#rrggbb` colour; null for anything else. */
export function hexLuminance(color: string): number | null {
  const m = /^#?([0-9a-f]{6})$/i.exec(color.trim());
  if (!m) return null;
  const n = parseInt(m[1], 16);
  const lin = (c: number) => {
    const v = c / 255;
    return v <= 0.04045 ? v / 12.92 : ((v + 0.055) / 1.055) ** 2.4;
  };
  return 0.2126 * lin((n >> 16) & 255) + 0.7152 * lin((n >> 8) & 255) + 0.0722 * lin(n & 255);
}

/** The colour the backend gives a fleet added without one
 *  (`backend::fleets::next_color`): the first extra colour no extra fleet
 *  uses. What the Add form's colour input starts on (review w01-14). */
export function nextFleetColor(known: readonly Pick<FleetInfo, 'color' | 'primary'>[]): string {
  const used = new Set(known.filter((f) => !f.primary).map((f) => f.color.toLowerCase()));
  return FLEET_PALETTE.slice(1).find((c) => !used.has(c)) ?? FLEET_PALETTE[1];
}

/** Test seam: reset module state. */
export function _resetFleetsForTest(): void {
  fleetsStore.set([]);
  rowsStore.set(new Map());
  tombstones.clear();
  fleetFilter.set('all');
  fleetSelection.set(null);
  races.clear();
  started = false;
}

/** Test seam: seed one extra fleet's rows. */
export function _setFleetRowsForTest(fleet: string, rows: FleetRows): void {
  rowsStore.update((m) => new Map(m).set(fleet, rows));
}

/** Test seam: seed the fleet list. */
export function _setFleetsForTest(list: FleetInfo[]): void {
  fleetsStore.set(list);
}

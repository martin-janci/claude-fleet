// Whether this window's live link to the hub is up — the "disconnected"
// banner the design asks for ("a dropped event stream reconnects with backoff
// and one refetch, showing a banner while disconnected").
//
// Fed by the backend's event bridge (`src-tauri/src/backend/connection.rs`):
// the `hub_connection` command for the state at mount time, then every
// `hub:connection` event. Its own small store on purpose — this is a fact
// about this process's socket, not a row, and no existing store changes.
// The reason text arrives already redacted, one line, and capped.
import { writable } from 'svelte/store';
import { listen } from '@tauri-apps/api/event';
import { invokeCmd } from './result';

export type HubConnection =
  | { state: 'standalone' | 'connecting' }
  // `clock_skew_secs`: the hub's clock minus this machine's, when its
  // `ready` frame showed a difference worth correcting for (review w15-3).
  | { state: 'connected'; clock_skew_secs?: number }
  | { state: 'reconnecting' | 'offline'; attempt: number; retry_in_secs: number; reason: string }
  // The hub's `ready` frame named a wire-contract revision this app does not
  // accept (`src-tauri/src/backend/contract.rs`). While in either state the
  // backend applies no row event and no re-list from that connection.
  | { state: 'hub_too_old'; hub_contract: number; min_contract: number }
  | { state: 'hub_too_new'; hub_contract: number; max_contract: number };

export const hubConnection = writable<HubConnection>({ state: 'standalone' });

export const isLost = (c: HubConnection): c is Extract<HubConnection, { state: 'reconnecting' | 'offline' }> =>
  c.state === 'reconnecting' || c.state === 'offline';

/** The hub's clock minus this machine's, in seconds: what to add to a local
 *  "now" before comparing it with a timestamp the hub wrote (a usage
 *  reading's age, a countdown's due time). 0 standalone, and until a
 *  `ready` frame says otherwise; kept across a reconnect. */
export const hubClockSkew = writable<number>(0);

/** Redesign step 3.14: when this window lost its link to the hub (ms since
 *  the epoch), or null while it holds one. Stamped by the first
 *  `reconnecting` or `offline` (a hub that never answered included), kept
 *  across the retries after it and across a skew verdict, cleared by
 *  `connected`. The banner says "Lost … at 14:52" from it and turns its
 *  Gravity well into Signal lost after SIGNAL_LOST_AFTER_MS. */
export const lostSince = writable<number | null>(null);

/** How long a lost hub reads as reconnecting before it reads as lost. */
export const SIGNAL_LOST_AFTER_MS = 6000;

// Follows the store whoever sets it (the bridge's events, the query at
// mount, a test), so the two can never disagree.
hubConnection.subscribe((c) => {
  if (c.state === 'connected') hubClockSkew.set(Number.isFinite(c.clock_skew_secs) ? (c.clock_skew_secs as number) : 0);
  else if (c.state === 'standalone') hubClockSkew.set(0);
  if (isLost(c)) lostSince.update((t) => t ?? Date.now());
  else if (c.state === 'connected' || c.state === 'standalone') lostSince.set(null);
});

/** "14:52", on this machine's clock. */
function clockTime(ms: number): string {
  const d = new Date(ms);
  return `${String(d.getHours()).padStart(2, '0')}:${String(d.getMinutes()).padStart(2, '0')}`;
}

/** The lost banner's line, as the design writes it: "Lost the hub at 14:52 ·
 *  try 3 · your sessions keep running on their hosts". The banner puts the
 *  reason, the live countdown and Retry now beside it. */
export function lostLine(c: HubConnection, lostAt: number | null, url: string | null): string | null {
  if (!isLost(c)) return null;
  const hub = url ?? 'the hub';
  const at = lostAt === null ? null : clockTime(lostAt);
  const head =
    c.state === 'reconnecting'
      ? `Lost ${hub}${at ? ` at ${at}` : ''}`
      : `Cannot reach ${hub}${at ? ` since ${at}` : ''}`;
  // Review r13: the list under the banner is what was read before the link
  // went, and it says so ("showing what was cached at 13:38", States board).
  const cached = at ? ` · showing what was cached at ${at}` : '';
  return `${head} · try ${c.attempt} · your sessions keep running on their hosts${cached}`;
}

/** Why the link is down, read from the transport's own words. */
export type LinkCause =
  | 'dns'
  | 'network'
  | 'timeout'
  | 'refused'
  | 'hub_restarting'
  | 'tunnel_down'
  | 'auth'
  | 'tls'
  | 'recycled'
  | 'silent';

export interface LinkDiagnosis {
  cause: LinkCause;
  /** What is wrong, in one sentence. */
  what: string;
  /** What to do about it; '' when waiting is all there is. */
  fix: string;
  /** The hub's address is a private one and the failure is the kind a VPN
   *  that is down gives. */
  vpn: boolean;
}

/** Whether `url`'s host is reachable only over a VPN or a private network:
 *  an RFC 1918 or link-local address, 100.64.0.0/10 (Tailscale and other
 *  meshes), a unique-local IPv6 one, or a name only a private resolver
 *  knows. The same rule the hub's `host_unreachable` detector uses
 *  (`private_net` in `service/autofix/host_unreachable.rs`). */
export function privateHubAddress(url: string | null): boolean {
  if (!url) return false;
  let host: string;
  try {
    host = new URL(url.includes('://') ? url : `https://${url}`).hostname;
  } catch {
    return false;
  }
  host = host.replace(/^\[|\]$/g, '').replace(/\.$/, '').toLowerCase();
  const v4 = /^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/.exec(host);
  if (v4) {
    const [a, b] = [Number(v4[1]), Number(v4[2])];
    return (
      a === 10 ||
      (a === 172 && b >= 16 && b <= 31) ||
      (a === 192 && b === 168) ||
      (a === 169 && b === 254) ||
      (a === 100 && b >= 64 && b <= 127)
    );
  }
  if (host.includes(':')) return /^f[cd][0-9a-f]{2}:/.test(host) || /^fe[89ab][0-9a-f]:/.test(host);
  return ['.ts.net', '.lan', '.local', '.internal', '.home.arpa', '.localdomain', '.intranet', '.corp', '.vpn', '.wg'].some(
    (sfx) => host.endsWith(sfx),
  );
}

const LINK_CAUSES: [LinkCause, RegExp][] = [
  // Cloudflare's own answers first: a 530 carrying 1033 is its tunnel, not the hub.
  ['tunnel_down', /answered 530\b|error code: 1033\b/i],
  ['hub_restarting', /answered 50[234]\b/i],
  ['auth', /answered 40[13]\b/i],
  ['dns', /no such host is known|os error 11001\b|failed to lookup address|name or service not known|nodename nor servname|temporary failure in name resolution|dns error/i],
  ['network', /unreachable network|network is unreachable|no route to host|os error (10051|10065|101|113|51|65)\b/i],
  ['refused', /connection refused|actively refused|os error (10061|111|61)\b/i],
  ['tls', /certificate|unknownissuer|invalid peer/i],
  ['timeout', /timed out|os error (10060|110|60)\b/i],
  ['recycled', /forcibly closed|connection reset|close_notify|os error (10054|104|54)\b|closed the event stream/i],
  ['silent', /went silent/i],
];

/** What the reason of a lost link means and what to do, or null when its
 *  words are none this recognises (the banner then shows them as they are).
 *  `url` is the hub's: a private address turns a DNS failure, a timeout or
 *  an unreachable network into "check your VPN". */
export function diagnoseLink(reason: string, url: string | null): LinkDiagnosis | null {
  // The hub's own 503 that names its fix ("events are not enabled on this
  // server") is no restart and no proxy: its words stand (review w05-6).
  if (/answered 50[234]\b.*\bnot enabled\b/i.test(reason)) return null;
  const cause = LINK_CAUSES.find(([, re]) => re.test(reason))?.[0];
  if (!cause) return null;
  const vpn = privateHubAddress(url) && (cause === 'dns' || cause === 'network' || cause === 'timeout');
  const vpnFix = 'The hub is at a private address: connect this computer to its VPN (WireGuard, Tailscale) or network.';
  const text: Record<LinkCause, [string, string]> = {
    dns: [
      "This computer cannot look up the hub's name.",
      vpn ? vpnFix : 'It is offline, or its DNS is not answering: check the network connection here.',
    ],
    network: [
      'This computer has no route to the hub.',
      vpn ? vpnFix : 'It is offline or between networks: check the connection here.',
    ],
    timeout: [
      'The hub does not answer in time.',
      vpn ? vpnFix : "The network here is slow or down, or the hub's machine is: check the connection, then the hub.",
    ],
    refused: [
      "The hub's machine answers, but nothing is listening for the app there.",
      'The hub is stopped: start it (its container or service) on that machine.',
    ],
    hub_restarting: [
      'The proxy in front of the hub has no hub to hand the request to.',
      'The hub is restarting, as it does during an upgrade; it is usually back within a minute. If not, look at its container.',
    ],
    tunnel_down: [
      "Cloudflare cannot reach the hub's tunnel.",
      "The cloudflared tunnel on the hub's machine is down: restart it there.",
    ],
    auth: [
      "The hub refused this app's token.",
      'The token was revoked or replaced: pair this app with the hub again in Settings.',
    ],
    tls: [
      "The hub's certificate was not accepted.",
      'It expired, or something else is answering at that address: check the certificate before going on.',
    ],
    recycled: ['The connection was closed from the other side.', 'A proxy recycles long connections now and then; this reconnects by itself.'],
    silent: ['The connection stopped carrying anything, even the keep-alive.', 'This reconnects by itself; if it keeps happening, the network here drops idle connections.'],
  };
  const [what, fix] = text[cause];
  return { cause, what, fix, vpn };
}

/** Runs after the backend's event bridge re-listed sessions, hosts, tasks
 * and accounts following a gap it could not replay (`hub:resynced`). The
 * app installs the loaders for the stores whose list tools answer a
 * different shape than their events: projects (with worktrees) and
 * trackers (with work items). */
export type GapHandler = () => void;
let onGap: GapHandler | null = null;
export function setGapHandler(fn: GapHandler | null): void {
  onGap = fn;
}

/** Start following the link. Only a hub client calls this. */
export async function startHubConnection(): Promise<void> {
  // Listen first, then ask: an event landing between the two is then applied
  // on top of the answer rather than overwritten by it.
  await listen<HubConnection>('hub:connection', (e) => hubConnection.set(e.payload));
  await listen('hub:resynced', () => onGap?.());
  const r = await invokeCmd<HubConnection>('hub_connection');
  // A failed query keeps what we had; inventing "connected" would hide the
  // one banner this exists to show.
  if (r.ok && r.value) hubConnection.set(r.value);
}

/** The banner's Retry now: try the hub again at once instead of after the
 *  backoff. Its answer is the next `hub:connection` event. */
export async function retryHubNow(): Promise<boolean> {
  return (await invokeCmd<null>('hub_retry_now')).ok;
}

/** The banner's sentence, or null when there is nothing to say. `live`:
 *  the banner counts the wait down beside it, so the sentence leaves it out. */
export function connectionBanner(c: HubConnection, url: string | null, opts: { live?: boolean } = {}): string | null {
  const hub = url ?? 'the hub';
  const wait = (secs: number) => (opts.live ? '' : `, next try in ${secs} s`);
  switch (c.state) {
    case 'reconnecting':
      return `Lost the live connection to ${hub}; what you see may be out of date. Reconnecting — attempt ${c.attempt}${wait(c.retry_in_secs)} (${c.reason}).`;
    case 'offline':
      return `Cannot reach ${hub}; what you see may be out of date. Retrying — attempt ${c.attempt}${wait(c.retry_in_secs)} (${c.reason}).`;
    case 'hub_too_old':
      return `${hub}'s wire contract is revision ${c.hub_contract}, older than the ${c.min_contract} this app requires; what you see may be out of date. Update the hub.`;
    case 'hub_too_new':
      return `${hub}'s wire contract is revision ${c.hub_contract}, newer than the ${c.max_contract} this app understands; what you see may be out of date. Update this app.`;
    default:
      return null;
  }
}

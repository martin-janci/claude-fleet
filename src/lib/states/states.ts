// The states kit (redesign step 10.6): what every empty, loading, offline and
// no-results state shares. A loading state appears only after
// LOADING_DELAY_MS, so a quick load never flashes; the loaders (0.8, 10.10)
// wait the same.

/** How long a load runs before its skeleton (or loader) shows. */
export const LOADING_DELAY_MS = 400;

/** A way out of an empty or no-results state: one button. */
export interface StateAction {
  label: string;
  onclick: () => void;
  primary?: boolean;
  testid?: string;
}

/** "6 m", "2 h", "3 d": how long ago, at most two characters of unit. */
export function sinceWords(at: number | null | undefined, now: number): string | null {
  if (at === null || at === undefined) return null;
  const secs = Math.max(0, now - at);
  if (secs < 60) return `${secs} s`;
  if (secs < 3600) return `${Math.floor(secs / 60)} m`;
  if (secs < 86_400) return `${Math.floor(secs / 3600)} h`;
  return `${Math.floor(secs / 86_400)} d`;
}

/** Review w33-2: a host whose probe failed on SSH's own refusal is up, and
 *  waiting will not bring it back: the fix is on known_hosts or
 *  authorized_keys. The reconcile writes such a failure as
 *  `"<kind summary>: <ssh's last line>"` (`ssh_diag::failure_line`); these
 *  prefixes are `SshFailureKind::summary()`'s words, held to it by a
 *  fleet-core test. `null` for any other reason (a plain offline host). */
export interface SshRefusal {
  /** Replaces "<alias> is offline". */
  head: string;
  /** The one step that fixes it. */
  step: string;
}

const SSH_REFUSALS: readonly (readonly [string, (alias: string) => SshRefusal])[] = [
  [
    'host key CHANGED since it was recorded',
    (a) => ({
      head: `${a}'s SSH host key changed`,
      step: `If ${a} was reinstalled, replace its line in fleet's known_hosts (ssh-keygen -R, then ssh-keyscan -H); otherwise find out why before connecting`,
    }),
  ],
  [
    'host key not in known_hosts',
    (a) => ({
      head: `fleet doesn't know ${a}'s SSH host key`,
      step: `Add it to fleet's known_hosts (ssh-keyscan -H ${a}), then try again`,
    }),
  ],
  [
    'authentication refused',
    (a) => ({
      head: `fleet can't sign in to ${a}`,
      step: `Add fleet's SSH key to ~/.ssh/authorized_keys on ${a}, then try again`,
    }),
  ],
  [
    'hostname does not resolve',
    (a) => ({
      head: `${a}'s name doesn't resolve`,
      step: `Check the HostName in fleet's SSH config for ${a}`,
    }),
  ],
];

export function sshRefusal(alias: string, reason: string | null | undefined): SshRefusal | null {
  if (!reason) return null;
  for (const [prefix, make] of SSH_REFUSALS) {
    if (reason.startsWith(`${prefix}:`) || reason === prefix) return make(alias);
  }
  return null;
}

<script lang="ts">
  import { errorText } from './error_copy';
  // + Add account's sign-in step (M15 step G2.9): the login pane fleet
  // opened on the host (`fleet-login--<name>`, running `claude /login`).
  // Its last lines, the sign-in link (Open, Copy), its numbered choices and
  // keys as buttons, a field for the code the page shows, and Done once the
  // host reports the login; Done and Cancel close the pane. "Run it there
  // instead" is the command for a terminal on the host, whatever the CLI's
  // flow becomes.
  import { onDestroy, tick, untrack } from 'svelte';
  import Modal from './Modal.svelte';
  import { copyAndSay } from './clipboard';
  import { openExternal } from './open_external';
  import { push } from './toasts';
  import { refreshAccountUsage } from './account_usage_store';
  import { requestNewSessionOnHost } from './app_views';
  import { hostByAlias } from './hosts';
  import { accountByUuid } from './accounts';
  import {
    asksForCode,
    deviceCode,
    endLogin,
    expiryLine,
    linkMinutes,
    startLogin,
    loginCode,
    loginKey,
    loginStatus,
    paneChoices,
    type LoginKey,
    type LoginStatus,
  } from './add_account';

  let {
    login,
    onclose,
    pollMs = 2000,
  }: {
    /** `again`: an existing login signed in again (profile '' = the host's own). */
    login: { host: string; profile: string; again?: boolean };
    onclose: () => void;
    pollMs?: number;
  } = $props();

  const again = $derived(!!login.again);
  /** "work" or, signing the host's own login in again, "the host login". */
  const loginName = $derived(login.profile || 'the host login');
  let status = $state<LoginStatus | null>(null);
  /** When this link first showed (M15 G7.12: its expiry counts from here). */
  let linkSeen = $state<{ url: string; at: number } | null>(null);
  let now = $state(Date.now());
  let code = $state('');
  let sending = $state(false);
  let stepError = $state<string | null>(null);
  let doneBtn = $state<HTMLButtonElement | null>(null);

  // Review w19-9: signing in replaces the body (and the focused Send code
  // button) with "Signed in as …": move focus to Done, which is now on.
  const signedIn = $derived(!!status?.logged_in);
  $effect(() => {
    if (signedIn) void tick().then(() => doneBtn?.focus());
  });
  // Review 2026-11-03 F8: read the new login's usage straight away, so New
  // session can rank it by its room instead of "no reading" for an hour.
  let refreshedFor: string | null = null;
  $effect(() => {
    const uuid = status?.logged_in ? (status.account_uuid ?? null) : null;
    if (uuid && refreshedFor !== uuid) {
      refreshedFor = uuid;
      void refreshAccountUsage(uuid);
    }
  });

  // Review 2026-11-03 F7: the same account signed in twice on one host shares
  // one limit, so a second login adds no room; say so before Done.
  const sameAs = $derived.by(() => {
    const uuid = status?.logged_in ? (status.account_uuid ?? null) : null;
    const h = $hostByAlias.get(login.host);
    if (!uuid || !h) return null;
    // Signing a login in again adds no login: only a change of account
    // there can make it share another login's limit (review w01-4).
    if (again && uuid === storedUuid) return null;
    if (login.profile && h.account_uuid === uuid) return 'the host login';
    const p = (h.claude_profiles ?? []).find((x) => x.name !== login.profile && x.account_uuid === uuid);
    return p ? `the ${p.name} login` : null;
  });

  async function startOnIt() {
    await finish();
    requestNewSessionOnHost(login.host);
  }

  /** Review w25-8: one status read at a time. Each is an SSH capture, and
   *  on a slow host the 2 s ticks piled up and answered out of order, an
   *  older "not signed in" landing over a newer "signed in". A tick is
   *  skipped while one runs; a read asked for after a key or a code (`now`)
   *  runs once the one in flight, which may predate it, is back. */
  let polling = false;
  let pollAgain = false;
  /** Why the last read failed; the pane is then not being read. */
  let pollError = $state<string | null>(null);
  async function poll(fresh = false) {
    if (polling) {
      if (fresh) pollAgain = true;
      return;
    }
    polling = true;
    const r = await loginStatus(login.host, login.profile, again);
    polling = false;
    if (r.ok) {
      status = r.value;
      pollError = null;
      const url = r.value.sign_in_url;
      if (url && linkSeen?.url !== url) linkSeen = { url, at: Date.now() };
    } else {
      pollError = `Could not read the sign-in on ${login.host}: ${errorText(r.error)}`;
    }
    now = Date.now();
    if (pollAgain) {
      pollAgain = false;
      void poll();
    }
  }

  async function startOver() {
    stepError = null;
    await endLogin(login.host, login.profile, again);
    const r = await startLogin(login.host, login.profile, again);
    if (!r.ok) stepError = errorText(r.error);
    linkSeen = null;
    void poll(true);
  }

  // Review w17-3: keyed on the boolean, not on `status` (each poll assigns a
  // new object, which re-ran this effect and polled back to back).
  $effect(() => {
    if (signedIn) return;
    untrack(() => void poll());
    const t = setInterval(() => void poll(), pollMs);
    return () => clearInterval(t);
  });

  async function press(key: LoginKey) {
    stepError = null;
    const r = await loginKey(login.host, login.profile, key, again);
    if (!r.ok) stepError = errorText(r.error);
    void poll(true);
  }

  async function sendCode() {
    if (!code.trim()) return;
    sending = true;
    stepError = null;
    const r = await loginCode(login.host, login.profile, code, again);
    sending = false;
    if (r.ok) code = '';
    else stepError = errorText(r.error);
    void poll(true);
  }

  async function copy(text: string, what: string) {
    await copyAndSay(text, what);
  }

  // Review 20 (batch A follow-up): a dialog closed any other way than
  // Done or Cancel still closes its login pane on the host.
  let ended = false;
  onDestroy(() => {
    if (!ended) void endLogin(login.host, login.profile, again);
  });

  // Signing in again reads the account live from the host (review w02-6):
  // the browser may have picked another account than the one stored, so
  // say which it was.
  const storedUuid = untrack(() => {
    const h = $hostByAlias.get(login.host);
    if (!login.again || !h) return null;
    return login.profile ? ((h.claude_profiles ?? []).find((p) => p.name === login.profile)?.account_uuid ?? null) : h.account_uuid;
  });
  const wasAccount = $derived.by(() => {
    const uuid = status?.logged_in ? (status.account_uuid ?? null) : null;
    if (!again || !uuid || !storedUuid || uuid === storedUuid) return null;
    const a = $accountByUuid.get(storedUuid);
    return a?.email ?? a?.nickname ?? storedUuid.slice(0, 8);
  });

  /** Done or Cancel is on its way: `end_login` is an SSH call, and a second
   *  click sent a second one and a second toast (review w25-8). */
  let finishing = $state(false);
  async function finish() {
    if (finishing) return;
    finishing = true;
    ended = true;
    await endLogin(login.host, login.profile, again);
    if (status?.logged_in) {
      push({
        kind: 'success',
        message: `${again ? `${loginName} on ${login.host} is signed in again` : `${login.profile} on ${login.host} is signed in`}${status.email ? ` as ${status.email}` : ''}.`,
      });
    }
    onclose();
  }

  const choices = $derived(paneChoices(status?.pane));
  const code_ = $derived(deviceCode(status?.pane));
  const expiry = $derived(linkSeen ? expiryLine(linkSeen.at, linkMinutes(status?.pane), now) : null);
</script>

<Modal label="Sign in" width="560px" testid="add-account-login">
  <div class="sheet">
    <h3>{again ? `Sign ${loginName} in again on ${login.host}` : `Sign in ${login.profile} on ${login.host}`}</h3>
    {#if status?.logged_in}
      <p class="done" role="status" data-testid="add-account-signed-in">
        Signed in{status.email ? ` as ${status.email}` : ''}. New sessions on {login.host} can bill it.
      </p>
      {#if wasAccount}
        <p class="err" role="alert" data-testid="add-account-was">
          This login was {wasAccount} before; it bills the account above from now on.
        </p>
      {/if}
      {#if sameAs}
        <p class="err" role="alert" data-testid="add-account-same-as">
          This is the same account as {sameAs} on {login.host}, so the two share one usage limit. To add room, start over and
          sign in with another account.
        </p>
      {/if}
    {:else}
      <p class="lead">
        Claude's own sign-in runs on {login.host}. Open the link, sign in, and paste the code the page shows.
      </p>
      {#if status?.sign_in_url}
        <div class="row">
          <button type="button" class="btn primary" data-testid="add-account-open-link" onclick={() => status?.sign_in_url && void openExternal(status.sign_in_url)}
            >Open sign-in page</button
          >
          <button type="button" class="btn" data-testid="add-account-copy-link" onclick={() => status?.sign_in_url && void copy(status.sign_in_url, 'Link')}
            >Copy link</button
          >
        </div>
        {#if code_}
          <div class="row device-code">
            <span class="lbl">Code</span>
            <code class="big" data-testid="add-account-device-code">{code_}</code>
            <button type="button" class="btn" data-testid="add-account-copy-code" onclick={() => code_ && void copy(code_, 'Code')}
              >Copy code</button
            >
          </div>
        {/if}
        {#if expiry}
          <p class="lead" class:err={expiry.expired} data-testid="add-account-expiry">
            {expiry.text}
            {#if expiry.expired}<button type="button" class="btn-quiet" data-testid="add-account-start-over" onclick={() => void startOver()}
                >Start over</button
              >{/if}
          </p>
        {/if}
      {/if}
      <pre class="pane" data-testid="add-account-pane">{status?.pane ?? 'Waiting for the login pane…'}</pre>
      <div class="row keys">
        {#each choices as c (c.key)}
          <button type="button" class="btn" data-testid={`add-account-choice-${c.key}`} onclick={() => void press(c.key)}
            >{c.key}. {c.label}</button
          >
        {/each}
        <button type="button" class="btn-quiet" data-testid="add-account-key-up" aria-label="Up" onclick={() => void press('Up')}>↑</button>
        <button type="button" class="btn-quiet" data-testid="add-account-key-down" aria-label="Down" onclick={() => void press('Down')}>↓</button>
        <button type="button" class="btn-quiet" data-testid="add-account-key-enter" onclick={() => void press('Enter')}>Enter</button>
      </div>
      <form
        class="row"
        onsubmit={(e) => {
          e.preventDefault();
          void sendCode();
        }}>
        <input
          class="code"
          class:asked={asksForCode(status?.pane)}
          type="text"
          autocomplete="off"
          spellcheck="false"
          placeholder="Code from the sign-in page"
          aria-label="Sign-in code"
          data-testid="add-account-code"
          bind:value={code} />
        <button type="submit" class="btn" data-testid="add-account-send-code" disabled={sending || !code.trim()}
          >{sending ? 'Sending…' : 'Send code'}</button
        >
      </form>
      {#if stepError}<p class="err" role="alert" data-testid="add-account-step-error">{stepError}</p>{/if}
      {#if pollError && !signedIn}<p class="err" role="status" data-testid="add-account-poll-error">{pollError}</p>{/if}
      <details class="fallback">
        <summary>Run it there instead</summary>
        <p>In a terminal on {login.host}:</p>
        <div class="row">
          <code data-testid="add-account-command">{status?.command ?? ''}</code>
          <button type="button" class="btn-quiet" data-testid="add-account-copy-command" onclick={() => status && void copy(status.command, 'Command')}
            >Copy</button
          >
        </div>
        <p>This window turns Done on when {login.host} reports the login.</p>
      </details>
    {/if}
    <div class="row">
      <span class="grow"></span>
      {#if !status?.logged_in}
        <button type="button" class="btn" data-testid="add-account-cancel" disabled={finishing} onclick={() => void finish()}>Cancel</button>
      {/if}
      {#if status?.logged_in}
        <button type="button" class="btn" data-testid="add-account-start-session" disabled={finishing} onclick={() => void startOnIt()}
          >Start a session on {login.host}</button
        >
      {/if}
      <button bind:this={doneBtn} type="button" class="btn primary" data-testid="add-account-done" disabled={!status?.logged_in || finishing} onclick={() => void finish()}
        >Done</button
      >
    </div>
  </div>
</Modal>

<style>
  .sheet {
    padding: 1rem 1.25rem;
    display: flex;
    flex-direction: column;
    gap: 0.6rem;
  }
  h3 {
    margin: 0;
    font-size: var(--text-md);
  }
  .lead,
  .fallback p {
    margin: 0;
    color: var(--fg-muted);
    font-size: var(--text-xs);
  }
  .done {
    margin: 0;
  }
  .pane {
    margin: 0;
    font-family: var(--font-mono);
    font-size: var(--text-xs);
    padding: 0.5rem 0.6rem;
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--bg-sunk);
    max-height: 16rem;
    overflow: auto;
    white-space: pre-wrap;
    word-break: break-all;
  }
  .row {
    display: flex;
    gap: 0.5rem;
    align-items: center;
    flex-wrap: wrap;
  }
  .code {
    flex: 1;
    font-family: var(--font-mono);
  }
  .code.asked {
    border-color: var(--accent);
  }
  .err {
    margin: 0;
    color: var(--danger);
    font-size: var(--text-xs);
  }
  .fallback code {
    font-family: var(--font-mono);
    font-size: var(--text-xs);
    word-break: break-all;
  }
  .grow {
    flex: 1;
  }
  .device-code .lbl {
    color: var(--fg-muted);
    font-size: var(--text-xs);
  }
  .device-code .big {
    font-family: var(--font-mono);
    font-size: var(--text-md);
    letter-spacing: 0.08em;
  }
</style>

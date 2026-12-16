<script lang="ts">
  import { errorText } from './error_copy';
  // One autofix finding (src/lib/autofix.ts): what is wrong, in plain words,
  // and its one-click fix. Shared by the Needs-you "Problems & fixes" rows,
  // the `fix` chat card and Control's own finding in the Agent panel.
  //
  // Fix always asks first, listing what the fix changes; only the desktop or
  // a trusted device may press it (`canApplyFixes`, from the hub). Later
  // hides the finding for a day. Details opens the explanation, the evidence
  // and the changes. A finding fleet cannot fix may carry a login on its
  // host, run here as the `error` card's login next step is.
  import ConfirmDialog from './ConfirmDialog.svelte';
  import AddAccountDialog from './AddAccountDialog.svelte';
  import { push } from './toasts';
  import {
    applyFinding,
    autoWords,
    canApplyFixes,
    dismissFinding,
    evidenceWords,
    loadFindings,
    RUNNING_SECS,
    stateWords,
    subjectSession,
    subjectWords,
    type Finding,
  } from './autofix';
  import { sessions } from './sessions';
  import { displayName } from './attention';
  import { focusSession } from './session_focus';

  let { finding, compact = false }: { finding: Finding; compact?: boolean } = $props();

  let open = $state(false);
  let confirming = $state(false);
  let busy = $state(false);
  // Review r17-8 (r08-7): a failure is about the row as it stood when the
  // press happened (or as the answer left it). Once the row moves on (a pass
  // re-checked it, another device acted), the alert goes with it.
  let failure = $state<{ text: string; rows: string[] } | null>(null);
  let loginOn = $state<string | null>(null);

  const rowKey = (f: Finding) => `${f.state}:${f.attempts}:${f.last_error ?? ''}`;
  const shownFailure = $derived(failure && failure.rows.includes(rowKey(finding)) ? failure.text : null);
  const fix = $derived(finding.fix ?? null);
  const status = $derived(stateWords(finding));
  // Review r17-12: a session's problem (a stuck screen) is looked at in the
  // session itself; offer it when this window has that session.
  const sessionRow = $derived.by(() => {
    const id = subjectSession(finding.subject);
    return id == null ? null : ($sessions.find((s) => s.id === id) ?? null);
  });
  const autoLine = $derived(autoWords(finding, Date.now() / 1000));
  const running = $derived(
    finding.state === 'verifying' && finding.last_attempt_at != null && Date.now() / 1000 - finding.last_attempt_at < RUNNING_SECS,
  );
  const fixLabel = $derived(finding.state === 'apply_failed' ? 'Try again…' : 'Fix…');

  async function apply() {
    confirming = false;
    if (busy) return;
    busy = true;
    failure = null;
    const pressed = rowKey(finding);
    const r = await applyFinding(finding.id);
    busy = false;
    if (!r.ok) {
      // Review r17-1: a refused fix (nothing ran) answers an error with its
      // reason, and the row stays as it was. A row that moved on meanwhile
      // (E_INVALID: already cleared; E_NOTFOUND) is re-read now.
      // A refusal writes its own note on an open or verifying row, so the
      // re-read row is keyed by it (review r20-1).
      const { message: note } = r.error; // a key, never shown
      failure = {
        text: errorText(r.error),
        rows: [pressed, `${finding.state}:${finding.attempts}:${note}`],
      };
      if (r.error.code === 'E_INVALID' || r.error.code === 'E_NOTFOUND') void loadFindings();
      return;
    }
    const what = finding.title ?? finding.kind;
    if (r.value.state === 'cleared') push({ kind: 'success', message: `Fixed: ${what}` });
    else if (r.value.state === 'retired')
      push({ kind: 'info', message: `No longer checked: ${what}. Its host or session is gone, or the check is off.` });
    else if (r.value.state === 'apply_failed')
      failure = { text: r.value.last_error ?? 'The fix did not work.', rows: [pressed, rowKey(r.value)] };
  }

  async function later() {
    if (busy) return;
    busy = true;
    failure = null;
    const pressed = rowKey(finding);
    const r = await dismissFinding(finding.id);
    busy = false;
    if (!r.ok) failure = { text: errorText(r.error), rows: [pressed] };
  }
</script>

<section
  class="fix-card"
  class:compact
  class:blocking={finding.severity === 'blocking'}
  data-testid="fix-card"
  data-finding={finding.id}
  data-kind={finding.kind}
  aria-label={finding.title ?? 'Problem'}
>
  <header>
    <span class="dot" aria-hidden="true"></span>
    <strong class="title" data-testid="fix-card-title">{finding.title ?? finding.kind}</strong>
    <span class="subject">{subjectWords(finding.subject)}</span>
  </header>
  {#if !compact || open}
    {#if finding.explanation}<p class="why" data-testid="fix-card-explanation">{finding.explanation}</p>{/if}
  {/if}
  {#if open}
    <div class="details" data-testid="fix-card-details">
      {#if finding.evidence.length}
        <p class="label">What fleet saw</p>
        <ul>{#each finding.evidence as e, i (i)}<li>{evidenceWords(e)}</li>{/each}</ul>
      {/if}
      {#if fix}
        <p class="label">What the fix does{fix.reversible ? '' : ' (cannot be undone)'}</p>
        <ul>{#each fix.changes as c, i (i)}<li>{c}</li>{/each}</ul>
      {/if}
    </div>
  {/if}
  <!-- Review w19-10: the progress is announced; a failed fix says its error
       once, in the alert, not again in the status line (nor a refusal, whose
       note an open row carries, r17-1/r17-2). -->
  {#if status && !(shownFailure && (finding.state === 'apply_failed' || finding.state === 'open'))}<p
      class="status"
      class:warn={finding.state === 'apply_failed' || (finding.state === 'open' && !!finding.last_error)}
      role="status"
      data-testid="fix-card-status"
    >
      {status}
    </p>{/if}
  {#if shownFailure}<p class="status warn" role="alert" data-testid="fix-card-failure">{shownFailure}</p>{/if}
  {#if autoLine}<p class="meta" data-testid="fix-card-auto">{autoLine}</p>{/if}
  <div class="actions">
    {#if fix}
      {#if $canApplyFixes}
        <button
          type="button"
          class="btn btn--primary"
          disabled={busy || running}
          data-testid="fix-card-fix"
          title={fix.summary}
          onclick={() => (confirming = true)}>{busy ? 'Fixing…' : fixLabel}</button
        >
      {:else}
        <span class="meta" data-testid="fix-card-readonly">The desktop or a trusted device can apply this fix.</span>
      {/if}
    {:else if finding.action?.action === 'login'}
      <button type="button" class="btn btn--primary" data-testid="fix-card-login" onclick={() => (loginOn = finding.action!.host)}
        >Log in on {finding.action.host}</button
      >
    {/if}
    {#if sessionRow}
      <button
        type="button"
        class="btn"
        data-testid="fix-card-open-session"
        onclick={() => sessionRow && focusSession(sessionRow.id, displayName(sessionRow, true))}>Open session</button
      >
    {/if}
    {#if $canApplyFixes && finding.state !== 'dismissed'}
      <button type="button" class="btn" disabled={busy} data-testid="fix-card-later" onclick={() => void later()}>Later</button>
    {/if}
    <button type="button" class="link" aria-expanded={open} data-testid="fix-card-details-btn" onclick={() => (open = !open)}
      >{open ? 'Hide details' : 'Details'}</button
    >
  </div>
</section>

{#if confirming && fix}
  <ConfirmDialog
    title={fix.summary}
    confirmLabel="Fix"
    danger={!fix.reversible}
    confirmTestId="fix-card-confirm"
    onconfirm={() => void apply()}
    oncancel={() => (confirming = false)}
  >
    <p>This changes:</p>
    <ul data-testid="fix-card-changes">{#each fix.changes as c, i (i)}<li>{c}</li>{/each}</ul>
    {#if !fix.reversible}<p>It cannot be undone.</p>{/if}
  </ConfirmDialog>
{/if}

{#if loginOn}
  <AddAccountDialog host={loginOn} onclose={() => (loginOn = null)} />
{/if}

<style>
  .fix-card {
    display: flex;
    flex-direction: column;
    gap: 0.35rem;
    padding: 0.55rem 0.7rem;
    border: 1px solid var(--border);
    border-left: 3px solid var(--status-waiting);
    border-radius: var(--radius-md);
    background: var(--bg-pane);
  }
  .fix-card.blocking {
    border-left-color: var(--usage-crit);
  }
  header {
    display: flex;
    align-items: baseline;
    gap: 0.45rem;
    min-width: 0;
  }
  .dot {
    flex: none;
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--status-waiting);
    transform: translateY(-1px);
  }
  .blocking .dot {
    background: var(--usage-crit);
  }
  .title {
    font-size: var(--text-sm);
    font-weight: 600;
    color: var(--fg);
    min-width: 0;
  }
  .subject {
    margin-left: auto;
    flex: none;
    font-size: var(--text-2xs);
    color: var(--fg-muted);
  }
  .why,
  .status,
  .meta,
  .details {
    margin: 0;
    font-size: var(--text-xs);
    color: var(--fg-2);
  }
  .details ul {
    margin: 0.1rem 0 0.3rem;
    padding-left: 1.1rem;
  }
  .label {
    margin: 0.2rem 0 0;
    font-size: var(--text-2xs);
    text-transform: uppercase;
    letter-spacing: 0.05em;
    color: var(--fg-muted);
  }
  .meta {
    color: var(--fg-muted);
  }
  .status.warn {
    color: var(--usage-warn);
  }
  .actions {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 0.45rem;
  }
  .link {
    padding: 0;
    border: none;
    background: none;
    color: var(--accent);
    font: inherit;
    font-size: var(--text-xs);
    cursor: pointer;
    text-decoration: underline;
  }
</style>

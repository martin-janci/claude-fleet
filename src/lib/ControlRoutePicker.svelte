<!--
  The choices of a Control routing question ("Which mission or session is
  this about?", ControlRouteReceipts). It used to draw one chip per target,
  which with many missions and sessions pushed the chat off the screen
  (owner report 2026-12-15). Now it is one row whatever the count: the
  first few targets, "Control itself", and "All N", which opens every
  target in a list grouped into missions and sessions, with a filter once
  the list is long. A long name is cut and kept whole in the tooltip.
  The list opens in the row's flow, below the chips, not as a popup: the
  picker sits in the composer's tray, a scroll container that clipped a
  popup opening upward out of sight (review w25-1).
-->
<script lang="ts">
  import { tick } from 'svelte';
  import PickerList, { optionId, type PickerItem } from './PickerList.svelte';
  import { CONTROL, optionOf, type RouteTarget } from './control_route';

  let { targets, onpick }: { targets: readonly RouteTarget[]; onpick: (option: string) => void } = $props();

  /** Targets drawn as chips; with at most one more, all of them are. */
  const INLINE = 3;
  /** From this many targets on, the list gets a filter. */
  const FILTER_FROM = 9;

  const overflow = $derived(targets.length > INLINE + 1);
  const inline = $derived(overflow ? targets.slice(0, INLINE) : targets);

  let open = $state(false);
  let query = $state('');
  let active = $state<string | null>(null);
  let root: HTMLElement | undefined = $state();
  let moreEl: HTMLButtonElement | undefined = $state();
  let filterEl: HTMLInputElement | undefined = $state();
  let popEl: HTMLElement | undefined = $state();
  const filtered = $derived(targets.length >= FILTER_FROM);
  const listId = `ctl-route-${Math.random().toString(36).slice(2, 8)}`;

  const items = $derived.by((): PickerItem[] => {
    const q = query.trim().toLowerCase();
    const rows = (kind: RouteTarget['kind'], group: string): PickerItem[] =>
      targets.flatMap((t) => {
        if (t.kind !== kind) return [];
        const at = q ? t.name.toLowerCase().indexOf(q) : 0;
        if (at < 0) return [];
        return [{ key: optionOf(t), label: t.name, group, testid: 'control-route-option', marks: q ? [[at, at + q.length]] : undefined }];
      });
    const control: PickerItem[] = !q || 'control itself'.includes(q) ? [{ key: CONTROL, label: 'Control itself', testid: 'control-route-option-control' }] : [];
    return [...rows('mission', 'Missions'), ...rows('session', 'Sessions'), ...control];
  });

  $effect(() => {
    if (!items.some((i) => i.key === active)) active = items[0]?.key ?? null;
  });

  async function toggle() {
    open = !open;
    if (!open) return;
    query = '';
    await tick();
    // Without the filter the listbox itself takes focus and names the
    // highlighted row (aria-activedescendant), so the arrows are heard
    // (review w25-5).
    (filterEl ?? popEl?.querySelector<HTMLElement>('[role=listbox]'))?.focus();
  }

  function close() {
    open = false;
    moreEl?.focus();
  }

  function pick(option: string) {
    open = false;
    onpick(option);
  }

  function onDocDown(e: PointerEvent) {
    if (open && root && !root.contains(e.target as Node)) open = false;
  }
  // Tab out of the picker closes the list rather than leaving it open
  // behind the focus, where Escape no longer reaches it (review w25-4).
  function onFocusOut(e: FocusEvent) {
    const to = e.relatedTarget as Node | null;
    if (open && to && root && !root.contains(to)) open = false;
  }

  function onKey(e: KeyboardEvent) {
    if (!open) return;
    if (e.key === 'Escape') {
      e.preventDefault();
      e.stopPropagation();
      close();
      return;
    }
    if (!popEl?.contains(e.target as Node)) return;
    const i = items.findIndex((x) => x.key === active);
    const go = (n: number) => {
      e.preventDefault();
      if (items.length) active = items[(n + items.length) % items.length].key;
    };
    if (e.key === 'ArrowDown') go(i + 1);
    else if (e.key === 'ArrowUp') go(i - 1);
    else if (e.key === 'Home') go(0);
    else if (e.key === 'End') go(items.length - 1);
    else if ((e.key === 'Enter' || (e.key === ' ' && !filtered)) && active !== null) {
      e.preventDefault();
      pick(active);
    }
  }
</script>

<svelte:document onpointerdown={onDocDown} />

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class="choices" class:open bind:this={root} onkeydown={onKey} onfocusout={onFocusOut}>
  {#each inline as t (optionOf(t))}
    <button type="button" class="btn btn--chip choice" data-testid="control-route-choice" title={t.name} onclick={() => pick(optionOf(t))}
      ><span class="choice-text">{t.name}</span></button
    >
  {/each}
  <button type="button" class="btn btn--chip" data-testid="control-route-choice-control" onclick={() => pick(CONTROL)}>Control itself</button>
  {#if overflow}
    <span class="wrap">
      <button
        type="button"
        bind:this={moreEl}
        class="btn btn--chip"
        data-testid="control-route-more"
        aria-haspopup="listbox"
        aria-expanded={open}
        aria-label={`All ${targets.length} missions and sessions`}
        onclick={() => void toggle()}>All {targets.length}</button
      >
    </span>
    {#if open}
      <div class="pop" data-testid="control-route-menu" bind:this={popEl}>
        {#if filtered}
          <input
            bind:this={filterEl}
            bind:value={query}
            class="filter"
            type="text"
            role="combobox"
            aria-expanded="true"
            aria-controls={listId}
            aria-activedescendant={active !== null ? optionId(listId, active) : undefined}
            aria-label="Filter by name"
            placeholder="Filter by name"
            data-testid="control-route-filter"
          />
        {/if}
        <PickerList
          {items}
          {listId}
          activeKey={active}
          onactivate={(k) => (active = k)}
          onpick={pick}
          focusable={!filtered}
          maxHeight="12rem"
          emptyText="No mission or session matches."
          ariaLabel="Missions and sessions"
        />
      </div>
    {/if}
  {/if}
</div>

<style>
  .choices {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: var(--space-1);
    min-width: 0;
  }
  .choices.open {
    flex-basis: 100%;
  }
  /* `.btn` is a centred flex box: text-overflow does nothing on its
     anonymous text, so the name is a child that can shrink (w25-3). */
  .choice {
    max-width: 22ch;
    justify-content: flex-start;
  }
  .choice-text {
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .wrap {
    position: relative;
    display: inline-flex;
    flex: none;
  }
  /* In flow, a full-width row under the chips (w25-1). */
  .pop {
    flex-basis: 100%;
    max-width: 28rem;
    min-width: 0;
    box-sizing: border-box;
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
    padding: var(--space-2);
    border: 1px solid var(--control-border);
    border-radius: var(--radius-lg);
    background: var(--bg-pane);
    color: var(--fg);
    font-size: var(--text-sm);
  }
  .filter {
    font: inherit;
    padding: 4px var(--space-2);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
    background: var(--bg);
    color: var(--fg);
  }
  .filter:focus-visible {
    outline: var(--ring-w) solid var(--ring);
    outline-offset: -1px;
  }
</style>

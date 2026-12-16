<!--
  The choices of a Control routing question ("Which mission or session is
  this about?", ControlRouteReceipts). It used to draw one chip per target,
  which with many missions and sessions pushed the chat off the screen
  (owner report 2026-12-15). Now it is one row whatever the count: the
  first few targets, "Control itself", and "All N", which opens every
  target in a list grouped into missions and sessions, with a filter once
  the list is long. A long name is cut and kept whole in the tooltip.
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
    (filterEl ?? popEl)?.focus();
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
    else if (e.key === 'Enter' && active !== null) {
      e.preventDefault();
      pick(active);
    }
  }
</script>

<svelte:document onpointerdown={onDocDown} />

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class="choices" bind:this={root} onkeydown={onKey}>
  {#each inline as t (optionOf(t))}
    <button type="button" class="btn btn--chip choice" data-testid="control-route-choice" title={t.name} onclick={() => pick(optionOf(t))}
      >{t.name}</button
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
      {#if open}
        <!-- svelte-ignore a11y_no_noninteractive_tabindex -->
        <div class="pop" data-testid="control-route-menu" bind:this={popEl} tabindex="-1">
          {#if targets.length >= FILTER_FROM}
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
            maxHeight="320px"
            emptyText="No mission or session matches."
            ariaLabel="Missions and sessions"
          />
        </div>
      {/if}
    </span>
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
  .choice {
    max-width: 22ch;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }
  .wrap {
    position: relative;
    display: inline-flex;
    flex: none;
  }
  .pop {
    position: absolute;
    left: 0;
    bottom: calc(100% + 6px);
    z-index: 20;
    width: 320px;
    max-width: 80vw;
    display: flex;
    flex-direction: column;
    gap: var(--space-1);
    padding: var(--space-2);
    border: 1px solid var(--control-border);
    border-radius: var(--radius-lg);
    background: var(--bg-pane);
    box-shadow: var(--shadow-pop);
    color: var(--fg);
    font-size: var(--text-sm);
  }
  .pop:focus-visible {
    outline: var(--ring-w) solid var(--ring);
    outline-offset: -1px;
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

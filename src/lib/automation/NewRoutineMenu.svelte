<script lang="ts">
  // + New on Automation's head (board Automation): a routine from a template
  // (Morning PR sweep first) or a blank one. It asks the Routines to open
  // the editor (`openRoutines`), so it works from every Automation tab. The
  // editor's footer opens the same menu upwards as "Use a template…".
  import { tick } from 'svelte';
  import Button from '../kit/Button.svelte';
  import { TEMPLATES } from '../routines';

  let {
    onpick,
    label = '+ New',
    testid = 'routine-new',
    up = false,
  }: { onpick: (template: string) => void; label?: string; testid?: string; up?: boolean } = $props();
  let open = $state(false);
  let root: HTMLDivElement | undefined = $state();

  const items = () => Array.from(root?.querySelectorAll<HTMLButtonElement>('[role="menuitem"]') ?? []);
  const trigger = () => root?.querySelector<HTMLButtonElement>(`[data-testid="${testid}"]`) ?? null;

  /** Close, and give focus back to the trigger when it was in the menu (w41-7). */
  function close(refocus: boolean) {
    open = false;
    if (refocus) void tick().then(() => trigger()?.focus());
  }

  async function toggle() {
    open = !open;
    if (!open) return;
    await tick();
    items()[0]?.focus();
  }

  function pick(id: string) {
    open = false;
    onpick(id);
  }

  // Outside the menu, a press closes it (as the Filters menu does).
  $effect(() => {
    if (!open) return;
    const away = (e: PointerEvent) => {
      if (root && !root.contains(e.target as Node)) open = false;
    };
    document.addEventListener('pointerdown', away, true);
    return () => document.removeEventListener('pointerdown', away, true);
  });

  // Esc inside the menu (on its trigger or an item) closes only the menu:
  // the editor's footer sits in a form whose own Esc cancels the routine.
  function menuKey(e: KeyboardEvent) {
    if (!open) return;
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      const list = items();
      if (list.length === 0) return;
      e.preventDefault();
      const at = list.indexOf(document.activeElement as HTMLButtonElement);
      const step = e.key === 'ArrowDown' ? 1 : -1;
      list[(at + step + list.length) % list.length].focus();
      return;
    }
    if (e.key !== 'Escape') return;
    e.preventDefault();
    e.stopPropagation();
    close(true);
  }
</script>

<svelte:window onkeydown={(e) => open && e.key === 'Escape' && (open = false)} />

<!-- svelte-ignore a11y_no_static_element_interactions -->
<div class="new" onkeydown={menuKey} bind:this={root}>
  <Button variant={up ? 'quiet' : 'default'} {testid} expanded={open} haspopup="menu" onclick={() => void toggle()}>{label}</Button>
  {#if open}
    <div class="menu" class:up role="menu" aria-label="New routine" data-testid="routine-new-menu">
      {#each TEMPLATES as t (t.id)}
        <button type="button" role="menuitem" data-testid={`routine-template-${t.id}`} onclick={() => pick(t.id)}>
          <span>{t.label}</span><span class="muted">{t.description}</span>
        </button>
      {/each}
      <button type="button" role="menuitem" data-testid="routine-template-blank" onclick={() => pick('blank')}>
        <span>Blank routine</span><span class="muted">Your own prompt and schedule</span>
      </button>
    </div>
  {/if}
</div>

<style>
  .new { position: relative; }
  .menu { position: absolute; right: 0; top: calc(100% + 4px); z-index: 5; min-width: 260px; display: flex; flex-direction: column; background: var(--bg-pane); border: 1px solid var(--border); border-radius: var(--radius-md); padding: 4px; box-shadow: var(--shadow-pop, 0 8px 24px rgb(0 0 0 / 0.25)); }
  .menu.up { right: auto; left: 0; top: auto; bottom: calc(100% + 4px); }
  .menu button { display: flex; flex-direction: column; align-items: flex-start; gap: 2px; text-align: left; padding: 6px 8px; border: 0; background: none; color: var(--fg); border-radius: var(--radius-sm); cursor: pointer; font: inherit; }
  .menu button:hover, .menu button:focus-visible { background: var(--bg-hover); }
  .muted { color: var(--fg-muted); font-size: var(--text-xs, 11.5px); }
</style>

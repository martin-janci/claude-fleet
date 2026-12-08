// Review w41-7: "+ New" says it opens a menu and whether it is open, moves
// focus into the menu, walks it with the arrows, and Escape gives focus back.
import { render, screen, fireEvent } from '@testing-library/svelte';
import { describe, it, expect, vi } from 'vitest';
import { tick } from 'svelte';
import NewRoutineMenu from './NewRoutineMenu.svelte';

describe('NewRoutineMenu', () => {
  it('announces its state, walks with the arrows and refocuses the trigger on Escape', async () => {
    render(NewRoutineMenu, { onpick: vi.fn() });
    const trigger = screen.getByTestId('routine-new');
    expect(trigger.getAttribute('aria-haspopup')).toBe('menu');
    expect(trigger.getAttribute('aria-expanded')).toBe('false');
    trigger.focus();
    await fireEvent.click(trigger);
    await tick();
    await tick();
    expect(trigger.getAttribute('aria-expanded')).toBe('true');
    const menu = screen.getByTestId('routine-new-menu');
    expect(menu.getAttribute('aria-label')).toBe('New routine');
    const items = menu.querySelectorAll<HTMLElement>('[role="menuitem"]');
    expect(document.activeElement).toBe(items[0]);
    await fireEvent.keyDown(items[0], { key: 'ArrowDown' });
    expect(document.activeElement).toBe(items[1]);
    await fireEvent.keyDown(items[1], { key: 'ArrowUp' });
    await fireEvent.keyDown(items[0], { key: 'ArrowUp' });
    expect(document.activeElement).toBe(items[items.length - 1]);
    await fireEvent.keyDown(document.activeElement!, { key: 'Escape' });
    await tick();
    await tick();
    expect(screen.queryByTestId('routine-new-menu')).toBeNull();
    expect(document.activeElement).toBe(trigger);
  });
});

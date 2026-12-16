// Review w20-9 (w94-3): one shell-quoting rule on the frontend.
import { describe, it, expect } from 'vitest';
import { shq, shqAlways } from './shell';
import { loginShellCommand } from './control_escalations';
import { pathsToPasteText } from './terminal_clipboard';

const RAW = import.meta.glob('../**/*.{svelte,ts}', {
  query: '?raw',
  import: 'default',
  eager: true,
}) as Record<string, string>;

describe('shq', () => {
  it('leaves plain words bare and quotes the rest', () => {
    expect(shq('htz')).toBe('htz');
    expect(shq('a/b-c_d.e@f:1,2+3%4')).toBe('a/b-c_d.e@f:1,2+3%4');
    expect(shq('key=value')).toBe('key=value');
    expect(shq('two words')).toBe("'two words'");
    expect(shq("it's")).toBe("'it'\\''s'");
    expect(shq('$(x)')).toBe("'$(x)'");
    expect(shq('')).toBe("''");
  });

  it('never leaves a leading = bare (zsh reads it as a command lookup)', () => {
    expect(shq('=ls')).toBe("'=ls'");
    expect(shqAlways('plain')).toBe("'plain'");
  });

  it('is what the pasted commands use', () => {
    expect(loginShellCommand('=x', null)).toContain("'=x'");
    expect(pathsToPasteText(['=x', 'a b', 'ok.txt'])).toBe("'=x' 'a b' ok.txt ");
  });

  it('is the only copy', () => {
    const copies = Object.entries(RAW)
      .filter(([path, text]) => !/\.test\.ts$/.test(path) && !path.endsWith('/shell.ts') && text.includes("replace(/'/g"))
      .map(([path]) => path);
    expect(copies).toEqual([]);
  });
});

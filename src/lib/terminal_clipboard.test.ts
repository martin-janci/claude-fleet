import { describe, it, expect } from 'vitest';
import { pathsToPasteText } from './terminal_clipboard';

describe('pathsToPasteText', () => {
  it('pastes a plain path bare, with a trailing space', () => {
    expect(pathsToPasteText(['/home/u/.claude-fleet/uploads/s/a-b_1.png'])).toBe(
      '/home/u/.claude-fleet/uploads/s/a-b_1.png ',
    );
  });
  it('quotes whitespace and escapes a quote', () => {
    expect(pathsToPasteText(['/u/my file.txt', "/u/it's.txt"])).toBe("'/u/my file.txt' '/u/it'\\''s.txt' ");
  });
  it('quotes every shell-active character (w48-2)', () => {
    for (const name of ['report(1).pdf', 'R&D.pdf', '$(x).png', '`x`.png', 'a;b', 'a|b', 'a*b', 'a>b', '~a', 'a#b', 'a"b', 'a\\b', 'a!b', 'ž.txt']) {
      expect(pathsToPasteText([`/u/${name}`])).toBe(`'/u/${name}' `);
    }
  });
});

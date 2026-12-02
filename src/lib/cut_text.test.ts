import { describe, it, expect } from 'vitest';
import { cutText } from './cut_text';

const wellFormed = (s: string) => !/[\ud800-\udbff](?![\udc00-\udfff])|(?<![\ud800-\udbff])[\udc00-\udfff]/.test(s);

describe('cutText', () => {
  it('leaves a short string alone', () => {
    expect(cutText('abc', 3)).toBe('abc');
    expect(cutText('a😀', 3)).toBe('a😀');
  });
  it('cuts at the limit', () => {
    expect(cutText('abcdef', 4)).toBe('abcd');
    expect(cutText('abc', 0)).toBe('');
  });
  it('never ends inside a surrogate pair (w48-4)', () => {
    const s = 'a'.repeat(9) + '😀' + 'tail';
    const cut = cutText(s, 10);
    expect(cut).toBe('a'.repeat(9));
    expect(wellFormed(cut)).toBe(true);
    // The pair fits whole one unit later.
    expect(cutText(s, 11)).toBe('a'.repeat(9) + '😀');
  });
});

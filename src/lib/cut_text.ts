/** The first `max` UTF-16 units of `s`, never ending inside a surrogate
 *  pair. A plain `.slice(0, max)` through an astral character (an emoji)
 *  leaves a lone surrogate; `JSON.stringify` writes it as `\ud83d` and the
 *  backend's JSON parser refuses the whole command (review w48-4). */
export function cutText(s: string, max: number): string {
  if (s.length <= max) return s;
  if (max <= 0) return '';
  const last = s.charCodeAt(max - 1);
  const splitsPair = last >= 0xd800 && last <= 0xdbff;
  return s.slice(0, splitsPair ? max - 1 : max);
}

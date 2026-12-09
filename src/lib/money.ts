/** Money, one rule everywhere (review w57-3): "$0.00", "<$0.01" under a
 *  cent, cents under $100, grouped whole dollars from $100 ("$1,234"). */
export function formatCostMicros(micros: number | null | undefined): string {
  if (micros == null || !Number.isFinite(micros) || micros <= 0) return '$0.00';
  const usd = micros / 1_000_000;
  if (usd < 0.01) return '<$0.01';
  if (usd < 100) return `$${usd.toFixed(2)}`;
  return `$${Math.round(usd).toLocaleString('en-US')}`;
}

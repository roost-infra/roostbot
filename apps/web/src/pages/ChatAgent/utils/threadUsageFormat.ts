/**
 * Number formatting for the composer's usage line.
 *
 * Kept pure and separate from the component: the line is one sentence made of
 * four independently-formatted numbers, and the rules (compact token counts,
 * one decimal at most, "unknown" stays null rather than 0) are the part worth
 * unit-testing without a DOM.
 */

/** One decimal at most, and no trailing `.0`: 55.0 -> "55", 99.6 -> "99.6". */
function trimFixed(value: number, digits: number): string {
  const fixed = value.toFixed(digits);
  return fixed.endsWith('.0') ? fixed.slice(0, -2) : fixed;
}

/**
 * Compact token counts (`1.2k`, `3.4M`), exact below 1000.
 *
 * Negative / non-finite input is 0: a status line must not print `NaN tok`.
 */
export function formatTokens(value: number): string {
  if (!Number.isFinite(value) || value <= 0) return '0';
  if (value >= 1_000_000) return `${trimFixed(value / 1_000_000, 1)}M`;
  if (value >= 1_000) return `${trimFixed(value / 1_000, 1)}k`;
  return String(Math.round(value));
}

/**
 * A ratio (0..1) as a percentage without the sign, one decimal at most:
 * `0.996` -> `"99.6"`, `0.55` -> `"55"`. Null / non-finite stays null so the
 * caller can omit the segment instead of printing "0%".
 */
export function formatPercent(ratio: number | null | undefined): string | null {
  if (ratio == null || !Number.isFinite(ratio)) return null;
  return trimFixed(Math.max(0, ratio) * 100, 1);
}

/**
 * tok/s, one decimal at most. Zero / negative / unknown is null: a rate needs
 * elapsed time, so "0 tok/s" would be a claim the data does not support.
 */
export function formatTokensPerSec(tokensPerSec: number | null | undefined): string | null {
  if (tokensPerSec == null || !Number.isFinite(tokensPerSec) || tokensPerSec <= 0) return null;
  return trimFixed(tokensPerSec, 1);
}

/** Tokens this line counts: prompt (input) + generated (output). */
export function totalTokens(usage: {
  input_tokens: number;
  output_tokens: number;
}): number {
  return usage.input_tokens + usage.output_tokens;
}

import { describe, expect, it } from 'vitest';

import {
  formatPercent,
  formatTokens,
  formatTokensPerSec,
  totalTokens,
} from '../threadUsageFormat';

describe('formatTokens', () => {
  it('keeps small counts exact', () => {
    expect(formatTokens(0)).toBe('0');
    expect(formatTokens(999)).toBe('999');
    expect(formatTokens(-5)).toBe('0');
    expect(formatTokens(Number.NaN)).toBe('0');
  });

  it('uses k below a million and M at and above it', () => {
    expect(formatTokens(1_000)).toBe('1k');
    expect(formatTokens(1_200)).toBe('1.2k');
    expect(formatTokens(3_400)).toBe('3.4k');
    expect(formatTokens(1_000_000)).toBe('1M');
    expect(formatTokens(3_400_000)).toBe('3.4M');
    // 2000M is what the original sketch showed for the aggregate; it stays M
    // until 1e9 would read better, which this rule never does.
    expect(formatTokens(2_000_000_000)).toBe('2000M');
  });

  it('drops a trailing .0', () => {
    expect(formatTokens(2_000)).toBe('2k');
    expect(formatTokens(5_000_000)).toBe('5M');
  });
});

describe('formatPercent', () => {
  it('renders a ratio with at most one decimal', () => {
    expect(formatPercent(0.996)).toBe('99.6');
    expect(formatPercent(0.55)).toBe('55');
    expect(formatPercent(0.8)).toBe('80');
    expect(formatPercent(0)).toBe('0');
  });

  it('is null when the ratio is unknown', () => {
    expect(formatPercent(null)).toBeNull();
    expect(formatPercent(undefined)).toBeNull();
    expect(formatPercent(Number.NaN)).toBeNull();
  });

  it('never prints a negative share', () => {
    expect(formatPercent(-0.2)).toBe('0');
  });
});

describe('formatTokensPerSec', () => {
  it('renders a rate with at most one decimal', () => {
    expect(formatTokensPerSec(211.4)).toBe('211.4');
    expect(formatTokensPerSec(211)).toBe('211');
    expect(formatTokensPerSec(0.5)).toBe('0.5');
  });

  it('is null when the rate has no elapsed time behind it', () => {
    expect(formatTokensPerSec(0)).toBeNull();
    expect(formatTokensPerSec(-1)).toBeNull();
    expect(formatTokensPerSec(null)).toBeNull();
    expect(formatTokensPerSec(Number.POSITIVE_INFINITY)).toBeNull();
  });
});

describe('totalTokens', () => {
  it('counts prompt + generated tokens, not the cached subset twice', () => {
    expect(totalTokens({ input_tokens: 1_000, output_tokens: 200 })).toBe(1_200);
  });
});

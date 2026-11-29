// @vitest-environment jsdom
/**
 * Which card clicks open a live chart, and for which symbol (issue #114).
 *
 * A single-symbol `quote` is a card about one stock even when the artifact
 * predates the backend's top-level `symbol` — the row still names it — so the
 * card opens ChartTab. A multi-symbol quote is a list: its click stays the
 * tool detail. `stock_prices` has always carried the top-level symbol.
 */
import { describe, expect, it, vi } from 'vitest';
import '@/test/domEnv';
import { chartSymbolOf, openCardTarget } from '../InlineArtifactCards';

describe('chartSymbolOf', () => {
  it('reads the top-level symbol of a quote', () => {
    expect(chartSymbolOf({ type: 'quote', symbol: '600519.SH' })).toBe('600519.SH');
  });

  it('falls back to the only quote row when the artifact has no top-level symbol', () => {
    expect(
      chartSymbolOf({ type: 'quote', quotes: [{ symbol: 'aapl', price: 245.1 }] }),
    ).toBe('AAPL');
  });

  it('keeps a multi-symbol quote on the tool-detail path', () => {
    expect(
      chartSymbolOf({
        type: 'quote',
        quotes: [{ symbol: 'AAPL' }, { symbol: 'MSFT' }],
      }),
    ).toBeNull();
  });

  it('prefers the top-level symbol over the row', () => {
    expect(
      chartSymbolOf({ type: 'quote', symbol: 'MSFT', quotes: [{ symbol: 'AAPL' }] }),
    ).toBe('MSFT');
  });

  it('reads a stock-prices card', () => {
    expect(chartSymbolOf({ type: 'stock_prices', symbol: '600519.SH' })).toBe('600519.SH');
  });

  it('does not chart a card type that is not a price', () => {
    expect(chartSymbolOf({ type: 'company_overview', symbol: 'AAPL' })).toBeNull();
    expect(chartSymbolOf(null)).toBeNull();
  });
});

describe('openCardTarget', () => {
  it('opens the chart for a one-row quote without a top-level symbol', () => {
    const onOpenChart = vi.fn();
    const fallback = vi.fn();
    openCardTarget({ type: 'quote', quotes: [{ symbol: '600519.SH' }] }, onOpenChart, fallback);
    expect(onOpenChart).toHaveBeenCalledWith({ symbol: '600519.SH' });
    expect(fallback).not.toHaveBeenCalled();
  });

  it('falls back to the tool detail for a multi-symbol quote', () => {
    const onOpenChart = vi.fn();
    const fallback = vi.fn();
    openCardTarget({ type: 'quote', quotes: [{ symbol: 'AAPL' }, { symbol: 'MSFT' }] }, onOpenChart, fallback);
    expect(onOpenChart).not.toHaveBeenCalled();
    expect(fallback).toHaveBeenCalledOnce();
  });
});

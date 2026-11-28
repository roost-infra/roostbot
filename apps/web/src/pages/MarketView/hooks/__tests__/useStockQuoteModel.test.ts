import { describe, it, expect } from 'vitest';
import type { TFunction } from 'i18next';
import {
  deriveStockQuote, quoteDotState, quoteSessionText, type StockQuoteInputs,
} from '../useStockQuoteModel';

const base: StockQuoteInputs = {
  symbol: 'AMD',
  stockInfo: null,
  realTimePrice: null,
  quoteData: null,
  snapshot: null,
  marketStatus: { providers: [] },
  wsStatus: 'disconnected',
};

const row = { symbol: 'AMD', price: 101.23, open: 100, high: 102, low: 99, change: 1.23, changePercent: 1.23, volume: 0, previousClose: 100 };

describe('deriveStockQuote', () => {
  it('keeps a missing change pair null rather than zero', () => {
    const q = deriveStockQuote({ ...base, stockInfo: { Symbol: 'AMD', Name: 'AMD', Price: 101.23 } as never });
    expect(q.price).toBe(101.23);
    expect(q.change).toBeNull();
    expect(q.changePercent).toBeNull();
    expect(q.tone).toBe('');
    expect(q.headline).toEqual({ price: 101.23, change: null, pct: null, tone: '' });
  });

  it('headlines the row price in a regular session', () => {
    const q = deriveStockQuote({
      ...base,
      marketStatus: { market: 'open', afterHours: false, earlyHours: false, providers: [] },
      realTimePrice: row,
    });
    expect(q.ext).toBeNull();
    expect(q.headline).toEqual({ price: 101.23, change: 1.23, pct: 1.23, tone: 'positive' });
  });

  it('headlines the settled close after hours and keeps the session move in ext', () => {
    const q = deriveStockQuote({
      ...base,
      marketStatus: { market: 'closed', afterHours: false, earlyHours: false, providers: [] },
      snapshot: { symbol: 'AMD', price: 96.5, previous_close: 100, regular_trading_change: -4, late_trading_change_percent: -1, source: 'x' },
      realTimePrice: { ...row, price: 96.5, change: -3.5, changePercent: -3.5 },
    });
    expect(q.ext?.type).toBe('post');
    expect(q.headline.price).toBe(96);
    expect(q.headline.change).toBe(-4);
    expect(q.headline.pct).toBe(-4);
    expect(q.headline.tone).toBe('negative');
  });

  it('status: a closed phase wins over a live feed, a live feed reads live, anything else delayed', () => {
    expect(deriveStockQuote({ ...base, wsStatus: 'connected', wsHasData: true, marketPhase: 'closed' }).status).toBe('closed');
    expect(deriveStockQuote({ ...base, wsStatus: 'connected', wsHasData: true, marketPhase: 'post' }).status).toBe('live');
    expect(deriveStockQuote({ ...base, marketPhase: 'closed' }).status).toBe('closed');
    expect(deriveStockQuote({ ...base, marketPhase: 'post' }).status).toBe('delayed');
    expect(deriveStockQuote({ ...base }).status).toBe('delayed');
    // Only a US equity can be live off the WS feed.
    expect(deriveStockQuote({ ...base, symbol: '0700.HK', wsStatus: 'connected', wsHasData: true }).status).toBe('delayed');
  });

  it('carries the live tick time only when the row is a tick', () => {
    expect(deriveStockQuote({ ...base, realTimePrice: row }).tickAt).toBeNull();
    expect(deriveStockQuote({ ...base, realTimePrice: { ...row, timestamp: 1700000000000 } }).tickAt).toBe(1700000000000);
  });
});

describe('quoteDotState', () => {
  const dot = (snapshot: StockQuoteInputs['snapshot']) => quoteDotState(deriveStockQuote({ ...base, snapshot }));

  it('keeps a delay neutral and warns only on stale or short-of-close data', () => {
    expect(dot({ symbol: 'AMD', tier: 'delayed_15m' })).toBe('delayed');
    expect(dot({ symbol: 'AMD', tier: 'eod' })).toBe('delayed');
    expect(dot({ symbol: 'AMD', freshness: { label: 'stale', measured: true } })).toBe('warning');
    expect(dot({ symbol: 'AMD', freshness: { label: 'incomplete', measured: true } })).toBe('warning');
  });

  it('reads a current REST print as realtime and leaves the venue states alone', () => {
    expect(dot({ symbol: 'AMD', freshness: { label: 'live', measured: true } })).toBe('realtime');
    expect(quoteDotState(deriveStockQuote({ ...base, marketPhase: 'closed', snapshot: { symbol: 'AMD', freshness: { label: 'stale', measured: true } } }))).toBe('closed');
  });
});

describe('quoteSessionText — the fallback is honest about the transport', () => {
  // Identity translator: returns the key, which is what the mapping test reads.
  const tKey = ((key: string) => key) as unknown as TFunction;

  it('reads the snapshot refresh cadence when the realtime feed is disabled', () => {
    const q = deriveStockQuote({ ...base });
    expect(q.status).toBe('delayed');
    expect(quoteSessionText(tKey, q, 'disabled')).toBe('marketView.quote.snapshotRefresh');
  });

  it('keeps the delayed word for a transport that just is not connected', () => {
    const q = deriveStockQuote({ ...base, wsStatus: 'disconnected' });
    expect(quoteSessionText(tKey, q, 'disconnected')).toBe('marketView.quote.delayed');
    // No transport passed (the legend strip before this change): unchanged.
    expect(quoteSessionText(tKey, q)).toBe('marketView.quote.delayed');
  });

  it('lets a declared freshness tier win over the transport fallback', () => {
    const q = deriveStockQuote({
      ...base,
      wsStatus: 'disabled',
      snapshot: { symbol: 'AMD', source: 'fmp', tier: 'delayed_15m' },
    });
    expect(quoteSessionText(tKey, q, 'disabled')).toBe('marketView.header.statusDelayed15m');
  });
});

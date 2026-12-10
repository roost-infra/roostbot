/**
 * MarketView API utilities
 * All backend endpoints used by the MarketView page
 */
import { api } from '@/api/client';
import { normalizeIndexKey } from '@/lib/marketUtils';
import { isIndexFamilySpelling } from '@/lib/bars/exchanges';
import type { RealTimePrice, SnapshotData, StockInfo, StockQuoteResult } from '@/types/market';
import type { CompanyOverviewArtifact } from '@/lib/quotes/overview';

// Legacy full-window bar loader now lives in lib/bars (so lib/ never imports a
// page); re-exported for page-internal callers that still import it from here.
export { fetchStockData } from '@/lib/bars/legacyBars';
export type { StockDataResult } from '@/lib/bars/legacyBars';

const baseURL = api.defaults.baseURL;

/**
 * Build the WebSocket URL for the market data stream.
 * Converts the HTTP baseURL (e.g. http://localhost:8000) to ws:// scheme.
 *
 * The subscription set travels in `?symbols=a,b`: the server registers those
 * with its interest set and answers a full `snapshot` first frame, then `tick`
 * increments. See docs/design/market-streaming.md.
 * @param {string} [market='stock'] - Market segment; the push API v1 serves `stock`
 * @param {string[]} [symbols=[]] - Initial interest set (comma-joined, URL-encoded)
 * @returns {string} Full WS URL with path and query
 */
export function getMarketDataWSUrl(market: string = 'stock', symbols: string[] = []): string {
  const wsBase = baseURL
    ? (baseURL as string).replace(/^http/, 'ws')
    : `${window.location.protocol === 'https:' ? 'wss:' : 'ws:'}//${window.location.host}`;
  const base = `${wsBase}/ws/v1/market-data/${encodeURIComponent(market)}`;
  if (symbols.length === 0) return base;
  return `${base}?symbols=${encodeURIComponent(symbols.join(','))}`;
}

/**
 * GET /api/v1/market-data/snapshots/stocks/{symbol} — single stock snapshot
 * Returns snapshot data with name, price, change, previous_close, open, high, low, volume, etc.
 */
export async function fetchSnapshot(symbol: string, { signal }: { signal?: AbortSignal } = {}): Promise<SnapshotData | null> {
  if (!symbol || !symbol.trim()) throw new Error('Symbol is required');
  const symbolUpper = symbol.trim().toUpperCase();
  const isIndex = isIndexFamilySpelling(symbolUpper);
  const norm = normalizeIndexKey(symbolUpper);
  const endpoint = isIndex
    ? `/api/v1/market-data/snapshots/indexes?symbols=${encodeURIComponent(norm)}`
    : `/api/v1/market-data/snapshots/stocks/${encodeURIComponent(symbolUpper)}`;
  try {
    const { data } = await api.get(endpoint, { signal });
    // Single stock endpoint returns SnapshotData directly;
    // index batch returns { snapshots: [...], count } — extract first match
    if (isIndex) {
      const results: SnapshotData[] = data?.snapshots || data?.results || [];
      if (Array.isArray(results)) return results.find((s: SnapshotData) => normalizeIndexKey(s.symbol) === norm) || results[0] || null;
      return null;
    }
    return data || null;
  } catch (error: unknown) {
    if (error instanceof Error && (error.name === 'CanceledError' || error.name === 'AbortError')) throw error;
    console.error('Error fetching snapshot:', error);
    return null;
  }
}

/**
 * Pure transform: raw snapshot row → { stockInfo, realTimePrice, snapshot }.
 * A null/price-less snapshot yields the fallback shape (no realTimePrice). Kept
 * side-effect-free so both `fetchStockQuote` and the quote-layer-driven
 * `useStockData` derive an identical result from the same snapshot.
 */
export function mapSnapshotToStockQuote(symbol: string, snap: SnapshotData | null): StockQuoteResult {
  const symbolUpper = symbol.trim().toUpperCase();
  const fallbackInfo: StockInfo = {
    Symbol: symbolUpper,
    // No name and no exchange yet: invent neither a company name nor a venue
    // (a CN or HK listing is not on NASDAQ).
    Name: null,
    Exchange: '',
    Price: 0,
    Open: 0,
    High: 0,
    Low: 0,
    '52WeekHigh': null,
    '52WeekLow': null,
    AverageVolume: null,
    SharesOutstanding: null,
    MarketCapitalization: null,
    DividendYield: null,
  };

  if (!snap || snap.price == null) {
    return { stockInfo: fallbackInfo, realTimePrice: null, snapshot: null };
  }

  const price = snap.price;
  const previousClose = snap.previous_close ?? 0;
  const change = snap.change ?? (price - previousClose);
  const changePct = snap.change_percent != null
    ? parseFloat(snap.change_percent.toFixed(2))
    : (previousClose ? parseFloat(((change / previousClose) * 100).toFixed(2)) : 0);

  const stockInfo: StockInfo = {
    Symbol: symbolUpper,
    Name: snap.name || null,
    NameLocal: snap.name_local,
    NameEn: snap.name_en,
    Exchange: '',
    Price: price,
    Open: snap.open ?? 0,
    High: snap.high ?? 0,
    Low: snap.low ?? 0,
    Volume: snap.volume ?? 0,
    '52WeekHigh': null,
    '52WeekLow': null,
    AverageVolume: null,
    SharesOutstanding: null,
    MarketCapitalization: null,
    DividendYield: null,
  };

  const realTimePrice: RealTimePrice = {
    symbol: symbolUpper,
    price,
    open: snap.open ?? 0,
    high: snap.high ?? 0,
    low: snap.low ?? 0,
    change,
    changePercent: changePct,
    volume: snap.volume ?? 0,
    previousClose,
  };

  return { stockInfo, realTimePrice, snapshot: snap };
}

/**
 * Consolidated stock quote — uses snapshot endpoint for accurate price/change data.
 * Returns { stockInfo, realTimePrice, snapshot } where snapshot is the raw snapshot data.
 */
export async function fetchStockQuote(symbol: string, { signal }: { signal?: AbortSignal } = {}): Promise<StockQuoteResult> {
  if (!symbol || !symbol.trim()) {
    throw new Error('Symbol is required');
  }

  try {
    const snap = await fetchSnapshot(symbol, { signal });
    return mapSnapshotToStockQuote(symbol, snap);
  } catch (error: unknown) {
    if (error instanceof Error && (error.name === 'CanceledError' || error.name === 'AbortError')) {
      throw error;
    }
    console.error('Error fetching stock quote:', error);
    return mapSnapshotToStockQuote(symbol, null);
  }
}


/**
 * Fetch company overview data (fundamentals, analyst ratings, earnings, revenue breakdown).
 * Uses backend API endpoint: GET /api/v1/market-data/stocks/{symbol}/overview
 *
 * @param {string} symbol - Stock symbol
 * @param {Object} [options] - Additional options
 * @param {AbortSignal} [options.signal] - AbortController signal for cancellation
 * @returns {Promise<Object>} Company overview data
 */
export async function fetchCompanyOverview(symbol: string, { signal }: { signal?: AbortSignal } = {}): Promise<CompanyOverviewArtifact> {
  if (!symbol || !symbol.trim()) {
    throw new Error('Symbol is required');
  }
  const { data } = await api.get(
    `/api/v1/market-data/stocks/${encodeURIComponent(symbol.trim().toUpperCase())}/overview`,
    { signal }
  );
  return data;
}

/**
 * Fetch analyst data (price targets + grades) for a stock symbol.
 * Uses backend API endpoint: GET /api/v1/market-data/stocks/{symbol}/analyst-data
 *
 * @param {string} symbol - Stock symbol
 * @param {Object} [options] - Additional options
 * @param {AbortSignal} [options.signal] - AbortController signal for cancellation
 * @returns {Promise<Object>} Analyst data with priceTargets and grades
 */
export async function fetchAnalystData(symbol: string, { signal }: { signal?: AbortSignal } = {}): Promise<unknown> {
  if (!symbol || !symbol.trim()) {
    throw new Error('Symbol is required');
  }
  try {
    const { data } = await api.get(
      `/api/v1/market-data/stocks/${encodeURIComponent(symbol.trim().toUpperCase())}/analyst-data`,
      { signal }
    );
    return data;
  } catch (error: unknown) {
    if (error instanceof Error && (error.name === 'CanceledError' || error.name === 'AbortError')) {
      throw error;
    }
    console.error('Error fetching analyst data:', error);
    return null;
  }
}

// --- Tape / order flow / indicators (issue #110) --------------------------

/**
 * One trade from `GET /market-data/details/{market}/{symbol}`.
 *
 * `time` is Unix milliseconds and `time_iso` the venue clock. Volume is in the
 * unit the response names: A-share lots (`lot`) or shares (`share`); the tape
 * converts a lot to 100 shares when it computes a trade's amount.
 */
export interface MarketTick {
  time: number;
  time_iso?: string | null;
  price: number;
  volume: number;
  side?: 'buy' | 'sell' | 'neutral' | null;
}

export interface MarketTicksResponse {
  symbol: string;
  as_of?: string | null;
  count: number;
  volume_unit: 'lot' | 'share' | string;
  details: MarketTick[];
  /** The upstream served a cached answer; the backend also adds `Warning: 110`. */
  stale?: boolean | null;
  source?: string | null;
}

/**
 * GET /api/v1/market-data/details/{stocks|indexes}/{symbol} — recent trades.
 *
 * The page polls this while the tape / order-flow tab is open. The WS tick
 * frame is deliberately not extended for per-trade data: issue #86 owns the
 * tick shape (OHLC / volume) and any push semantics; this reuses the existing
 * REST endpoint, which issue #110 names as the fallback.
 */
export async function fetchTicks(
  symbol: string,
  limit = 100,
  { signal }: { signal?: AbortSignal } = {},
): Promise<MarketTicksResponse> {
  if (!symbol || !symbol.trim()) throw new Error('Symbol is required');
  const symbolUpper = symbol.trim().toUpperCase();
  const market = isIndexFamilySpelling(symbolUpper) ? 'indexes' : 'stocks';
  const clamped = Math.min(100, Math.max(1, Math.trunc(limit)));
  const { data, headers } = await api.get<MarketTicksResponse>(
    `/api/v1/market-data/details/${market}/${encodeURIComponent(symbolUpper)}`,
    { params: { limit: clamped }, signal },
  );
  // A degraded upstream is a 200 with a cached body (`stale: true`) plus the
  // same `Warning: 110` the indicator endpoint uses. Either signal is enough:
  // the panel must say "stale" rather than pass the old tape off as live.
  return {
    ...data,
    stale: data.stale === true || (headers?.warning ?? '').includes('110'),
  };
}

export type IndicatorPeriod = '1day' | '1week' | '1month';

/** One daily/weekly/monthly bar of the indicator answer (the endpoint's `{t,o,h,l,c,v}`). */
export interface IndicatorBar {
  /** Trading date, `YYYY-MM-DD`. */
  time: string;
  open: number;
  high: number;
  low: number;
  close: number;
  volume: number;
}

/** One indicator line, aligned 1:1 with `bars`; warm-up values are null. */
export type IndicatorLine = Array<number | null>;

export interface MarketIndicatorsData {
  symbol: string;
  period: IndicatorPeriod;
  as_of: string | null;
  bars: IndicatorBar[];
  /** Grouped by indicator (`MA`, `EMA`, `MACD`, …), then by line. */
  indicators: Record<string, Record<string, IndicatorLine>>;
}

export interface MarketIndicatorsResult {
  data: MarketIndicatorsData;
  /** True when the endpoint served a stale daily series (`Warning: 110`). */
  stale: boolean;
}

function indicatorBarOf(raw: unknown): IndicatorBar | null {
  if (!raw || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const time = typeof row.t === 'string' ? row.t : null;
  const close = typeof row.c === 'number' && Number.isFinite(row.c) ? row.c : null;
  if (!time || close === null) return null;
  const numberOr = (value: unknown, fallback: number): number =>
    typeof value === 'number' && Number.isFinite(value) ? value : fallback;
  return {
    time,
    open: numberOr(row.o, close),
    high: numberOr(row.h, close),
    low: numberOr(row.l, close),
    close,
    volume: numberOr(row.v, 0),
  };
}

function indicatorLinesOf(raw: unknown): Record<string, Record<string, IndicatorLine>> {
  if (!raw || typeof raw !== 'object') return {};
  const groups: Record<string, Record<string, IndicatorLine>> = {};
  for (const [group, value] of Object.entries(raw as Record<string, unknown>)) {
    if (!value || typeof value !== 'object') continue;
    const lines: Record<string, IndicatorLine> = {};
    for (const [name, line] of Object.entries(value as Record<string, unknown>)) {
      lines[name] = Array.isArray(line)
        ? line.map((point) => (typeof point === 'number' && Number.isFinite(point) ? point : null))
        : [];
    }
    groups[group] = lines;
  }
  return groups;
}

/**
 * GET /api/v1/market-data/indicators/{symbol} (ADR 0019 §6, #104 backend).
 *
 * Day / week / month only: the endpoint resamples daily bars server-side, and
 * its shape is `{symbol, period, as_of, bars, indicators}` — no proxy envelope.
 * The panel reads this instead of recomputing on the client, so its numbers
 * stay the ones the backend's golden tests pin.
 */
export async function fetchIndicators(
  symbol: string,
  {
    period = '1day',
    days = 120,
    periods = 'MA,EMA,MACD,KDJ,RSI,BOLL,ATR',
    signal,
  }: {
    period?: IndicatorPeriod;
    days?: number;
    periods?: string;
    signal?: AbortSignal;
  } = {},
): Promise<MarketIndicatorsResult> {
  if (!symbol || !symbol.trim()) throw new Error('Symbol is required');
  const symbolUpper = symbol.trim().toUpperCase();
  const { data, headers } = await api.get<Record<string, unknown>>(
    `/api/v1/market-data/indicators/${encodeURIComponent(symbolUpper)}`,
    { params: { period, days, periods }, signal },
  );
  const bars = Array.isArray(data.bars)
    ? data.bars.map(indicatorBarOf).filter((bar): bar is IndicatorBar => bar !== null)
    : [];
  return {
    data: {
      symbol: typeof data.symbol === 'string' ? data.symbol : symbolUpper,
      period: typeof data.period === 'string' ? (data.period as IndicatorPeriod) : period,
      as_of: typeof data.as_of === 'string' ? data.as_of : null,
      bars,
      indicators: indicatorLinesOf(data.indicators),
    },
    stale: (headers.warning ?? '').includes('110'),
  };
}

/**
 * Delete a thread
 * @param {string} threadId - Thread ID to delete
 * @returns {Promise<void>}
 */
export async function deleteMarketThread(threadId: string): Promise<void> {
  if (!threadId || threadId === '__default__') {
    return; // Don't delete default placeholder
  }
  try {
    await api.delete(`/api/v1/threads/${threadId}`);
  } catch (error: unknown) {
    // Silently fail - thread might already be deleted
    console.warn('[MarketView] Failed to delete thread:', threadId, error);
  }
}

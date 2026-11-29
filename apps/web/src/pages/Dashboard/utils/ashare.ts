/**
 * Dashboard calls the A-share P0 widgets make against endpoints that already
 * exist (ADR 0019, batch 1).
 *
 * These go through the shared client directly instead of the legacy snapshot
 * helpers (`lib/quotes/snapshotApi`): those swallow a failed read into `{}`,
 * which is right for the quote layer's "no quote, never an error" contract but
 * cannot express the error state a widget has to draw. A failure here rejects,
 * so the widget can say what happened instead of rendering an empty board.
 *
 * Batch 2's `/ashare/*` aggregates are deliberately absent: their shape is
 * pinned in ADR 0019 and lands with the backend.
 *
 * @module pages/Dashboard/utils/ashare
 */
import { api } from '@/api/client';
import { normalizeIndexKey } from '@/lib/marketUtils';
import type { SnapshotData } from '@/types/market';

/** One index tile's figures, in the widget's own terms. */
export interface AshareQuote {
  /** The requested spelling, normalized (caret stripped, uppercased). */
  symbol: string;
  price: number | null;
  change: number | null;
  changePercent: number | null;
  /** Time of the print (Unix ms), null when the row carried none. */
  asOf: number | null;
  /** The provider's own freshness verdict, `stale` only when it said so. */
  stale: boolean;
}

export interface AshareIndexSnapshot {
  /** One entry per requested symbol, in the requested order; a missing row
   *  still has its slot with null figures, so the tiles never reshuffle. */
  quotes: AshareQuote[];
  /** Newest print across the row (Unix ms), null when nothing carried one. */
  asOf: number | null;
  /** True when any row was declared stale by its provider. */
  stale: boolean;
}

/** The batch snapshot envelope: three spellings, one list. */
interface SnapshotBatch {
  snapshots?: SnapshotData[];
  results?: SnapshotData[];
  data?: SnapshotData[];
}

function finite(value: unknown): number | null {
  return typeof value === 'number' && Number.isFinite(value) ? value : null;
}

/** A percent move, from the row's own field or worked out of its change. */
function changePercentOf(row: SnapshotData | undefined): number | null {
  const declared = finite(row?.change_percent);
  if (declared !== null) return declared;
  const change = finite(row?.change);
  const previous = finite(row?.previous_close);
  if (change === null || previous === null || previous === 0) return null;
  return (change / previous) * 100;
}

/**
 * GET /api/v1/market-data/snapshots/indexes — the A-share index strip.
 *
 * The row comes back under its shown spelling, and the request's own spellings
 * are named in `requested`; a venue that answers `000001.SS` for `000001.SH`
 * must still fill the tile that asked for it.
 */
export async function getAshareIndexSnapshot(
  symbols: readonly string[],
  { signal }: { signal?: AbortSignal } = {},
): Promise<AshareIndexSnapshot> {
  const list = symbols.map(normalizeIndexKey).filter(Boolean);
  if (list.length === 0) return { quotes: [], asOf: null, stale: false };

  const { data } = await api.get<SnapshotBatch>('/api/v1/market-data/snapshots/indexes', {
    params: { symbols: list.join(',') },
    signal,
  });
  const rows = data?.snapshots ?? data?.results ?? data?.data ?? [];

  const bySymbol = new Map<string, SnapshotData>();
  for (const row of rows) {
    if (!row?.symbol) continue;
    bySymbol.set(normalizeIndexKey(row.symbol), row);
    for (const requested of row.requested ?? []) {
      bySymbol.set(normalizeIndexKey(requested), row);
    }
  }

  const quotes = list.map((symbol): AshareQuote => {
    const row = bySymbol.get(symbol);
    return {
      symbol,
      price: finite(row?.price),
      change: finite(row?.change),
      changePercent: changePercentOf(row),
      asOf: finite(row?.as_of),
      stale: row?.freshness?.label === 'stale',
    };
  });

  let asOf: number | null = null;
  for (const quote of quotes) {
    if (quote.asOf !== null && (asOf === null || quote.asOf > asOf)) asOf = quote.asOf;
  }
  return { quotes, asOf, stale: quotes.some((quote) => quote.stale) };
}

/** One upstream the provider chain reports for itself. */
export interface AshareHealthSource {
  source: string;
  /** `ok | degraded | down`, the same vocabulary as `upstream`. */
  state: string;
  consecutiveFailures: number;
  lastStatus: number | null;
  lastError: string | null;
  lastSuccessAt: string | null;
}

/**
 * The health endpoint's body. `sources` exists only on the native provider's
 * answer (this instance's per-source breakers); the proxy deployment echoes one
 * upstream, so the array is optional and reads as empty.
 */
export interface AshareHealth {
  configured: boolean;
  /** `ok | degraded | down` — a closed upstream is `down`, not "healthy". */
  upstream: string;
  consecutiveFailures: number;
  lastStatus: number | null;
  lastError: string | null;
  lastSuccessAt: string | null;
  lastFailureAt: string | null;
  cooldownUntil: string | null;
  retryAfterSecs: number | null;
  /** When this instance read its health (RFC 3339). */
  asOf: string | null;
  sources: AshareHealthSource[];
}

interface HealthWire {
  configured?: unknown;
  upstream?: unknown;
  consecutive_failures?: unknown;
  last_status?: unknown;
  last_error?: unknown;
  last_success_at?: unknown;
  last_failure_at?: unknown;
  cooldown_until?: unknown;
  retry_after_secs?: unknown;
  as_of?: unknown;
  sources?: unknown;
}

function text(value: unknown): string | null {
  return typeof value === 'string' && value.length > 0 ? value : null;
}

function count(value: unknown): number {
  return typeof value === 'number' && Number.isFinite(value) ? value : 0;
}

/** Normalize one source row; the health page only draws what it can explain. */
function sourceOf(raw: unknown): AshareHealthSource | null {
  if (!raw || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const source = text(row.source);
  if (!source) return null;
  return {
    source,
    state: text(row.state) ?? 'unknown',
    consecutiveFailures: count(row.consecutive_failures),
    lastStatus: finite(row.last_status),
    lastError: text(row.last_error),
    lastSuccessAt: text(row.last_success_at),
  };
}

/**
 * GET /api/v1/market-data/status — the instance's observation of its upstream.
 *
 * Not gated on the market feature: this is the surface that *reports* the
 * capability being unconfigured (`configured: false`), so hiding it would hide
 * the one answer a reader needs.
 */
export async function getAshareHealth(
  { signal }: { signal?: AbortSignal } = {},
): Promise<AshareHealth> {
  const { data } = await api.get<HealthWire>('/api/v1/market-data/status', { signal });
  const sources = Array.isArray(data?.sources)
    ? data.sources.map(sourceOf).filter((row): row is AshareHealthSource => row !== null)
    : [];
  return {
    configured: data?.configured === true,
    upstream: text(data?.upstream) ?? 'down',
    consecutiveFailures: count(data?.consecutive_failures),
    lastStatus: finite(data?.last_status),
    lastError: text(data?.last_error),
    lastSuccessAt: text(data?.last_success_at),
    lastFailureAt: text(data?.last_failure_at),
    cooldownUntil: text(data?.cooldown_until),
    retryAfterSecs: finite(data?.retry_after_secs),
    asOf: text(data?.as_of),
    sources,
  };
}

// ---------------------------------------------------------------------------
// Batch 2: the `/ashare/*` aggregate endpoints (ADR 0019 / #157).
//
// All four answer a flat object (`{as_of, stale, source, …}`); `as_of` is an
// RFC 3339 string, so it is read into Unix ms here and widgets never parse
// dates. Figures the upstream omits stay `null` — a stopped stock is not a
// zero.

/** A timestamp from the wire: RFC 3339 text, or Unix ms the endpoint already used. */
function timeOf(value: unknown): number | null {
  if (typeof value === 'number' && Number.isFinite(value)) return value;
  if (typeof value === 'string' && value.length > 0) {
    const parsed = Date.parse(value);
    return Number.isNaN(parsed) ? null : parsed;
  }
  return null;
}

/** The envelope every `/ashare/*` answer shares. */
export interface AshareEnvelope {
  /** Data time (Unix ms), null when the endpoint carried none. */
  asOf: number | null;
  /** The provider served an expired snapshot instead of a live read. */
  stale: boolean;
}

function envelopeOf(raw: Record<string, unknown> | undefined): AshareEnvelope {
  return { asOf: timeOf(raw?.as_of), stale: raw?.stale === true };
}

/** One bucket of the breadth distribution, in the order the API prints it. */
export interface AshareBreadthBucket {
  bucket: string;
  count: number;
}

/** `GET /api/v1/market-data/ashare/breadth`. */
export interface AshareBreadth extends AshareEnvelope {
  total: number;
  up: number;
  down: number;
  flat: number;
  limitUp: number;
  limitDown: number;
  /** Up share, 0..1 (three decimals as the endpoint rounds it). */
  temperature: number;
  distribution: AshareBreadthBucket[];
}

/** The ADR 0019 seven-bucket spelling, read when the API answers an object. */
const ADR_BUCKETS: ReadonlyArray<[string, string]> = [
  ['down_gt_7', '≥7'],
  ['down_3_7', '3~7'],
  ['down_0_3', '0~3'],
  ['flat', 'flat'],
  ['up_0_3', '0~3'],
  ['up_3_7', '3~7'],
  ['up_gt_7', '≥7'],
];

function distributionOf(raw: unknown): AshareBreadthBucket[] {
  if (Array.isArray(raw)) {
    return raw
      .filter((row): row is Record<string, unknown> => !!row && typeof row === 'object')
      .map((row) => ({ bucket: String(row.bucket ?? ''), count: count(row.count) }));
  }
  if (raw && typeof raw === 'object') {
    // The ADR's object spelling: keep the seven buckets, labelled from their keys.
    return ADR_BUCKETS.filter(([key]) => key in (raw as Record<string, unknown>)).map(
      ([key, label]) => ({ bucket: label, count: count((raw as Record<string, unknown>)[key]) }),
    );
  }
  return [];
}

/** GET /api/v1/market-data/ashare/breadth — the whole market in one read. */
export async function getAshareBreadth(
  { signal }: { signal?: AbortSignal } = {},
): Promise<AshareBreadth> {
  const { data } = await api.get<Record<string, unknown>>(
    '/api/v1/market-data/ashare/breadth',
    { signal },
  );
  return {
    ...envelopeOf(data),
    total: count(data.total),
    up: count(data.up),
    down: count(data.down),
    flat: count(data.flat),
    limitUp: count(data.limit_up),
    limitDown: count(data.limit_down),
    temperature: finite(data.temperature) ?? 0,
    distribution: distributionOf(data.distribution),
  };
}

/** The four columns `/ashare/rank` can be sorted by. */
export type AshareRankField = 'change' | 'volume_ratio' | 'turnover' | 'amplitude';
export type AshareRankOrder = 'desc' | 'asc';

/** One row of the movers board. */
export interface AshareRankItem {
  symbol: string;
  name: string;
  price: number | null;
  changePct: number | null;
  volumeRatio: number | null;
  turnover: number | null;
  amplitude: number | null;
  amount: number | null;
}

/** `GET /api/v1/market-data/ashare/rank`. */
export interface AshareRank extends AshareEnvelope {
  field: AshareRankField;
  order: AshareRankOrder;
  items: AshareRankItem[];
}

function rankItemOf(raw: unknown): AshareRankItem | null {
  if (!raw || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const symbol = text(row.symbol);
  if (!symbol) return null;
  return {
    symbol,
    name: text(row.name) ?? symbol,
    price: finite(row.price),
    changePct: finite(row.change_pct),
    volumeRatio: finite(row.volume_ratio),
    // `turnover` is the #157 spelling; `turnover_rate` is ADR 0019's.
    turnover: finite(row.turnover) ?? finite(row.turnover_rate),
    amplitude: finite(row.amplitude),
    amount: finite(row.amount),
  };
}

/** GET /api/v1/market-data/ashare/rank — one field, one direction, one page. */
export async function getAshareRank(
  field: AshareRankField,
  order: AshareRankOrder,
  limit: number,
  { signal }: { signal?: AbortSignal } = {},
): Promise<AshareRank> {
  const { data } = await api.get<Record<string, unknown>>(
    '/api/v1/market-data/ashare/rank',
    { params: { field, order, limit }, signal },
  );
  const items = Array.isArray(data.items)
    ? data.items.map(rankItemOf).filter((item): item is AshareRankItem => item !== null)
    : [];
  return {
    ...envelopeOf(data),
    field: (text(data.field) as AshareRankField | null) ?? field,
    order: (text(data.order) as AshareRankOrder | null) ?? order,
    items,
  };
}

/** `GET /api/v1/market-data/ashare/sectors?kind=`. */
export type AshareSectorKind = 'industry' | 'concept';

export interface AshareSectorItem {
  name: string;
  code: string;
  changePct: number | null;
  up: number | null;
  down: number | null;
  /** The stock leading the sector, null when the provider named none. */
  leading: string | null;
  amount: number | null;
}

export interface AshareSectors extends AshareEnvelope {
  kind: AshareSectorKind;
  items: AshareSectorItem[];
}

function sectorItemOf(raw: unknown): AshareSectorItem | null {
  if (!raw || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const name = text(row.name);
  const code = text(row.code);
  if (!name && !code) return null;
  return {
    name: name ?? code ?? '',
    code: code ?? '',
    changePct: finite(row.change_pct),
    up: finite(row.up),
    down: finite(row.down),
    // `leading` is the #157 spelling; `lead_name` is ADR 0019's.
    leading: text(row.leading) ?? text(row.lead_name),
    amount: finite(row.amount),
  };
}

/** GET /api/v1/market-data/ashare/sectors — industry or concept heat. */
export async function getAshareSectors(
  kind: AshareSectorKind,
  limit: number,
  { signal }: { signal?: AbortSignal } = {},
): Promise<AshareSectors> {
  const { data } = await api.get<Record<string, unknown>>(
    '/api/v1/market-data/ashare/sectors',
    { params: { kind, limit }, signal },
  );
  const items = Array.isArray(data.items)
    ? data.items.map(sectorItemOf).filter((item): item is AshareSectorItem => item !== null)
    : [];
  return {
    ...envelopeOf(data),
    kind: (text(data.kind) as AshareSectorKind | null) ?? kind,
    items,
  };
}

/** One row of the volume-surge board. */
export interface AshareSurgeItem {
  symbol: string;
  name: string;
  /** Today's volume ÷ the trailing `days` average. */
  ratio: number | null;
  amount: number | null;
  /** The look-back the endpoint was asked for. */
  days: number;
  changePct: number | null;
}

/** `GET /api/v1/market-data/ashare/volume-surge`. */
export interface AshareVolumeSurge extends AshareEnvelope {
  days: number;
  items: AshareSurgeItem[];
}

function surgeItemOf(raw: unknown): AshareSurgeItem | null {
  if (!raw || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const symbol = text(row.symbol);
  if (!symbol) return null;
  return {
    symbol,
    name: text(row.name) ?? symbol,
    // `ratio` is the #157 spelling; `volume_ratio` is ADR 0019's.
    ratio: finite(row.ratio) ?? finite(row.volume_ratio),
    amount: finite(row.amount),
    days: count(row.days),
    changePct: finite(row.change_pct),
  };
}

/** GET /api/v1/market-data/ashare/volume-surge — today's turnover vs its average. */
export async function getAshareVolumeSurge(
  days: number,
  limit: number,
  { signal }: { signal?: AbortSignal } = {},
): Promise<AshareVolumeSurge> {
  const { data } = await api.get<Record<string, unknown>>(
    '/api/v1/market-data/ashare/volume-surge',
    { params: { days, limit }, signal },
  );
  const items = Array.isArray(data.items)
    ? data.items.map(surgeItemOf).filter((item): item is AshareSurgeItem => item !== null)
    : [];
  return {
    ...envelopeOf(data),
    days: count(data.days) || days,
    items,
  };
}

/** One holding of a combo-risk answer. */
export interface AshareComboRiskItem {
  symbol: string;
  name: string;
  /** Share of the portfolio, 0..1 as the endpoint normalizes it. */
  weight: number | null;
  /** Annualized volatility, a decimal (`0.18` is 18%). */
  volatility: number | null;
  /** Max drawdown over the window, a negative decimal (`-0.09` is -9%). */
  maxDrawdown: number | null;
  sharpe: number | null;
  /** Sensitivity to the benchmark. */
  beta: number | null;
}

/** The whole-portfolio view of the requested holdings. */
export interface AshareComboRiskPortfolio {
  volatility: number | null;
  maxDrawdown: number | null;
  sharpe: number | null;
  beta: number | null;
}

/** How much of the book the top holdings carry. */
export interface AshareComboRiskConcentration {
  top1: number | null;
  top3: number | null;
  /** Herfindahl–Hirschman index, 0..1. */
  hhi: number | null;
}

/** The cross-holdings correlation matrix, symmetric with a diagonal of 1. */
export interface AshareComboRiskMatrix {
  symbols: string[];
  corr: Array<Array<number | null>>;
}

/** `GET /api/v1/market-data/ashare/combo-risk`. */
export interface AshareComboRisk extends AshareEnvelope {
  source: string | null;
  /** The look-back the endpoint answered for, in trading days. */
  window: number;
  benchmark: string | null;
  /** The normalized weights of `items`, in their order. */
  weights: number[];
  items: AshareComboRiskItem[];
  portfolio: AshareComboRiskPortfolio;
  concentration: AshareComboRiskConcentration;
  matrix: AshareComboRiskMatrix;
}

function comboItemOf(raw: unknown): AshareComboRiskItem | null {
  if (!raw || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const symbol = text(row.symbol);
  if (!symbol) return null;
  return {
    symbol,
    name: text(row.name) ?? symbol,
    weight: finite(row.weight),
    volatility: finite(row.volatility),
    maxDrawdown: finite(row.max_drawdown),
    sharpe: finite(row.sharpe),
    beta: finite(row.beta),
  };
}

function comboPortfolioOf(raw: unknown): AshareComboRiskPortfolio {
  const row = (raw && typeof raw === 'object' ? raw : {}) as Record<string, unknown>;
  return {
    volatility: finite(row.volatility),
    maxDrawdown: finite(row.max_drawdown),
    sharpe: finite(row.sharpe),
    beta: finite(row.beta),
  };
}

function comboConcentrationOf(raw: unknown): AshareComboRiskConcentration {
  const row = (raw && typeof raw === 'object' ? raw : {}) as Record<string, unknown>;
  return { top1: finite(row.top1), top3: finite(row.top3), hhi: finite(row.hhi) };
}

function comboMatrixOf(raw: unknown): AshareComboRiskMatrix {
  if (!raw || typeof raw !== 'object') return { symbols: [], corr: [] };
  const row = raw as Record<string, unknown>;
  const symbols = Array.isArray(row.symbols)
    ? row.symbols.map((value) => text(value)).filter((value): value is string => value !== null)
    : [];
  const corr = Array.isArray(row.corr)
    ? row.corr.map((line) =>
        Array.isArray(line) ? line.map((value) => finite(value)) : [],
      )
    : [];
  return { symbols, corr };
}

/**
 * GET /api/v1/market-data/ashare/combo-risk — a watchlist read as one book.
 *
 * `weights` is the reader's own split in the order of `symbols`; null/absent
 * asks the endpoint for equal weights. The endpoint refuses a window with less
 * than 60 aligned trading days with a 422 `insufficient_history` detail, which
 * the widget reads from the error rather than a field here.
 */
export async function getAshareComboRisk(
  symbols: readonly string[],
  {
    weights,
    days,
    benchmark,
  }: { weights?: readonly number[] | null; days?: number; benchmark?: string } = {},
  { signal }: { signal?: AbortSignal } = {},
): Promise<AshareComboRisk> {
  const list = symbols.map((symbol) => symbol.trim().toUpperCase()).filter(Boolean);
  const params: Record<string, string | number> = { symbols: list.join(',') };
  if (typeof days === 'number' && Number.isFinite(days) && days > 0) params.days = days;
  if (weights && weights.length > 0) params.weights = weights.join(',');
  if (benchmark) params.benchmark = benchmark;

  const { data } = await api.get<Record<string, unknown>>(
    '/api/v1/market-data/ashare/combo-risk',
    { params, signal },
  );
  const items = Array.isArray(data.items)
    ? data.items.map(comboItemOf).filter((item): item is AshareComboRiskItem => item !== null)
    : [];
  const rawWeights = Array.isArray(data.weights)
    ? data.weights.map((value) => finite(value)).filter((value): value is number => value !== null)
    : [];
  return {
    ...envelopeOf(data),
    source: text(data.source),
    window: count(data.window),
    benchmark: text(data.benchmark),
    weights: rawWeights,
    items,
    portfolio: comboPortfolioOf(data.portfolio),
    concentration: comboConcentrationOf(data.concentration),
    matrix: comboMatrixOf(data.matrix),
  };
}

/** One daily bar of the indicator answer (`{t,o,h,l,c,v}`). */
export interface AshareBar {
  time: string;
  open: number;
  high: number;
  low: number;
  close: number;
  volume: number;
}

/** The indicator lines the widget draws, each aligned to `bars` (null before warm-up). */
export interface AshareIndicatorLines {
  ma: Record<string, Array<number | null>>;
  macd: { dif: Array<number | null>; dea: Array<number | null>; hist: Array<number | null> };
  rsi: Record<string, Array<number | null>>;
}

/** `GET /api/v1/market-data/indicators/{symbol}`. */
export interface AshareIndicators extends AshareEnvelope {
  symbol: string;
  period: string;
  bars: AshareBar[];
  lines: AshareIndicatorLines;
}

function numbersOf(raw: unknown): Array<number | null> {
  return Array.isArray(raw)
    ? raw.map((value) => (typeof value === 'number' && Number.isFinite(value) ? value : null))
    : [];
}

function barOf(raw: unknown): AshareBar | null {
  if (!raw || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const time = text(row.t);
  const close = finite(row.c);
  if (!time || close === null) return null;
  return {
    time,
    open: finite(row.o) ?? close,
    high: finite(row.h) ?? close,
    low: finite(row.l) ?? close,
    close,
    volume: finite(row.v) ?? 0,
  };
}

function linesOf(raw: unknown): AshareIndicatorLines {
  const indicators = (raw && typeof raw === 'object' ? raw : {}) as Record<string, unknown>;
  const group = (key: string): Record<string, unknown> => {
    const value = indicators[key];
    return (value && typeof value === 'object' ? value : {}) as Record<string, unknown>;
  };
  const maGroup = group('MA');
  const rsiGroup = group('RSI');
  const macdGroup = group('MACD');
  const lines: Record<string, Array<number | null>> = {};
  for (const [name, value] of Object.entries(maGroup)) lines[name] = numbersOf(value);
  const rsi: Record<string, Array<number | null>> = {};
  for (const [name, value] of Object.entries(rsiGroup)) rsi[name] = numbersOf(value);
  return {
    ma: lines,
    macd: {
      dif: numbersOf(macdGroup.dif),
      dea: numbersOf(macdGroup.dea),
      hist: numbersOf(macdGroup.hist),
    },
    rsi,
  };
}

/**
 * GET /api/v1/market-data/indicators/{symbol} — bars + computed lines.
 *
 * The endpoint's shape is pinned by ADR 0019 and has no `stale` field: a
 * degraded read is flagged by the `Warning: 110` response header, which the
 * shared client exposes lower-cased.
 */
export async function getAshareIndicators(
  symbol: string,
  periods: string,
  days: number,
  { signal }: { signal?: AbortSignal } = {},
): Promise<AshareIndicators> {
  const { data, headers } = await api.get<Record<string, unknown>>(
    `/api/v1/market-data/indicators/${encodeURIComponent(symbol)}`,
    { params: { periods, days, period: '1day' }, signal },
  );
  const bars = Array.isArray(data.bars)
    ? data.bars.map(barOf).filter((bar): bar is AshareBar => bar !== null)
    : [];
  return {
    symbol: text(data.symbol) ?? symbol,
    period: text(data.period) ?? '1day',
    asOf: timeOf(data.as_of),
    stale: typeof headers?.warning === 'string',
    bars,
    lines: linesOf(data.indicators),
  };
}

// ---------------------------------------------------------------------------
// P1-A: the push2ex pools, the unusual tape and the sentiment aggregate
// (ADR 0030 / #173).
//
// These keep the batch-2 flat-object shape (`{as_of, stale, source, …}` plus
// the payload). The pool endpoints state the *actual* data day: on a weekend or
// before the open the upstream falls back to the last trading day, so `date`
// and the day that was asked for are two different fields. The sentiment
// endpoint leaves a yesterday-derived figure `null` until local history holds a
// yesterday pool — a `null` is not a zero, and the widgets must not print one.

/** The three pools `/ashare/limit-pools` answers. */
export type AshareLimitPoolKind = 'up' | 'down' | 'broken';

/** The upstream's per-stock limit-up tally (`{days, times}`); may be absent. */
export interface AshareLimitStat {
  days: number;
  times: number;
}

/**
 * One row of a limit pool. The three kinds carry a union of fields and a kind
 * simply leaves the others `null` rather than defaulting them to zero.
 */
export interface AshareLimitPoolItem {
  symbol: string;
  name: string;
  price: number | null;
  /** Percent, as the endpoint prints it (`10.0144` = +10.0144%). */
  changePct: number | null;
  amount: number | null;
  turnoverRate: number | null;
  floatMarketCap: number | null;
  totalMarketCap: number | null;
  /** Up/broken: consecutive limit-up boards. Down: consecutive limit-downs. */
  boards: number | null;
  firstSealTime: string | null;
  lastSealTime: string | null;
  sealAmount: number | null;
  /** Up: times the seal broke. Down: times the limit-down opened. */
  brokenTimes: number | null;
  /** Broken pool only: the price the stock would seal at. */
  limitPrice: number | null;
  amplitude: number | null;
  peRatio: number | null;
  industry: string | null;
  limitStat: AshareLimitStat | null;
}

/** `GET /api/v1/market-data/ashare/limit-pools?kind=&date=`. */
export interface AshareLimitPools extends AshareEnvelope {
  kind: AshareLimitPoolKind;
  /** The actual data day (`YYYY-MM-DD`); the last trading day on a closed day. */
  date: string | null;
  /** The day the widget asked for; differs from `date` on a non-trading day. */
  requestedDate: string | null;
  count: number;
  items: AshareLimitPoolItem[];
}

function limitStatOf(raw: unknown): AshareLimitStat | null {
  if (!raw || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const days = finite(row.days);
  const times = finite(row.times);
  if (days === null && times === null) return null;
  return { days: days ?? 0, times: times ?? 0 };
}

function limitPoolItemOf(raw: unknown): AshareLimitPoolItem | null {
  if (!raw || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const symbol = text(row.symbol);
  if (!symbol) return null;
  return {
    symbol,
    name: text(row.name) ?? symbol,
    price: finite(row.price),
    changePct: finite(row.change_pct),
    amount: finite(row.amount),
    turnoverRate: finite(row.turnover_rate),
    floatMarketCap: finite(row.float_market_cap),
    totalMarketCap: finite(row.total_market_cap),
    boards: finite(row.boards),
    firstSealTime: text(row.first_seal_time),
    lastSealTime: text(row.last_seal_time),
    sealAmount: finite(row.seal_amount),
    brokenTimes: finite(row.broken_times),
    limitPrice: finite(row.limit_price),
    amplitude: finite(row.amplitude),
    peRatio: finite(row.pe_ratio),
    industry: text(row.industry),
    limitStat: limitStatOf(row.limit_stat),
  };
}

/**
 * GET /api/v1/market-data/ashare/limit-pools — one pool of one trading day.
 *
 * Omitting `date` reads live (the server falls back to the last trading day and
 * writes the pool through to its history). An explicit `date` reads local
 * history only and answers 404 when that day was never captured; the hook keeps
 * that as an error rather than an empty pool, because "no rows" would claim the
 * day had no limit-ups.
 */
export async function getAshareLimitPools(
  kind: AshareLimitPoolKind,
  date?: string | null,
  { signal }: { signal?: AbortSignal } = {},
): Promise<AshareLimitPools> {
  const { data } = await api.get<Record<string, unknown>>(
    '/api/v1/market-data/ashare/limit-pools',
    { params: { kind, date: date || undefined }, signal },
  );
  const items = Array.isArray(data.items)
    ? data.items
        .map(limitPoolItemOf)
        .filter((item): item is AshareLimitPoolItem => item !== null)
    : [];
  return {
    ...envelopeOf(data),
    kind: (text(data.kind) as AshareLimitPoolKind | null) ?? kind,
    date: text(data.date),
    requestedDate: text(data.requested_date),
    count: count(data.count) || items.length,
    items,
  };
}

/** One rung of the limit-up board ladder (`boards` and how many stocks sit on it). */
export interface AshareSentimentBoardBucket {
  boards: number;
  count: number;
}

/** One day of the sentiment trend; every figure may be `null` when it was not captured. */
export interface AshareSentimentTrendPoint {
  date: string;
  limitUpCount: number | null;
  limitDownCount: number | null;
  brokenCount: number | null;
  maxBoards: number | null;
  sealRate: number | null;
  promotionRate: number | null;
  yesterdayLimitUpPremium: number | null;
  losingEffect: number | null;
}

/** `GET /api/v1/market-data/ashare/sentiment`. */
export interface AshareSentiment extends AshareEnvelope {
  /** The actual data day (`YYYY-MM-DD`). */
  date: string | null;
  limitUpCount: number | null;
  limitDownCount: number | null;
  brokenCount: number | null;
  /** `limitUpCount + brokenCount`; the endpoint computes it, never the client. */
  touchedCount: number | null;
  /** The tallest open board (`0` on an empty pool, `null` when not captured). */
  maxBoards: number | null;
  boardDistribution: AshareSentimentBoardBucket[];
  /** Sealed / touched, 0..1; `null` when nothing touched. */
  sealRate: number | null;
  /** Share of yesterday's limit-ups that limit-up again today, 0..1. */
  promotionRate: number | null;
  /** Yesterday's limit-ups' mean move today as a fraction (`0.0123` = +1.23%). */
  yesterdayLimitUpPremium: number | null;
  /** Share of yesterday's limit-ups that fell today, 0..1. */
  losingEffect: number | null;
  /** Size of the yesterday pool; `null` until local history has one. */
  yesterdayLimitUpCount: number | null;
  /** The last 20 trading days, oldest first; a new deployment starts with one point. */
  trend: AshareSentimentTrendPoint[];
}

function sentimentBucketOf(raw: unknown): AshareSentimentBoardBucket | null {
  if (!raw || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const boards = finite(row.boards);
  if (boards === null) return null;
  return { boards, count: count(row.count) };
}

function sentimentTrendPointOf(raw: unknown): AshareSentimentTrendPoint | null {
  if (!raw || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const date = text(row.date);
  if (!date) return null;
  return {
    date,
    limitUpCount: finite(row.limit_up_count),
    limitDownCount: finite(row.limit_down_count),
    brokenCount: finite(row.broken_count),
    maxBoards: finite(row.max_boards),
    sealRate: finite(row.seal_rate),
    promotionRate: finite(row.promotion_rate),
    yesterdayLimitUpPremium: finite(row.yesterday_limit_up_premium),
    losingEffect: finite(row.losing_effect),
  };
}

/**
 * GET /api/v1/market-data/ashare/sentiment — today's limit-up tape as five
 * figures, plus the last 20 days of the same figures.
 *
 * The endpoint derives every rate itself (ADR 0030 pins the formulas), so the
 * widget only formats; it must never recompute a missing rate into a zero.
 */
export async function getAshareSentiment(
  { signal }: { signal?: AbortSignal } = {},
): Promise<AshareSentiment> {
  const { data } = await api.get<Record<string, unknown>>(
    '/api/v1/market-data/ashare/sentiment',
    { signal },
  );
  const boardDistribution = Array.isArray(data.board_distribution)
    ? data.board_distribution
        .map(sentimentBucketOf)
        .filter((bucket): bucket is AshareSentimentBoardBucket => bucket !== null)
    : [];
  const trend = Array.isArray(data.trend)
    ? data.trend
        .map(sentimentTrendPointOf)
        .filter((point): point is AshareSentimentTrendPoint => point !== null)
    : [];
  return {
    ...envelopeOf(data),
    date: text(data.date),
    limitUpCount: finite(data.limit_up_count),
    limitDownCount: finite(data.limit_down_count),
    brokenCount: finite(data.broken_count),
    touchedCount: finite(data.touched_count),
    maxBoards: finite(data.max_boards),
    boardDistribution,
    sealRate: finite(data.seal_rate),
    promotionRate: finite(data.promotion_rate),
    yesterdayLimitUpPremium: finite(data.yesterday_limit_up_premium),
    losingEffect: finite(data.losing_effect),
    yesterdayLimitUpCount: finite(data.yesterday_limit_up_count),
    trend,
  };
}

/**
 * The 22 unusual-event slugs `/ashare/unusual` accepts, in the order the ADR
 * lists them. `GET /ashare/unusual` takes them comma-joined; the widget offers
 * one at a time.
 */
export const ASHARE_UNUSUAL_TYPES = [
  'rocket',
  'rebound',
  'big_buy',
  'seal_up',
  'open_down',
  'big_bid',
  'auction_up',
  'gap_up_5d',
  'gap_up',
  'high_60d',
  'surge_60d',
  'accelerate_down',
  'plunge',
  'big_sell',
  'seal_down',
  'open_up',
  'big_ask',
  'auction_down',
  'gap_down_5d',
  'gap_down',
  'low_60d',
  'slump_60d',
] as const;

export type AshareUnusualType = (typeof ASHARE_UNUSUAL_TYPES)[number];

const ASHARE_UNUSUAL_TYPE_SET: ReadonlySet<string> = new Set(ASHARE_UNUSUAL_TYPES);

/** Whether a wire value is one of the 22 event slugs (unknown stays unknown). */
export function isAshareUnusualType(value: unknown): value is AshareUnusualType {
  return typeof value === 'string' && ASHARE_UNUSUAL_TYPE_SET.has(value);
}

/** One print of the unusual tape (`info` is the upstream's raw string). */
export interface AshareUnusualItem {
  time: string;
  symbol: string;
  name: string;
  type: AshareUnusualType | null;
  typeCode: number | null;
  /** The raw `i` field; its format depends on the type, so it is passed through. */
  info: string | null;
}

/** `GET /api/v1/market-data/ashare/unusual?type=&limit=`. */
export interface AshareUnusual extends AshareEnvelope {
  /** The slugs the request asked for; empty = every type. */
  types: AshareUnusualType[];
  count: number;
  items: AshareUnusualItem[];
}

function unusualItemOf(raw: unknown): AshareUnusualItem | null {
  if (!raw || typeof raw !== 'object') return null;
  const row = raw as Record<string, unknown>;
  const symbol = text(row.symbol);
  if (!symbol) return null;
  return {
    time: text(row.time) ?? '',
    symbol,
    name: text(row.name) ?? symbol,
    type: isAshareUnusualType(row.type) ? row.type : null,
    typeCode: finite(row.type_code),
    info: text(row.info),
  };
}

/**
 * GET /api/v1/market-data/ashare/unusual — the latest prints of the event tape.
 *
 * `type` null asks for every type. `limit` defaults to the endpoint's own 50 and
 * is capped at 200 by the server; the widget only ever asks for its own page.
 */
export async function getAshareUnusual(
  type: AshareUnusualType | null,
  limit = 50,
  { signal }: { signal?: AbortSignal } = {},
): Promise<AshareUnusual> {
  const { data } = await api.get<Record<string, unknown>>(
    '/api/v1/market-data/ashare/unusual',
    { params: { type: type ?? undefined, limit }, signal },
  );
  const types = Array.isArray(data.types) ? data.types.filter(isAshareUnusualType) : [];
  const items = Array.isArray(data.items)
    ? data.items
        .map(unusualItemOf)
        .filter((item): item is AshareUnusualItem => item !== null)
    : [];
  return {
    ...envelopeOf(data),
    types,
    count: count(data.count) || items.length,
    items,
  };
}

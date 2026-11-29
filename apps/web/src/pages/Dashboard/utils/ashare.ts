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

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

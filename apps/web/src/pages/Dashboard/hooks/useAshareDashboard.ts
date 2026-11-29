/**
 * Server state for the A-share P0 widgets (ADR 0019, batch 1).
 *
 * Batch 1 draws only on endpoints that already exist, so each read is either a
 * page-local call (indices, health) or a hook the dashboard already owns
 * (watchlist, threads, automations). Every hook reports what its widget needs
 * to draw four states — first-load `loading`, `error`, `empty` (an empty list),
 * and `stale` (a refresh failed after data landed, or the provider declared its
 * own row stale) — plus the `asOf` the stale banner prints.
 *
 * @module pages/Dashboard/hooks/useAshareDashboard
 */
import { useMemo } from 'react';
import { useQuery } from '@tanstack/react-query';
import type { QuoteRow } from '@/lib/quotes';
import { queryKeys } from '@/lib/queryKeys';
import { useLocale } from '@/hooks/useLocale';
import { useQuotes } from '@/lib/quotes';
import { getRecentThreads } from '@/pages/ChatAgent/utils/api';
import { useAutomations } from '@/pages/Automations/hooks/useAutomations';
import { automationCensus } from '@/pages/Automations/utils/status';

import type { ThreadsResponse } from '@/types/api';
import { useDashboardContext } from '../widgets/framework/DashboardDataContext';
import type { WatchlistRow } from './useWatchlistData';
import {
  getAshareBreadth,
  getAshareComboRisk,
  getAshareHealth,
  getAshareIndexSnapshot,
  getAshareIndicators,
  getAshareLimitPools,
  getAshareRank,
  getAshareSectors,
  getAshareSentiment,
  getAshareUnusual,
  getAshareVolumeSurge,
} from '../utils/ashare';
import type {
  AshareBreadth,
  AshareComboRisk,
  AshareHealth,
  AshareIndicators,
  AshareLimitPoolKind,
  AshareLimitPools,
  AshareRank,
  AshareRankField,
  AshareRankOrder,
  AshareSectorKind,
  AshareSectors,
  AshareSentiment,
  AshareUnusual,
  AshareUnusualType,
  AshareVolumeSurge,
} from '../utils/ashare';
import { marketIndexName, marketIndexSymbols } from '../utils/markets';

/** One tile of the index strip: the region's name for the index plus its print. */
export interface AshareIndexTile {
  symbol: string;
  name: string;
  price: number | null;
  change: number | null;
  changePercent: number | null;
}

export interface AshareIndicesResult {
  tiles: AshareIndexTile[];
  asOf: number | null;
  /** A refresh that failed while tiles are still on screen, or a row the
   *  provider declared stale. The tiles stay up either way. */
  stale: boolean;
  loading: boolean;
  error: Error | null;
  refetch: () => void;
}

const INDEX_REFETCH_MS = 30_000;

/**
 * The A-share index strip, from the existing batch snapshot endpoint.
 *
 * Pinned to the CN catalog rather than to the dashboard's current region: an
 * A-share preset's tape says A-share even when the reader has switched the rest
 * of the page to US.
 */
export function useAshareIndices(): AshareIndicesResult {
  const locale = useLocale();
  const symbols = useMemo(() => marketIndexSymbols('cn'), []);
  const query = useQuery({
    queryKey: queryKeys.ashare.indices(symbols),
    queryFn: ({ signal }) => getAshareIndexSnapshot(symbols, { signal }),
    staleTime: 10_000,
    refetchInterval: INDEX_REFETCH_MS,
    refetchIntervalInBackground: false,
  });

  const tiles = useMemo<AshareIndexTile[]>(
    () =>
      symbols.map((symbol, i) => {
        const quote = query.data?.quotes[i];
        return {
          symbol,
          name: marketIndexName(symbol, locale) ?? symbol,
          price: quote?.price ?? null,
          change: quote?.change ?? null,
          changePercent: quote?.changePercent ?? null,
        };
      }),
    [symbols, query.data, locale],
  );

  return {
    tiles,
    asOf: query.data?.asOf ?? null,
    // A failed refetch turns the query `error` but keeps its last `data`; that
    // is precisely the case the stale banner exists for.
    stale: query.data?.stale === true || (query.isError && query.data !== undefined),
    loading: query.isLoading,
    error: query.error,
    refetch: () => { void query.refetch(); },
  };
}

/** Where a quote row states its print time: the row's own, else the measured one. */
function quoteTime(row: QuoteRow | undefined): number | null {
  if (!row) return null;
  if (typeof row.as_of === 'number' && Number.isFinite(row.as_of)) return row.as_of;
  const measured = row.freshness?.actual_latest;
  return typeof measured === 'number' && Number.isFinite(measured) ? measured : null;
}

export interface AshareWatchlistResult {
  rows: WatchlistRow[];
  asOf: number | null;
  /** Every listed symbol is missing its quote, or the provider declared one
   *  stale. The symbols stay listed: an unpriced board is not an empty one. */
  stale: boolean;
  loading: boolean;
  error: Error | null;
  refetch: () => void;
}

/**
 * The watchlist board: membership from the dashboard's watchlist, prices from
 * the shared quote layer.
 *
 * The quote layer is keyed per symbol, so observing the same symbols here
 * shares the dashboard's one batch read — and the market WebSocket's
 * write-through — instead of asking the upstream for them a second time. The
 * observer repeats the watchlist hook's own options so it cannot change the
 * shared entries' freshness policy; it reads their timestamps and nothing else.
 */
export function useAshareWatchlistBoard(): AshareWatchlistResult {
  const { watchlist } = useDashboardContext();
  const symbols = useMemo(
    () => watchlist.rows.map((row) => String(row.symbol).trim().toUpperCase()).filter(Boolean),
    [watchlist.rows],
  );
  const { quotes } = useQuotes(symbols, { staleTime: 30_000, refetchInterval: 60_000 });

  const asOf = useMemo(() => {
    let newest: number | null = null;
    for (const symbol of symbols) {
      const t = quoteTime(quotes[symbol]);
      if (t !== null && (newest === null || t > newest)) newest = t;
    }
    return newest;
  }, [symbols, quotes]);

  const unpriced =
    watchlist.rows.length > 0 && watchlist.rows.every((row) => row.quoteAvailable === false);
  const declaredStale = symbols.some((symbol) => quotes[symbol]?.freshness?.label === 'stale');
  // A settled membership read that did not arrive is an error; a settled
  // membership whose prices are missing is the stale case (the list itself is
  // content the reader can still act on).
  const membershipFailed = !watchlist.loading && !watchlist.loaded;

  return {
    rows: watchlist.rows,
    asOf,
    stale: unpriced || declaredStale,
    loading: watchlist.loading,
    error: membershipFailed ? new Error('watchlist unavailable') : null,
    refetch: () => { void watchlist.fetchWatchlist(); },
  };
}

/** One thread as the desk lists it. */
export interface AshareDeskThread {
  id: string;
  title: string;
  updatedAt: string | null;
}

/** The automations census the desk prints beside the thread list. */
export interface AshareDeskCensus {
  total: number;
  attention: number;
  running: number;
  scheduled: number;
}

export interface AshareAgentDeskResult {
  threads: AshareDeskThread[];
  census: AshareDeskCensus;
  asOf: number | null;
  /** One of the two reads failed while the other still shows content. */
  stale: boolean;
  loading: boolean;
  error: Error | null;
  refetch: () => void;
}

const DESK_THREAD_LIMIT = 6;

/** The agents' desk: what is open, what is running, what needs a decision. */
export function useAshareAgentDesk(): AshareAgentDeskResult {
  const threadsQuery = useQuery({
    queryKey: queryKeys.threads.recent(DESK_THREAD_LIMIT),
    queryFn: () => getRecentThreads(DESK_THREAD_LIMIT, 0) as Promise<ThreadsResponse>,
    staleTime: 30_000,
  });
  const automations = useAutomations();

  const threads = useMemo<AshareDeskThread[]>(
    () =>
      (threadsQuery.data?.threads ?? []).slice(0, DESK_THREAD_LIMIT).map((thread) => ({
        id: thread.thread_id,
        title: thread.title ?? '',
        updatedAt: thread.updated_at ?? null,
      })),
    [threadsQuery.data],
  );

  const census = useMemo<AshareDeskCensus>(() => {
    const counts = automationCensus(automations.automations);
    return {
      total: automations.automations.length,
      attention: counts.attention,
      running: counts.running,
      scheduled: counts.scheduled,
    };
  }, [automations.automations]);

  const hasThreads = threads.length > 0;
  const hasAutomations = census.total > 0;
  const threadsFailed = threadsQuery.isError && !hasThreads;
  const automationsFailed = !!automations.error && !hasAutomations;

  return {
    threads,
    census,
    // The read time is the honest "as of" here: neither endpoint stamps a data
    // time, and the desk's content is whatever the two lists last answered.
    asOf: threadsQuery.dataUpdatedAt > 0 ? threadsQuery.dataUpdatedAt : null,
    stale: (threadsQuery.isError && hasThreads) || (!!automations.error && hasAutomations),
    loading: (threadsQuery.isLoading && !hasThreads) || (automations.loading && !hasAutomations),
    error: threadsFailed && automationsFailed ? (threadsQuery.error ?? automations.error) : null,
    refetch: () => { void threadsQuery.refetch(); },
  };
}

export interface AshareHealthResult {
  health: AshareHealth | null;
  asOf: string | null;
  /** The upstream feeding the data is not `ok`, or a refresh failed after the
   *  last answer landed. */
  stale: boolean;
  loading: boolean;
  error: Error | null;
  refetch: () => void;
}

const HEALTH_REFETCH_MS = 30_000;

/** Upstream health: which provider answers, its breaker state, the last error. */
export function useAshareHealth(): AshareHealthResult {
  const query = useQuery({
    queryKey: queryKeys.ashare.health(),
    queryFn: ({ signal }) => getAshareHealth({ signal }),
    staleTime: 15_000,
    refetchInterval: HEALTH_REFETCH_MS,
    refetchIntervalInBackground: false,
  });
  const health = query.data ?? null;
  const degraded = health !== null && health.upstream !== 'ok';
  return {
    health,
    asOf: health?.asOf ?? null,
    stale: degraded || (query.isError && health !== null),
    loading: query.isLoading,
    error: query.error,
    refetch: () => { void query.refetch(); },
  };
}

/** What every A-share widget view needs to draw its four states, whichever
 *  hook fills it. Kept here so the views can be rendered in a test with plain
 *  props instead of a QueryClient and a dashboard around them. */
export interface AshareViewState {
  loading: boolean;
  error: Error | null;
  stale: boolean;
  /** Print time of the content on screen (Unix ms), null when unknown. */
  asOf: number | null;
  refetch: () => void;
}

// ---------------------------------------------------------------------------
// Batch 2: the `/ashare/*` aggregates (ADR 0019 / #157).
//
// The backend caches each answer for 45s, so the widgets poll at that cadence:
// a faster interval would only re-read the cache, and a slower one would let a
// widget show a figure the server already has fresher.

/** The four states, for a widget whose content is a single aggregate answer. */
export interface AshareAggregateView {
  loading: boolean;
  error: Error | null;
  stale: boolean;
  /** Data time (Unix ms) of the answer on screen. */
  asOf: number | null;
  refetch: () => void;
}

const AGGREGATE_REFETCH_MS = 45_000;
const AGGREGATE_STALE_TIME_MS = 20_000;

export interface AshareBreadthResult extends AshareAggregateView {
  breadth: AshareBreadth | null;
}

/** The whole-market distribution, one read per minute at most. */
export function useAshareBreadth(): AshareBreadthResult {
  const query = useQuery({
    queryKey: queryKeys.ashare.breadth(),
    queryFn: ({ signal }) => getAshareBreadth({ signal }),
    staleTime: AGGREGATE_STALE_TIME_MS,
    refetchInterval: AGGREGATE_REFETCH_MS,
    refetchIntervalInBackground: false,
  });
  const breadth = query.data ?? null;
  return {
    breadth,
    asOf: breadth?.asOf ?? null,
    stale: breadth?.stale === true || (query.isError && breadth !== null),
    loading: query.isLoading,
    error: query.error,
    refetch: () => { void query.refetch(); },
  };
}

export interface AshareMoversResult extends AshareAggregateView {
  rank: AshareRank | null;
}

/** The movers board: one field, one direction, one page. */
export function useAshareMovers(
  field: AshareRankField,
  order: AshareRankOrder = 'desc',
  limit = 20,
): AshareMoversResult {
  const query = useQuery({
    queryKey: queryKeys.ashare.rank(field, order, limit),
    queryFn: ({ signal }) => getAshareRank(field, order, limit, { signal }),
    staleTime: AGGREGATE_STALE_TIME_MS,
    refetchInterval: AGGREGATE_REFETCH_MS,
    refetchIntervalInBackground: false,
  });
  const rank = query.data ?? null;
  return {
    rank,
    asOf: rank?.asOf ?? null,
    stale: rank?.stale === true || (query.isError && rank !== null),
    loading: query.isLoading,
    error: query.error,
    refetch: () => { void query.refetch(); },
  };
}

export interface AshareSectorsResult extends AshareAggregateView {
  sectors: AshareSectors | null;
}

/** Industry or concept heat; switching `kind` reads its own cache entry. */
export function useAshareSectors(kind: AshareSectorKind, limit = 50): AshareSectorsResult {
  const query = useQuery({
    queryKey: queryKeys.ashare.sectors(kind, limit),
    queryFn: ({ signal }) => getAshareSectors(kind, limit, { signal }),
    staleTime: AGGREGATE_STALE_TIME_MS,
    refetchInterval: AGGREGATE_REFETCH_MS,
    refetchIntervalInBackground: false,
  });
  const sectors = query.data ?? null;
  return {
    sectors,
    asOf: sectors?.asOf ?? null,
    stale: sectors?.stale === true || (query.isError && sectors !== null),
    loading: query.isLoading,
    error: query.error,
    refetch: () => { void query.refetch(); },
  };
}

export interface AshareVolumeSurgeResult extends AshareAggregateView {
  surge: AshareVolumeSurge | null;
}

/** The volume-surge board for one look-back window. */
export function useAshareVolumeSurge(days = 5, limit = 20): AshareVolumeSurgeResult {
  const query = useQuery({
    queryKey: queryKeys.ashare.volumeSurge(days, limit),
    queryFn: ({ signal }) => getAshareVolumeSurge(days, limit, { signal }),
    staleTime: AGGREGATE_STALE_TIME_MS,
    refetchInterval: AGGREGATE_REFETCH_MS,
    refetchIntervalInBackground: false,
  });
  const surge = query.data ?? null;
  return {
    surge,
    asOf: surge?.asOf ?? null,
    stale: surge?.stale === true || (query.isError && surge !== null),
    loading: query.isLoading,
    error: query.error,
    refetch: () => { void query.refetch(); },
  };
}

/** The indicator lines the technicals widget draws, and their bars. */
export interface AshareTechnicalsResult extends AshareAggregateView {
  indicators: AshareIndicators | null;
}

const TECHNICALS_PERIODS = 'MA,MACD,RSI';
const TECHNICALS_DAYS = 120;
const TECHNICALS_REFETCH_MS = 60_000;

/** One symbol's daily bars and computed MA / MACD / RSI lines. */
export function useAshareTechnicals(symbol: string): AshareTechnicalsResult {
  const normalized = symbol.trim().toUpperCase();
  const query = useQuery({
    queryKey: queryKeys.ashare.indicators(normalized),
    queryFn: ({ signal }) =>
      getAshareIndicators(normalized, TECHNICALS_PERIODS, TECHNICALS_DAYS, { signal }),
    enabled: normalized.length > 0,
    staleTime: 30_000,
    refetchInterval: TECHNICALS_REFETCH_MS,
    refetchIntervalInBackground: false,
  });
  const indicators = query.data ?? null;
  return {
    indicators,
    asOf: indicators?.asOf ?? null,
    stale: indicators?.stale === true || (query.isError && indicators !== null),
    loading: query.isLoading,
    error: query.error,
    refetch: () => { void query.refetch(); },
  };
}

// ---------------------------------------------------------------------------
// P1-A: the push2ex pools, the unusual tape and the sentiment aggregate
// (ADR 0030 / #173).
//
// The backend caches each of these answers for 30s, so the widgets poll at that
// cadence: faster would only re-read the cache, slower would let the screen lag
// a figure the server already holds.

const ASHARE_LIVE_REFETCH_MS = 30_000;
const ASHARE_LIVE_STALE_TIME_MS = 15_000;

export interface AshareLimitPoolsResult extends AshareAggregateView {
  limitPools: AshareLimitPools | null;
}

/**
 * One pool (up / down / broken) of one day.
 *
 * `date` null is the live read — the server falls back to the last trading day
 * and states that day back as `date`; an explicit date reads local history only
 * and answers 404 when the day was never captured (kept as an error, because
 * "no rows" would claim a quiet day). Each (kind, date) is its own cache entry,
 * so flipping the tabs never shows another pool's rows.
 */
export function useAshareLimitPools(
  kind: AshareLimitPoolKind,
  date: string | null = null,
): AshareLimitPoolsResult {
  const query = useQuery({
    queryKey: queryKeys.ashare.limitPools(kind, date),
    queryFn: ({ signal }) => getAshareLimitPools(kind, date, { signal }),
    staleTime: ASHARE_LIVE_STALE_TIME_MS,
    refetchInterval: ASHARE_LIVE_REFETCH_MS,
    refetchIntervalInBackground: false,
  });
  const limitPools = query.data ?? null;
  return {
    limitPools,
    asOf: limitPools?.asOf ?? null,
    stale: limitPools?.stale === true || (query.isError && limitPools !== null),
    loading: query.isLoading,
    error: query.error,
    refetch: () => { void query.refetch(); },
  };
}

export interface AshareSentimentResult extends AshareAggregateView {
  sentiment: AshareSentiment | null;
}

/** Today's limit-up tape as five figures plus the last 20 days of the same. */
export function useAshareSentiment(): AshareSentimentResult {
  const query = useQuery({
    queryKey: queryKeys.ashare.sentiment(),
    queryFn: ({ signal }) => getAshareSentiment({ signal }),
    staleTime: ASHARE_LIVE_STALE_TIME_MS,
    refetchInterval: ASHARE_LIVE_REFETCH_MS,
    refetchIntervalInBackground: false,
  });
  const sentiment = query.data ?? null;
  return {
    sentiment,
    asOf: sentiment?.asOf ?? null,
    stale: sentiment?.stale === true || (query.isError && sentiment !== null),
    loading: query.isLoading,
    error: query.error,
    refetch: () => { void query.refetch(); },
  };
}

export interface AshareUnusualResult extends AshareAggregateView {
  unusual: AshareUnusual | null;
}

/** The latest unusual prints, one event type at a time (`null` = every type). */
export function useAshareUnusual(
  type: AshareUnusualType | null,
  limit = 50,
): AshareUnusualResult {
  const query = useQuery({
    queryKey: queryKeys.ashare.unusual(type, limit),
    queryFn: ({ signal }) => getAshareUnusual(type, limit, { signal }),
    staleTime: ASHARE_LIVE_STALE_TIME_MS,
    refetchInterval: ASHARE_LIVE_REFETCH_MS,
    refetchIntervalInBackground: false,
  });
  const unusual = query.data ?? null;
  return {
    unusual,
    asOf: unusual?.asOf ?? null,
    stale: unusual?.stale === true || (query.isError && unusual !== null),
    loading: query.isLoading,
    error: query.error,
    refetch: () => { void query.refetch(); },
  };
}

// The server caches a combo-risk answer for 300s, so a faster poll would only
// re-read its cache; a shorter staleTime keeps a manual retry from being
// swallowed by the entry the failed read already has.
const COMBO_RISK_REFETCH_MS = 300_000;
const COMBO_RISK_STALE_TIME_MS = 30_000;

export interface AshareComboRiskResult extends AshareAggregateView {
  comboRisk: AshareComboRisk | null;
}

/**
 * A watchlist read as one book: volatility, drawdown, beta and the cross-
 * holdings correlation matrix over the requested window.
 *
 * `weights` is the reader's split in the order of `symbols`; null asks for
 * equal weights. Nothing is read for an empty list — with no holdings there is
 * no portfolio to describe.
 */
export function useAshareComboRisk(
  symbols: readonly string[],
  weights: number[] | null,
  days: number,
): AshareComboRiskResult {
  const query = useQuery({
    queryKey: queryKeys.ashare.comboRisk(symbols, weights, days),
    queryFn: ({ signal }) => getAshareComboRisk(symbols, { weights, days }, { signal }),
    enabled: symbols.length > 0,
    staleTime: COMBO_RISK_STALE_TIME_MS,
    refetchInterval: COMBO_RISK_REFETCH_MS,
    refetchIntervalInBackground: false,
  });
  const comboRisk = query.data ?? null;
  return {
    comboRisk,
    asOf: comboRisk?.asOf ?? null,
    stale: comboRisk?.stale === true || (query.isError && comboRisk !== null),
    loading: query.isLoading,
    error: query.error,
    refetch: () => { void query.refetch(); },
  };
}

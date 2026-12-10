/**
 * The recent-trades tape, polled while its tab is open.
 *
 * Issue #110 allows either a WS trade channel or the existing `details` REST
 * endpoint on a short poll. This takes the poll: issue #86 owns the tick frame
 * shape and any push semantics, and the two must not grow competing versions of
 * the same protocol. The endpoint is the one the page already has; the poll is
 * one request per second for the single selected symbol.
 */
import { useQuery } from '@tanstack/react-query';
import { useFeatureEnabled } from '@/hooks/useFeatures';
import { queryKeys } from '@/lib/queryKeys';
import { fetchTicks, type MarketTick, type MarketTicksResponse } from '../utils/api';

/** One second, the cadence issue #110 names for the fallback. */
const TAPE_POLL_MS = 1000;
/** The endpoint caps `limit` at 100. */
const TAPE_LIMIT = 100;

export interface MarketTicksResult {
  ticks: MarketTick[];
  asOf: string | null;
  /** `lot` for A-shares, `share` for US/HK. */
  volumeUnit: string;
  loading: boolean;
  error: Error | null;
  /**
   * The backend served a cached tape (`stale: true` / `Warning: 110`), or a
   * poll failed after an earlier answer landed. The old tape stays up and the
   * panel labels it rather than blanking.
   */
  stale: boolean;
  refetch: () => void;
}

export function useMarketTicks(symbol: string, { enabled }: { enabled: boolean }): MarketTicksResult {
  const marketEnabled = useFeatureEnabled('market');
  const query = useQuery<MarketTicksResponse>({
    queryKey: queryKeys.marketView.ticks(symbol),
    queryFn: ({ signal }) => fetchTicks(symbol, TAPE_LIMIT, { signal }),
    enabled: enabled && !!symbol && marketEnabled,
    refetchInterval: TAPE_POLL_MS,
    refetchIntervalInBackground: false,
    staleTime: 0,
    retry: 1,
  });

  return {
    ticks: query.data?.details ?? [],
    asOf: query.data?.as_of ?? null,
    volumeUnit: query.data?.volume_unit ?? 'share',
    loading: query.isLoading,
    error: query.error,
    stale: query.data?.stale === true || (query.isError && query.data != null),
    refetch: () => { void query.refetch(); },
  };
}

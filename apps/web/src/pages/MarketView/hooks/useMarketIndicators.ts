/**
 * The indicator panel's series, from the backend's #104 endpoint.
 *
 * The panel draws exactly what `GET /market-data/indicators/{symbol}` returned
 * — the backend's golden-tested calculations — rather than recomputing on the
 * client. The endpoint resamples daily bars for week/month; it has no intraday
 * period, which is why the panel offers day/week/month and leaves intraday
 * overlays on the chart.
 */
import { useQuery } from '@tanstack/react-query';
import { useFeatureEnabled } from '@/hooks/useFeatures';
import { queryKeys } from '@/lib/queryKeys';
import {
  fetchIndicators,
  type IndicatorPeriod,
  type MarketIndicatorsData,
  type MarketIndicatorsResult as FetchResult,
} from '../utils/api';

/** Warm-up room for MA60 / RSI24; week/month are resampled from these bars. */
const INDICATOR_DAYS = 500;

export interface MarketIndicatorsResult {
  data: MarketIndicatorsData | null;
  /** The endpoint served a stale daily series (`Warning: 110`). */
  stale: boolean;
  loading: boolean;
  error: Error | null;
  refetch: () => void;
}

export function useMarketIndicators(
  symbol: string,
  period: IndicatorPeriod,
  { enabled }: { enabled: boolean },
): MarketIndicatorsResult {
  const marketEnabled = useFeatureEnabled('market');
  const query = useQuery<FetchResult>({
    queryKey: queryKeys.marketView.indicators(symbol, period),
    queryFn: ({ signal }) => fetchIndicators(symbol, { period, days: INDICATOR_DAYS, signal }),
    enabled: enabled && !!symbol && marketEnabled,
    // Daily source: a minute of cache is plenty, and the panel is a reading,
    // not a live feed.
    staleTime: 60_000,
    refetchInterval: 60_000,
    refetchIntervalInBackground: false,
    retry: 1,
  });

  return {
    data: query.data?.data ?? null,
    stale: query.data?.stale ?? false,
    loading: query.isLoading,
    error: query.error,
    refetch: () => { void query.refetch(); },
  };
}

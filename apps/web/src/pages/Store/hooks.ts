/**
 * React Query bindings for the built-in Bot market.
 *
 * The list and installed reads follow the app's usual shape: a query key from
 * the page's own factory, a 30s stale window, and `keepPreviousData` so
 * changing a filter holds the grid on screen instead of flashing a skeleton.
 * The install mutation invalidates the whole market family, which refreshes
 * the "Installed" badges on every card, any open detail and the Installed tab.
 */
import { keepPreviousData, useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { useFeatureEnabled } from '@/hooks/useFeatures';
import {
  getMarketBot,
  getMyMarketInstalls,
  installMarketBot,
  listMarketBots,
  storeKeys,
  type MarketInstallInput,
} from './api';

export function useMarketBots(q: string, category: string | null) {
  // /market/bots is the `marketplace` capability. Off, the page draws its
  // "not enabled" state and this read never starts. Default-on today, so the
  // normal path is unchanged.
  const enabled = useFeatureEnabled('marketplace');
  return useQuery({
    queryKey: storeKeys.bots(q, category),
    queryFn: () => listMarketBots({ q, category }),
    enabled,
    staleTime: 30_000,
    placeholderData: keepPreviousData,
  });
}

/** One template's full detail. Disabled while no card is open, and while the
 *  marketplace capability itself is off (its list is gated the same way). */
export function useMarketBot(slug: string | null) {
  const marketplaceEnabled = useFeatureEnabled('marketplace');
  return useQuery({
    queryKey: storeKeys.bot(slug ?? ''),
    queryFn: () => getMarketBot(slug!),
    enabled: marketplaceEnabled && !!slug,
    staleTime: 30_000,
  });
}

/** The caller's installs. Kept off until the Installed tab is the one showing. */
export function useMyMarketInstalls(enabled: boolean) {
  const marketplaceEnabled = useFeatureEnabled('marketplace');
  return useQuery({
    queryKey: storeKeys.installs(),
    queryFn: () => getMyMarketInstalls(),
    enabled: marketplaceEnabled && enabled,
    staleTime: 30_000,
  });
}

export function useInstallMarketBot() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ slug, input }: { slug: string; input: MarketInstallInput }) =>
      installMarketBot(slug, input),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: storeKeys.all });
    },
  });
}

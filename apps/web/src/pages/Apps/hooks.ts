import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';

import { useFeatureEnabled } from '@/hooks/useFeatures';

import {
  clearComposioKey,
  connectConnectedApp,
  connectedAppsKeys,
  disconnectConnectedAccount,
  getConnectedApps,
  saveComposioKey,
} from './api';

export function useConnectedApps() {
  // /connected-apps answers 503 while the integration is unconfigured, so the
  // feature flag decides whether any surface reads it at all. Sharing the hook
  // means every consumer (Apps, bot grants, the in-chat connect card) is gated
  // by this one check instead of each remembering to be.
  const enabled = useFeatureEnabled('connected_apps');
  return useQuery({
    queryKey: connectedAppsKeys.all,
    queryFn: getConnectedApps,
    enabled,
    staleTime: 30_000,
  });
}

export function useSaveComposioKey() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: saveComposioKey,
    onSuccess: (data) => queryClient.setQueryData(connectedAppsKeys.all, data),
  });
}

export function useClearComposioKey() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: clearComposioKey,
    onSuccess: (data) => queryClient.setQueryData(connectedAppsKeys.all, data),
  });
}

export function useConnectConnectedApp() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ slug, alias }: { slug: string; alias?: string }) =>
      connectConnectedApp(slug, alias),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: connectedAppsKeys.all });
    },
  });
}

export function useDisconnectConnectedAccount() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => disconnectConnectedAccount(id),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: connectedAppsKeys.all });
    },
  });
}

import { useEffect } from 'react';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { getPagePlugins, setPagePlugin, type PagePluginList, type PagePluginState } from './api';
import { PAGE_PLUGINS } from './registry';
import { setEnabledPagePlugins } from './state';

const KEY = ['page-plugins'] as const;

/**
 * The enabled plugin ids for a server read.
 *
 * `GET /api/v1/page-plugins` only returns rows the user has touched, so a
 * plugin with no row has never been switched either way and its built-in
 * `defaultEnabled` is the answer — not "off". A row that IS there with
 * `enabled: false` is an explicit choice and stays off; that distinction is
 * the whole point of the fallback.
 */
export function enabledPagePluginIds(states: readonly PagePluginState[]): Set<string> {
  const rowsById = new Map(states.map((state) => [state.plugin_id, state.enabled]));
  return new Set([
    ...PAGE_PLUGINS
      .filter((plugin) => rowsById.get(plugin.id) ?? plugin.defaultEnabled)
      .map((plugin) => plugin.id),
    // A row for a plugin this build does not ship cannot render a page, but
    // keeping it in the set is what the server-state consumers already saw.
    ...states.filter((state) => state.enabled).map((state) => state.plugin_id),
  ]);
}

export function usePagePlugins() {
  const queryClient = useQueryClient();
  const query = useQuery({ queryKey: KEY, queryFn: getPagePlugins });
  const states = query.data?.plugins ?? [];
  const enabled = enabledPagePluginIds(states);
  // Publish the answer for surfaces that read it without their own query.
  useEffect(() => { setEnabledPagePlugins(enabled); }, [enabled]);
  const toggle = useMutation({
    mutationFn: ({ pluginId, enabled }: { pluginId: string; enabled: boolean }) =>
      setPagePlugin(pluginId, enabled),
    onSuccess: (next) => {
      queryClient.setQueryData<PagePluginList>(KEY, (current) => {
        const plugins = current?.plugins ?? [];
        return {
          plugins: plugins.some((plugin) => plugin.plugin_id === next.plugin_id)
            ? plugins.map((plugin) => (plugin.plugin_id === next.plugin_id ? next : plugin))
            : [...plugins, next],
        };
      });
      // A failed refetch must not roll back the switch we just saved.
      void queryClient.invalidateQueries({ queryKey: KEY, refetchType: 'none' });
    },
  });
  return {
    plugins: PAGE_PLUGINS,
    states,
    enabled,
    isLoading: query.isLoading,
    isError: query.isError,
    refetch: query.refetch,
    toggle: toggle.mutateAsync,
    isToggling: toggle.isPending,
  };
}

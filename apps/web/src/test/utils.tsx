import React, { type ReactElement, type ReactNode } from 'react';
import { render, renderHook, type RenderOptions } from '@testing-library/react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { MemoryRouter } from 'react-router';
import { queryKeys } from '@/lib/queryKeys';
import type { FeatureState } from '@/types/api';

function createTestQueryClient() {
  return new QueryClient({
    defaultOptions: {
      queries: { retry: false, gcTime: 0 },
      mutations: { retry: false },
    },
  });
}

/**
 * Prime a client's feature-flag cache with exactly the flags listed as on.
 * Anything else reads off (the real hook fails closed), and -- because the
 * primed data is fresh -- no /features request is attempted.
 */
function seedFeatures(client: QueryClient, enabled: readonly string[]): QueryClient {
  const features: FeatureState[] = enabled.map((key) => ({
    key,
    label: key,
    description: '',
    tradeoffs: null,
    enabled: true,
    gate: 'none',
    min_tier: null,
    user_override: null,
  }));
  client.setQueryData(queryKeys.features.list(), features);
  return client;
}

function createWrapper(queryClient: QueryClient, route = '/') {
  return function Wrapper({ children }: { children: ReactNode }) {
    return (
      <QueryClientProvider client={queryClient}>
        <MemoryRouter initialEntries={[route]}>
          {children}
        </MemoryRouter>
      </QueryClientProvider>
    );
  };
}

interface RenderWithProvidersOptions extends Omit<RenderOptions, 'wrapper'> {
  route?: string;
  queryClient?: QueryClient;
}

export function renderWithProviders(ui: ReactElement, { route = '/', queryClient, ...options }: RenderWithProvidersOptions = {}) {
  const client = queryClient || createTestQueryClient();
  const Wrapper = createWrapper(client, route);
  return { ...render(ui, { wrapper: Wrapper, ...options }), queryClient: client };
}

export function renderHookWithProviders<TResult>(hook: () => TResult, { route = '/', queryClient, ...options }: RenderWithProvidersOptions = {}) {
  const client = queryClient || createTestQueryClient();
  const wrapper = createWrapper(client, route);
  return { ...renderHook(hook, { wrapper, ...options }), queryClient: client };
}

export { createTestQueryClient, seedFeatures };

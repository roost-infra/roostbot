// @vitest-environment jsdom
import '@/test/domEnv';
import React from 'react';
import { describe, expect, it, vi, beforeEach } from 'vitest';
import { renderHook, waitFor } from '@testing-library/react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';

vi.mock('@/hooks/useFeatures', () => ({ useFeatureEnabled: () => true }));

vi.mock('../../utils/api', () => ({
  fetchTicks: vi.fn(),
}));

import { fetchTicks, type MarketTicksResponse } from '../../utils/api';
import { useMarketTicks } from '../useMarketTicks';

const fetchTicksMock = fetchTicks as unknown as ReturnType<typeof vi.fn>;

const PAYLOAD: MarketTicksResponse = {
  symbol: '600519.SH',
  as_of: '2026-11-29T09:32:05+08:00',
  count: 1,
  volume_unit: 'lot',
  details: [{ time: 1_764_300_000_000, price: 1472.36, volume: 3, side: 'buy' }],
  stale: false,
};

let client: QueryClient;

function wrapper({ children }: { children: React.ReactNode }) {
  return <QueryClientProvider client={client}>{children}</QueryClientProvider>;
}

beforeEach(() => {
  client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  fetchTicksMock.mockReset();
});

describe('useMarketTicks', () => {
  it('marks a cached tape stale while keeping its trades', async () => {
    fetchTicksMock.mockResolvedValue({ ...PAYLOAD, stale: true });
    const { result } = renderHook(
      () => useMarketTicks('600519.SH', { enabled: true }),
      { wrapper },
    );

    await waitFor(() => expect(result.current.ticks).toHaveLength(1));
    expect(result.current.stale).toBe(true);
    expect(result.current.volumeUnit).toBe('lot');
  });

  it('does not mark a fresh answer stale', async () => {
    fetchTicksMock.mockResolvedValue(PAYLOAD);
    const { result } = renderHook(
      () => useMarketTicks('600519.SH', { enabled: true }),
      { wrapper },
    );

    await waitFor(() => expect(result.current.ticks).toHaveLength(1));
    expect(result.current.stale).toBe(false);
  });
});

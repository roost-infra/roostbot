// @vitest-environment jsdom
/**
 * The dashboard's news and market-data calls are capability-gated.
 *
 * /news and /market-data answer 503 until an operator configures a provider.
 * The rule is "off = no request", not "request and show the failure": these
 * tests pin that on the data hook, where both upstreams are read.
 */
import '@/test/domEnv';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import type { Mock } from 'vitest';
import { waitFor } from '@testing-library/react';
import { createTestQueryClient, renderHookWithProviders, seedFeatures } from '../../../../test/utils';
import { useDashboardData } from '../useDashboardData';

// The CN-eligibility probe reads the user record; this file is about gates.
vi.mock('../useCnNewsEligibility', () => ({ useCnNewsEligibility: () => false }));

// Partial mocks: the pure helpers stay real, only the network leaves are stubs.
vi.mock('../../utils/api', async (importOriginal) => {
  const actual = await importOriginal<typeof import('../../utils/api')>();
  return { ...actual, getNews: vi.fn(), getIndex: vi.fn() };
});
vi.mock('@/lib/quotes/snapshotApi', () => ({
  getSnapshotIndexes: vi.fn(),
  getSnapshotStocks: vi.fn(),
}));
vi.mock('@/lib/marketUtils', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/marketUtils')>()),
  fetchMarketStatus: vi.fn(),
}));

import { getNews, getIndex } from '../../utils/api';
import { getSnapshotIndexes } from '@/lib/quotes/snapshotApi';
import { fetchMarketStatus } from '@/lib/marketUtils';

const mockGetNews = getNews as Mock;
const mockGetIndex = getIndex as Mock;
const mockGetSnapshotIndexes = getSnapshotIndexes as Mock;
const mockFetchMarketStatus = fetchMarketStatus as Mock;

function renderDashboard(enabledFlags: string[]) {
  const client = seedFeatures(createTestQueryClient(), enabledFlags);
  return renderHookWithProviders(() => useDashboardData(), { queryClient: client });
}

/** Let every effect/query that could start do so, then check nothing did. */
function settle() {
  return new Promise((resolve) => setTimeout(resolve, 80));
}

describe('dashboard feature gates', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockFetchMarketStatus.mockResolvedValue({ market: 'open' });
    mockGetIndex.mockResolvedValue({ sparklineData: [], asOfDate: undefined });
    mockGetSnapshotIndexes.mockResolvedValue({ snapshots: [] });
    mockGetNews.mockResolvedValue({ results: [], count: 0 });
  });

  it('news off: neither news feed requests /news, and neither reports loading', async () => {
    const { result } = renderDashboard([]);
    await settle();

    expect(mockGetNews).not.toHaveBeenCalled();
    expect(result.current.newsLoading).toBe(false);
    expect(result.current.curatedLoading).toBe(false);
    expect(result.current.newsItems).toEqual([]);
  });

  it('market off: market-status, intraday and snapshot requests are all withheld', async () => {
    const { result } = renderDashboard([]);
    await settle();

    expect(mockFetchMarketStatus).not.toHaveBeenCalled();
    expect(mockGetIndex).not.toHaveBeenCalled();
    expect(mockGetSnapshotIndexes).not.toHaveBeenCalled();
    expect(result.current.marketStatus).toBeNull();
    expect(result.current.indicesLoading).toBe(false);
  });

  it('news on: the feed fetches, while market stays off independently', async () => {
    renderDashboard(['news']);

    await waitFor(() => expect(mockGetNews).toHaveBeenCalled());
    expect(mockFetchMarketStatus).not.toHaveBeenCalled();
    expect(mockGetSnapshotIndexes).not.toHaveBeenCalled();
  });

  it('market on: all three market-data paths fetch as before', async () => {
    renderDashboard(['market']);

    await waitFor(() => {
      expect(mockFetchMarketStatus).toHaveBeenCalled();
      expect(mockGetSnapshotIndexes).toHaveBeenCalled();
      expect(mockGetIndex).toHaveBeenCalled();
    });
    expect(mockGetNews).not.toHaveBeenCalled();
  });
});

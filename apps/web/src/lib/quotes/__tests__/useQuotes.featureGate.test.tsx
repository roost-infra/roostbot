// @vitest-environment jsdom
/**
 * Every quote surface funnels through `useQuotes`, and its only upstream is
 * `/market-data`. The `market` feature gate therefore lives here, so a surface
 * added later cannot forget it — the dashboard's fix should not be undone by
 * the next watchlist.
 */
import { describe, it, expect, vi, beforeEach } from 'vitest';
import type { Mock } from 'vitest';
import { waitFor } from '@testing-library/react';
import { createTestQueryClient, renderHookWithProviders, seedFeatures } from '@/test/utils';
import '@/test/domEnv';

vi.mock('../snapshotApi', () => ({
  getSnapshotStocks: vi.fn(),
  getSnapshotIndexes: vi.fn(),
}));

import { getSnapshotStocks, getSnapshotIndexes } from '../snapshotApi';
import { useQuotes } from '../useQuotes';

const mockGetSnapshotStocks = getSnapshotStocks as Mock;
const mockGetSnapshotIndexes = getSnapshotIndexes as Mock;

function renderQuotes(enabledFlags: string[]) {
  const client = seedFeatures(createTestQueryClient(), enabledFlags);
  return renderHookWithProviders(() => useQuotes(['AAPL', '^GSPC']), { queryClient: client });
}

describe('useQuotes market feature gate', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockGetSnapshotStocks.mockResolvedValue({ snapshots: [{ symbol: 'AAPL', price: 100 }] });
    mockGetSnapshotIndexes.mockResolvedValue({ snapshots: [{ symbol: 'GSPC', price: 5000 }] });
  });

  it('market off: no snapshot request is made and nothing is priced', async () => {
    const { result } = renderQuotes([]);
    await new Promise((resolve) => setTimeout(resolve, 80));

    expect(mockGetSnapshotStocks).not.toHaveBeenCalled();
    expect(mockGetSnapshotIndexes).not.toHaveBeenCalled();
    expect(result.current.quotes).toEqual({});
    expect(result.current.isLoading).toBe(false);
  });

  it('market on: the batched snapshots are requested as before', async () => {
    const { result } = renderQuotes(['market']);

    await waitFor(() => expect(mockGetSnapshotStocks).toHaveBeenCalled());
    await waitFor(() => expect(result.current.quotes.AAPL?.price).toBe(100));
  });
});

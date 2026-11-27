// @vitest-environment jsdom
/**
 * `GET /api/v1/market/bots` is the `marketplace` capability. It is ON by
 * default today, so the normal path must keep requesting; with the flag off the
 * page's reads stay idle instead of hitting an upstream that answers 503.
 */
import '@/test/domEnv';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import type { Mock } from 'vitest';
import { waitFor } from '@testing-library/react';
import { createTestQueryClient, renderHookWithProviders, seedFeatures } from '@/test/utils';

vi.mock('../api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../api')>()),
  listMarketBots: vi.fn(),
}));

import { listMarketBots } from '../api';
import { useMarketBots } from '../hooks';

const mockListMarketBots = listMarketBots as Mock;

function renderBots(enabledFlags: string[]) {
  const client = seedFeatures(createTestQueryClient(), enabledFlags);
  return renderHookWithProviders(() => useMarketBots('', null), { queryClient: client });
}

describe('useMarketBots feature gate', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockListMarketBots.mockResolvedValue({ bots: [], categories: [] });
  });

  it('marketplace off: the bot market is not read', async () => {
    const { result } = renderBots([]);
    await new Promise((resolve) => setTimeout(resolve, 30));

    expect(mockListMarketBots).not.toHaveBeenCalled();
    expect(result.current.isError).toBe(false);
  });

  it('marketplace on (the current default): the list is requested as before', async () => {
    renderBots(['marketplace']);

    await waitFor(() => expect(mockListMarketBots).toHaveBeenCalledTimes(1));
  });
});

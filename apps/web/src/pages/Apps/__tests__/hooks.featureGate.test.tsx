// @vitest-environment jsdom
/**
 * `GET /api/v1/connected-apps` answers 503 until the integration is
 * configured. The shared query hook is the one gate every consumer passes
 * through, so it must not start while the flag is off.
 */
import '@/test/domEnv';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import type { Mock } from 'vitest';
import { waitFor } from '@testing-library/react';
import { createTestQueryClient, renderHookWithProviders, seedFeatures } from '@/test/utils';

vi.mock('../api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../api')>()),
  getConnectedApps: vi.fn(),
}));

import { getConnectedApps } from '../api';
import { useConnectedApps } from '../hooks';

const mockGetConnectedApps = getConnectedApps as Mock;

function renderConnectedApps(enabledFlags: string[]) {
  const client = seedFeatures(createTestQueryClient(), enabledFlags);
  return renderHookWithProviders(() => useConnectedApps(), { queryClient: client });
}

describe('useConnectedApps feature gate', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockGetConnectedApps.mockResolvedValue({ configured: false, using_deployment_key: false, apps: [] });
  });

  it('connected_apps off: no request is made and no error is surfaced', async () => {
    const { result } = renderConnectedApps([]);
    await new Promise((resolve) => setTimeout(resolve, 30));

    expect(mockGetConnectedApps).not.toHaveBeenCalled();
    expect(result.current.isError).toBe(false);
    expect(result.current.data).toBeUndefined();
  });

  it('connected_apps on: the read happens as before', async () => {
    renderConnectedApps(['connected_apps']);

    await waitFor(() => expect(mockGetConnectedApps).toHaveBeenCalledTimes(1));
  });
});

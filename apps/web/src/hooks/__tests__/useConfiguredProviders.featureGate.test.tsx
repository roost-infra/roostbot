// @vitest-environment jsdom
/**
 * The three subscription status reads (`/oauth/{claude,codex,grok}/status`)
 * answer 503 until OAuth is configured. With `oauth` off none of them may be
 * requested — neither by the provider list nor by a single-status reader.
 */
import '@/test/domEnv';
import { describe, it, expect, vi, beforeEach } from 'vitest';
import type { Mock } from 'vitest';
import { waitFor } from '@testing-library/react';
import { createTestQueryClient, renderHookWithProviders, seedFeatures } from '@/test/utils';

vi.mock('@/hooks/useApiKeys', () => ({
  useApiKeys: () => ({ apiKeys: null, isLoading: false }),
}));
vi.mock('@/api/oauth', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/api/oauth')>()),
  getOAuthStatus: vi.fn(),
}));

import { getOAuthStatus } from '@/api/oauth';
import { useConfiguredProviders, useOAuthStatus } from '../useConfiguredProviders';

const mockGetOAuthStatus = getOAuthStatus as Mock;

function clientWith(enabledFlags: string[]) {
  return seedFeatures(createTestQueryClient(), enabledFlags);
}

describe('oauth status feature gate', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockGetOAuthStatus.mockResolvedValue({
      connected: false,
      state: 'disconnected',
      account_id: null,
      email: null,
      plan_type: null,
      expires_at: null,
      needs_reauth_at: null,
      last_error_code: null,
    });
  });

  it('oauth off: the provider list requests none of the three statuses', async () => {
    const { result } = renderHookWithProviders(() => useConfiguredProviders(), {
      queryClient: clientWith([]),
    });
    await new Promise((resolve) => setTimeout(resolve, 30));

    expect(mockGetOAuthStatus).not.toHaveBeenCalled();
    expect(result.current.providers).toEqual([]);
    expect(result.current.statusLoading).toBe(false);
  });

  it('oauth off: a single-status reader stays idle too', async () => {
    renderHookWithProviders(() => useOAuthStatus('claude-oauth'), {
      queryClient: clientWith([]),
    });
    await new Promise((resolve) => setTimeout(resolve, 30));

    expect(mockGetOAuthStatus).not.toHaveBeenCalled();
  });

  it('oauth on: all three statuses are read (the keycloak list path)', async () => {
    renderHookWithProviders(() => useConfiguredProviders(), {
      queryClient: clientWith(['oauth']),
    });

    await waitFor(() => expect(mockGetOAuthStatus).toHaveBeenCalledTimes(3));
  });
});

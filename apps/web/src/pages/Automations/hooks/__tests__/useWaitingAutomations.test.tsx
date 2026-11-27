// @vitest-environment jsdom
/**
 * `["automations","waiting",threadId]` used to fail with React Query's
 * "Query data cannot be undefined" when the run feed answered without the
 * `executions` array (a backend that does not implement the feed, or a null
 * list). Nothing waiting is a valid answer; the hook must normalize it to `[]`
 * so every open chat does not log an error on its mount.
 */
import '@/test/domEnv';
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import type { Mock } from 'vitest';
import { waitFor } from '@testing-library/react';
import { createTestQueryClient, renderHookWithProviders } from '@/test/utils';

vi.mock('../../utils/api', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../../utils/api')>()),
  listRecentRuns: vi.fn(),
}));

import { listRecentRuns } from '../../utils/api';
import { useWaitingAutomations } from '../useWaitingAutomations';

const mockListRecentRuns = listRecentRuns as Mock;
const THREAD_ID = '01a21dba-3a2c-73c2-affa-e136f329e36e';

describe('useWaitingAutomations empty payload', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('an answer without `executions` is read as nothing waiting, without a Query error', async () => {
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    mockListRecentRuns.mockResolvedValue({ data: {} });

    const { result } = renderHookWithProviders(
      () => useWaitingAutomations(THREAD_ID),
      { queryClient: createTestQueryClient() },
    );

    await waitFor(() => expect(mockListRecentRuns).toHaveBeenCalledTimes(1));
    await waitFor(() => expect(result.current).toEqual([]));
    expect(errorSpy).not.toHaveBeenCalled();
  });

  it('a null list is read the same way', async () => {
    const errorSpy = vi.spyOn(console, 'error').mockImplementation(() => {});
    mockListRecentRuns.mockResolvedValue({ data: { executions: null, has_more: false } });

    const { result } = renderHookWithProviders(
      () => useWaitingAutomations(THREAD_ID),
      { queryClient: createTestQueryClient() },
    );

    await waitFor(() => expect(result.current).toEqual([]));
    expect(errorSpy).not.toHaveBeenCalled();
  });

  it('the real runs still come through', async () => {
    mockListRecentRuns.mockResolvedValue({
      data: { executions: [{ id: 'run-1' }], has_more: false },
    });

    const { result } = renderHookWithProviders(
      () => useWaitingAutomations(THREAD_ID),
      { queryClient: createTestQueryClient() },
    );

    await waitFor(() => expect(result.current).toEqual([{ id: 'run-1' }]));
  });
});

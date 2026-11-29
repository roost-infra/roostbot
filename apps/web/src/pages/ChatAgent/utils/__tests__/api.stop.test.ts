/**
 * Tests for the hard-stop API surface: cancelWorkflow() and the AbortError
 * handling threaded through streamFetch via sendChatMessageStream.
 *
 * - cancelWorkflow POSTs to /threads/{id}/cancel.
 * - An AbortController.abort() during the stream is treated as an intentional
 *   stop: streamFetch returns { aborted: true } instead of throwing, so callers
 *   never show an error toast or run double cleanup.
 * - The retired softInterruptWorkflow export is gone.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import type { Mock } from 'vitest';

vi.mock('@/api/client', () => {
  const mockPost = vi.fn().mockResolvedValue({ data: {} });
  return {
    api: {
      get: vi.fn().mockResolvedValue({ data: {} }),
      post: mockPost,
      put: vi.fn().mockResolvedValue({ data: {} }),
      delete: vi.fn().mockResolvedValue({ data: {} }),
      patch: vi.fn().mockResolvedValue({ data: {} }),
      defaults: { baseURL: 'http://localhost:8000' },
    },
  };
});

vi.mock('@/lib/supabase', () => ({ supabase: null }));

import { api } from '@/api/client';
import * as apiModule from '../api';
import { cancelWorkflow, sendChatMessageStream, parseThreadIdFromContentLocation } from '../api';

const mockPost = api.post as Mock;

/** The page `latestTurnId` reads: one item, naming the thread's newest turn. */
function historyPage(turnId: string | null) {
  return {
    ok: true,
    status: 200,
    headers: new Headers(),
    json: async () => ({ items: turnId ? [{ turn_id: turnId }] : [] }),
  };
}

describe('cancelWorkflow', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  afterEach(() => {
    vi.unstubAllGlobals();
  });

  it('throws when threadId is falsy', async () => {
    await expect(cancelWorkflow('')).rejects.toThrow('Thread ID is required');
  });

  it("POSTs the interrupt for the thread's newest turn and reports the stop", async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(historyPage('turn-1')));
    mockPost.mockResolvedValue({ data: { state: 'cancelling', run_id: 'run-9' } });

    const result = await cancelWorkflow('t-1');

    // Bounded by a 5s timeout so a network-level hang can't block the stop retries.
    expect(mockPost).toHaveBeenCalledWith(
      '/api/v1/threads/t-1/turns/turn-1/interrupt',
      undefined,
      { timeout: 5000 },
    );
    expect(result).toMatchObject({
      cancelled: true,
      thread_id: 't-1',
      message: 'cancelling run-9',
      returned_steers: [],
    });
  });

  it('stops the turn that owns the run a caller names, and says so when another run was stopped', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(historyPage('turn-1')));
    // The server names the run the turn's interrupt actually stopped; a caller
    // that meant a different one must not read that as its own stop.
    mockPost.mockResolvedValue({ data: { state: 'cancelling', run_id: 'run-8' } });

    const result = await cancelWorkflow('t-1', 'run-9');

    expect(mockPost).toHaveBeenCalledWith(
      '/api/v1/threads/t-1/turns/turn-1/interrupt',
      undefined,
      { timeout: 5000 },
    );
    expect(result).toMatchObject({ cancelled: true, message: 'cancelling run-8 (asked to stop run-9)' });
  });

  it('stops nothing, and asks for nothing, on a thread that never ran', async () => {
    vi.stubGlobal('fetch', vi.fn().mockResolvedValue(historyPage(null)));

    const result = await cancelWorkflow('t-1');

    expect(mockPost).not.toHaveBeenCalled();
    expect(result).toMatchObject({ cancelled: false, state: 'no_active_run', thread_id: 't-1' });
  });
});

describe('softInterruptWorkflow removal', () => {
  it('is no longer exported', () => {
    expect(
      (apiModule as Record<string, unknown>).softInterruptWorkflow,
    ).toBeUndefined();
  });
});

describe('sendChatMessageStream — AbortError handling', () => {
  let originalFetch: typeof global.fetch;

  beforeEach(() => {
    originalFetch = global.fetch;
  });

  afterEach(() => {
    global.fetch = originalFetch;
  });

  // A send is two requests on our backend: the POST is accepted with the run's
  // location, then the stream is read from GET …/events. `read` is the stream.
  function acceptedThen(read: () => Promise<never>) {
    return vi.fn()
      .mockResolvedValueOnce({
        ok: true,
        status: 202,
        headers: new Headers({ 'Content-Location': '/api/v1/runs/run-9' }),
      })
      .mockResolvedValueOnce({
        ok: true,
        status: 200,
        headers: new Headers(),
        body: { getReader: () => ({ read }) },
      });
  }

  it('returns { aborted: true } when the reader is aborted (no throw)', async () => {
    const abortErr = new DOMException('aborted', 'AbortError');
    global.fetch = acceptedThen(vi.fn().mockRejectedValue(abortErr)) as unknown as typeof fetch;

    const controller = new AbortController();
    const result = await sendChatMessageStream(
      'hi', 'ws-1', 't-1', { onEvent: () => {}, signal: controller.signal },
    );

    expect(result).toMatchObject({ aborted: true, disconnected: false });
  });

  it('returns { aborted: true } when fetch itself rejects with AbortError', async () => {
    const abortErr = new DOMException('aborted', 'AbortError');
    global.fetch = vi.fn().mockRejectedValue(abortErr) as unknown as typeof fetch;

    const controller = new AbortController();
    const result = await sendChatMessageStream(
      'hi', 'ws-1', 't-1', { onEvent: () => {}, signal: controller.signal },
    );

    expect(result).toMatchObject({ aborted: true });
  });

  it('still rethrows non-abort stream errors', async () => {
    const boom = new Error('kaboom');
    global.fetch = acceptedThen(vi.fn().mockRejectedValue(boom)) as unknown as typeof fetch;

    await expect(
      sendChatMessageStream('hi', 'ws-1', 't-1', { onEvent: () => {} }),
    ).rejects.toThrow('kaboom');
  });
});

describe('parseThreadIdFromContentLocation', () => {
  it('extracts the thread id from a Content-Location stream URL', () => {
    expect(
      parseThreadIdFromContentLocation(
        '/api/v1/threads/abc-123/messages/stream?run_id=run-9',
      ),
    ).toBe('abc-123');
  });

  it('decodes percent-encoded ids and ignores the query string', () => {
    expect(
      parseThreadIdFromContentLocation(
        '/api/v1/threads/t%2F1/messages/stream?run_id=r',
      ),
    ).toBe('t/1');
  });

  it('returns null for missing / malformed values', () => {
    expect(parseThreadIdFromContentLocation(null)).toBeNull();
    expect(parseThreadIdFromContentLocation(undefined)).toBeNull();
    expect(parseThreadIdFromContentLocation('')).toBeNull();
    expect(parseThreadIdFromContentLocation('/api/v1/threads/messages')).toBeNull();
  });

  it('returns null (does not throw) on malformed percent-encoding', () => {
    expect(
      parseThreadIdFromContentLocation(
        '/api/v1/threads/%ZZ/messages/stream?run_id=r',
      ),
    ).toBeNull();
  });
});

/**
 * A plain send the inbox takes has no run of its own: the 202 carries a
 * `disposition` instead of a run id, and the reply belongs to a run this view
 * is not reading yet. The send claims the stream slot before its POST, so the
 * queued branch must hand that claim back before asking whether another reader
 * is live — otherwise the flag is true for the send's own claim, the watcher
 * never arms, and the eventual answer has no reader.
 *
 * Real hook internals; only the api module (the transport) is mocked.
 */
import { describe, it, expect, vi, beforeEach } from 'vitest';
import type { Mock } from 'vitest';
import { act, waitFor } from '@testing-library/react';
import { renderHookWithProviders } from '@/test/utils';
import { settleMountEffect, threadStatus } from './chatHookHarness';

vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: (k: string) => k }),
}));

vi.mock('@/lib/supabase', () => ({ supabase: null }));

vi.mock('../utils/threadStorage', () => ({
  getStoredThreadId: vi.fn().mockReturnValue(null),
  setStoredThreadId: vi.fn(),
  removeStoredThreadId: vi.fn(),
}));

vi.mock('../../utils/api', async () => (await import('./chatHookHarness')).apiMockModule());

import {
  getWorkflowStatus,
  reconnectToWorkflowStream,
  replayThreadHistory,
  sendChatMessageStream,
  watchThread,
} from '../../utils/api';
import { useChatMessages } from '../useChatMessages';

const mockStatus = getWorkflowStatus as Mock;
const mockReconnect = reconnectToWorkflowStream as Mock;
const mockReplay = replayThreadHistory as Mock;
const mockSendStream = sendChatMessageStream as Mock;
const mockWatch = watchThread as Mock;

const flush = () => new Promise((r) => setTimeout(r, 0));

async function mount(threadId = 'th-1') {
  mockStatus.mockResolvedValue(threadStatus());
  const hook = renderHookWithProviders(() => useChatMessages('ws', threadId));
  await settleMountEffect();
  await waitFor(() => expect(hook.result.current.isLoadingHistory).toBe(false));
  return hook;
}

/** The queued 202: no Content-Location, only the inbox disposition. */
const queuedResult = (disposition: 'steered' | 'queued' | 'interrupted') =>
  ({ disconnected: false, aborted: false, contentLocation: null, queued: disposition });

describe('useChatMessages: a send the inbox took follows the run that consumes it', () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it.each(['steered', 'queued', 'interrupted'] as const)(
    'hands back the stream claim and watches for the consuming run (%s)',
    async (disposition) => {
      const hook = await mount();
      mockSendStream.mockResolvedValue(queuedResult(disposition));
      const watchAbort = new AbortController();
      mockWatch.mockImplementation(() => ({ abort: watchAbort }));

      await act(async () => {
        await hook.result.current.handleSendMessage('go on');
      });

      // The send's own claim must not count as "a reader is live": the watcher
      // has to arm, or the reply of the run that consumes the message is lost.
      await waitFor(() => expect(mockWatch).toHaveBeenCalledTimes(1));
      expect(mockWatch.mock.calls[0][0]).toBe('th-1');
      const onStarted = mockWatch.mock.calls[0][1] as (p: { run_id?: string }) => Promise<void>;

      // The run is (or becomes) live: /watch names it, the status confirms it,
      // and the view attaches to it — settling the loading state the send left.
      mockStatus.mockResolvedValue({
        can_reconnect: true,
        status: 'running',
        run_id: 'run-live',
        active_tasks: [],
      });
      mockReconnect.mockResolvedValue({ disconnected: false, aborted: false });

      await act(async () => {
        await onStarted({ run_id: 'run-live' });
        await flush();
      });

      expect(watchAbort.signal.aborted).toBe(true);
      expect(mockReconnect).toHaveBeenCalledWith(
        'th-1',
        'run-live',
        null,
        expect.any(Function),
        expect.anything(),
      );
      await waitFor(() => expect(hook.result.current.isLoading).toBe(false));
    },
  );

  it('leaves the claim of a reader that took the slot during the POST alone', async () => {
    let tid = 'th-1';
    mockStatus.mockResolvedValue(threadStatus());
    const hook = renderHookWithProviders(() => useChatMessages('ws', tid));
    await settleMountEffect();
    await waitFor(() => expect(hook.result.current.isLoadingHistory).toBe(false));

    let resolveSend: ((value: unknown) => void) | undefined;
    mockSendStream.mockImplementation(() => new Promise((res) => { resolveSend = res; }));

    let sending: Promise<void> = Promise.resolve();
    await act(async () => {
      sending = hook.result.current.handleSendMessage('go on');
      await flush();
    });
    expect(mockSendStream).toHaveBeenCalledTimes(1);

    // Navigate to another thread while the POST is in flight: the landing
    // thread's load supersedes this send and its reader takes the slot.
    mockStatus.mockResolvedValue({
      can_reconnect: true,
      status: 'running',
      run_id: 'run-other',
      active_tasks: [],
    });
    // A reader that stays live, so the slot is visibly owned by someone else.
    mockReconnect.mockImplementation(() => new Promise(() => {}));
    tid = 'th-2';
    await act(async () => {
      hook.rerender();
      await flush();
    });
    await waitFor(() => expect(mockReconnect).toHaveBeenCalled());
    expect(mockWatch).not.toHaveBeenCalled();

    // The POST answers only now. Releasing here would clear the new reader's
    // ownership (and start a second one on the send's old thread).
    await act(async () => {
      resolveSend?.(queuedResult('steered'));
      await sending;
      await flush();
    });

    expect(mockWatch).not.toHaveBeenCalled();
    await waitFor(() => expect(hook.result.current.isLoading).toBe(true));
  });

  it('settles a send whose run finished before the status could be confirmed', async () => {
    const hook = await mount();
    mockSendStream.mockResolvedValue(queuedResult('steered'));
    const watchAbort = new AbortController();
    mockWatch.mockImplementation(() => ({ abort: watchAbort }));
    await act(async () => {
      await hook.result.current.handleSendMessage('go on');
    });
    await waitFor(() => expect(mockWatch).toHaveBeenCalledTimes(1));
    const onStarted = mockWatch.mock.calls[0][1] as (p: { run_id?: string }) => Promise<void>;
    const replaysBefore = mockReplay.mock.calls.length;

    // /watch announced the run, but by the time the view reads /status the
    // run is over: nothing reconnectable, and no second wake is coming.
    mockStatus.mockResolvedValue({
      can_reconnect: false,
      status: 'completed',
      run_id: null,
      active_tasks: [],
    });
    await act(async () => {
      await onStarted({ run_id: 'run-done' });
      await flush();
    });

    // The follow stops (no stale watch), does not attach, settles the loading
    // state the queued branch left, and reloads the transcript that holds the
    // run's reply in place of the optimistic bubbles.
    await waitFor(() => expect(watchAbort.signal.aborted).toBe(true));
    expect(mockReconnect).not.toHaveBeenCalled();
    await waitFor(() => expect(hook.result.current.isLoading).toBe(false));
    await waitFor(() => expect(mockReplay.mock.calls.length).toBeGreaterThan(replaysBefore));
  });

  it('retries a failed status read instead of waiting for another wake', async () => {
    const hook = await mount();
    mockSendStream.mockResolvedValue(queuedResult('steered'));
    const watchAbort = new AbortController();
    mockWatch.mockImplementation(() => ({ abort: watchAbort }));
    await act(async () => {
      await hook.result.current.handleSendMessage('go on');
    });
    await waitFor(() => expect(mockWatch).toHaveBeenCalledTimes(1));
    const onStarted = mockWatch.mock.calls[0][1] as (p: { run_id?: string }) => Promise<void>;

    // The wake named a live run; the first status read fails transiently.
    // `/watch` will not announce that run again, so the follow itself must
    // retry rather than leave the reply unshown.
    mockStatus
      .mockRejectedValueOnce(new Error('network'))
      .mockResolvedValue({
        can_reconnect: true,
        status: 'running',
        run_id: 'run-live',
        active_tasks: [],
      });
    mockReconnect.mockResolvedValue({ disconnected: false, aborted: false });

    await act(async () => {
      await onStarted({ run_id: 'run-live' });
      await flush();
    });

    await waitFor(() => expect(mockReconnect).toHaveBeenCalledTimes(1), { timeout: 5000 });
    expect(mockReconnect.mock.calls[0][0]).toBe('th-1');
    expect(mockReconnect.mock.calls[0][1]).toBe('run-live');
    await waitFor(() => expect(hook.result.current.isLoading).toBe(false));
  });
});

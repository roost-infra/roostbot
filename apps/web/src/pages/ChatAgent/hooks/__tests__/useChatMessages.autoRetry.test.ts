/**
 * A turn the server ends with a `retry` frame instead of an `error`.
 *
 * ADR 0023: the frame is recovery advice for a failed attempt — `POST /retry`
 * for a run the server started, the same send again for one it never did. The
 * client resends on its own a bounded number of times and leaves a failed
 * reply with Retry on it when it stops. It arrives after `turn_started`, so it
 * is advice for the whole run, not only for a reader that broke early.
 *
 * The transport is stubbed at the api boundary and driven with the frontend
 * events the projector emits; the wire form and its retry mapping live in
 * `lib/roostbot/__tests__/projectFrame.test.ts`.
 */
import { describe, it, expect, vi, beforeEach, afterEach } from 'vitest';
import type { Mock } from 'vitest';
import { act, waitFor } from '@testing-library/react';
import { renderHookWithProviders } from '@/test/utils';
import { settleMountEffect } from './chatHookHarness';
import type { AssistantMessage, ChatMessage, UserMessage } from '@/types/chat';

vi.mock('react-i18next', () => ({
  useTranslation: () => ({ t: (k: string) => k }),
}));

vi.mock('@/lib/supabase', () => ({ supabase: null }));

vi.mock('@/lib/authToken', async (importOriginal) => ({
  ...(await importOriginal<typeof import('@/lib/authToken')>()),
  getAuthHeaders: async () => ({}),
}));

vi.mock('../utils/threadStorage', () => ({
  getStoredThreadId: vi.fn().mockReturnValue(null),
  setStoredThreadId: vi.fn(),
  removeStoredThreadId: vi.fn(),
}));

// The transport is stubbed at the api boundary: the frames below are the
// frontend events the projector emits (the wire form and its retry mapping are
// pinned in lib/roostbot/__tests__/projectFrame.test.ts). What this suite owns
// is the hook's recovery: what it sends again, when, and what it shows.
const h = vi.hoisted(() => {
  interface Call {
    path: 'messages' | 'retry';
    body: Record<string, unknown>;
    requestKey: string | null;
    subagentsAllowed?: boolean;
    additionalContext: Record<string, unknown>[] | null;
  }
  const calls: Call[] = [];
  /** One SSE block (or several) → the events its lines describe. */
  const parse = (text: string): Record<string, unknown>[] => {
    const events: Record<string, unknown>[] = [];
    let name = '';
    for (const raw of text.split('\n')) {
      const line = raw.trimEnd();
      if (line.startsWith(':')) continue;
      if (line.startsWith('event: ')) name = line.slice(7).trim();
      else if (line.startsWith('data: ')) {
        try {
          events.push({ ...(JSON.parse(line.slice(6)) as Record<string, unknown>), event: name });
        } catch {
          // A malformed fixture line names no event to deliver.
        }
        name = '';
      } else if (line === '') name = '';
    }
    return events;
  };
  interface Outcome { runId?: string; frames?: string[]; drop?: boolean; conflict?: Record<string, unknown> }
  const run = (
    outcome: Outcome,
    onEvent: (event: Record<string, unknown>) => void,
    onRunIdResolved: ((runId: string, threadId: string | null) => void) | null | undefined,
    threadId: string | null,
  ) => {
    if (outcome.conflict) {
      throw Object.assign(new Error(String(outcome.conflict.message ?? 'refused')), {
        status: 409,
        errorInfo: outcome.conflict,
      });
    }
    if (outcome.runId) onRunIdResolved?.(outcome.runId, threadId);
    for (const text of outcome.frames ?? []) for (const event of parse(text)) onEvent(event);
    return { disconnected: !!outcome.drop, aborted: false, contentLocation: null };
  };
  return {
    calls,
    run,
    onSend: null as null | ((n: number) => Outcome),
    onRetry: null as null | ((n: number) => Outcome),
  };
});

vi.mock('../../utils/api', async () => {
  const { apiMockModule } = await import('./chatHookHarness');
  return apiMockModule({
    sendChatMessageStream: async (
      message: string,
      _workspaceId: string,
      threadId: string | null,
      options: Record<string, unknown> = {},
    ) => {
      h.calls.push({
        path: 'messages',
        body: {
          message,
          ...(Array.isArray(options.additionalContext) && options.additionalContext.length > 0
            ? { additional_context: options.additionalContext }
            : {}),
        },
        requestKey: (options.requestKey as string | null) ?? null,
        ...((options.threadSettings as { subagentsAllowed?: boolean } | undefined)?.subagentsAllowed !== undefined
          ? { subagentsAllowed: (options.threadSettings as { subagentsAllowed: boolean }).subagentsAllowed }
          : {}),
        additionalContext: (options.additionalContext as Record<string, unknown>[] | null) ?? null,
      });
      if (!h.onSend) throw new Error('the test set no send outcome');
      return h.run(
        h.onSend(h.calls.filter((call) => call.path === 'messages').length),
        options.onEvent as (event: Record<string, unknown>) => void,
        options.onRunIdResolved as ((runId: string, threadId: string | null) => void) | null,
        threadId,
      );
    },
    sendRetryStream: async (
      _workspaceId: string,
      threadId: string,
      onEvent: (event: Record<string, unknown>) => void,
      _llmModel: unknown,
      _reasoningEffort: unknown,
      _fastMode: unknown,
      onRunIdResolved: ((runId: string, threadId: string | null) => void) | null,
      _signal: unknown,
      _requestKey: unknown,
      runId: string | null,
      additionalContext: Record<string, unknown>[] | null,
    ) => {
      h.calls.push({
        path: 'retry',
        // ADR 0023: the route takes `run_id`; attachments/context are not sent.
        body: runId ? { run_id: runId } : {},
        requestKey: null,
        additionalContext,
      });
      if (!h.onRetry) throw new Error('the test set no retry outcome');
      return h.run(
        h.onRetry(h.calls.filter((call) => call.path === 'retry').length),
        onEvent,
        onRunIdResolved,
        threadId,
      );
    },
  });
});

import { getWorkflowStatus, reconnectToWorkflowStream, replayThreadHistory } from '../../utils/api';
import { useChatMessages } from '../useChatMessages';

const mockStatus = getWorkflowStatus as Mock;
const mockReplay = replayThreadHistory as Mock;
const mockReconnect = reconnectToWorkflowStream as Mock;

const WS = 'ws-x';
const TID = 'th-x';

// error_handling.py yields these as f-strings over json.dumps, so the default
// ", " and ": " separators are part of the wire, and `retry` has no `id:` line.
const STARTING = `id: 0\nevent: workspace_status\ndata: {"status": "starting", "workspace_id": "${WS}"}\n\n`;
const retryFrame = (retryCount: number, recovery: 'retry' | 'resend' = 'retry') =>
  `event: retry\ndata: {"message": "Temporary error occurred, you can retry or resume the turn", "thread_id": "${TID}", "auto_retry": true, "error_type": "timeout_error", "error_class": "RuntimeError", "retry_count": ${retryCount}, "max_retries": 3, "recovery": "${recovery}"}\n\n`;
const failureFrame = (recovery: 'retry' | 'resend') =>
  `event: error\ndata: {"thread_id": "${TID}", "error": "Workspace ${WS} not found", "type": "workflow_error", "error_type": "workspace_not_found", "error_class": "ValueError", "recovery": "${recovery}"}\n\n`;
const metadataFrame = (runId: string, turn?: number) =>
  `id: 1\nevent: metadata\ndata: {"thread_id": "${TID}", "run_id": "${runId}"${turn === undefined ? '' : `, "turn_index": ${turn}`}}\n\n`;
const ANSWER = `id: 2\nevent: message_chunk\ndata: {"agent": "main", "role": "assistant", "content": "Recovered answer", "content_type": "text"}\n\n`;
const RUN_END = `id: 3\nevent: run_end\ndata: {"outcome": "completed", "next_summary": null}\n\n`;

/** A 200 SSE response. `drop` ends the body the way the server's re-raise
 * does: the read rejects with a TypeError instead of finishing. */
/** A fake stream: the frames a transport would deliver, and whether the link
 * drops after them (a `reader.read()` TypeError, as the server's re-raise). */
function sse(runId: string, frames: string[], { drop }: { drop: boolean }) {
  return { runId, frames, drop };
}

/** A 409 the send's route would answer: `{status, errorInfo}` as the transport
 * throws it, carrying the code the recovery branches on. */
function conflict(detail: Record<string, unknown>) {
  return { conflict: detail };
}

const retryPosts = () => h.calls.filter((call) => call.path === 'retry');
const sendPosts = () => h.calls.filter((call) => call.path === 'messages');

const QUESTION = 'what moved NVDA today?';
const CONTEXT = [{ type: 'image', data: 'data:image/png;base64,iVBORw0KGgo=', description: 'chart.png' }];
const users = (messages: readonly ChatMessage[]) => messages.filter((m) => m.role === 'user');

const assistants = (messages: readonly ChatMessage[]): AssistantMessage[] =>
  messages.filter((m): m is AssistantMessage => m.role === 'assistant');

/** An assistant bubble that settled with nothing on it: what MessageList hides,
 * and what this flow used to leave behind. */
const settledEmpty = (messages: readonly ChatMessage[]): boolean =>
  assistants(messages).some((m) =>
    !m.isStreaming && !m.content && !m.error && !m.stopped && (m.contentSegments?.length ?? 0) === 0,
  );

/** Let the stream's promise chain run between timer steps. */
async function advance(ms: number) {
  await act(async () => {
    await vi.advanceTimersByTimeAsync(ms);
  });
  for (let i = 0; i < 5; i++) {
    await act(async () => {
      await vi.advanceTimersByTimeAsync(0);
    });
  }
}

async function mountAndSend(
  additionalContext: Record<string, unknown>[] | null = null,
  options: { subagentsAllowed?: boolean } = {},
) {
  const rendered = renderHookWithProviders(() => useChatMessages(WS, TID));
  await waitFor(() => expect(mockReplay).toHaveBeenCalled());
  await settleMountEffect();
  // Every transcript the hook publishes, so a bubble that settles empty for a
  // single write is caught too.
  const published: ChatMessage[][] = [];
  rendered.result.current.liveMessages.subscribe(() => {
    published.push([...rendered.result.current.liveMessages.get()]);
  });
  const statusCallsAtMount = mockStatus.mock.calls.length;
  vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout'] });
  await act(async () => {
    await rendered.result.current.handleSendMessage(QUESTION, additionalContext, null, options);
  });
  return { ...rendered, published, statusCallsAtMount };
}

describe('useChatMessages: a turn the server ends with `retry`', () => {
  beforeEach(() => {
    vi.clearAllMocks();
    mockReplay.mockReset();
    mockReplay.mockResolvedValue(undefined);
    mockStatus.mockReset();
    mockStatus.mockResolvedValue({ can_reconnect: false, status: 'completed' });
    h.calls.length = 0;
    h.onSend = null;
    h.onRetry = null;
  });

  afterEach(() => {
    vi.useRealTimers();
  });

  it('resends through /retry and keeps the reply streaming until the new attempt answers', async () => {
    h.onSend = () => sse('run-1', [STARTING, retryFrame(1)], { drop: true });
    h.onRetry = () => sse('run-2', [metadataFrame('run-2'), ANSWER], { drop: false });

    const { result, published, statusCallsAtMount } = await mountAndSend();

    // Waiting out the backoff: still loading, the reply still streaming, and
    // no reconnect to a run the server already ended.
    expect(result.current.isLoading).toBe(true);
    expect(assistants(result.current.messages)).toHaveLength(1);
    expect(assistants(result.current.messages)[0]).toMatchObject({ isStreaming: true });
    expect(assistants(result.current.messages)[0].error).toBeFalsy();
    expect(mockStatus.mock.calls.length).toBe(statusCallsAtMount);

    await advance(999);
    expect(retryPosts()).toHaveLength(0);

    await advance(1);
    expect(retryPosts()).toHaveLength(1);
    // Pinned to the run that failed, so the server refuses rather than retry
    // a different turn's attempt.
    expect(retryPosts()[0].body).toMatchObject({ run_id: 'run-1' });

    const replies = assistants(result.current.messages);
    expect(replies).toHaveLength(1);
    expect(replies[0].isStreaming).toBe(false);
    expect(replies[0].error).toBeFalsy();
    expect(JSON.stringify(replies[0])).toContain('Recovered answer');
    expect(result.current.isLoading).toBe(false);
    expect(published.some(settledEmpty)).toBe(false);
  });

  it('stops at the client bound and leaves the reply failed, and the manual Retry still works', async () => {
    // Every attempt fails the same way, and the server reports attempt 1 each
    // time (it does when the failure lands outside the run it numbers), so
    // only the client's own count can end the chain.
    h.onSend = () => sse('run-1', [STARTING, retryFrame(1)], { drop: true });
    h.onRetry = (n) => sse(`run-${n + 1}`, [STARTING, retryFrame(1)], { drop: true });

    const { result, published } = await mountAndSend();

    await advance(1000);
    expect(retryPosts()).toHaveLength(1);
    expect(retryPosts()[0].body.run_id).toBe('run-1');
    await advance(2000);
    expect(retryPosts()).toHaveLength(2);
    expect(retryPosts()[1].body.run_id).toBe('run-2');
    await advance(4000);
    expect(retryPosts()).toHaveLength(3);
    await advance(60_000);
    expect(retryPosts()).toHaveLength(3);

    // Failed rather than settled empty: `error` is what puts Retry on the bubble.
    const replies = assistants(result.current.messages);
    expect(replies).toHaveLength(1);
    expect(replies[0]).toMatchObject({ isStreaming: false, error: true, structuredError: { message: 'chat.autoRetryExhausted' } });
    expect(result.current.isLoading).toBe(false);
    expect(published.some(settledEmpty)).toBe(false);

    // The manual Retry takes the failed bubble's place, as it does after an `error`.
    h.onRetry = () => sse('run-9', [metadataFrame('run-9'), ANSWER], { drop: false });
    await act(async () => {
      await result.current.handleRetry();
    });
    expect(retryPosts()).toHaveLength(4);
    // The run the last automatic attempt left, which is the latest.
    expect(retryPosts()[3].body.run_id).toBe('run-4');
    const after = assistants(result.current.messages);
    expect(after).toHaveLength(1);
    expect(after[0].error).toBeFalsy();
    expect(JSON.stringify(after[0])).toContain('Recovered answer');
  });

  it('a stop during the wait cancels the resend', async () => {
    h.onSend = () => sse('run-1', [STARTING, retryFrame(1)], { drop: true });
    h.onRetry = () => sse('run-2', [metadataFrame('run-2'), ANSWER], { drop: false });

    const { result } = await mountAndSend();
    await act(async () => {
      await result.current.stopWorkflow();
    });
    await advance(10_000);

    expect(retryPosts()).toHaveLength(0);
    expect(assistants(result.current.messages)[0]).toMatchObject({ isStreaming: false, stopped: true });
    expect(result.current.isLoading).toBe(false);
  });

  it('a `retry` after the run started still resends through /retry', async () => {
    // Our server emits `turn_started` before the run can fail, so the advice
    // always arrives after `metadata`; it is still advice to retry, not a
    // reader-only drop to reconnect.
    h.onSend = () => sse('run-1', [metadataFrame('run-1'), retryFrame(1)], { drop: true });
    h.onRetry = () => sse('run-2', [metadataFrame('run-2'), ANSWER], { drop: false });

    const { result } = await mountAndSend();
    await advance(10_000);

    expect(retryPosts()).toHaveLength(1);
    expect(retryPosts()[0].body).toMatchObject({ run_id: 'run-1' });
    // Retried, not reconnected to a run the server already ended.
    expect(mockReconnect).not.toHaveBeenCalled();
    expect(JSON.stringify(result.current.messages)).toContain('Recovered answer');
  });

  it('resends the same message as a send when the server started no run', async () => {
    h.onSend = (n) => n === 1
      ? sse('run-1', [STARTING, retryFrame(1, 'resend')], { drop: true })
      : sse('run-2', [metadataFrame('run-2'), ANSWER, RUN_END], { drop: false });

    const { result, published, statusCallsAtMount } = await mountAndSend(CONTEXT);
    await advance(1000);

    expect(retryPosts()).toHaveLength(0);
    const [first, again] = sendPosts();
    expect(again.body).toMatchObject({
      message: QUESTION,
      additional_context: CONTEXT,
    });
    // A new request: the first never became a run to deduplicate against.
    expect(again.requestKey).not.toBe(first.requestKey);
    expect(users(result.current.messages)).toHaveLength(1);
    const replies = assistants(result.current.messages);
    expect(replies).toHaveLength(1);
    expect(JSON.stringify(replies[0])).toContain('Recovered answer');
    expect(mockStatus.mock.calls.length).toBe(statusCallsAtMount);
    expect(published.some(settledEmpty)).toBe(false);
  });

  it('resends the subagents pick the send carried', async () => {
    h.onSend = (n) => n === 1
      ? sse('run-1', [STARTING, retryFrame(1, 'resend')], { drop: true })
      : sse('run-2', [metadataFrame('run-2'), ANSWER], { drop: false });

    await mountAndSend(null, { subagentsAllowed: false });
    await advance(1000);

    const [first, again] = sendPosts();
    // The hook carries the pick it was sent with on the resend; the send body
    // itself has no subagents field on this backend yet (see api.test.ts).
    expect(first.subagentsAllowed).toBe(false);
    expect(again.subagentsAllowed).toBe(false);
  });

  it('sends the context the send carried with /retry', async () => {
    h.onSend = () => sse('run-1', [STARTING, retryFrame(1)], { drop: true });
    h.onRetry = () => sse('run-2', [metadataFrame('run-2'), ANSWER], { drop: false });

    await mountAndSend(CONTEXT);
    await advance(1000);

    expect(retryPosts()[0].body).toMatchObject({ run_id: 'run-1' });
    // Carried to the transport, which sends only the run id today (ADR 0023).
    expect(retryPosts()[0].additionalContext).toBe(CONTEXT);
  });

  it('a failure `error` with no run left keeps the send for the manual Retry', async () => {
    h.onSend = (n) => n === 1
      ? sse('run-1', [STARTING, failureFrame('resend')], { drop: true })
      : sse('run-2', [metadataFrame('run-2'), ANSWER], { drop: false });

    const { result, statusCallsAtMount } = await mountAndSend(CONTEXT);
    await advance(60_000);

    // Failed in place, with no reconnect to a run that was never started, and
    // the question still on screen: no reload may take what was never stored.
    expect(sendPosts()).toHaveLength(1);
    expect(mockStatus.mock.calls.length).toBe(statusCallsAtMount);
    expect(assistants(result.current.messages)[0]).toMatchObject({ isStreaming: false, error: true });
    expect(users(result.current.messages)[0].isHistory).toBeFalsy();
    expect(result.current.isLoading).toBe(false);

    await act(async () => {
      await result.current.handleRetry();
    });

    expect(retryPosts()).toHaveLength(0);
    expect(sendPosts()[1].body).toMatchObject({
      message: QUESTION,
      additional_context: CONTEXT,
    });
    expect(users(result.current.messages)).toHaveLength(1);
    const after = assistants(result.current.messages);
    expect(after).toHaveLength(1);
    expect(after[0].error).toBeFalsy();
    expect(JSON.stringify(after[0])).toContain('Recovered answer');
  });

  it.each([
    ['ends on an `error`', () => sse('run-1', [STARTING, failureFrame('resend')], { drop: true }), 0],
    ['runs out of resends', () => sse('run-1', [STARTING, retryFrame(1, 'resend')], { drop: true }), 3],
  ])('a send the server never stored that %s takes no turn, so the next send is counted as the server counts it', async (_case, failed, resends) => {
    h.onSend = (n) => (n <= resends + 1
      ? failed()
      : sse('run-2', [metadataFrame('run-2', 0), ANSWER], { drop: false }));

    const { result } = await mountAndSend();
    for (const ms of [1000, 2000, 4000, 60_000]) await advance(ms);
    expect(sendPosts()).toHaveLength(resends + 1);
    expect(users(result.current.messages)[0]).toMatchObject({ content: QUESTION, unadmitted: true });
    expect(assistants(result.current.messages)[0]).toMatchObject({ error: true, unadmitted: true });

    // The server holds no turn of the first, so it numbers the next send as
    // its first turn. Counted the same here, no reload runs, and the question
    // it never stored stays on screen with its Retry.
    const replays = mockReplay.mock.calls.length;
    await act(async () => {
      await result.current.handleSendMessage('and AMD?');
    });
    await advance(1000);
    expect(mockReplay.mock.calls.length).toBe(replays);
    expect((users(result.current.messages) as UserMessage[]).map((m) => [m.content, m.turnIndex, !!m.unadmitted])).toEqual([
      [QUESTION, 0, true],
      ['and AMD?', 0, false],
    ]);
  });

  it('names the end of the server\'s own retries in the reader\'s language', async () => {
    const outOfRetries = `event: error\ndata: {"thread_id": "${TID}", "message": "Turn failed after 3 retry attempts", "retry_count": 4, "max_retries": 3, "recovery": "retry"}\n\n`;
    h.onSend = () => sse('run-1', [STARTING, outOfRetries], { drop: true });

    const { result } = await mountAndSend();
    await advance(60_000);

    expect(retryPosts()).toHaveLength(0);
    expect(assistants(result.current.messages)[0]).toMatchObject({
      isStreaming: false,
      error: true,
      structuredError: { message: 'chat.autoRetryExhausted' },
    });
  });

  it('a failure `error` on a started run retries that run from the manual Retry', async () => {
    h.onSend = () => sse('run-1', [STARTING, failureFrame('retry')], { drop: true });
    h.onRetry = () => sse('run-2', [metadataFrame('run-2'), ANSWER], { drop: false });

    const { result } = await mountAndSend(CONTEXT);
    await advance(60_000);
    expect(retryPosts()).toHaveLength(0);

    await act(async () => {
      await result.current.handleRetry();
    });

    expect(retryPosts()[0].body).toMatchObject({ run_id: 'run-1' });
    expect(retryPosts()[0].additionalContext).toBe(CONTEXT);
    expect(JSON.stringify(assistants(result.current.messages))).toContain('Recovered answer');
  });

  describe('a send whose connection drops during setup', () => {
    const KEEPALIVE = ':keepalive\n\n';
    const conflict409 = (detail: Record<string, unknown>) => conflict({
      code: 'duplicate_request', message: 'already accepted', thread_id: TID, run_id: 'run-1', ...detail,
    });
    const answered = (runId: string) => sse(runId, [metadataFrame(runId), ANSWER, RUN_END], { drop: false });

    it('sends the message again under its key, without a second bubble', async () => {
      h.onSend = (n) => (n === 1 ? sse('run-1', [KEEPALIVE, KEEPALIVE], { drop: true }) : answered('run-2'));

      const { result, statusCallsAtMount } = await mountAndSend();

      // Waiting out the backoff, not attaching to a run that may not exist.
      expect(result.current.isLoading).toBe(true);
      expect(mockStatus.mock.calls.length).toBe(statusCallsAtMount);

      await advance(1000);

      expect(sendPosts()).toHaveLength(2);
      expect(sendPosts()[1].requestKey).toBeTruthy();
      expect(sendPosts()[1].requestKey).toBe(sendPosts()[0].requestKey);
      expect(users(result.current.messages)).toHaveLength(1);
      expect(assistants(result.current.messages)).toHaveLength(1);
      expect(JSON.stringify(result.current.messages)).toContain('Recovered answer');
      expect(result.current.isLoading).toBe(false);
    });

    it('attaches to the run when the first copy got further than this client heard', async () => {
      h.onSend = (n) => (n === 1
        ? sse('run-1', [KEEPALIVE], { drop: true })
        : conflict409({ run_status: 'in_progress', retryable: false }));
      mockStatus.mockResolvedValue({ can_reconnect: true, status: 'running', run_id: 'run-1', active_tasks: [] });
      mockReconnect.mockImplementation(async (_tid: string, _rid: string, _cursor: unknown, onEvent: (e: Record<string, unknown>) => void) => {
        onEvent({ event: 'metadata', thread_id: TID, run_id: 'run-1', _eventId: 1 });
        onEvent({ event: 'message_chunk', agent: 'main', role: 'assistant', content: 'Recovered answer', content_type: 'text', _eventId: 2 });
        return { disconnected: false, aborted: false };
      });

      const { result } = await mountAndSend();
      await advance(1000);

      expect(mockReconnect).toHaveBeenCalled();
      expect(sendPosts()).toHaveLength(2);
      expect(retryPosts()).toHaveLength(0);
      expect(JSON.stringify(result.current.messages)).toContain('Recovered answer');
    });

    // The first copy's server may not hear its client is gone until after the
    // resend: its own disconnect then cancels the run the resend adopted.
    it.each([
      ['its reader ends with nothing heard', { can_reconnect: true, status: 'running', run_id: 'run-1', active_tasks: [] }],
      ['its status says it is over', { can_reconnect: false, status: 'cancelled' }],
    ])('asks again when an adopted run goes without a word: %s', async (_how, status) => {
      h.onSend = (n) => {
        if (n === 1) return sse('run-1', [KEEPALIVE], { drop: true });
        return n === 2
          ? conflict409({ run_status: 'in_progress', retryable: false })
          : conflict409({ run_status: 'cancelled', retryable: true });
      };
      h.onRetry = () => answered('run-2');
      mockStatus.mockResolvedValue(status);
      mockReconnect.mockResolvedValue({ disconnected: false, aborted: false });

      const { result } = await mountAndSend();
      await advance(1000);
      expect(sendPosts()).toHaveLength(2);
      expect(result.current.isLoading).toBe(true);

      await advance(2000);

      expect(sendPosts()).toHaveLength(3);
      expect(sendPosts()[2].requestKey).toBe(sendPosts()[0].requestKey);
      expect(retryPosts()).toHaveLength(1);
      expect(users(result.current.messages)).toHaveLength(1);
      expect(assistants(result.current.messages)).toHaveLength(1);
      expect(JSON.stringify(result.current.messages)).toContain('Recovered answer');
      expect(result.current.isLoading).toBe(false);
    });

    it('stops asking at the budget and leaves the reply failed', async () => {
      h.onSend = (n) => (n === 1
        ? sse('run-1', [KEEPALIVE], { drop: true })
        : conflict409({ run_status: 'in_progress', retryable: false }));
      mockStatus.mockResolvedValue({ can_reconnect: false, status: 'cancelled' });

      const { result } = await mountAndSend();
      const replaysAtMount = mockReplay.mock.calls.length;
      await advance(60_000);

      expect(sendPosts()).toHaveLength(4);
      // No reload: the reply is only on this page, and its Retry with it.
      expect(mockReplay.mock.calls.length).toBe(replaysAtMount);
      expect(assistants(result.current.messages)[0]).toMatchObject({ isStreaming: false, error: true, structuredError: { message: 'chat.autoRetryExhausted' } });
      expect(result.current.isLoading).toBe(false);
    });

    it('reruns a run the drop cancelled before it ran', async () => {
      h.onSend = (n) => (n === 1
        ? sse('run-1', [KEEPALIVE], { drop: true })
        : conflict409({ run_status: 'cancelled', retryable: true }));
      h.onRetry = () => answered('run-2');

      const { result } = await mountAndSend();
      await advance(1000);

      expect(retryPosts()).toHaveLength(1);
      expect(retryPosts()[0].body).toMatchObject({ run_id: 'run-1' });
      expect(users(result.current.messages)).toHaveLength(1);
      expect(assistants(result.current.messages)).toHaveLength(1);
      expect(JSON.stringify(result.current.messages)).toContain('Recovered answer');
    });

    it('tries a rerun that could not open again', async () => {
      h.onSend = (n) => (n === 1
        ? sse('run-1', [KEEPALIVE], { drop: true })
        : conflict409({ run_status: 'cancelled', retryable: true }));
      h.onRetry = (n) => {
        if (n === 1) throw new TypeError('Load failed');
        return answered('run-2');
      };

      const { result } = await mountAndSend();
      await advance(1000);
      expect(retryPosts()).toHaveLength(1);

      await advance(2000);

      expect(retryPosts()).toHaveLength(2);
      expect(JSON.stringify(result.current.messages)).toContain('Recovered answer');
    });

    it('leaves a run the user stopped elsewhere stopped', async () => {
      h.onSend = (n) => (n === 1
        ? sse('run-1', [KEEPALIVE], { drop: true })
        : conflict409({ run_status: 'cancelled', retryable: false }));
      h.onRetry = () => answered('run-2');

      await mountAndSend();
      await advance(1000);

      expect(retryPosts()).toHaveLength(0);
    });

    it('waits for a link before sending again', async () => {
      const onLine = vi.spyOn(navigator, 'onLine', 'get').mockReturnValue(false);
      try {
        h.onSend = (n) => (n === 1 ? sse('run-1', [KEEPALIVE], { drop: true }) : answered('run-2'));

        const { result } = await mountAndSend();
        await advance(60_000);
        expect(sendPosts()).toHaveLength(1);
        expect(result.current.isLoading).toBe(true);

        onLine.mockReturnValue(true);
        await act(async () => {
          window.dispatchEvent(new Event('online'));
        });
        await advance(0);

        expect(sendPosts()).toHaveLength(2);
        expect(sendPosts()[1].requestKey).toBe(sendPosts()[0].requestKey);
      } finally {
        onLine.mockRestore();
      }
    });

    it('a stop while offline cancels the resend', async () => {
      const onLine = vi.spyOn(navigator, 'onLine', 'get').mockReturnValue(false);
      try {
        h.onSend = (n) => (n === 1 ? sse('run-1', [KEEPALIVE], { drop: true }) : answered('run-2'));

        const { result } = await mountAndSend();
        await advance(2000);
        await act(async () => {
          await result.current.stopWorkflow();
        });

        onLine.mockReturnValue(true);
        await advance(10_000);

        expect(sendPosts()).toHaveLength(1);
      } finally {
        onLine.mockRestore();
      }
    });

    it('reconnects, and sends nothing again, once its run has spoken', async () => {
      h.onSend = () => sse('run-1', [KEEPALIVE, metadataFrame('run-1'), ANSWER], { drop: true });

      const { statusCallsAtMount } = await mountAndSend();
      await advance(10_000);

      expect(sendPosts()).toHaveLength(1);
      expect(mockStatus.mock.calls.length).toBeGreaterThan(statusCallsAtMount);
    });
  });
});

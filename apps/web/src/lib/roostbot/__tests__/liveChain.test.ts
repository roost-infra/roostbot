// @vitest-environment node
/**
 * The end-to-end check that matters: our frames, projected, through the **real**
 * live handler chain (`createStreamEventProcessor`). If the projection's field
 * names were wrong, this is where the state machine would silently do nothing —
 * the unit tests on `projectFrame` alone cannot see that.
 *
 * The runtime/deps/refs harness mirrors
 * `session/stream/__tests__/processStreamEvent.*.test.ts`: the processor is
 * pure with respect to React, so a plain object stands in for the lane.
 */
import { describe, expect, it, vi } from 'vitest';
import type { ChatMessage } from '@/types/chat';
import type { SSEEvent } from '@/pages/ChatAgent/session/types';
import { createStreamEventProcessor } from '@/pages/ChatAgent/session/stream/processStreamEvent';
import { projectFrame } from '../projectFrame';
import { frame, item } from './fixtures';

type Processor = Parameters<typeof createStreamEventProcessor>;

const BUBBLE = 'a1';

function setup() {
  let messages: ChatMessage[] = [{
    id: BUBBLE,
    role: 'assistant',
    content: '',
    isStreaming: true,
    contentSegments: [],
    reasoningProcesses: {},
    toolCallProcesses: {},
  } as unknown as ChatMessage];
  const setMessages = (updater: (prev: ChatMessage[]) => ChatMessage[]) => {
    messages = updater(messages);
  };
  const rt = {
    setMessages,
    queueMessages: setMessages,
    flushMessages: vi.fn(),
    updateSubagentCard: vi.fn(),
    lastEventIdRef: { current: null as unknown },
    threadIdRef: { current: 'thread-1' },
    threadId: 'thread-1',
    setThreadId: vi.fn(),
    currentRunIdRef: { current: null as string | null },
    latestRunIdRef: { current: null as string | null },
    latestRunEpochRef: { current: 0 },
    currentMessageRef: { current: BUBBLE as string | null },
    pendingPTCBackfillRef: { current: new Map() },
    subagentHistory: { toolCalls: new Map() },
    setTokenUsage: vi.fn(),
    setNextSummary: vi.fn(),
    nextSummaryOwedRef: { current: false },
    setFallbackSuggestion: vi.fn(),
    setMessageError: vi.fn(),
    setIsLoading: vi.fn(),
    setWorkspaceStarting: vi.fn(),
    setTurnHeld: vi.fn(),
    t: (k: string) => k,
  };
  const deps = {
    clearModelStatus: vi.fn(),
    armReportBack: vi.fn(),
    refreshWorkspaces: vi.fn(),
    releaseStreamOwnership: vi.fn(),
  };
  const refs = {
    contentOrderCounterRef: { current: 0 },
    currentReasoningIdRef: { current: null as string | null },
    currentToolCallIdRef: { current: null as string | null },
    subagentStateRefs: {},
    isReconnect: false,
  };
  const process = createStreamEventProcessor(
    rt as unknown as Processor[0],
    deps as unknown as Processor[1],
    BUBBLE,
    refs as unknown as Processor[3],
    (event) => (event.agent as string) ?? null,
  );
  /** Our frames → projected events → the live processor, as `streamRoostbot` does. */
  const feed = (frames: Parameters<typeof projectFrame>[0][]) => {
    for (const raw of frames) {
      for (const event of projectFrame(raw)) process(event as unknown as SSEEvent);
    }
  };
  const bubble = () => messages.find((m) => m.id === BUBBLE) as unknown as Record<string, unknown>;
  return { feed, bubble, rt, process };
}

describe('live chain: a turn’s text', () => {
  it('accumulates into one bubble and stops writing on the close chunk', () => {
    const { feed, bubble } = setup();
    feed([
      frame(1, 'turn_started', { turn_id: 'turn-1' }),
      frame(2, 'item_started', { item: item('agent_message', { text: '' }, { id: 'm1', status: 'started' }) }),
      frame(3, 'item_delta', { item_id: 'm1', delta: '你好' }),
      frame(4, 'item_delta', { item_id: 'm1', delta: '，世界' }),
      frame(5, 'item_completed', { item: item('agent_message', { text: '你好，世界' }, { id: 'm1' }) }),
    ]);

    expect(bubble()).toMatchObject({ content: '你好，世界', isStreaming: false });
    const segments = bubble().contentSegments as { type: string; content?: string }[];
    expect(segments.map((s) => s.type)).toEqual(['text']);
    expect(segments[0].content).toBe('你好，世界');
    // The text run stayed one segment (chunk orders are numeric seqs).
    expect((segments[0] as { chunks?: unknown }).chunks).toBeDefined();
  });

  it('latches the run and the thread from metadata, and the cursor from the ids', () => {
    const { feed, rt } = setup();
    feed([
      frame(1, 'turn_started', { turn_id: 'turn-1' }),
      frame(2, 'item_delta', { item_id: 'm1', delta: 'hi' }),
    ]);
    expect(rt.currentRunIdRef.current).toBe('11111111-1111-7111-8111-111111111111');
    expect(rt.threadIdRef.current).toBe('22222222-2222-7222-8222-222222222222');
    // Numeric seq, not the `run:…#seq` string: our backend's `?after=` cursor
    // and the handlers' segment `order` both want the number.
    expect(rt.lastEventIdRef.current).toBe(2);
  });
});

describe('live chain: tools', () => {
  it('opens a tool row and closes it with the result', () => {
    const { feed, bubble } = setup();
    feed([
      frame(1, 'turn_started', { turn_id: 'turn-1' }),
      frame(2, 'item_started', {
        item: item('tool_call', { call_id: 'call-1', name: 'web_search', args: { q: 'rust' } }, { id: 'tc-1', status: 'started' }),
      }),
      frame(3, 'item_completed', {
        item: item('tool_result', { call_id: 'call-1', ok: true, preview: '3 hits' }, { id: 'tr-1' }),
      }),
    ]);

    const tool = (bubble().toolCallProcesses as Record<string, Record<string, unknown>>)['call-1'];
    expect(tool).toMatchObject({
      toolName: 'web_search',
      isInProgress: false,
      isComplete: true,
      isFailed: false,
      toolCallResult: { content: '3 hits', tool_call_id: 'call-1' },
    });
    expect(tool.toolCall).toMatchObject({ id: 'call-1', args: { q: 'rust' } });
  });

  it('shows a cancelled call as failed, with the preview the engine wrote', () => {
    const { feed, bubble } = setup();
    feed([
      frame(1, 'turn_started', { turn_id: 'turn-1' }),
      frame(2, 'item_started', {
        item: item('tool_call', { call_id: 'call-2', name: 'run_command', args: { cmd: 'ls' } }, { id: 'tc-2', status: 'started' }),
      }),
      // What `Engine::synthesize_cancelled_result` writes for a stop.
      frame(3, 'item_completed', {
        item: item('tool_result', { call_id: 'call-2', ok: false, preview: '已取消（user）' }, { id: 'tr-2' }),
      }),
      frame(4, 'turn_completed', { turn_id: 'turn-1', status: 'cancelled', error: null }),
    ]);

    const tool = (bubble().toolCallProcesses as Record<string, Record<string, unknown>>)['call-2'];
    expect(tool).toMatchObject({ isComplete: true, isFailed: true });
    expect(tool.toolCallResult).toMatchObject({ content: '已取消（user）' });
  });
});

describe('live chain: reasoning', () => {
  it('opens and closes its block from a snapshot item', () => {
    const { feed, bubble } = setup();
    feed([
      frame(1, 'turn_started', { turn_id: 'turn-1' }),
      frame(2, 'item_started', { item: item('reasoning', { text: 'bond markets…' }, { id: 'r1', status: 'started' }) }),
      frame(3, 'item_completed', { item: item('reasoning', { text: 'bond markets…' }, { id: 'r1' }) }),
    ]);
    const thoughts = Object.values(bubble().reasoningProcesses as Record<string, Record<string, unknown>>);
    expect(thoughts).toHaveLength(1);
    expect(thoughts[0]).toMatchObject({ content: 'bond markets…', isReasoning: false, reasoningComplete: true });
  });
});

describe('live chain: a whole turn, no throw', () => {
  it('folds reasoning, text, a tool pair and the close into one bubble', () => {
    const { feed, bubble } = setup();
    const frames = [
      frame(1, 'turn_started', { turn_id: 'turn-1' }),
      frame(2, 'item_started', { item: item('reasoning', { text: 'think' }, { id: 'r1', status: 'started' }) }),
      frame(3, 'item_completed', { item: item('reasoning', { text: 'think' }, { id: 'r1' }) }),
      frame(4, 'item_started', { item: item('agent_message', { text: '' }, { id: 'm1', status: 'started' }) }),
      frame(5, 'item_delta', { item_id: 'm1', delta: '查一下' }),
      frame(6, 'item_completed', { item: item('agent_message', { text: '查一下' }, { id: 'm1' }) }),
      frame(7, 'item_started', {
        item: item('tool_call', { call_id: 'c1', name: 'web_search', args: { q: 'AAPL' } }, { id: 'tc1', status: 'started' }),
      }),
      frame(8, 'item_completed', { item: item('tool_result', { call_id: 'c1', ok: true, preview: 'ok' }, { id: 'tr1' }) }),
      frame(9, 'item_started', { item: item('agent_message', { text: '' }, { id: 'm2', status: 'started' }) }),
      frame(10, 'item_delta', { item_id: 'm2', delta: '是 24x' }),
      frame(11, 'item_completed', { item: item('agent_message', { text: '是 24x' }, { id: 'm2' }) }),
      frame(12, 'turn_completed', { turn_id: 'turn-1', status: 'completed', error: null }),
    ];
    expect(() => feed(frames)).not.toThrow();

    expect(bubble().content).toBe('查一下是 24x');
    expect((bubble().contentSegments as unknown[]).length).toBeGreaterThan(1);
    const tool = (bubble().toolCallProcesses as Record<string, Record<string, unknown>>)['c1'];
    expect(tool).toMatchObject({ isComplete: true, isFailed: false });
  });

  it('does not throw on frames that carry nothing this view draws', () => {
    const { feed } = setup();
    expect(() => feed([
      frame(1, 'thread_created', { thread_id: 't', workspace_id: 'w' }),
      frame(2, 'item_completed', { item: item('summary', { text: '…' }) }),
      frame(3, 'item_completed', { item: item('compaction', { strategy: 'summary' }) }),
      frame(4, 'item_completed', { item: item('series_marker', { series_id: 2 }) }),
      frame(5, 'item_completed', { item: item('system_message', { text: 'prompt' }) }),
      frame(6, 'brand_new_notification', { anything: true }),
    ])).not.toThrow();
  });
});

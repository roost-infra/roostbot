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
    terminalTaskOutcomesRef: { current: new Map<string, 'completed' | 'cancelled' | 'error'>() },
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

describe('live chain: forwarded subagent frames (issue #306)', () => {
  const AGENT = 'task:sa-1a2b3c4d';
  const SHORT = 'sa-1a2b3c4d';

  /** The spawn_agent call the model made, as the parent lane renders it. */
  const spawnCall = () => frame(20, 'item_started', {
    item: item('tool_call', { call_id: 'call-spawn', name: 'spawn_agent', args: { message: '查 AAPL 估值', agent_type: 'research' } }, { id: 'tc-spawn', status: 'started' }),
  });
  /** Its reply: the artifact carries the call ↔ task link the refresh replay
   *  also relies on (`artifact.task_id`). */
  const spawnReply = () => frame(21, 'item_completed', {
    item: item('tool_result', {
      call_id: 'call-spawn',
      ok: true,
      preview: `已派生 ${SHORT}`,
      artifact: { task_id: SHORT, action: 'spawned' },
    }, { id: 'tr-spawn' }),
  });
  const started = () => frame(22, 'subagent_started', {
    agent: AGENT,
    child_thread_id: 'child-thread-1',
    child_run_id: 'child-run-1',
    role: 'research',
    title: '查 AAPL 估值',
    tool_call_id: 'call-spawn',
  });
  const done = (status = 'completed') => frame(23, 'subagent_done', {
    agent: AGENT,
    status,
    summary: '查完了',
    usage: { input_tokens: 10, output_tokens: 5 },
  });

  /** A parent-lane tool call (spawn_agent / resume_agent / send_message …). */
  const toolCall = (seq: number, name: string, args: Record<string, unknown>, id = `call-${name}`) => frame(
    seq,
    'item_started',
    { item: item('tool_call', { call_id: id, name, args }, { id: `tc-${name}`, status: 'started' }) },
  );
  const MESSAGE_PREFIX = `subagent-${AGENT}-assistant`;
  const cardPatches = (rt: ReturnType<typeof setup>['rt']) => (
    (rt.updateSubagentCard as unknown as { mock: { calls: [string, Record<string, unknown>][] } }).mock.calls
      .filter(([taskId]) => taskId === AGENT)
      .map(([, patch]) => patch)
  );
  /** The task's transcript as the latest card write that carried one. */
  const cardMessages = (rt: ReturnType<typeof setup>['rt']) => {
    const patches = cardPatches(rt);
    for (let i = patches.length - 1; i >= 0; i -= 1) {
      const messages = patches[i].messages as { id: string; content?: string }[] | undefined;
      if (Array.isArray(messages)) return messages;
    }
    return [];
  };

  it('creates the task card on subagent_started, before any terminal frame', () => {
    const { feed, rt } = setup();
    feed([spawnCall(), started()]);

    expect(rt.updateSubagentCard).toHaveBeenCalledWith(AGENT, expect.objectContaining({
      agentId: AGENT,
      taskId: AGENT,
      displayId: `Task-${SHORT}`,
      description: '查 AAPL 估值',
      prompt: '查 AAPL 估值',
      type: 'research',
      status: 'running',
      isActive: true,
    }));
    // The spawn call → task link, which the inline card's click path uses.
    expect(rt.subagentHistory.toolCalls.get('call-spawn')).toBe(AGENT);
  });

  it('settles the card and the inline row from subagent_done, with the run usage', () => {
    const { feed, bubble, rt } = setup();
    feed([spawnCall(), spawnReply(), started(), done()]);

    // Inline row: the segment is keyed by the spawn call id (deriveTaskSegment),
    // and the artifact mapped it to the task the done frame names.
    const tasks = bubble().subagentTasks as Record<string, { status: string }>;
    expect(tasks['call-spawn'].status).toBe('completed');

    const lastPatch = (rt.updateSubagentCard as unknown as { mock: { calls: [string, Record<string, unknown>][] } })
      .mock.calls.filter(([taskId]) => taskId === AGENT).at(-1)?.[1];
    expect(lastPatch).toMatchObject({ status: 'completed', isActive: false });
    // The child run's cumulative usage replaces the card total; it is never
    // added to the parent turn's usage.
    expect(lastPatch?.tokenUsage).toEqual({ input: 10, output: 5, total: 15 });
    expect(rt.terminalTaskOutcomesRef.current.get(SHORT)).toBe('completed');
  });

  it('normalizes the wire vocabulary (failed → error) and keeps it monotonic', () => {
    const { feed, rt } = setup();
    feed([
      spawnCall(), started(),
      frame(23, 'subagent_status', { agent: AGENT, status: 'failed', error: '模型超时' }),
      // A stale running signal after the settle must not reopen the card…
      frame(24, 'subagent_status', { agent: AGENT, status: 'running' }),
      // …and neither may the spawn frame itself, replayed by a reconnect.
      started(),
    ]);
    expect(rt.terminalTaskOutcomesRef.current.get(SHORT)).toBe('error');
    const patches = (rt.updateSubagentCard as unknown as { mock: { calls: [string, Record<string, unknown>][] } })
      .mock.calls.filter(([taskId]) => taskId === AGENT).map(([, patch]) => patch);
    // started (running), the failure, then the replayed spawn keeping it settled.
    expect(patches.map((patch) => patch.status)).toEqual(['running', 'error', 'error']);
    expect(patches[1].error).toBe('模型超时');
    expect(patches.slice(1).some((patch) => patch.isActive === true)).toBe(false);
  });

  it('opens a new assistant message for a resumed run after a settle', () => {
    const { feed, rt } = setup();
    // Run 0: one piece of prose, then the task settles.
    feed([
      spawnCall(), spawnReply(), started(),
      frame(24, 'subagent_message', { agent: AGENT, item_id: 'm0', kind: 'agent_message', phase: 'delta', delta: '第一段' }),
      done(),
    ]);
    expect(rt.terminalTaskOutcomesRef.current.get(SHORT)).toBe('completed');
    expect(cardMessages(rt).map((m) => m.id)).toEqual([`${MESSAGE_PREFIX}-0`]);

    // The model resumes it. The forwarded lane has no user_message boundary, so
    // the resume tool call is what retracts the settle and opens run 1.
    feed([toolCall(30, 'resume_agent', { target: SHORT }, 'call-resume')]);
    expect(rt.terminalTaskOutcomesRef.current.get(SHORT)).toBeUndefined();

    feed([
      frame(31, 'subagent_status', { agent: AGENT, status: 'running' }),
      frame(32, 'subagent_message', { agent: AGENT, item_id: 'm1', kind: 'agent_message', phase: 'delta', delta: '第二段' }),
    ]);

    const messages = cardMessages(rt);
    expect(messages.map((m) => m.id)).toEqual([`${MESSAGE_PREFIX}-0`, `${MESSAGE_PREFIX}-1`]);
    // The previous run's message is untouched; the new prose opened its own.
    expect(messages[0].content).toBe('第一段');
    expect(messages[1].content).toBe('第二段');
  });

  it('does not open a new message for a task that is still running', () => {
    const { feed, rt } = setup();
    feed([
      spawnCall(), started(),
      frame(25, 'subagent_message', { agent: AGENT, item_id: 'm0', kind: 'agent_message', phase: 'delta', delta: '第一段' }),
      // Not settled: `send_message` only queues text into the running task (the
      // backend's send on a finished task is what opens a new run).
      toolCall(26, 'send_message', { agent_id: SHORT }, 'call-send'),
      frame(27, 'subagent_message', { agent: AGENT, item_id: 'm0', kind: 'agent_message', phase: 'delta', delta: '第二段' }),
    ]);

    const messages = cardMessages(rt);
    expect(messages.map((m) => m.id)).toEqual([`${MESSAGE_PREFIX}-0`]);
    expect(messages[0].content).toBe('第一段第二段');
  });

  it('advances the reconnect cursor with a forwarded frame, but not with a mux task frame', () => {
    const { feed, process, rt } = setup();
    feed([started()]); // parent seq 22
    expect(rt.lastEventIdRef.current).toBe(22);

    // A dsalpa mux task frame carries a per-task seq (no parent cursor); using
    // it would overshoot the parent run's replay window.
    process({
      event: 'message_chunk', agent: AGENT, content_type: 'text', content: 'x', _eventId: 7,
    } as unknown as SSEEvent);
    expect(rt.lastEventIdRef.current).toBe(22);
  });

  it('does not draw a second card or count tokens again for the legacy sub_agent_result item', () => {
    const { feed, rt } = setup();
    const before = (rt.updateSubagentCard as unknown as { mock: { calls: unknown[] } }).mock.calls.length;
    feed([
      started(),
      done(),
      // `notify_parent` still writes this item; it maps to `workflow_status`,
      // which this view has never drawn. It must stay that way.
      frame(24, 'item_completed', {
        item: item('sub_agent_result', { child_thread_id: 'child-thread-1', status: 'completed', summary: '查完了' }),
      }),
    ]);
    const after = (rt.updateSubagentCard as unknown as { mock: { calls: [string, Record<string, unknown>][] } }).mock.calls;
    const taskPatches = after.slice(before).filter(([taskId]) => taskId === AGENT);
    // One card: started (create) + done (settle), nothing from sub_agent_result.
    expect(taskPatches.map(([, patch]) => patch.status)).toEqual(['running', 'completed']);
    // The terminal usage appears exactly once, on the done write.
    expect(taskPatches.filter(([, patch]) => 'tokenUsage' in patch)).toHaveLength(1);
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

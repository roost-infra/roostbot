// @vitest-environment node
/**
 * `projectFrame`: one of our frames → the dsalpha events the live handler
 * chain consumes (`session/stream/processStreamEvent.ts`).
 *
 * The assertions name the fields the handlers actually read (`content_type`,
 * `tool_calls[].id`, `interrupt_id`, …), because a projection that is merely
 * "an event with the right name" renders nothing.
 */
import { describe, expect, it } from 'vitest';
import { projectFrame } from '../projectFrame';
import { RUN_ID, THREAD_ID, frame, item } from './fixtures';

const names = (frames: Parameters<typeof projectFrame>[0][]) => frames.flatMap((f) => projectFrame(f)).map((e) => e.event);

describe('text: started + 2 deltas + completed', () => {
  const frames = [
    frame(1, 'turn_started', { turn_id: 'turn-1' }),
    frame(2, 'item_started', { item: item('agent_message', { text: '' }, { id: 'msg-1', status: 'started' }) }),
    frame(3, 'item_delta', { item_id: 'msg-1', delta: '你好' }),
    frame(4, 'item_delta', { item_id: 'msg-1', delta: '，世界' }),
    frame(5, 'item_completed', { item: item('agent_message', { text: '你好，世界' }, { id: 'msg-1' }) }),
  ];
  const events = frames.flatMap((f) => projectFrame(f));

  it('opens the turn with metadata naming the run, the thread and the turn', () => {
    expect(events[0]).toMatchObject({
      event: 'metadata',
      run_id: expect.any(String),
      thread_id: expect.any(String),
      turn_id: 'turn-1',
    });
  });

  it('yields metadata plus three message chunks: two deltas and the close', () => {
    expect(events.map((e) => e.event)).toEqual([
      'metadata', 'message_chunk', 'message_chunk', 'message_chunk',
    ]);
    const chunks = events.filter((e) => e.event === 'message_chunk');
    expect(chunks.map((e) => e.content)).toEqual(['你好', '，世界', '']);
    for (const chunk of chunks) expect(chunk.content_type).toBe('text');
    // The close is the content-less `finish_reason` chunk dsalpha's own model
    // calls end with; `handleTextContent` uses it to drop `isStreaming`.
    expect(chunks[2].finish_reason).toBe('stop');
  });

  it('stamps a numeric order (a string cursor would break segment merging)', () => {
    for (const event of events) {
      expect(typeof event._eventId).toBe('number');
      expect(String(event._cursor)).toMatch(/^run:.+#\d+$/);
    }
    expect(events.slice(1).map((e) => e._eventId)).toEqual([3, 4, 5]);
  });

  it('does not repeat the item’s full text on completion', () => {
    // `item_completed(agent_message)` carries the accumulated text; emitting it
    // would double every reply.
    expect(events.filter((e) => e.content === '你好，世界')).toHaveLength(0);
  });
});

describe('reasoning: a snapshot item, not a stream', () => {
  it('opens, carries its text once and closes', () => {
    const frames = [
      frame(2, 'item_started', { item: item('reasoning', { text: 'bond markets…' }, { id: 'r1', status: 'started' }) }),
      frame(3, 'item_completed', { item: item('reasoning', { text: 'bond markets…' }, { id: 'r1' }) }),
    ];
    const events = frames.flatMap((f) => projectFrame(f));
    expect(events.map((e) => [e.event, e.content_type, e.content])).toEqual([
      ['message_chunk', 'reasoning_signal', 'start'],
      ['message_chunk', 'reasoning', 'bond markets…'],
      ['message_chunk', 'reasoning_signal', 'complete'],
    ]);
  });

  it('carries a delta as a thought when the stream says the item is reasoning', () => {
    // `ItemDelta` names no kind; the transport remembers the `item_started`'s.
    const events = projectFrame(frame(4, 'item_delta', { item_id: 'r1', delta: 'more' }), { itemKind: 'reasoning' });
    expect(events).toEqual([expect.objectContaining({ event: 'message_chunk', content_type: 'reasoning', content: 'more' })]);
  });

  it('treats an unhinted delta as text, which is what our wire streams', () => {
    const events = projectFrame(frame(4, 'item_delta', { item_id: 'm1', delta: 'more' }));
    expect(events).toEqual([expect.objectContaining({ event: 'message_chunk', content_type: 'text', content: 'more' })]);
  });
});

describe('tools: call and result pair up', () => {
  it('emits tool_calls with the full arguments, then the result on the same id', () => {
    const call = item('tool_call', { call_id: 'call-1', name: 'web_search', args: { q: 'rust' } }, { id: 'tc-1', status: 'started' });
    const result = item('tool_result', { call_id: 'call-1', ok: true, preview: '3 hits' }, { id: 'tr-1' });
    const callEvents = projectFrame(frame(6, 'item_started', { item: call }));
    const resultEvents = projectFrame(frame(7, 'item_completed', { item: result }));

    expect(callEvents).toEqual([expect.objectContaining({
      event: 'tool_calls',
      tool_calls: [{ id: 'call-1', name: 'web_search', args: { q: 'rust' } }],
    })]);
    expect(resultEvents).toEqual([expect.objectContaining({
      event: 'tool_call_result',
      tool_call_id: 'call-1',
      content: '3 hits',
      content_type: 'text',
      status: 'success',
    })]);
    // We never emit tool_call_chunks: our arguments arrive whole.
    expect(names([frame(6, 'item_started', { item: call })])).not.toContain('tool_call_chunks');
  });

  it('never draws a result before its call (the handler skips orphans)', () => {
    const result = item('tool_result', { call_id: 'call-9', ok: true, preview: 'x' });
    // A `tool_result` that is still in progress has no result to show.
    expect(projectFrame(frame(8, 'item_started', { item: result }))).toEqual([]);
  });

  it('passes the tool_result artifact through to the result event', () => {
    const artifact = {
      type: 'chart_annotation',
      op: 'add',
      chart_id: 'GOOGL:1day',
      annotations: [{ annotation_id: 'ann-1', type: 'price_line', price: 205 }],
    };
    const result = item('tool_result', { call_id: 'call-1', ok: true, preview: '已画 1 条', artifact });
    const [event] = projectFrame(frame(10, 'item_completed', { item: result }));

    expect(event).toMatchObject({ event: 'tool_call_result', tool_call_id: 'call-1', artifact });
  });

  it('marks a cancelled result as a failure carrying the preview', () => {
    // The engine synthesizes `ToolResult{ok:false, preview:"已取消（user）"}` for
    // a call the stop swallowed (the "no dangling tool call" invariant).
    const cancelled = item('tool_result', { call_id: 'call-2', ok: false, preview: '已取消（user）' });
    const [event] = projectFrame(frame(9, 'item_completed', { item: cancelled }));
    expect(event).toMatchObject({
      event: 'tool_call_result',
      tool_call_id: 'call-2',
      content: '已取消（user）',
      status: 'error',
    });
  });
});

describe('approval: item → interrupt', () => {
  const approval = item('approval_request', {
    reason: '需要确认 mcp__broker__place_order',
    payload: { symbol: 'AAPL', qty: 1 },
    decision: null,
  }, { id: 'ap-1', status: 'started' });

  it('carries the action kind, tool name and approval id of a roostbot item', () => {
    // The wire item now names the tool and the action kind; both are what let a
    // builtin tool (no `mcp__` name) reach a card court, and the item id is the
    // row `POST /approvals/{id}/answer` settles.
    const shaped = item('approval_request', {
      kind: 'tool_approval',
      reason: '需要确认 publish_artifact',
      action: 'publish_artifact',
      payload: { path: '/tmp/report.md' },
      tool_call_id: 'call_00_1',
      decision: null,
    }, { id: '3f0a6a2e-0000-4000-8000-000000000001', status: 'started' });
    const [event] = projectFrame(frame(101, 'item_started', { item: shaped }));
    expect(event).toMatchObject({
      event: 'interrupt',
      interrupt_id: '3f0a6a2e-0000-4000-8000-000000000001',
      kind: 'tool_approval',
      action_requests: [{
        name: 'publish_artifact',
        args: { path: '/tmp/report.md' },
        tool_call_id: 'call_00_1',
        approval_id: '3f0a6a2e-0000-4000-8000-000000000001',
      }],
    });
  });

  it('is an interrupt keyed by the item id, with one action request', () => {
    const events = projectFrame(frame(10, 'item_completed', { item: approval }));
    expect(events).toHaveLength(1);
    expect(events[0]).toMatchObject({
      event: 'interrupt',
      interrupt_id: 'ap-1',
      role: 'assistant',
      action_requests: [{
        // The tool name has to be recovered from the reason: our item drops it.
        name: 'mcp__broker__place_order',
        args: { symbol: 'AAPL', qty: 1 },
        description: '需要确认 mcp__broker__place_order',
      }],
    });
  });

  it('passes a HITL payload through with its own type', () => {
    const question = item('approval_request', {
      reason: '需要用户选择',
      payload: { type: 'ask_user_question', question: '哪一份？', options: ['A', 'B'] },
      decision: null,
    }, { id: 'ap-2' });
    const [event] = projectFrame(frame(11, 'item_started', { item: question }));
    const requests = event.action_requests as Record<string, unknown>[];
    expect(requests[0]).toMatchObject({
      type: 'ask_user_question', question: '哪一份？', options: ['A', 'B'],
    });
  });

  it('stays quiet once the approval is answered', () => {
    const answered = { ...approval, decision: 'approve' };
    expect(projectFrame(frame(12, 'item_updated', { item: answered }))).toEqual([]);
  });
});

describe('user message and turn end', () => {
  it('projects a stored user message', () => {
    const [event] = projectFrame(frame(13, 'item_completed', { item: item('user_message', { text: 'hi' }) }));
    expect(event).toMatchObject({ event: 'user_message', content: 'hi' });
  });

  it('closes a completed turn with finish', () => {
    const [event] = projectFrame(frame(14, 'turn_completed', { turn_id: 'turn-1', status: 'completed', error: null }));
    expect(event).toMatchObject({ event: 'finish', finish_reason: 'stop' });
  });

  it('closes a cancelled turn as stopped', () => {
    const [event] = projectFrame(frame(15, 'turn_completed', { turn_id: 'turn-1', status: 'cancelled', error: null }));
    expect(event).toMatchObject({ event: 'finish', finish_reason: 'stopped' });
  });

  it('reports a failed turn as an error instead of a finish', () => {
    const events = projectFrame(frame(16, 'turn_completed', { status: 'failed', error: 'upstream 500' }));
    expect(events).toHaveLength(1);
    expect(events[0]).toMatchObject({ event: 'error', error: 'upstream 500' });
  });
});

describe('retry: recovery advice for a failed attempt', () => {
  const retryFrame = () => frame(17, 'retry', {
    error_type: 'upstream_error',
    message: 'temporary upstream failure',
    auto_retry: true,
    retry_count: 1,
    max_retries: 3,
    recovery: 'retry',
  });

  it('projects the advice with the fields the stream handler reads', () => {
    const [event] = projectFrame(retryFrame());
    expect(event).toMatchObject({
      event: 'retry',
      run_id: RUN_ID,
      error_type: 'upstream_error',
      message: 'temporary upstream failure',
      auto_retry: true,
      retry_count: 1,
      max_retries: 3,
      recovery: 'retry',
    });
    // The run a retry is pinned to comes from the frame, and the event is
    // ordered by the run's seq like every other frame.
    expect(typeof event._eventId).toBe('number');
  });

  it('reads a frame that names no auto retry as advice only the user can take', () => {
    const [event] = projectFrame(frame(18, 'retry', {
      message: 'failed', auto_retry: false, recovery: 'retry',
    }));
    expect(event).toMatchObject({ event: 'retry', auto_retry: false, recovery: 'retry' });
  });
});

describe('inbox splice', () => {
  it('opens a steering continuation for a steered message', () => {
    const [event] = projectFrame(frame(17, 'inbox_spliced', {
      inbox_id: 'ib-1', kind: 'steer', disposition: 'steered',
    }));
    expect(event).toMatchObject({ event: 'steering_delivered', messages: [] });
  });

  it('says nothing for a queued one, which no turn has taken yet', () => {
    expect(projectFrame(frame(18, 'inbox_spliced', { inbox_id: 'ib-2', kind: 'queue', disposition: 'queued' }))).toEqual([]);
  });
});

describe('forward compatibility', () => {
  it('ignores an unknown notification type', () => {
    expect(projectFrame(frame(19, 'brand_new_notification', { whatever: 1 }))).toEqual([]);
  });

  it('ignores an unknown item kind', () => {
    expect(projectFrame(frame(20, 'item_completed', { item: item('future_kind', { payload: 1 }) }))).toEqual([]);
  });

  it('survives a malformed frame instead of throwing', () => {
    expect(projectFrame({} as never)).toEqual([]);
    expect(projectFrame(undefined as never)).toEqual([]);
    // A frame whose item is not an object draws nothing.
    expect(projectFrame(frame(21, 'item_started', { item: 'nope' as unknown as never }))).toEqual([]);
  });

  it('does not emit the three events it has no facts for', () => {
    const everything = names([
      frame(22, 'turn_started', { turn_id: 't' }),
      frame(23, 'item_completed', { item: item('agent_message', { text: 'x' }) }),
      frame(24, 'turn_completed', { status: 'completed', error: null }),
    ]);
    expect(everything).not.toContain('provenance');
    expect(everything).not.toContain('task_steering_accepted');
    expect(everything).not.toContain('model_fallback');
    expect(everything).not.toContain('thread_created');
  });
});

/**
 * issue #306: the backend forwards a spawned child's frames on the **parent
 * run's** SSE. Each event must carry `agent = "task:<sa-id>"`, which is the only
 * thing the live router uses to send it to the task lane instead of the main
 * transcript; the envelope (`seq`/`run_id`/`thread_id`) stays the parent run's.
 */
const SUBAGENT = 'task:sa-1a2b3c4d';

describe('subagent frames: forwarded on the parent run', () => {
  const started = () => frame(30, 'subagent_started', {
    agent: SUBAGENT,
    parent_run_id: RUN_ID,
    child_thread_id: 'child-thread-1',
    child_run_id: 'child-run-1',
    role: 'research',
    title: '查估值',
    tool_call_id: 'call-spawn',
  });

  it('projects subagent_started with the fields that create the card and link the call', () => {
    const [event] = projectFrame(started());
    expect(event).toMatchObject({
      event: 'subagent_started',
      agent: SUBAGENT,
      child_thread_id: 'child-thread-1',
      child_run_id: 'child-run-1',
      role: 'research',
      title: '查估值',
      tool_call_id: 'call-spawn',
      thread_id: THREAD_ID,
    });
    // Parent run's seq: the child's frames are ordered by the stream they ride.
    expect(event._eventId).toBe(30);
    expect(event._cursor).toMatch(/^run:.+#30$/);
  });

  it('projects subagent_tool_call as a task-lane tool row', () => {
    const [event] = projectFrame(frame(31, 'subagent_tool_call', {
      agent: SUBAGENT,
      item: item('tool_call', { call_id: 'c-1', name: 'web_search', args: { q: 'AAPL' } }, { id: 'tc-1', status: 'started' }),
    }));
    expect(event).toMatchObject({
      event: 'tool_calls',
      agent: SUBAGENT,
      tool_calls: [{ id: 'c-1', name: 'web_search', args: { q: 'AAPL' } }],
    });
  });

  it('projects subagent_tool_result as a task-lane result (failure keeps its status)', () => {
    const ok = projectFrame(frame(32, 'subagent_tool_result', {
      agent: SUBAGENT,
      item: item('tool_result', { call_id: 'c-1', ok: true, preview: '3 hits' }, { id: 'tr-1' }),
    }));
    expect(ok[0]).toMatchObject({ event: 'tool_call_result', agent: SUBAGENT, tool_call_id: 'c-1', content: '3 hits', status: 'success' });

    const bad = projectFrame(frame(33, 'subagent_tool_result', {
      agent: SUBAGENT,
      item: item('tool_result', { call_id: 'c-2', ok: false, preview: 'boom' }, { id: 'tr-2' }),
    }));
    expect(bad[0]).toMatchObject({ event: 'tool_call_result', agent: SUBAGENT, tool_call_id: 'c-2', status: 'error' });
  });

  it('maps agent_message start/delta/complete like the main lane (no repeated full text)', () => {
    const start = projectFrame(frame(34, 'subagent_message', {
      agent: SUBAGENT, item_id: 'm-1', kind: 'agent_message', phase: 'start', delta: '',
    }));
    const delta = projectFrame(frame(35, 'subagent_message', {
      agent: SUBAGENT, item_id: 'm-1', kind: 'agent_message', phase: 'delta', delta: '查一下',
    }));
    const complete = projectFrame(frame(36, 'subagent_message', {
      agent: SUBAGENT, item_id: 'm-1', kind: 'agent_message', phase: 'complete', delta: '查一下',
    }));

    expect(start).toEqual([]);
    expect(delta).toEqual([expect.objectContaining({
      event: 'message_chunk', agent: SUBAGENT, content_type: 'text', content: '查一下',
    })]);
    // complete carries the accumulated text; emitting it would double the reply.
    expect(complete).toEqual([expect.objectContaining({
      event: 'message_chunk', agent: SUBAGENT, content_type: 'text', content: '', finish_reason: 'stop',
    })]);
  });

  it('maps reasoning start/delta/complete without repeating the snapshot', () => {
    const start = projectFrame(frame(37, 'subagent_message', {
      agent: SUBAGENT, item_id: 'r-1', kind: 'reasoning', phase: 'start', delta: 'bond markets…',
    }));
    const delta = projectFrame(frame(38, 'subagent_message', {
      agent: SUBAGENT, item_id: 'r-1', kind: 'reasoning', phase: 'delta', delta: 'more',
    }));
    const complete = projectFrame(frame(39, 'subagent_message', {
      agent: SUBAGENT, item_id: 'r-1', kind: 'reasoning', phase: 'complete', delta: 'bond markets… more',
    }));

    expect(start.map((e) => [e.content_type, e.content])).toEqual([
      ['reasoning_signal', 'start'],
      ['reasoning', 'bond markets…'],
    ]);
    expect(delta).toEqual([expect.objectContaining({ content_type: 'reasoning', content: 'more', agent: SUBAGENT })]);
    expect(complete).toEqual([expect.objectContaining({ content_type: 'reasoning_signal', content: 'complete', agent: SUBAGENT })]);
    for (const event of [...start, ...delta, ...complete]) expect(event.agent).toBe(SUBAGENT);
  });

  it('projects subagent_status and subagent_done with usage', () => {
    const running = projectFrame(frame(40, 'subagent_status', {
      agent: SUBAGENT, parent_run_id: RUN_ID, status: 'running',
    }));
    expect(running[0]).toMatchObject({ event: 'subagent_status', agent: SUBAGENT, status: 'running' });
    expect(running[0].error).toBeUndefined();

    const failed = projectFrame(frame(41, 'subagent_status', {
      agent: SUBAGENT, status: 'failed', error: '模型超时',
    }));
    expect(failed[0]).toMatchObject({ event: 'subagent_status', agent: SUBAGENT, status: 'failed', error: '模型超时' });

    const done = projectFrame(frame(42, 'subagent_done', {
      agent: SUBAGENT,
      status: 'completed',
      summary: '查完了',
      usage: { input_tokens: 10, output_tokens: 5, cache_read_tokens: 2, cache_write_tokens: 1 },
    }));
    expect(done[0]).toMatchObject({
      event: 'subagent_done',
      agent: SUBAGENT,
      status: 'completed',
      summary: '查完了',
      usage: { input_tokens: 10, output_tokens: 5 },
    });
  });

  it('drops a subagent frame that names no agent (it cannot be routed)', () => {
    expect(projectFrame(frame(43, 'subagent_status', { status: 'running' }))).toEqual([]);
    expect(projectFrame(frame(44, 'subagent_started', { title: 'x' }))).toEqual([]);
  });

  it('ignores an unknown subagent item kind / phase instead of inventing content', () => {
    expect(projectFrame(frame(45, 'subagent_message', {
      agent: SUBAGENT, item_id: 'p-1', kind: 'plan', phase: 'start', delta: 'x',
    }))).toEqual([]);
    expect(projectFrame(frame(46, 'subagent_message', {
      agent: SUBAGENT, item_id: 'm-1', kind: 'agent_message', phase: 'teleported', delta: 'x',
    }))).toEqual([]);
  });
});

describe('user message images', () => {
  const image = {
    id: '019a-image',
    media_type: 'image/jpeg',
    path: '.agents/uploads/019a-image.jpg',
    url: '/api/v1/workspaces/ws-1/files/download?path=.agents/uploads/019a-image.jpg',
    description: '',
  };

  it('carries the image reference on the live event too', () => {
    const [event] = projectFrame(frame(21, 'item_completed', {
      item: item('user_message', { text: '看这张图', images: [image] }),
    }));
    expect(event).toMatchObject({
      event: 'user_message',
      content: '看这张图',
      metadata: {
        attachments: [{
          name: '019a-image.jpg',
          type: 'image/jpeg',
          path: image.path,
          url: image.url,
        }],
      },
    });
  });

  it('stays silent for the empty image list the wire omits', () => {
    const [event] = projectFrame(frame(22, 'item_completed', { item: item('user_message', { text: 'hi' }) }));
    expect(event).toMatchObject({ event: 'user_message', content: 'hi' });
    expect(event.metadata).toBeUndefined();
  });
});

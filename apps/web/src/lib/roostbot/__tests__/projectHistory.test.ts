// @vitest-environment node
/**
 * `projectHistory`: our stored items → the same event sequence a live turn
 * produces, so a refresh rebuilds the transcript through one handler chain.
 *
 * The assertions are about the **order** and the **envelope**
 * (`turn_index` / `role`), because that is what the replay handler
 * (`session/history/replayHistory.ts`) keys its bubbles on.
 */
import { describe, expect, it } from 'vitest';
import { projectHistory } from '../projectHistory';
import { storedItem } from './fixtures';

/** One turn of a real transcript: user, reply, a tool pair, the closing reply. */
const items = [
  storedItem(1, 'user_message', { text: 'hi' }, { id: 'u1', turn_id: 'turn-1' }),
  storedItem(2, 'agent_message', { text: 'let me look' }, { id: 'a1', turn_id: 'turn-1' }),
  storedItem(3, 'tool_call', { call_id: 'call-1', name: 'web_search', args: { q: 'rust' } }, { id: 'tc1', turn_id: 'turn-1' }),
  storedItem(4, 'tool_result', { call_id: 'call-1', ok: true, preview: '3 hits' }, { id: 'tr1', turn_id: 'turn-1' }),
  storedItem(5, 'agent_message', { text: 'done' }, { id: 'a2', turn_id: 'turn-1' }),
  storedItem(6, 'user_message', { text: 'again' }, { id: 'u2', turn_id: 'turn-2' }),
  storedItem(7, 'agent_message', { text: 'ok' }, { id: 'a3', turn_id: 'turn-2' }),
];

describe('history: the event sequence', () => {
  const events = projectHistory(items, 'thread-1');

  it('opens with metadata and closes with finish', () => {
    expect(events[0]).toMatchObject({ event: 'metadata', thread_id: 'thread-1' });
    expect(events[events.length - 1]).toMatchObject({ event: 'finish', finish_reason: 'stop' });
  });

  it('keeps the transcript order: user → assistant → tool call → result → assistant', () => {
    expect(events.slice(1, -1).map((e) => e.event)).toEqual([
      'user_message',
      'message_chunk',
      'tool_calls',
      'tool_call_result',
      'message_chunk',
      'user_message',
      'message_chunk',
    ]);
  });

  it('numbers the turns, and stamps every event with its own seq', () => {
    const body = events.slice(1, -1);
    expect(body.map((e) => e.turn_index)).toEqual([1, 1, 1, 1, 1, 2, 2]);
    expect(body.map((e) => e._eventId)).toEqual([1, 2, 3, 4, 5, 6, 7]);
  });

  it('carries the roles each handler branch requires', () => {
    const [user, chunk, call, result] = events.slice(1, 5);
    expect(user).toMatchObject({ role: 'user', content: 'hi' });
    // The replay processor only reads a `message_chunk` whose role is assistant.
    expect(chunk).toMatchObject({ role: 'assistant', content_type: 'text', content: 'let me look' });
    expect(call).toMatchObject({ role: 'assistant', tool_calls: [{ id: 'call-1', name: 'web_search', args: { q: 'rust' } }] });
    expect(result).toMatchObject({ role: 'tool', tool_call_id: 'call-1', status: 'success', content: '3 hits' });
  });

  it('pairs every call with its result, in order', () => {
    const calls = events.filter((e) => e.event === 'tool_calls');
    const results = events.filter((e) => e.event === 'tool_call_result');
    expect(calls).toHaveLength(results.length);
    calls.forEach((_, i) => {
      expect((calls[i].tool_calls as { id: string }[])[0].id).toBe(results[i].tool_call_id);
      // A result after its call, never before: the handler skips orphan results.
      expect(events.indexOf(results[i] as never)).toBeGreaterThan(events.indexOf(calls[i] as never));
    });
  });

  it('sorts by seq, not by the array it was handed', () => {
    const shuffled = [items[4], items[1], items[0], items[3], items[2], items[5], items[6]];
    expect(projectHistory(shuffled, 'thread-1')).toEqual(events);
  });
});

describe('history: shapes the live stream also produces', () => {
  it('opens a reasoning block, fills it once and closes it', () => {
    const events = projectHistory([
      storedItem(1, 'user_message', { text: 'hi' }),
      storedItem(2, 'reasoning', { text: 'thinking…' }, { id: 'r1' }),
      storedItem(3, 'agent_message', { text: 'answer' }, { id: 'a1' }),
    ], 'thread-1');
    expect(events.filter((e) => e.event === 'message_chunk').map((e) => [e.content_type, e.content])).toEqual([
      ['reasoning_signal', 'start'],
      ['reasoning', 'thinking…'],
      ['reasoning_signal', 'complete'],
      ['text', 'answer'],
    ]);
  });

  it('renders a pending approval as an interrupt and skips the answered one', () => {
    const events = projectHistory([
      storedItem(1, 'user_message', { text: 'buy it' }),
      storedItem(2, 'approval_request', {
        reason: '需要确认 mcp__broker__place_order', payload: { qty: 1 }, decision: null,
      }, { id: 'ap-1' }),
      storedItem(3, 'approval_request', {
        reason: '需要确认 mcp__broker__place_order', payload: { qty: 1 }, decision: 'approve',
      }, { id: 'ap-2' }),
      storedItem(4, 'tool_call', { call_id: 'c1', name: 'mcp__broker__place_order', args: { qty: 1 } }),
      storedItem(5, 'tool_result', { call_id: 'c1', ok: true, preview: 'placed' }),
    ], 'thread-1');
    const interrupts = events.filter((e) => e.event === 'interrupt');
    expect(interrupts).toHaveLength(1);
    expect(interrupts[0]).toMatchObject({ interrupt_id: 'ap-1', turn_index: 1 });
  });

  it('replays a tool result artifact for the inline chart card', () => {
    const artifact = {
      type: 'chart_annotation',
      op: 'add',
      chart_id: 'GOOGL:1day',
      annotations: [{ annotation_id: 'ann-1', type: 'price_line', price: 205 }],
    };
    const events = projectHistory([
      storedItem(1, 'user_message', { text: '标一下 205' }),
      storedItem(2, 'tool_call', { call_id: 'c1', name: 'draw_chart_annotation', args: {} }),
      storedItem(3, 'tool_result', { call_id: 'c1', ok: true, preview: '已画 1 条', artifact }),
    ], 'thread-1');

    expect(events.find((e) => e.event === 'tool_call_result')).toMatchObject({
      tool_call_id: 'c1', artifact,
    });
  });

  /**
   * A delivered artifact is a stored `ItemKind::Artifact` item, not a
   * `tool_result`. Before #184 the projection had no `artifact` case for it, so
   * an inline widget or a preview card that rendered live simply vanished on
   * reload — the replay handler branches existed, but nothing ever fed them.
   */
  describe('stored artifact items', () => {
    it('replays an inline widget as an artifact event', () => {
      const events = projectHistory([
        storedItem(1, 'user_message', { text: '画一下' }, { turn_id: 'turn-1' }),
        storedItem(2, 'artifact', {
          artifact_type: 'html_widget',
          artifact_id: 'widget_019a1b2c',
          payload: { type: 'html_widget', html: '<div>hi</div>', title: 'Revenue mix' },
        }, { turn_id: 'turn-1' }),
      ], 'thread-1');
      const artifact = events.find((e) => e.event === 'artifact');
      expect(artifact).toMatchObject({
        artifact_type: 'html_widget',
        artifact_id: 'widget_019a1b2c',
        turn_index: 1,
        payload: { html: '<div>hi</div>', title: 'Revenue mix' },
      });
    });

    it('replays a preview_url artifact so the panel reopens', () => {
      const events = projectHistory([
        storedItem(1, 'user_message', { text: '起个 dashboard' }, { turn_id: 'turn-1' }),
        storedItem(2, 'artifact', {
          artifact_type: 'preview_url',
          artifact_id: 'preview_8050',
          payload: { type: 'preview_url', port: 8050, title: 'App on port 8050', command: 'bash start.sh' },
        }, { turn_id: 'turn-1' }),
      ], 'thread-1');
      expect(events.find((e) => e.event === 'artifact')).toMatchObject({
        artifact_type: 'preview_url',
        payload: { port: 8050, command: 'bash start.sh' },
      });
    });

    it('does not replay the artifacts that have their own channel', () => {
      // `todo_update` / `command_output` come from their own items; replaying
      // them here would draw the card twice.
      const events = projectHistory([
        storedItem(1, 'user_message', { text: 'go' }, { turn_id: 'turn-1' }),
        storedItem(2, 'artifact', {
          artifact_type: 'todo_update', artifact_id: 'p1', payload: { todos: [] },
        }, { turn_id: 'turn-1' }),
        storedItem(3, 'artifact', {
          artifact_type: 'command_output', artifact_id: 'c1', payload: {},
        }, { turn_id: 'turn-1' }),
        storedItem(4, 'artifact', { artifact_type: '', artifact_id: 'x', payload: {} }, { turn_id: 'turn-1' }),
      ], 'thread-1');
      expect(events.filter((e) => e.event === 'artifact')).toHaveLength(0);
    });
  });

  it('keeps a cancelled call visible as a failed result', () => {    const events = projectHistory([
      storedItem(1, 'user_message', { text: 'go' }),
      storedItem(2, 'tool_call', { call_id: 'c1', name: 'run_command', args: { cmd: 'ls' } }),
      storedItem(3, 'tool_result', { call_id: 'c1', ok: false, preview: '已取消（user）' }),
    ], 'thread-1');
    expect(events.find((e) => e.event === 'tool_call_result')).toMatchObject({
      tool_call_id: 'c1', status: 'error', content: '已取消（user）',
    });
  });

  it('opens a turn head when a page cut it off, and draws nothing for it', () => {
    // A second page can start mid-turn: the reply's items are there, its user
    // message is not. The replay handler needs the opener to create the pair.
    const events = projectHistory([storedItem(9, 'agent_message', { text: 'tail' }, { turn_id: 'turn-9' })], 'thread-1');
    expect(events.slice(1, -1).map((e) => e.event)).toEqual(['user_message', 'message_chunk']);
    expect(events[1]).toMatchObject({ content: '', turn_index: 1 });
  });

  it('is empty-safe: a thread with no items still opens and closes', () => {
    expect(projectHistory([], 'thread-1').map((e) => e.event)).toEqual(['metadata', 'finish']);
  });
});

describe('history: user screenshots', () => {
  const image = {
    id: '019a-image',
    media_type: 'image/png',
    path: '.agents/uploads/019a-image.png',
    url: '/api/v1/workspaces/ws-1/files/download?path=.agents/uploads/019a-image.png',
    description: 'GOOGL 1D 图表',
    width: 1280,
    height: 720,
  };

  it('passes an image reference through as the bubble attachment', () => {
    const events = projectHistory([
      storedItem(1, 'user_message', { text: '看这张图', images: [image] }, { turn_id: 'turn-1' }),
    ], 'thread-1');
    const user = events.find((e) => e.event === 'user_message');
    expect(user).toMatchObject({
      content: '看这张图',
      role: 'user',
      metadata: {
        attachments: [{
          name: 'GOOGL 1D 图表',
          type: 'image/png',
          path: image.path,
          url: image.url,
          id: image.id,
          description: image.description,
          width: 1280,
          height: 720,
        }],
      },
    });
  });

  it('leaves a text-only message without an attachment list', () => {
    const events = projectHistory([
      storedItem(1, 'user_message', { text: 'hi' }, { turn_id: 'turn-1' }),
    ], 'thread-1');
    const user = events.find((e) => e.event === 'user_message');
    expect(user?.metadata).toBeUndefined();
  });

  it('drops a reference with no readable location, and keeps the rest', () => {
    const events = projectHistory([
      storedItem(1, 'user_message', {
        text: '看图',
        images: [{ id: 'gone', media_type: 'image/png', path: '', url: '' }, image],
      }, { turn_id: 'turn-1' }),
    ], 'thread-1');
    const attachments = (events.find((e) => e.event === 'user_message')?.metadata as {
      attachments: Array<Record<string, unknown>>;
    }).attachments;
    expect(attachments).toHaveLength(1);
    expect(attachments[0].id).toBe('019a-image');
  });
});

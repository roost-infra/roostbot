// @vitest-environment node
import { describe, expect, it } from 'vitest';
import { storedItem } from '@/lib/roostbot/__tests__/fixtures';
import { applyFrame, emptySource, overlayItems } from '../source';
import { projectTrajectory, recordsInSelection } from '../project';
import { frame } from '@/lib/roostbot/__tests__/fixtures';
import { clampDomain, domainOf, formatDurationMs, indexAt, marksOf, visibleRange, zoomDomain } from '../overview';

describe('projectTrajectory', () => {
  const items = [
    storedItem(1, 'user_message', { text: 'hi' }, { id: 'u1', turn_id: 'turn-1' }),
    storedItem(2, 'agent_message', { text: 'looking' }, { id: 'a1', turn_id: 'turn-1' }),
    storedItem(3, 'tool_call', { call_id: 'call-1', name: 'web_search', args: { q: 'rust' } }, { id: 'tc1', turn_id: 'turn-1' }),
    storedItem(4, 'reasoning', { text: 'think' }, { id: 'r1', turn_id: 'turn-1' }),
    storedItem(5, 'tool_result', { call_id: 'call-1', ok: true, preview: '3 hits' }, { id: 'tr1', turn_id: 'turn-1' }),
    storedItem(6, 'compaction', { strategy: 'summary', tokens_before: 1000, tokens_after: 200, dropped_turns: 2 }, { id: 'c1', turn_id: 'turn-1' }),
    storedItem(7, 'provider_opaque', { blocks: [] }, { id: 'p1', turn_id: 'turn-1' }),
    storedItem(8, 'user_message', { text: 'again' }, { id: 'u2', turn_id: 'turn-2' }),
  ];

  it('groups a turn, pairs a tool with its result, and skips internal rows', () => {
    const model = projectTrajectory(items);
    expect(model.turns.map((turn) => turn.index)).toEqual([1, 2]);
    const kinds = model.turns[0].records.map((record) => record.kind);
    expect(kinds).toEqual(['user', 'assistant', 'tool', 'reasoning', 'compaction']);
    const tool = model.turns[0].records[2];
    expect(tool.title).toBe('web_search');
    expect(tool.input).toBe('{"q":"rust"}');
    expect(tool.output).toBe('3 hits');
    expect(tool.inProgress).toBe(false);
    expect(tool.startedAtMs).toBeUndefined();
    expect(tool.durationMs).toBeUndefined();
    const compaction = model.turns[0].records[4];
    expect(compaction.preview).toContain('1000');
    expect(compaction.output).toBe('tokens_after 200');
  });

  it('leaves timing blank when the item recorded none', () => {
    const [user] = projectTrajectory(items).records;
    expect(user.startedAtMs).toBeUndefined();
    expect(user.endedAtMs).toBeUndefined();
    expect(user.durationMs).toBeUndefined();
  });

  it('keeps a recorded start on an in-progress call and does not invent a duration', () => {
    const open = storedItem(1, 'tool_call', {
      call_id: 'call-2',
      name: 'bash',
      args: { cmd: 'ls' },
      created_at: '2026-12-12T00:00:00.000Z',
      finished_at: '2026-12-12T00:00:05.000Z',
      duration_ms: 5000,
    }, { id: 'tc', turn_id: 'turn-1', status: 'started' });
    const [tool] = projectTrajectory([open]).records;
    expect(tool.inProgress).toBe(true);
    expect(tool.startedAtMs).toBe(Date.parse('2026-12-12T00:00:00.000Z'));
    expect(tool.endedAtMs).toBeUndefined();
    expect(tool.durationMs).toBeUndefined();
  });

  it('uses a recorded start and end on a settled record', () => {
    const done = storedItem(1, 'agent_message', {
      text: 'ok',
      started_at: 1_000,
      finished_at: 1_400,
    }, { id: 'a', turn_id: 'turn-1' });
    const [row] = projectTrajectory([done]).records;
    expect(row.inProgress).toBe(false);
    expect(row.startedAtMs).toBe(1_000);
    expect(row.endedAtMs).toBe(1_400);
    expect(row.durationMs).toBe(400);
  });

  it('nests a subagent under its call and only spans a run that recorded both bounds', () => {
    const call = storedItem(1, 'tool_call', { call_id: 'call-1', name: 'spawn_agent', args: {} }, { id: 'tc', turn_id: 'turn-1' });
    const open = projectTrajectory([call], new Map(), [{
      callId: 'call-1',
      messages: [{
        id: 'm1',
        role: 'assistant',
        content: 'working',
        toolCallProcesses: {
          inner: { toolName: 'read_file', isInProgress: true, isComplete: false, order: 1, toolCall: { args: { path: 'a.ts' } }, toolCallResult: null },
        },
      }],
      startedAtMs: 5_000,
      tokenUsage: { input: 10, output: 4 },
    }]);
    expect(open.records.map((record) => record.title)).toEqual(['spawn_agent', 'assistant', 'read_file']);
    expect(open.records[0].startedAtMs).toBe(5_000);
    expect(open.records[0].durationMs).toBeUndefined();
    expect(open.records[0].usage).toEqual({ inputTokens: 10, outputTokens: 4, scope: 'subagent' });
    expect(open.records[2].inProgress).toBe(true);
    expect(open.records[2].durationMs).toBeUndefined();
    expect(open.records[2].depth).toBe(1);

    const closed = projectTrajectory([call], new Map(), [{
      callId: 'call-1',
      messages: [],
      startedAtMs: 5_000,
      finishedAtMs: 8_000,
    }]);
    expect(closed.records[0].durationMs).toBe(3_000);
    expect(closed.records[0].endedAtMs).toBe(8_000);
  });

  it('attaches turn usage from the frame and does not copy it onto a row duration', () => {
    const usage = new Map([['turn-1', { inputTokens: 20, outputTokens: 5, modelMs: 2500 }]]);
    const model = projectTrajectory([
      storedItem(1, 'user_message', { text: 'hi' }, { id: 'u', turn_id: 'turn-1' }),
    ], usage);
    expect(model.turns[0].usage?.modelMs).toBe(2500);
    expect(model.records[0].durationMs).toBeUndefined();
  });

  it('filters a time range to records that overlap it and drops rows with no clock', () => {
    const model = projectTrajectory([
      storedItem(1, 'user_message', { text: 'timed', started_at: 100, finished_at: 180 }, { id: 'u', turn_id: 'turn-1' }),
      storedItem(2, 'agent_message', { text: 'plain' }, { id: 'a', turn_id: 'turn-1' }),
    ]);
    const hit = recordsInSelection(model.records, { kind: 'time', startMs: 150, endMs: 160 });
    expect(hit.map((record) => record.id)).toEqual(['u']);
    const order = recordsInSelection(model.records, { kind: 'order', from: 1, to: 1 });
    expect(order.map((record) => record.id)).toEqual(['a']);
  });
});

describe('live frames', () => {
  it('appends deltas until the record settles, then ignores a replay', () => {
    let source = emptySource();
    source = applyFrame(source, frame(1, 'item_started', {
      item: { id: 'a1', turn_id: 'turn-1', status: 'started', type: 'agent_message', text: '' },
    }));
    source = applyFrame(source, frame(2, 'item_delta', { item_id: 'a1', delta: 'hel', kind: 'agent_message' }));
    source = applyFrame(source, frame(3, 'item_delta', { item_id: 'a1', delta: 'lo', kind: 'agent_message' }));
    expect(source.items.get('a1')?.text).toBe('hello');
    expect(source.items.get('a1')?.status).toBe('started');
    source = applyFrame(source, frame(4, 'item_completed', {
      item: { id: 'a1', turn_id: 'turn-1', status: 'completed', type: 'agent_message', text: 'hello' },
    }));
    source = applyFrame(source, frame(2, 'item_delta', { item_id: 'a1', delta: 'lo', kind: 'agent_message' }));
    source = applyFrame(source, frame(1, 'item_started', {
      item: { id: 'a1', turn_id: 'turn-1', status: 'started', type: 'agent_message', text: '' },
    }));
    expect(source.items.get('a1')?.text).toBe('hello');
    expect(source.items.get('a1')?.status).toBe('completed');
  });

  it('stores turn usage and treats model_ms 0 as unrecorded', () => {
    const source = applyFrame(emptySource(), frame(9, 'turn_completed', {
      turn_id: 'turn-1',
      status: 'completed',
      usage: { input_tokens: 8, output_tokens: 3, model_ms: 0, cache_read_tokens: 2 },
    }));
    expect(source.turnUsage.get('turn-1')).toEqual({
      inputTokens: 8,
      outputTokens: 3,
      cacheReadTokens: 2,
    });
    const missing = applyFrame(emptySource(), frame(9, 'turn_completed', { turn_id: 'turn-1', status: 'completed' }));
    expect(missing.turnUsage.size).toBe(0);
  });

  it('keeps a settled history row when a replay is still on item_started', () => {
    const history = [storedItem(4, 'agent_message', { text: 'final' }, { id: 'a1', turn_id: 'turn-1' })];
    const live = applyFrame(emptySource(), frame(1, 'item_started', {
      item: { id: 'a1', turn_id: 'turn-1', status: 'started', type: 'agent_message', text: '' },
    }));
    expect(overlayItems(history, live)[0]?.text).toBe('final');
    expect(overlayItems(history, live)[0]?.seq).toBe(4);
  });
});

describe('overview geometry', () => {
  it('places only recorded bounds and leaves a point when there is no end', () => {
    const model = projectTrajectory([
      storedItem(1, 'agent_message', { text: 'a', started_at: 10, finished_at: 30 }, { id: 'a', turn_id: 't' }),
      storedItem(2, 'tool_call', { call_id: 'c', name: 'bash', args: {}, created_at: 40 }, { id: 'b', turn_id: 't', status: 'started' }),
      storedItem(3, 'user_message', { text: 'c' }, { id: 'c', turn_id: 't' }),
    ]);
    const marks = marksOf(model.records);
    expect(domainOf(marks)).toEqual({ startMs: 10, endMs: 40 });
    expect(marks[1].startMs).toBe(40);
    expect(marks[1].endMs).toBeUndefined();
    expect(marks[2].startMs).toBeUndefined();
  });

  it('zooms inside the recorded domain and does not widen a single instant', () => {
    const full = { startMs: 0, endMs: 1000 };
    const zoomed = clampDomain(zoomDomain(full, 0.5, 0.25), full);
    expect(zoomed.endMs - zoomed.startMs).toBeCloseTo(500);
    expect(zoomed.startMs).toBeGreaterThanOrEqual(0);
    expect(clampDomain(zoomDomain({ startMs: 5, endMs: 5 }, 0.5, 0.5), { startMs: 5, endMs: 5 })).toEqual({ startMs: 5, endMs: 5 });
  });

  it('opens a long ledger on the tail', () => {
    expect(visibleRange(Number.POSITIVE_INFINITY, 100, 50, 36, 2)).toEqual({ start: 45, end: 50 });
    expect(indexAt(0, 100, 4)).toBe(0);
    expect(indexAt(99, 100, 4)).toBe(3);
    expect(formatDurationMs(2500)).toBe('2.5s');
    expect(formatDurationMs(Number.NaN)).toBe('');
  });
});

// @vitest-environment node
/**
 * `toolResult`: the single shape table both the live projector (`projectFrame`)
 * and history replay (`projectHistory`) call. The inline chart / market card
 * reads `proc.toolCallResult.artifact`, so the artifact must survive this
 * function; old results without one must keep the pre-fix event shape.
 */
import { describe, expect, it } from 'vitest';
import { toolResult } from '../events';
import { item } from './fixtures';

describe('toolResult: artifact passthrough', () => {
  it('carries the artifact object onto tool_call_result', () => {
    const artifact = {
      type: 'chart_annotation',
      op: 'add',
      chart_id: 'GOOGL:1day',
      annotations: [{ annotation_id: 'ann-1', type: 'price_line', price: 205 }],
    };
    const [event] = toolResult(item('tool_result', {
      call_id: 'c1', ok: true, preview: '已画 1 条', artifact,
    }));

    expect(event).toMatchObject({
      event: 'tool_call_result',
      tool_call_id: 'c1',
      status: 'success',
      content: '已画 1 条',
      artifact,
    });
  });

  it('omits the key for old results that have no artifact', () => {
    const [event] = toolResult(item('tool_result', {
      call_id: 'c1', ok: true, preview: '3 条',
    }));

    expect(event).toMatchObject({ event: 'tool_call_result', tool_call_id: 'c1' });
    expect(event).not.toHaveProperty('artifact');
  });
});

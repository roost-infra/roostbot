// @vitest-environment node
/**
 * A turn the user opened with a screenshot instead of words.
 *
 * The stored `user_message` carries `images` only; the projector turns those
 * into `metadata.attachments`, and the replay handler must still draw the
 * user's row for it. Before this, `turnOpenerRow` returned null on empty text
 * and a pure-image turn lost its opener entirely — the reply appeared with no
 * question above it and no thumbnail.
 *
 * The same path carries the negative cases: a reference with no readable
 * location (empty `path` *and* `url`) is not an attachment, so nothing is
 * drawn for it; one with only a workspace `path` is usable and is drawn.
 */
import { describe, it, expect, vi, beforeEach } from 'vitest';
import type { ChatMessage } from '@/types/chat';
import { projectHistory } from '@/lib/roostbot/projectHistory';
import { storedItem } from '@/lib/roostbot/__tests__/fixtures';

const api = vi.hoisted(() => ({ replayThreadHistory: vi.fn() }));

vi.mock('../../../utils/api', () => ({
  replayThreadHistory: api.replayThreadHistory,
}));

import { loadConversationHistory } from '../replayHistory';
import { buildRuntime, makeDeps } from './replayHarness';

const IMAGE = {
  id: '019a-image',
  media_type: 'image/png',
  path: '.agents/uploads/019a-image.png',
  url: '/api/v1/workspaces/ws-1/files/download?path=.agents/uploads/019a-image.png',
  description: 'GOOGL 1D 图表',
  width: 1280,
  height: 720,
};

/** One downloaded turn: the user's opener, then the reply. */
function turn(text: string, images: Array<Record<string, unknown>>) {
  return [
    storedItem(1, 'user_message', { text, images }, { id: 'u1', turn_id: 'turn-1' }),
    storedItem(2, 'agent_message', { text: '看到了。' }, { id: 'a1', turn_id: 'turn-1' }),
  ];
}

/** `replayThreadHistory` emits the flat events `projectHistory` builds (the
 *  same shape the live stream hands the handlers), not the `{event, data}`
 *  envelopes the other suites write by hand. */
async function replay(items: ReturnType<typeof turn>) {
  const { rt, read } = buildRuntime();
  api.replayThreadHistory.mockImplementation(
    async (_threadId: string, onEvent: (event: Record<string, unknown>) => void) => {
      for (const event of projectHistory(items, 'thread-1')) onEvent(event as unknown as Record<string, unknown>);
    },
  );
  await loadConversationHistory(rt, makeDeps());
  return read() as ChatMessage[];
}

beforeEach(() => vi.clearAllMocks());

describe('history replay: a user turn that is only screenshots', () => {
  it('draws the opener row for an image with no words', async () => {
    const messages = await replay(turn('', [IMAGE]));
    const user = messages.find((m) => m.role === 'user');

    expect(user).toBeDefined();
    expect(user).toMatchObject({ content: '', isHistory: true, turnIndex: 1 });
    expect(user!.attachments).toHaveLength(1);
    expect(user!.attachments![0]).toMatchObject({
      name: 'GOOGL 1D 图表',
      type: 'image/png',
      path: IMAGE.path,
      url: IMAGE.url,
    });
  });

  it('keeps both the words and the screenshots of a captioned turn', async () => {
    const messages = await replay(turn('看这张图', [IMAGE]));
    const user = messages.find((m) => m.role === 'user');

    expect(user).toMatchObject({ content: '看这张图', isHistory: true });
    expect(user!.attachments).toHaveLength(1);
  });

  it('draws every screenshot of a multi-image turn', async () => {
    const second = {
      id: '019a-image-2', media_type: 'image/jpeg', path: '.agents/uploads/019a-image-2.jpg',
      description: 'NVDA 分时', width: 720, height: 1280,
    };
    const messages = await replay(turn('', [IMAGE, second]));
    const attachments = messages.find((m) => m.role === 'user')!.attachments!;

    expect(attachments).toHaveLength(2);
    expect(attachments.map((a) => a.path)).toEqual([IMAGE.path, second.path]);
  });

  it('keeps a path-only reference, whose download url is empty', async () => {
    const pathOnly = { ...IMAGE, url: '' };
    const messages = await replay(turn('', [pathOnly]));
    const attachments = messages.find((m) => m.role === 'user')!.attachments!;

    expect(attachments).toHaveLength(1);
    expect(attachments[0]).toMatchObject({ path: IMAGE.path, url: '' });
  });

  it('draws no row for a reference with no readable location', async () => {
    const broken = { ...IMAGE, path: '', url: '' };
    const messages = await replay(turn('', [broken]));

    expect(messages.some((m) => m.role === 'user')).toBe(false);
    // The rest of the turn is still replayed.
    expect(messages.some((m) => m.role === 'assistant')).toBe(true);
  });
});

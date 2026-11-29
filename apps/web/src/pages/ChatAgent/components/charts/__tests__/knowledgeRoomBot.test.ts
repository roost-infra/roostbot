// @vitest-environment node
/**
 * The knowledge / room / bot readers: each tool's two payload shapes, and the
 * preview fallback that carries no rows.
 */
import { describe, expect, it, vi } from 'vitest';

// This module graph reaches the bars client, which loads `@/lib/supabase` and
// with it @supabase/realtime-js; that reads `window` at import and cannot load
// under a node environment. These tests cover pure readers, so the browser-only
// client is stubbed out rather than the pragma being dropped.
vi.mock('@/lib/supabase', () => ({ supabase: null }));
import {
  readBots,
  readKnowledgeNote,
  readKnowledgeNotes,
  readRoomMessages,
} from '../knowledgeRoomBot';

describe('readKnowledgeNotes', () => {
  it('reads the widget-facing `notes` list with titles and kinds', () => {
    const view = readKnowledgeNotes({
      type: 'knowledge_notes',
      path: 'research',
      notes: [
        { path: 'research/aapl.md', title: 'AAPL thesis', kind: 'file', updated: '2026-08-01T00:00:00Z' },
        { path: 'research/macro', kind: 'dir' },
      ],
    });

    expect(view).toMatchObject({ path: 'research', truncated: false });
    expect(view!.notes[0]).toMatchObject({ title: 'AAPL thesis', kind: 'file', updated: '2026-08-01T00:00:00Z' });
    // A folder has no title on the wire: its own name is what it is called.
    expect(view!.notes[1]).toMatchObject({ title: 'macro', kind: 'dir' });
  });

  it('reads the older `entries` key and a preview fallback', () => {
    expect(readKnowledgeNotes({ entries: [{ path: 'a.md' }] })!.notes).toHaveLength(1);
    expect(readKnowledgeNotes({ preview: '{"root":"knowledge"' })).toMatchObject({
      notes: [],
      preview: '{"root":"knowledge"',
    });
  });

  it('is null when there is nothing to draw', () => {
    expect(readKnowledgeNotes({})).toBeNull();
  });
});

describe('readKnowledgeNote', () => {
  it('reads the body, tags and truncation', () => {
    const view = readKnowledgeNote({
      path: 'research/aapl.md',
      title: 'AAPL',
      content: '# AAPL\ntext',
      tags: ['aapl', '', 3],
      truncated: true,
    });

    expect(view).toMatchObject({
      path: 'research/aapl.md',
      title: 'AAPL',
      content: '# AAPL\ntext',
      tags: ['aapl'],
      truncated: true,
    });
  });
});

describe('readRoomMessages', () => {
  const room = { room_id: 'room-1', name: 'Desk' };

  it('reads a log entry list under a nested room', () => {
    const view = readRoomMessages({
      room,
      entries: [
        { seq: 1, sender_type: 'user', content: 'What moved?' },
        { seq: 2, sender_type: 'bot', content: 'NVDA.' },
      ],
      latest_seq: 2,
    });

    expect(view).toMatchObject({ roomId: 'room-1', roomName: 'Desk', sent: false, latestSeq: 2 });
    expect(view!.messages.map((m) => m.sender)).toEqual(['user', 'bot']);
  });

  it('reads a post as sent, without inventing a log', () => {
    const view = readRoomMessages({ type: 'room_post', room_id: 'room-1', item_id: 'i-1', seq: 9 });

    expect(view).toMatchObject({ roomId: 'room-1', sent: true, seq: 9 });
    expect(view!.messages).toEqual([]);
  });
});

describe('readBots', () => {
  it('reads the list', () => {
    const view = readBots({
      bots: [
        { bot_id: 'b-1', name: 'Ada', role: 'analyst', status: 'active' },
        { name: '' },
      ],
    });

    expect(view!.bots).toEqual([{ botId: 'b-1', name: 'Ada', role: 'analyst', status: 'active' }]);
    expect(view!.created).toBeNull();
  });

  it('reads the one bot a create names', () => {
    expect(readBots({ type: 'bot_created', bot_id: 'b-2', name: 'Bo', status: 'active' })!.created)
      .toMatchObject({ botId: 'b-2', name: 'Bo', status: 'active' });
  });

  it('keeps a preview-only result readable', () => {
    expect(readBots({ type: 'bots', preview: '3 个 Bot：Ada、Bo、Cyd' })).toMatchObject({
      bots: [],
      preview: '3 个 Bot：Ada、Bo、Cyd',
    });
  });
});

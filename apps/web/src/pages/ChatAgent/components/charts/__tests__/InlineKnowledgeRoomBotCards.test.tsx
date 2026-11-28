// @vitest-environment jsdom
/**
 * The knowledge / room / bot cards: what a tool result becomes in the
 * transcript, and the preview fallback when the tool sent no artifact.
 */
import React from 'react';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, beforeAll, describe, expect, it } from 'vitest';
import { MemoryRouter, useLocation } from 'react-router';

import '@/test/domEnv';
import i18n, { initI18n } from '@/i18n';
import enUS from '@/locales/en-US.json';
import { cardArtifactOf } from '../InlineArtifactCards';
import {
  InlineBotCard,
  InlineKnowledgeNoteCard,
  InlineKnowledgeNotesCard,
  InlineRoomCard,
} from '../InlineKnowledgeRoomBotCards';

beforeAll(async () => {
  // The repo's vitest setup is not wired into a config yet; give this file
  // both catalogs synchronously so `t()` returns real strings.
  await initI18n({ 'en-US': { translation: enUS } });
  await i18n.changeLanguage('en-US');
});

afterEach(async () => {
  cleanup();
  await act(() => i18n.changeLanguage('en-US'));
});

function LocationProbe(): React.ReactElement {
  const location = useLocation();
  return <div data-testid="location">{location.pathname}{location.search}</div>;
}

function renderInRouter(ui: React.ReactElement) {
  return render(
    <MemoryRouter initialEntries={['/chat']}>
      {ui}
      <LocationProbe />
    </MemoryRouter>,
  );
}

describe('knowledge cards', () => {
  it('lists notes with their count, folding the excess', () => {
    const notes = Array.from({ length: 7 }, (_, i) => ({
      path: `research/note-${i + 1}.md`,
      title: `Note ${i + 1}`,
      kind: 'file',
    }));
    renderInRouter(
      <InlineKnowledgeNotesCard artifact={{ type: 'knowledge_notes', path: 'research', notes }} />,
    );

    expect(screen.getByText('Knowledge Base')).toBeInTheDocument();
    expect(screen.getByText('7 notes')).toBeInTheDocument();
    expect(screen.getByText('Note 5')).toBeInTheDocument();
    expect(screen.queryByText('Note 6')).not.toBeInTheDocument();
    expect(screen.getByText('+2 more notes')).toBeInTheDocument();
  });

  it('draws a note body and its tags', () => {
    renderInRouter(
      <InlineKnowledgeNoteCard
        artifact={{
          type: 'knowledge_note',
          path: 'research/aapl.md',
          title: 'AAPL thesis',
          content: '# AAPL thesis\n\nServices growth is the story.',
          tags: ['aapl', 'thesis'],
        }}
      />,
    );

    expect(screen.getByText('AAPL thesis')).toBeInTheDocument();
    expect(screen.getByText(/Services growth is the story/)).toBeInTheDocument();
    expect(screen.getByText('aapl')).toBeInTheDocument();
  });

  it('falls back to the preview text when the result carried no structure', () => {
    renderInRouter(
      <InlineKnowledgeNoteCard artifact={{ type: 'knowledge_note', preview: '{"path":"a.md"' }} />,
    );

    expect(screen.getByText('Knowledge Note')).toBeInTheDocument();
    expect(screen.getByText('{"path":"a.md"')).toBeInTheDocument();
  });
});

describe('room card', () => {
  const artifact = {
    type: 'room_messages',
    room: { room_id: 'room-1', name: 'Desk' },
    entries: [
      { seq: 1, sender_type: 'user', content: 'What moved?' },
      { seq: 2, sender_type: 'bot', content: 'NVDA broke out.' },
    ],
    latest_seq: 2,
  };

  it('shows the newest messages and jumps to the room', () => {
    renderInRouter(<InlineRoomCard artifact={artifact} />);

    expect(screen.getByText('Desk')).toBeInTheDocument();
    expect(screen.getByText('2 messages')).toBeInTheDocument();
    expect(screen.getByText('NVDA broke out.')).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: /Open room/ }));
    expect(screen.getByTestId('location')).toHaveTextContent('/rooms?room=room-1');
  });

  it('says a post was sent and still links back', () => {
    renderInRouter(
      <InlineRoomCard artifact={{ type: 'room_post', room_id: 'room-1', seq: 9, item_id: 'i-1' }} />,
    );

    expect(screen.getByText('Sent')).toBeInTheDocument();
    expect(screen.getByText('#9')).toBeInTheDocument();
    expect(screen.getByRole('button', { name: /Open room/ })).toBeInTheDocument();
  });
});

describe('bot cards', () => {
  it('lists bots, with each one\'s face, role and state', () => {
    renderInRouter(
      <InlineBotCard
        artifact={{
          type: 'bots',
          bots: [
            { bot_id: 'b-1', name: 'Ada', role: 'analyst', status: 'active' },
            { bot_id: 'b-2', name: 'Bo', role: 'analyst', status: 'paused' },
          ],
        }}
      />,
    );

    expect(screen.getByText('Bots')).toBeInTheDocument();
    expect(screen.getByText('2 bots')).toBeInTheDocument();
    expect(screen.getByText('Ada')).toBeInTheDocument();
    expect(screen.getByText('Paused')).toBeInTheDocument();
  });

  it('opens the bots list after a create', () => {
    renderInRouter(
      <InlineBotCard artifact={{ type: 'bot_created', bot_id: 'b-3', name: 'Cyd', status: 'active' }} />,
    );

    expect(screen.getByText('Cyd')).toBeInTheDocument();
    expect(screen.getByText('Created')).toBeInTheDocument();

    fireEvent.click(screen.getByRole('button', { name: /Open/ }));
    expect(screen.getByTestId('location')).toHaveTextContent('/settings?tab=bots');
  });
});

describe('cardArtifactOf', () => {
  it('keeps the tool\'s own artifact', () => {
    const artifact = { type: 'knowledge_notes', notes: [] };
    expect(cardArtifactOf('list_knowledge_notes', { artifact })).toBe(artifact);
  });

  it('parses a complete JSON preview and names its card type', () => {
    const content = JSON.stringify({ bots: [{ name: 'Ada' }], count: 1 });
    expect(cardArtifactOf('list_bots', { content })).toEqual({
      type: 'bots',
      bots: [{ name: 'Ada' }],
      count: 1,
    });
  });

  it('keeps a truncated preview as text', () => {
    expect(cardArtifactOf('read_knowledge_note', { content: '{"path":"a.md"' })).toEqual({
      type: 'knowledge_note',
      preview: '{"path":"a.md"',
    });
  });

  it('names a created bot from the call\'s arguments when the preview cannot', () => {
    expect(cardArtifactOf('create_bot', { content: '已创建 Ada（b-1）' }, { name: 'Ada' })).toEqual({
      type: 'bot_created',
      preview: '已创建 Ada（b-1）',
      name: 'Ada',
    });
  });

  it('is null for a tool this build has no preview card for', () => {
    expect(cardArtifactOf('get_quote', {})).toBeNull();
  });
});

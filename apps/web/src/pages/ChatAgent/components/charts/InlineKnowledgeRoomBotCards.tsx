import React from 'react';
import { useTranslation } from 'react-i18next';
import { useNavigate } from 'react-router';
import { BotMark } from '@/components/bots/BotMark';
import type { InlineCardProps } from './cardReaders';
import { TermCard, TermMore, TermStatus } from './TermCard';
import { TermTable } from './TermTable';
import {
  readBots,
  readKnowledgeNote,
  readKnowledgeNotes,
  readRoomMessages,
  type BotRowView,
  type RoomMessageRow,
} from './knowledgeRoomBot';

/** The rows a list card draws before it folds the rest into `+N MORE`. */
const MAX_INLINE = 5;
/** How much of a note's body the card shows before the detail panel. */
const NOTE_EXCERPT_CHARS = 320;

/**
 * The quiet line a card draws when the tool sent no structured payload: its
 * preview text. The result is still readable, and the card's own title says
 * what it is, rather than the transcript falling back to a raw JSON row.
 */
function PreviewLine({ value }: { value?: string }): React.ReactElement | null {
  const preview = value?.trim();
  if (!preview) return null;
  return (
    <div
      className="term-t2"
      style={{
        fontFamily: 'var(--font-content)',
        fontSize: '0.75rem',
        lineHeight: 1.5,
        whiteSpace: 'pre-wrap',
        overflowWrap: 'anywhere',
        maxHeight: '5.4em',
        overflow: 'hidden',
      }}
    >
      {preview}
    </div>
  );
}

/** The button a card uses to leave the transcript, inside the card's click
 *  target so it must stop the card's own open-the-panel click. */
function CardLink({ label, onClick }: { label: string; onClick: () => void }): React.ReactElement {
  return (
    <div className="term-more">
      <button
        type="button"
        className="bg-transparent border-0 p-0 cursor-pointer hover:text-foreground"
        style={{ color: 'inherit', font: 'inherit' }}
        onClick={(event) => {
          event.stopPropagation();
          onClick();
        }}
      >
        {label} →
      </button>
    </div>
  );
}

// ─── Knowledge ──────────────────────────────────────────────────────

/** `list_knowledge_notes`: the notes and folders under the listed path. */
export function InlineKnowledgeNotesCard({ artifact, onClick }: InlineCardProps): React.ReactElement | null {
  const { t } = useTranslation();
  const view = readKnowledgeNotes(artifact);
  if (!view) return null;
  return (
    <TermCard
      title={t('toolArtifact.knowledge.notes')}
      sub={view.path}
      meta={view.notes.length > 0 ? t('toolArtifact.knowledge.count', { count: view.notes.length }) : undefined}
      onClick={onClick}
      testid="knowledge-notes-card"
    >
      {view.notes.length > 0 ? (
        <TermTable
          rows={view.notes}
          limit={MAX_INLINE}
          more={(n) => t('toolArtifact.knowledge.nMore', { count: n })}
          rowKey={(note) => note.path}
          columns={[
            { key: 'title', fill: 'clip', cell: (note) => note.title, title: (note) => note.path },
            {
              key: 'path',
              num: true,
              className: 'term-t3',
              cell: (note) => (note.kind === 'dir' ? `${note.path}/` : note.path),
              title: (note) => note.path,
            },
          ]}
        />
      ) : (
        <PreviewLine value={view.preview ?? t('toolArtifact.knowledge.empty')} />
      )}
      {view.truncated && <TermMore>{t('toolArtifact.knowledge.truncated')}</TermMore>}
    </TermCard>
  );
}

/** `read_knowledge_note`: one note's title, tags and opening lines. */
export function InlineKnowledgeNoteCard({ artifact, onClick }: InlineCardProps): React.ReactElement | null {
  const { t } = useTranslation();
  const note = readKnowledgeNote(artifact);
  if (!note) return null;
  const content = note.content.trim();
  const excerpt = content.length > NOTE_EXCERPT_CHARS ? `${content.slice(0, NOTE_EXCERPT_CHARS)}…` : content;
  const title = note.title || note.path?.split('/').pop() || t('toolArtifact.knowledge.note');
  return (
    <TermCard
      title={title}
      sub={note.path}
      meta={note.truncated ? t('toolArtifact.knowledge.truncated') : undefined}
      onClick={onClick}
      testid="knowledge-note-card"
    >
      {excerpt ? <PreviewLine value={excerpt} /> : <PreviewLine value={note.preview} />}
      {note.tags.length > 0 && (
        <div className="flex flex-wrap gap-x-3 gap-y-1 mt-1">
          {note.tags.map((tag) => (
            <span className="term-tag" key={tag}>{tag}</span>
          ))}
        </div>
      )}
    </TermCard>
  );
}

// ─── Rooms ──────────────────────────────────────────────────────────

function senderLabel(sender: RoomMessageRow['sender'], t: (key: string) => string): string {
  return t(`toolArtifact.room.sender.${sender}`);
}

/**
 * `read_room` / `post_to_room`: the room's newest messages, with the room as
 * the card's title and a way back to it. A post shows the item it wrote
 * rather than a log it did not read.
 */
export function InlineRoomCard({ artifact, onClick }: InlineCardProps): React.ReactElement | null {
  const { t } = useTranslation();
  const navigate = useNavigate();
  const view = readRoomMessages(artifact);
  if (!view) return null;
  const messages = view.messages.slice(-MAX_INLINE);
  const title = view.roomName || t('toolArtifact.room.title');
  const meta = view.sent
    ? <TermStatus tone="success">{t('toolArtifact.room.sent')}</TermStatus>
    : t('toolArtifact.room.count', { count: view.messages.length });
  return (
    <TermCard title={title} meta={meta} onClick={onClick} testid="room-card">
      {messages.length > 0 ? (
        <TermTable
          rows={messages}
          rowKey={(message, i) => message.seq ?? i}
          columns={[
            {
              key: 'sender',
              className: 'term-t3 term-caps',
              cell: (message) => senderLabel(message.sender, t),
            },
            { key: 'content', fill: 'clip', cell: (message) => message.content },
          ]}
        />
      ) : (
        <PreviewLine value={view.preview ?? t('toolArtifact.room.empty')} />
      )}
      {view.sent && view.seq !== undefined && (
        <div className="term-t3" style={{ marginTop: '0.25rem' }}>#{view.seq}</div>
      )}
      {view.roomId && (
        <CardLink
          label={t('toolArtifact.room.open')}
          onClick={() => navigate(`/rooms?room=${encodeURIComponent(view.roomId!)}`)}
        />
      )}
    </TermCard>
  );
}

// ─── Bots ───────────────────────────────────────────────────────────

function roleLabel(role: string | undefined, t: (key: string) => string): string | undefined {
  if (!role) return undefined;
  return t(`toolArtifact.bot.role.${role}`);
}

function statusLabel(status: string | undefined, t: (key: string) => string): string | undefined {
  if (!status) return undefined;
  return t(`toolArtifact.bot.status.${status}`);
}

function botIdentity(bot: BotRowView) {
  return { bot_id: bot.botId ?? null, name: bot.name, avatar: bot.avatar ?? null };
}

/**
 * `list_bots` / `create_bot`: each bot's face with its name and state. A
 * create answers with one bot and opens the list it now heads; a list shows
 * the rows the tool returned.
 */
export function InlineBotCard({ artifact, onClick }: InlineCardProps): React.ReactElement | null {
  const { t } = useTranslation();
  const navigate = useNavigate();
  const view = readBots(artifact);
  if (!view) return null;
  const openBots = () => navigate('/settings?tab=bots');

  if (view.created) {
    const bot = view.created;
    return (
      <TermCard
        title={bot.name}
        sub={roleLabel(bot.role, t)}
        meta={<TermStatus tone="profit">{t('toolArtifact.bot.created')}</TermStatus>}
        onClick={onClick}
        testid="bot-created-card"
      >
        <div className="flex items-center gap-2">
          <BotMark bot={botIdentity(bot)} size={20} decorative />
          <span className="term-t2">{statusLabel(bot.status, t) ?? t('toolArtifact.bot.status.unknown')}</span>
        </div>
        <CardLink label={t('toolArtifact.bot.open')} onClick={openBots} />
      </TermCard>
    );
  }

  return (
    <TermCard
      title={t('toolArtifact.bot.list')}
      meta={view.bots.length > 0 ? t('toolArtifact.bot.count', { count: view.bots.length }) : undefined}
      onClick={onClick}
      testid="bot-list-card"
    >
      {view.bots.length > 0 ? (
        <TermTable
          rows={view.bots}
          limit={MAX_INLINE}
          more={(n) => t('toolArtifact.bot.nMore', { count: n })}
          rowKey={(bot, i) => bot.botId ?? i}
          columns={[
            {
              key: 'name',
              fill: 'clip',
              cell: (bot) => (
                <span className="inline-flex items-center gap-1.5 min-w-0">
                  <BotMark bot={botIdentity(bot)} size={16} decorative />
                  <span className="truncate">{bot.name}</span>
                </span>
              ),
            },
            {
              key: 'role',
              num: true,
              className: 'term-t3 term-caps',
              cell: (bot) => roleLabel(bot.role, t) ?? '',
            },
            {
              key: 'status',
              num: true,
              className: 'term-caps',
              cell: (bot) => <TermStatus tone={bot.status === 'paused' ? 'warning' : 'profit'}>{statusLabel(bot.status, t) ?? t('toolArtifact.bot.status.unknown')}</TermStatus>,
            },
          ]}
        />
      ) : (
        <PreviewLine value={view.preview ?? t('toolArtifact.bot.empty')} />
      )}
      <CardLink label={t('toolArtifact.bot.open')} onClick={openBots} />
    </TermCard>
  );
}

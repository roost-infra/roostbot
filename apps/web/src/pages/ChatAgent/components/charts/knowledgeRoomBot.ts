/**
 * Readers for the knowledge-base, room and bot tool artifacts.
 *
 * The tools answer in JSON (`content`), and the engine passes a renderable
 * `artifact` through when the call carries one. These readers are the one
 * place that shapes either into the rows the cards draw, so the list and the
 * note cards cannot read the same payload differently.
 *
 * A card's artifact may also be the preview fallback `InlineArtifactCards`
 * builds when the tool sent no artifact: that carries only `preview` (the
 * truncated result text), and the cards draw it as a quiet line rather than
 * inventing rows.
 */
import { record, records, text } from './cardReaders';

// ─── Knowledge ──────────────────────────────────────────────────────

/** One row of `list_knowledge_notes`: a note or a folder under the root. */
export interface KnowledgeNoteRow {
  path: string;
  title: string;
  kind: 'file' | 'dir';
  /** RFC 3339; absent on older servers or a folder. */
  updated?: string;
}

export interface KnowledgeNotesView {
  /** The listed directory, relative to the knowledge root (`.` at the root). */
  path?: string;
  notes: KnowledgeNoteRow[];
  /** The server cut the listing short. */
  truncated: boolean;
  /** The result text, when there was no structured payload. */
  preview?: string;
}

function basename(path: string): string {
  return path.split('/').filter(Boolean).pop() ?? path;
}

export function readKnowledgeNotes(artifact: Record<string, unknown>): KnowledgeNotesView | null {
  // `notes` is the widget-facing key; `entries` is the older one. Both are
  // the same list on the wire.
  const raw = Array.isArray(artifact.notes) ? artifact.notes : artifact.entries;
  const notes = records(raw)
    .map((row): KnowledgeNoteRow | null => {
      const path = text(row.path);
      if (!path) return null;
      return {
        path,
        title: text(row.title) ?? basename(path),
        kind: row.kind === 'dir' ? 'dir' : 'file',
        ...(text(row.updated) ? { updated: text(row.updated) } : {}),
      };
    })
    .filter((row): row is KnowledgeNoteRow => row !== null);
  const preview = text(artifact.preview);
  if (!notes.length && !preview) return null;
  return {
    ...(text(artifact.path) && artifact.path !== '.' ? { path: text(artifact.path) } : {}),
    notes,
    truncated: artifact.truncated === true,
    ...(preview ? { preview } : {}),
  };
}

/** One `read_knowledge_note` result. */
export interface KnowledgeNoteView {
  path?: string;
  title?: string;
  /** The note's body, as far as the server returned it. */
  content: string;
  tags: string[];
  truncated: boolean;
  preview?: string;
}

export function readKnowledgeNote(artifact: Record<string, unknown>): KnowledgeNoteView | null {
  const content = text(artifact.content) ?? text(artifact.text) ?? '';
  const preview = text(artifact.preview);
  if (!content && !preview) return null;
  const path = text(artifact.path);
  const tags = Array.isArray(artifact.tags)
    ? artifact.tags.filter((tag): tag is string => typeof tag === 'string' && !!tag)
    : [];
  return {
    ...(path ? { path } : {}),
    ...(text(artifact.title) ? { title: text(artifact.title) } : {}),
    content,
    tags,
    truncated: artifact.truncated === true,
    ...(preview ? { preview } : {}),
  };
}

// ─── Rooms ──────────────────────────────────────────────────────────

export type RoomSender = 'user' | 'bot' | 'system';

export interface RoomMessageRow {
  seq?: number;
  sender: RoomSender;
  senderId?: string;
  kind?: string;
  content: string;
}

export interface RoomMessagesView {
  roomId?: string;
  roomName?: string;
  /** The log, oldest first, as the tool returned it. */
  messages: RoomMessageRow[];
  /** The tool posted a message rather than reading the log. */
  sent: boolean;
  /** The sequence the post landed at, when the server named it. */
  seq?: number;
  latestSeq?: number;
  preview?: string;
}

function senderOf(raw: unknown): RoomSender {
  return raw === 'user' || raw === 'bot' || raw === 'system' ? raw : 'bot';
}

export function readRoomMessages(artifact: Record<string, unknown>): RoomMessagesView | null {
  const room = record(artifact.room);
  const roomId = text(room?.room_id) ?? text(artifact.room_id);
  const rawMessages = Array.isArray(artifact.entries) ? artifact.entries : artifact.messages;
  const messages = records(rawMessages)
    .map((row): RoomMessageRow | null => {
      const content = text(row.content);
      if (content == null) return null;
      const seq = typeof row.seq === 'number' ? row.seq : undefined;
      return {
        ...(seq !== undefined ? { seq } : {}),
        sender: senderOf(row.sender_type ?? row.sender),
        ...(text(row.sender_id) ? { senderId: text(row.sender_id) } : {}),
        ...(text(row.kind) ? { kind: text(row.kind) } : {}),
        content,
      };
    })
    .filter((row): row is RoomMessageRow => row !== null);
  // `post_to_room` answers with the item it wrote and no log: the item id
  // (and a seq) is what distinguishes a post from a read that found nothing.
  const sent = artifact.type === 'room_post' || (!rawMessages && text(artifact.item_id) != null);
  const preview = text(artifact.preview);
  if (!messages.length && !sent && !preview) return null;
  return {
    ...(roomId ? { roomId } : {}),
    ...(text(room?.name) || text(artifact.room_name) ? { roomName: text(room?.name) ?? text(artifact.room_name) } : {}),
    messages,
    sent,
    ...(typeof artifact.seq === 'number' ? { seq: artifact.seq } : {}),
    ...(typeof artifact.latest_seq === 'number' ? { latestSeq: artifact.latest_seq } : {}),
    ...(preview ? { preview } : {}),
  };
}

// ─── Bots ───────────────────────────────────────────────────────────

export interface BotRowView {
  botId?: string;
  name: string;
  role?: string;
  status?: string;
  avatar?: Record<string, unknown>;
}

export interface BotsView {
  /** `list_bots`' rows, in the order sent. */
  bots: BotRowView[];
  /** `create_bot`'s one bot, when the call created rather than listed. */
  created: BotRowView | null;
  preview?: string;
}

function botRow(raw: Record<string, unknown>): BotRowView | null {
  const name = text(raw.name);
  if (!name) return null;
  return {
    ...(text(raw.bot_id) ? { botId: text(raw.bot_id) } : {}),
    name,
    ...(text(raw.role) ? { role: text(raw.role) } : {}),
    ...(text(raw.status) ? { status: text(raw.status) } : {}),
    ...(record(raw.avatar) ? { avatar: record(raw.avatar) } : {}),
  };
}

export function readBots(artifact: Record<string, unknown>): BotsView | null {
  const rawBots = Array.isArray(artifact.bots) ? artifact.bots : undefined;
  const bots = records(rawBots)
    .map(botRow)
    .filter((row): row is BotRowView => row !== null);
  const created = artifact.type === 'bot_created'
    ? botRow(record(artifact.bot) ?? artifact)
    : null;
  const preview = text(artifact.preview);
  if (!bots.length && !created && !preview) return null;
  return {
    bots,
    created,
    ...(preview ? { preview } : {}),
  };
}

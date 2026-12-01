/**
 * Rebuild task cards from the subagent registry after a refresh (issue #306).
 *
 * The live `subagent_*` frames are **transport-only** (the backend's
 * `persistable_item` drops them on purpose: a child's truth is its own thread's
 * history). So nothing in the parent thread's items recreates a card on reload —
 * the child threads the registry knows about are the durable source:
 *
 *     GET /api/v1/subagents?parent_thread_id=<threadId>
 *
 * Each row becomes the same card `subagent_started` would have created, only
 * inactive: a settled row carries its terminal status (authoritative), a running
 * one is marked `isHistory` so it can never overwrite a card that is genuinely
 * live. A card that is still live afterwards (the parent run reconnects and its
 * frames replay) is reactivated by those frames.
 *
 * Clicking the rebuilt card keeps the existing lazy hydrate path
 * (`hydrateTaskTranscript` → `GET /threads/{id}/tasks/{task_id}/history`), which
 * is why the row's task id, not a transcript, is all this needs.
 */
import {
  getThreadSubagents,
  type ThreadSubagentRecord,
  type ThreadSubagentsResponse,
} from '../../utils/api';
import type { ChatMessage } from '@/types/chat';
import type { CardUpdater } from '../streamRefs';
import type { ToolCallAgentIndex } from './historyStore';
import { stampInlineSubagentTaskStatus } from './cardEvents';
import { DEFAULT_SUBAGENT_TYPE } from './workflowRunState';
import {
  isTerminalStatus,
  normalizeWireStatus,
  type SubagentTerminalStatus,
} from './subagentStatus';

/** A plain `setMessages` updater (React's updater form; no direct-value form). */
type SetMessages = (update: (prev: ChatMessage[]) => ChatMessage[]) => void;

/** The card update one registry row stands for. */
export interface SubagentCardListEntry {
  /** `task:<sa-id>` — the same key the live lane's frames use. */
  agentId: string;
  patch: Record<string, unknown>;
}

/**
 * One registry row → the card patch `updateSubagentCard` applies.
 *
 * The route's `name` is the child **thread id** (the dsalpha-aligned view the
 * settings pane uses); the registry's own `sa-…` name is what live frames and
 * task routes call `task_id`. Prefer `task_id` so a reload keeps the exact keys
 * the live lane created — otherwise the same task would get a second card under
 * its thread id. The fallback keeps cards visible if a server predates the
 * field (they then hydrate by thread id, which `/tasks/{task_id}` also accepts).
 */
export function subagentCardFromRecord(record: ThreadSubagentRecord): SubagentCardListEntry | null {
  const shortId = (record.task_id || record.name || '').trim();
  if (!shortId) return null;
  const agentId = `task:${shortId}`;
  const status = normalizeWireStatus(record.status);
  const terminal = status && isTerminalStatus(status) ? status : null;
  const title = typeof record.title === 'string' ? record.title : '';
  const createdMs = typeof record.created_at === 'string' ? Date.parse(record.created_at) : NaN;
  return {
    agentId,
    patch: {
      agentId,
      taskId: agentId,
      displayId: `Task-${shortId}`,
      description: title,
      prompt: title,
      type: record.role || DEFAULT_SUBAGENT_TYPE,
      isActive: false,
      // A settled row is authoritative even if a live write got there first
      // (the reload's registry read can land after the reconnect's frame
      // replay): without `isHistory` the card guards let it settle an active
      // card, while a terminal write may also create the card outright. A
      // non-terminal row is only replayed history and must never overwrite a
      // card that is genuinely live.
      ...(terminal ? {} : { isHistory: true }),
      // A registry row with no status is a legacy thread (batch 9a predates the
      // registry): leave the field out and let the card keep its own default
      // rather than invent a completion.
      ...(status ? { status } : {}),
      // The list carries no "when it went quiet"; a settled card ages from its
      // creation stamp as the closest known time. An approximation, stated as
      // one: it never invents a status, only a clock.
      ...(terminal && Number.isFinite(createdMs) ? { lastActivityMs: createdMs } : {}),
    },
  };
}

/**
 * Fetch the thread's child tasks and apply their cards.
 *
 * Best-effort by design: a failed read must not fail (or delay) the transcript
 * load that triggered it; the cards this session already streamed stay as they
 * are.
 *
 * `load` is injectable for tests; production always reads the route.
 *
 * @returns how many cards were applied (0 when there is nothing to do).
 */
export async function rebuildSubagentCardsFromList({
  threadId,
  updateSubagentCard,
  terminalOutcomes,
  isCancelled,
  setMessages,
  toolCalls,
  load = getThreadSubagents,
}: {
  threadId: string;
  updateSubagentCard: CardUpdater | null | undefined;
  /** Observed terminal outcomes, so a stale registry/liveness frame cannot
   *  reopen a task this view already saw settle. */
  terminalOutcomes?: Map<string, SubagentTerminalStatus> | null;
  isCancelled?: () => boolean;
  /** The main transcript: a replayed `spawn_agent` inline row is stamped with
   *  the registry's terminal status here (its own replay can only say running). */
  setMessages?: SetMessages;
  /** The replay's tool-call → task index, which names the inline row's task. */
  toolCalls?: ToolCallAgentIndex | null;
  load?: (parentThreadId: string) => Promise<ThreadSubagentsResponse>;
}): Promise<number> {
  if (!threadId || threadId === '__default__' || !updateSubagentCard) return 0;
  // A load already overtaken by a thread switch must not even issue the read.
  if (isCancelled?.()) return 0;

  // What this view had settled when the read went out. The response describes
  // the world at the server's read time, which can predate a resume this page
  // processed while the read was in flight; that resume retracted the task's
  // outcome here, so the stale row must not put it back.
  const settledAtLoadStart = terminalOutcomes ? new Set(terminalOutcomes.keys()) : null;

  let response: ThreadSubagentsResponse;
  try {
    response = await load(threadId);
  } catch {
    return 0;
  }
  if (isCancelled?.()) return 0;

  const rows = Array.isArray(response?.subagents) ? response.subagents : [];
  let applied = 0;
  for (const record of rows) {
    const entry = subagentCardFromRecord(record);
    if (!entry) continue;
    const shortId = entry.agentId.slice('task:'.length);
    // Settled when the read went out, unsettled now: a resume started the
    // task's next run meanwhile. This snapshot is older than that boundary, so
    // writing it would re-record the old terminal (blocking the new run's
    // liveness frame) and settle the card over the run that just began.
    const retractedDuringLoad =
      settledAtLoadStart?.has(shortId) === true && terminalOutcomes?.has(shortId) !== true;
    if (retractedDuringLoad) continue;
    const status = entry.patch.status;
    if (typeof status === 'string' && isTerminalStatus(status)) {
      terminalOutcomes?.set(shortId, status);
      if (setMessages && toolCalls) {
        stampInlineSubagentTaskStatus(setMessages, toolCalls, entry.agentId, status);
      }
    } else if (terminalOutcomes?.has(shortId)) {
      // A registry row that still says running for a task this view saw settle:
      // the outcome on screen is newer than this snapshot, so keep it.
      continue;
    }
    updateSubagentCard(entry.agentId, entry.patch);
    applied++;
  }
  return applied;
}

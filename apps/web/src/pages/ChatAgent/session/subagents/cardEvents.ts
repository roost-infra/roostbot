/**
 * Card-side handlers for the backend-forwarded `subagent_*` lane (issue #306).
 *
 * The backend subscribes the child run's hub and re-emits the child's content
 * on the **parent run's** SSE. The projector (`lib/roostbot/projectFrame.ts`)
 * stamps every such event with `agent = "task:<sa-id>"`, so `processStreamEvent`
 * routes it here through the existing task lane.
 *
 * Card creation, liveness and closure reuse the machinery the dsalpa mux lane
 * already uses (`updateSubagentCard` / `isTerminalStatus` / `normalizeWireStatus`
 * / `mapToolCallIdToAgentId`); nothing here opens a mux or writes the main
 * transcript. The only extra write is the inline card's status (the map from
 * the spawn call id to the task id lives in the history store's tool-call index).
 */

import type { AssistantMessage, ChatMessage, SubagentTaskRecord } from '@/types/chat';
import type { CardUpdater } from '../streamRefs';
import type { ToolCallAgentIndex } from './historyStore';
import { mapToolCallIdToAgentId } from '../../hooks/utils/messageFinalizers';
import { extractTokenUsageDelta, type SubagentTokenUsage } from '../../utils/tokenUsage';
import { taskIdFromAgentId } from '../../utils/agentId';
import {
  isTerminalStatus,
  normalizeWireStatus,
  type SubagentTerminalStatus,
} from './subagentStatus';
import { DEFAULT_SUBAGENT_TYPE } from './workflowRunState';

/** A plain `setMessages` updater (React's updater form; no direct-value form). */
type SetMessages = (update: (prev: ChatMessage[]) => ChatMessage[]) => void;

function textOf(value: unknown): string {
  return typeof value === 'string' ? value : '';
}

/**
 * `subagent_started` → create the task card **now**, not at the terminal frame,
 * and link the `spawn_agent` call that produced it.
 *
 * Creates the card with `isActive: true` — the card machinery's live flag, so the
 * detail tab and the sidebar row show "Running" from the first frame. A task that
 * never streams anything (spawned then sealed before this page attached) is still
 * corrected by the refresh list / per-task status read, which is the settled truth.
 */
export function handleSubagentStarted({
  taskId,
  event,
  updateSubagentCard,
  toolCalls,
  terminalOutcomes,
}: {
  taskId: string;
  event: Record<string, unknown>;
  updateSubagentCard: CardUpdater | null | undefined;
  toolCalls: ToolCallAgentIndex;
  terminalOutcomes: Map<string, SubagentTerminalStatus> | null | undefined;
}): boolean {
  if (!taskId || !updateSubagentCard) return false;
  const shortId = taskIdFromAgentId(taskId);
  if (!shortId) return false;

  const title = textOf(event.title);
  const role = textOf(event.role);
  // A task id is minted once per spawn, so a `started` frame for one already
  // seen settle is the original spawn replayed (a reconnect's backlog). It must
  // not paint the settled card as running again; its remaining frames are either
  // content (allowed while inactive) or the terminal frame that re-settles it.
  const settled = terminalOutcomes?.get(shortId);
  updateSubagentCard(taskId, {
    agentId: taskId,
    displayId: `Task-${shortId}`,
    taskId,
    description: title,
    prompt: title,
    type: role || DEFAULT_SUBAGENT_TYPE,
    ...(settled
      ? { status: settled, isActive: false, isHistory: true }
      : { status: 'running', isActive: true }),
  });

  // The model's own `spawn_agent` call, so the inline card in the main
  // transcript resolves to this task when clicked. Empty for a non-tool spawn
  // (hand-off / workflow), which has no inline call to link.
  const toolCallId = textOf(event.tool_call_id);
  if (toolCallId) {
    mapToolCallIdToAgentId(toolCallId, taskId, 'init', [], toolCalls);
  }
  return true;
}

/**
 * `subagent_status` / `subagent_done` → settle the same card.
 *
 * Terminal is monotonic: once this view saw completed/cancelled/error, a stale
 * `running` (a replayed frame, or a `/status` snapshot that has not refreshed
 * its ledger yet) must not reactivate the card or its inline row. The observed
 * outcome is recorded where the rest of the card machinery already looks for
 * it (`terminalTaskOutcomesRef`), so the tray and the reactivation guards agree.
 *
 * `usage` rides only on `subagent_done` and is the child run's **cumulative**
 * usage (not a delta), so it replaces the card's total instead of adding to it
 * — and it is the card's number, never the parent turn's.
 */
export function handleSubagentStatusFrame({
  taskId,
  event,
  updateSubagentCard,
  setMessages,
  toolCalls,
  terminalOutcomes,
}: {
  taskId: string;
  event: Record<string, unknown>;
  updateSubagentCard: CardUpdater | null | undefined;
  setMessages: SetMessages;
  toolCalls: ToolCallAgentIndex;
  terminalOutcomes: Map<string, SubagentTerminalStatus> | null | undefined;
}): boolean {
  if (!taskId || !updateSubagentCard) return false;
  const shortId = taskIdFromAgentId(taskId);
  if (!shortId) return false;

  const normalized = normalizeWireStatus(textOf(event.status));
  if (!normalized) return false;
  const terminal = isTerminalStatus(normalized) ? normalized : null;
  if (terminal) {
    terminalOutcomes?.set(shortId, terminal);
  } else if (terminalOutcomes?.get(shortId)) {
    // Already settled here: a later non-terminal frame is stale.
    return false;
  }

  const error = textOf(event.error);
  const usage = usageOf(event);
  updateSubagentCard(taskId, {
    // 'running' is the card vocabulary the tab/status bar derives from; the
    // wire's `initializing` (not sent by this lane) would be the only other.
    status: terminal ?? (normalized === 'initializing' ? 'initializing' : 'running'),
    isActive: terminal === null,
    // A resumed run reactivates the same card: the previous run's failure text
    // must not outlive it. A terminal frame without a reason (a completed one)
    // likewise keeps none.
    error: error || undefined,
    ...(usage ? { tokenUsage: usage } : {}),
  });

  if (terminal) {
    stampInlineSubagentTaskStatus(setMessages, toolCalls, taskId, terminal);
  }
  return true;
}

/**
 * Stamp the inline `subagent_task` row(s) that stand for one task with its
 * terminal status. Cards are keyed by the spawning call id, so the row is found
 * through the same tool-call → task index the click path uses (a resumed task's
 * follow-up row also names its target). Only running rows move: an earlier
 * cancelled/error stamp is authoritative.
 */
export function stampInlineSubagentTaskStatus(
  setMessages: SetMessages,
  toolCalls: ToolCallAgentIndex,
  agentId: string,
  status: SubagentTerminalStatus,
): void {
  setMessages((prev) => {
    let changed = false;
    const next = prev.map((msg) => {
      if (msg.role !== 'assistant') return msg;
      const aMsg = msg as AssistantMessage;
      const tasks = aMsg.subagentTasks;
      if (!tasks || Object.keys(tasks).length === 0) return msg;
      let local = false;
      const updated: Record<string, SubagentTaskRecord> = { ...tasks };
      for (const [toolCallId, task] of Object.entries(tasks)) {
        const belongs = toolCalls.get(toolCallId) === agentId || task.resumeTargetId === agentId;
        if (!belongs || task.status !== 'running') continue;
        updated[toolCallId] = { ...task, status };
        local = true;
      }
      if (!local) return msg;
      changed = true;
      return { ...aMsg, subagentTasks: updated };
    });
    return changed ? next : prev;
  });
}

/** Core `Usage` → the card's three-number shape. A frame that carries no usage
 *  leaves the card's number alone (a missing read is not a zero). */
function usageOf(event: Record<string, unknown>): SubagentTokenUsage | null {
  const raw = event.usage;
  if (typeof raw !== 'object' || raw === null || Array.isArray(raw)) return null;
  return extractTokenUsageDelta(raw as Record<string, unknown>);
}

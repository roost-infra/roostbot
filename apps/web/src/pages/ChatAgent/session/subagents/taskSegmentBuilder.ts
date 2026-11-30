/**
 * The one place a `subagent_task` segment and its `subagentTasks` record are
 * derived from a tool call. Live streaming and history replay both build the
 * inline card through here, so a reloaded thread renders exactly what the live
 * turn did — the two used to carry copy-pasted branches that drifted silently.
 */
import type { SubagentTaskRecord, SubagentTaskSegment } from '@/types/chat';
import { isToolResultFailure, isTerminalStatus, normalizeWireStatus } from './subagentStatus';
import { normalizeAction } from '../../hooks/utils/eventUtils';
import { WORKFLOW_TASK_TYPE, DEFAULT_SUBAGENT_TYPE } from './workflowRunState';
import { bareTaskId, isTaskAgentId } from '../../utils/agentId';

interface ToolCallLike {
  name?: string;
  args?: Record<string, unknown>;
}

export interface TaskSegmentDerivation {
  segment: SubagentTaskSegment;
  record: SubagentTaskRecord;
  /** A resume stacks a *second* card on the same message: its segment is
   *  pushed unconditionally and its record replaces the previous one. Spawns
   *  and workflow runs are idempotent — one segment, merged in place. */
  stacks: boolean;
}

/**
 * Returns `null` for tool calls that render no inline card. `order` is the
 * caller's already-resolved segment order (event id or counter).
 */
export function deriveTaskSegment(
  toolCall: ToolCallLike,
  toolCallId: string,
  order: number,
): TaskSegmentDerivation | null {
  const args = toolCall.args || {};
  const description = (args.description as string) || '';

  if (toolCall.name === 'RunWorkflow') {
    // Workflow run launch — same segment/record machinery as a Task spawn,
    // discriminated by type 'workflow' at render time.
    return {
      segment: { type: 'subagent_task', subagentId: toolCallId, order },
      record: {
        subagentId: toolCallId,
        description: description || (args.workflow as string) || '',
        prompt: description,
        type: WORKFLOW_TASK_TYPE,
        action: 'init',
        status: 'running',
      },
      stacks: false,
    };
  }

  // issue #306：后端自己的多 agent 工具是 `spawn_agent { message, agent_type }`
  // （#190），语义等同一次 Task spawn——同一条 segment/record 机制，同一张内联
  // 卡片。它与 `Task` 的差别只有参数名：没有 description，任务正文是 `message`，
  // 角色是 `agent_type`。卡片与任务的关联由 `subagent_started.tool_call_id`
  // （实时）或 ToolResult artifact 的 `task_id`（刷新回放）建立，这里只画卡片。
  if (toolCall.name === 'spawn_agent') {
    const message = (args.message as string) || description;
    return {
      segment: { type: 'subagent_task', subagentId: toolCallId, order },
      record: {
        subagentId: toolCallId,
        description: message,
        prompt: message,
        type: (args.agent_type as string) || DEFAULT_SUBAGENT_TYPE,
        action: 'init',
        status: 'running',
      },
      stacks: false,
    };
  }

  // Backend uses PascalCase "Task"; accept both for compatibility.
  if (toolCall.name !== 'task' && toolCall.name !== 'Task') return null;

  const action = normalizeAction((args.action as string) || (args.task_id ? 'resume' : 'init'));
  const prompt = (args.prompt as string) || description;
  const subagentType = (args.subagent_type as string) || 'general-purpose';

  if (action === 'init') {
    return {
      segment: { type: 'subagent_task', subagentId: toolCallId, order },
      record: {
        subagentId: toolCallId,
        description,
        prompt,
        type: subagentType,
        action: 'init',
        status: 'running',
      },
      stacks: false,
    };
  }

  // Resume/follow-up call — a new card with a "resumed" indicator, pointing at
  // the original task. Normalized to "task:xxx" to match floating card keys,
  // which carry the bare id whichever name the model wrote.
  const rawTargetId = bareTaskId((args.task_id as string) || '');
  const resumeTargetId = isTaskAgentId(rawTargetId) ? rawTargetId : `task:${rawTargetId}`;
  return {
    segment: { type: 'subagent_task', subagentId: toolCallId, resumeTargetId, order },
    record: {
      subagentId: toolCallId,
      resumeTargetId,
      description,
      prompt,
      // A follow-up rarely names the role; its task has one already, so an
      // unnamed one is left blank rather than called general-purpose.
      type: (args.subagent_type as string) || '',
      action,
      status: 'running',
    },
    stacks: true,
  };
}

/**
 * Stamp a launch card with the reply its `Task` / `RunWorkflow` call returned.
 *
 * The reply is never the task's outcome — both tools return the moment the
 * launch is dispatched, and terminal status arrives later per task (a replayed
 * artifact, or a live `chan_close`). The exception is a launch that never ran:
 * it opens no run, produces no task artifact and no channel, so nothing else
 * will ever settle its card and the reply has to. A *refused* launch says so
 * with an error status or its "Error" prefix (a thread with subagents turned
 * off answers "Refused: ..." under an error status), and the record keeps
 * that apart as `launchFailed`; one a stop refused mid-setup carries
 * `artifact.launch === 'cancelled'` and settles as stopped, since a stop is a
 * cancellation rather than a failure.
 *
 * Live streaming and history replay both stamp through here — they used to
 * carry a copy each, which is how they came to disagree on the field's name.
 */
export function applyLaunchReply(
  record: SubagentTaskRecord,
  result: { content?: unknown; artifact?: unknown; status?: unknown },
): SubagentTaskRecord {
  const launch = (result.artifact as { launch?: unknown } | null | undefined)?.launch;
  const stopped = launch === 'cancelled';
  const status = stopped ? 'cancelled' : isToolResultFailure(result) ? 'error' : undefined;
  return {
    ...record,
    ...(typeof result.content === 'string' ? { result: result.content } : {}),
    ...(status ? { status } : {}),
    ...(status === 'error' ? { launchFailed: true } : {}),
    ...(status === 'error' && launch === 'subagents_off' ? { launchRefusal: launch } : {}),
  };
}

/**
 * Apply a derivation in place onto a message's segment list + task map, honoring
 * the stack-vs-merge rule.
 */
export function applyTaskSegment(
  derived: TaskSegmentDerivation,
  toolCallId: string,
  contentSegments: Record<string, unknown>[],
  subagentTasks: Record<string, SubagentTaskRecord>,
): void {
  const exists = contentSegments.some(
    (s) => s.type === 'subagent_task' && s.subagentId === toolCallId
  );
  if (derived.stacks || !exists) {
    contentSegments.push({ ...derived.segment });
  }
  if (derived.stacks) {
    // A resume is a new card of its own; nothing to merge.
    subagentTasks[toolCallId] = { ...derived.record };
    return;
  }
  const existing = subagentTasks[toolCallId];
  const merged: SubagentTaskRecord = { ...(existing || {}), ...derived.record };
  // Terminal is monotonic: a launch card that already settled (a live
  // `subagent_done`, a refused launch, a refresh list stamp) must not be
  // painted back to `running` by a re-derived spawn — the same tool call is
  // re-applied as its args fill in, by a reconnect replay, and by a later
  // history replay in the same message.
  const settledStatus = normalizeWireStatus(existing?.status);
  if (settledStatus && isTerminalStatus(settledStatus)) merged.status = settledStatus;
  subagentTasks[toolCallId] = merged;
}

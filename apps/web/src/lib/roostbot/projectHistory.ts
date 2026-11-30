/**
 * roostbot 的 `items` → **和实时流同一套**前端事件序列。
 *
 * 前端的状态是从事件流长出来的：刷新、翻页、恢复都只是「把历史重新喂回同一个
 * handler 链」。所以历史不另写一套形状，而是把 items 合成 `projectFrame` 会用
 * 的那批事件（`metadata` / `user_message` / `message_chunk` / `tool_calls` /
 * `tool_call_result` / `artifact` / `interrupt` / `error` / `finish`）。
 *
 * 与 `projectFrame` 的唯一区别是**信封**：历史回放的处理器
 * （`session/history/replayHistory.ts`）靠 `turn_index` + `role` 认气泡，所以
 * 这里每个事件都带 `turn_index`（1 起）与 `role`/`agent`；实时处理器只读它认识
 * 的字段，多出来的无害。
 *
 * **不做补偿**：缺字段就是缺，宁可少画（或落进汇报的 TODO），不在这里造数据。
 * 工具调用与结果按 seq 顺序原样输出——成对是后端的不变量
 * （`docs/design/web-chat-protocol.md` 的「历史自洽不变量」），这里只排序，
 * 不配对、不改写；缺结果的老数据让 handler 自己跳过（它会 warn 后跳过孤儿结果）。
 */
import {
  approvalInterrupt,
  commandOutput,
  errorEvent,
  reasoningChunk,
  reasoningSignal,
  textChunk,
  todoUpdate,
  toolCalls,
  toolResult,
  userMessage,
  workflowStatus,
  type FrontendEvent,
} from './events';
import { asRecord, asString, itemType, type RoostbotItem } from './frames';

const ASSISTANT = 'assistant' as const;
const USER = 'user' as const;

/**
 * items → 事件序列：
 *
 * ```
 * metadata
 * ├─ turn 1: user_message → assistant 的 message_chunk / reasoning / tool_calls /
 * │          tool_call_result / artifact / interrupt / error
 * ├─ turn 2: …
 * finish
 * ```
 *
 * - `seq` 是线程内单调序号（**只有从存储读出来时才有**），按它升序才是阅读顺序；
 *   缺失的项按原数组位置兜底（稳定排序）。
 * - `turn_index` 按 turn 首次出现的顺序从 1 编。
 * - 一个 turn 里**没有** user_message item（翻页把回合头切掉了）时补一条空正文的
 *   `user_message`：回放处理器要用它建这一对的气泡（正文为空时它不画 user 行，
 *   只建 assistant 占位）。这是形状需要，不是数据补偿。
 * - 末尾一条 `finish`：dsalpha 每条流都以它收尾（`finish_reason:"stop"`）。
 *
 * `run_id` 我们不填：`GET /threads/{id}` 的 `turns` 是**由 items 派生**的
 * （`derive_turns(&[], &items)`），里面没有真实 run id。见汇报的 TODO。
 */
export function projectHistory(items: RoostbotItem[], threadId: string): FrontendEvent[] {
  const ordered = orderBySeq(items);
  const events: FrontendEvent[] = [
    { event: 'metadata', run_id: '', thread_id: threadId, agent: 'main' },
  ];
  for (const [index, turn] of groupByTurn(ordered).entries()) {
    const turnIndex = index + 1;
    // 回合内顺序即 items 顺序（seq 升序）。user_message 在正常回合里就是第一条；
    // steer 的 user_message 出现在回合中间，按它真实的位置画。
    if (!turn.some((item) => itemType(item) === 'user_message')) {
      events.push(envelope(threadId, {
        event: 'user_message', content: '', role: USER,
      }, turnIndex, seqOf(turn[0])));
    }
    for (const item of turn) {
      for (const event of projectItem(item)) {
        events.push(envelope(threadId, event, turnIndex, seqOf(item)));
      }
    }
  }
  events.push({ event: 'finish', finish_reason: 'stop', agent: 'main' });
  return events;
}

/** 历史信封：回放处理器按 `turn_index` + `role` 找气泡。 */
function envelope(
  threadId: string,
  event: FrontendEvent,
  turnIndex: number,
  seq: number | undefined,
): FrontendEvent {
  event.turn_index = turnIndex;
  // 与实时事件同信封：`dispatch` 的通用分支靠它把视图切到这条线程。
  if (threadId) event.thread_id = threadId;
  if (seq !== undefined) event._eventId = seq;
  if (event.role === undefined) event.role = ASSISTANT;
  if (event.agent === undefined) event.agent = 'main';
  return event;
}

function seqOf(item: RoostbotItem | undefined): number | undefined {
  const seq = item?.seq;
  return typeof seq === 'number' ? seq : undefined;
}

/** 按 `seq` 升序；没有 seq 的项保持相对位置（稳定排序，用原下标兜底）。 */
function orderBySeq(items: RoostbotItem[]): RoostbotItem[] {
  return items
    .map((item, index) => ({ item, index }))
    .sort((a, b) => {
      const left = seqOf(a.item) ?? Number.POSITIVE_INFINITY;
      const right = seqOf(b.item) ?? Number.POSITIVE_INFINITY;
      return left === right ? a.index - b.index : left - right;
    })
    .map(({ item }) => item);
}

/** 按 turn 首次出现的顺序分组（`turns` 是 1 起的阅读序号）。 */
function groupByTurn(items: RoostbotItem[]): RoostbotItem[][] {
  const turns: RoostbotItem[][] = [];
  const byTurnId = new Map<string, RoostbotItem[]>();
  for (const item of items) {
    const turnId = typeof item.turn_id === 'string' ? item.turn_id : '';
    let turn = byTurnId.get(turnId);
    if (!turn) {
      turn = [];
      byTurnId.set(turnId, turn);
      turns.push(turn);
    }
    turn.push(item);
  }
  return turns;
}

/** 工具结果里的子代理 artifact → 主车道的 `artifact{task}` 事件。 */
function taskCardFromArtifact(item: RoostbotItem): FrontendEvent | null {
  const artifact = asRecord(item.artifact);
  const taskId = asString(artifact.task_id);
  if (!taskId) return null;
  const callId = asString(item.call_id);
  return {
    event: 'artifact',
    artifact_type: 'task',
    artifact_id: `task:${taskId}`,
    payload: {
      task_id: taskId,
      action: asString(artifact.action) ?? 'spawned',
      description: asString(artifact.description) ?? '',
      prompt: asString(artifact.prompt) ?? '',
      type: asString(artifact.type) ?? 'general-purpose',
    },
    ...(callId ? { tool_call_id: callId } : {}),
  } as unknown as FrontendEvent;
}

/** 一条 item → 与实时投影同形状的事件。 */
function projectItem(item: RoostbotItem): FrontendEvent[] {
  switch (itemType(item)) {
    case 'agent_message': {
      // 历史里的正文是**完整**的：一条 item 一个 chunk（回放处理器每个 chunk
      // 落一个段，多余的空 chunk 只会添垃圾）。
      const text = asString(item.text) ?? '';
      return text ? [textChunk(text)] : [];
    }
    case 'reasoning': {
      const text = asString(item.text) ?? '';
      return text
        ? [reasoningSignal('start'), reasoningChunk(text), reasoningSignal('complete')]
        : [reasoningSignal('start'), reasoningSignal('complete')];
    }
    case 'tool_call':
      return toolCalls(item);
    case 'tool_result': {
      // 刷新恢复：spawn_agent 的 artifact 重建任务卡（与实时投影同一形状）。
      const task = taskCardFromArtifact(item);
      return task ? [task, ...toolResult(item)] : toolResult(item);
    }
    case 'user_message':
      // 与实时投影同一形状：`userMessage` 把 item 的 `images` 透传成
      // `metadata.attachments`，刷新后气泡下方的截图由历史处理器恢复。
      return [userMessage(item)];
    case 'approval_request': {
      const decision = item.decision;
      // 已作答的审批在历史里不画卡片：答案由紧随的 tool_call_result 落定。
      if (typeof decision === 'string' && decision.length > 0) return [];
      return [approvalInterrupt(item)];
    }
    case 'error':
      return [errorEvent(asString(item.message) ?? '')];
    case 'plan':
      return [todoUpdate(item)];
    case 'command_output':
      return [commandOutput(item)];
    case 'sub_agent_result': {
      const events = [workflowStatus(item)];
      const status = asString(item.status);
      const agentId = asString(item.agent_id) || asString(item.child_thread_id);
      if (status && agentId) {
        const summary = asString(item.summary);
        events.push({
          event: 'subagent_status',
          status,
          agent: `task:${agentId}`,
          ...(status !== 'completed' && summary ? { error: summary } : {}),
        });
      }
      return events;
    }
    case 'artifact': {
      // 制品（`chart_annotation` / `html_widget` / `preview_url` …）是后端落库的
      // `ItemKind::Artifact`。回放必须把它们还原成 `artifact` 事件，否则刷新后
      // 内联 widget 与预览卡片凭空消失——实时流有、历史里没有。
      //
      // `todo_update` / `command_output` 各有自己的来源（`plan` / `command_output`
      // item），这里不重发；`chart_annotation` 由 `tool_call_result.artifact`
      // + 前端 store 对齐，也不在这里重放（与实时投影同一套判断）。
      const artifactType = asString(item.artifact_type) ?? '';
      if (!artifactType) return [];
      if (artifactType === 'todo_update' || artifactType === 'command_output') return [];
      return [{
        event: 'artifact',
        artifact_type: artifactType,
        artifact_id: asString(item.artifact_id) ?? '',
        payload: asRecord(item.payload),
      } as FrontendEvent];
    }
    default:
      // system_message / summary / compaction / series_marker 不是对话内容；
      // 未知类型静默（加变体是兼容变更）。
      return [];
  }
}

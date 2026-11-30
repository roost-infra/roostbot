/**
 * roostbot 的 `Frame` → dsalpha 对话页认的命名事件（`FrontendEvent`）。
 *
 * 纯函数：不查库、不发请求、不读全局状态、不做补偿。一帧产出 0..n 个事件。
 *
 * 映射表的依据是 **handler 的真实期望**（`session/stream/processStreamEvent.ts`
 * + `session/stream/mainEventHandlers.ts`），不是设计文档的散文：dsalpha 的
 * 线上词汇里「思考开始/结束」是 `message_chunk` + `content_type:"reasoning_signal"`，
 * 不是 `event:"reasoning_signal"`（那个名字只在 `types/sse.ts` 的联合类型里躺着，
 * 活的处理器一个分支都不认它）。
 *
 * 事件形状在 `events.ts`；这里只决定**什么时候发哪一个**。
 * 三条硬规则见 `README.md`。
 */
import {
  approvalInterrupt,
  commandOutput,
  errorEvent,
  reasoningChunk,
  reasoningSignal,
  retryNotice,
  textChunk,
  textFinish,
  todoUpdate,
  toolCalls,
  toolResult,
  userMessage,
  workflowStatus,
  type FrontendEvent,
} from './events';
import {
  asNumber,
  asRecord,
  asString,
  frameCursor,
  itemType,
  type RoostbotFrameWithEvent,
  type RoostbotItem,
} from './frames';

export type { FrontendEvent } from './events';

/**
 * What the projector may know about a frame from earlier ones.
 *
 * `item_delta` is the one notification that names **no kind** on the wire
 * (`ItemDelta { item_id, delta }`), so a delta's kind has to come from the
 * `item_started` that opened it. `streamRoostbot` keeps that small map (one
 * stream's own state, in the transport) and hands it here; the pure function
 * only prefers it and otherwise treats a delta as text — what our encoder
 * streams (`WireMapper` sends `Reasoning` as a snapshot, never as deltas).
 */
export interface FrameHint {
  /** The `type` of the item this frame's `item_id` names. */
  itemKind?: string;
}

/**
 * 一帧 → 0..n 个前端事件。
 *
 * | 我们 | 前端 | 说明 |
 * |---|---|---|
 * | `turn_started` | `metadata` | 锁 run_id / thread_id |
 * | `item_delta`(agent_message) | `message_chunk`（text）| 逐字 |
 * | `item_completed`(agent_message) | `message_chunk`（空 + `finish_reason:stop`）| 收尾 |
 * | `item_started`(reasoning) | `message_chunk`（`reasoning_signal:start`）+ 正文 | 我们发的是快照 |
 * | `item_delta`(reasoning) | `message_chunk`（reasoning）| 帧不带 kind，靠 `FrameHint` |
 * | `item_completed`(reasoning) | `message_chunk`（`reasoning_signal:complete`）| |
 * | `item_*`(tool_call) | `tool_calls` | 一次给完整参数 |
 * | `item_completed`(tool_result) | `tool_call_result` | `ok=false` → `status:error` |
 * | `item_completed`(user_message) | `user_message` | steer 落库后的 UserMessage |
 * | `item_started/updated`(approval_request) | `interrupt` | HITL 卡片 |
 * | `item_completed`(error) | `error` | 回合内错误 |
 * | `item_*`(plan) | `artifact{todo_update}` | 整表替换 |
 * | `item_completed`(command_output) | `artifact{command_output}` | 前端暂不认 |
 * | `item_completed`(sub_agent_result) | `workflow_status` | 部分映射 |
 * | `inbox_spliced`(steered) | `steering_delivered` | 开延续气泡 |
 * | `turn_completed` | `finish`；failed+error 时 `error` | |
 * | 未知通知 / 未知 item 类型 | `[]` | 前向兼容 |
 *
 * **不发**：`provenance` / `task_steering_accepted` / `model_fallback`（我们没有
 * 对应事实）；`tool_call_chunks`（参数一次给全，`handleToolCalls` 只认
 * `tool_calls`，两条都发会把同一行画两遍）；`thread_created`（线程在我们这边
 * 一定已存在）。
 */
export function projectFrame(frame: RoostbotFrameWithEvent, hint?: FrameHint): FrontendEvent[] {
  if (!frame || typeof frame !== 'object') return [];
  const type = asString(frame.event) ?? asString(frame.type) ?? '';
  const seq = asNumber(frame.seq);
  const runId = asString(frame.run_id) ?? '';
  const threadId = asString(frame.thread_id) ?? '';
  // 一帧只有一个游标：`run:<run_id>#<seq>`（数字 seq 给 order，原文给重连）。
  //
  // `thread_id` 每个事件都带：`dispatch` 的 metadata 分支提前 return，所以
  // 「把视图切到服务端刚分配的线程」那条通用分支只会在 metadata 之后的事件上
  // 生效（新建线程的第一次发送靠它落 storage）。
  // 子代理帧带 `agent: "task:<id>"`：前端靠它把事件路由到对应卡片，而不是
  // 主对话气泡（`isSubagentEvent` / `getTaskIdFromEvent`）。
  const agent = asString(frame.agent);
  const stamp = (event: FrontendEvent): FrontendEvent => {
    if (seq !== undefined) {
      event._eventId = seq;
      event._cursor = frameCursor(runId, seq);
    }
    if (threadId) event.thread_id = threadId;
    if (agent) event.agent = agent;
    return event;
  };
  const stampAll = (events: FrontendEvent[]): FrontendEvent[] => events.map(stamp);

  switch (type) {
    case 'turn_started':
      return stampAll([{
        event: 'metadata',
        run_id: runId,
        thread_id: threadId,
        // 我们的 turn_id（取消按 `POST …/turns/{turn_id}/interrupt` 走）。
        turn_id: asString(frame.turn_id),
        agent: 'main',
      }]);

    // ---- 子代理实时卡片（issue #306） ----------------------------------
    // 后端把子 run 的帧投影成这些事件；`agent` 让前端复用 task 车道的
    // `updateSubagentCard` / `useSubagentTabs`，不必新增一套状态。
    case 'subagent_started': {
      const taskId = asString(frame.agent_id) ?? '';
      if (!taskId) return [];
      const title = asString(frame.title) ?? '';
      const role = asString(frame.role);
      const taskAgent = agent ?? `task:${taskId}`;
      // 卡片由主车道的 `artifact{task}` 建出来（dsalpha 的 Task 卡形状）：
      // 这个事件**不能**带 agent，否则会被 isSubagent 分支当作任务内部
      // artifact 吞掉。随后一条状态事件把卡片标成 running。
      return [
        {
          event: 'artifact',
          artifact_type: 'task',
          artifact_id: taskAgent,
          payload: {
            task_id: taskId,
            action: 'spawned',
            description: title,
            prompt: title,
            type: role || 'general-purpose',
          },
        } as unknown as FrontendEvent,
        stamp({ event: 'subagent_status', status: 'running', agent: taskAgent }),
      ];
    }

    case 'subagent_message': {
      const delta = asString(frame.delta) ?? '';
      const kind = asString(frame.kind) ?? 'agent_message';
      const finalMessage = frame.final_message === true;
      const begin = frame.begin === true;
      const events: FrontendEvent[] = [];
      // 思考正文需要先有 `start` 信号才会被 handler 收下。
      if (begin && kind === 'reasoning') events.push(reasoningSignal('start'));
      if (delta) events.push(kind === 'reasoning' ? reasoningChunk(delta) : textChunk(delta));
      if (finalMessage) events.push(kind === 'reasoning' ? reasoningSignal('complete') : textFinish());
      return stampAll(events);
    }

    case 'subagent_tool_call': {
      const callId = asString(frame.call_id);
      const name = asString(frame.name);
      if (!callId || !name) return [];
      return stampAll([{
        event: 'tool_calls',
        tool_calls: [{ id: callId, name, args: asRecord(frame.args) }],
        role: 'assistant',
      }]);
    }

    case 'subagent_tool_result': {
      const callId = asString(frame.call_id);
      if (!callId) return [];
      const artifact = frame.artifact;
      return stampAll([{
        event: 'tool_call_result',
        tool_call_id: callId,
        content: asString(frame.content) ?? '',
        content_type: 'text',
        status: frame.ok === false ? 'error' : 'success',
        role: 'tool',
        ...(artifact !== undefined ? { artifact } : {}),
      }]);
    }

    case 'subagent_status': {
      const status = asString(frame.status) ?? '';
      if (!status) return [];
      const error = asString(frame.error);
      return stampAll([{
        event: 'subagent_status',
        status,
        ...(error ? { error } : {}),
      }]);
    }

    case 'subagent_done': {
      const status = asString(frame.status) ?? 'completed';
      const error = asString(frame.error);
      const events: FrontendEvent[] = [{
        event: 'subagent_status',
        status,
        ...(error ? { error } : {}),
      }];
      // 用量走前端已有的 `context_window(token_usage)` 累加器，卡片上的
      // token 计数因此与主 agent 同一条路径。
      const tokens = asRecord(frame.tokens);
      if (asNumber(tokens.input_tokens) !== undefined || asNumber(tokens.output_tokens) !== undefined) {
        events.push({
          event: 'context_window',
          action: 'token_usage',
          input_tokens: asNumber(tokens.input_tokens) ?? 0,
          output_tokens: asNumber(tokens.output_tokens) ?? 0,
        });
      }
      return stampAll(events);
    }

    case 'item_started':
    case 'item_updated':
    case 'item_completed':
      return stampAll(projectItem(frame, type));

    case 'item_delta': {
      // No item on the wire: the kind (text vs thought) comes from the hint.
      const delta = asString(frame.delta) ?? '';
      if (!delta) return [];
      const kind = hint?.itemKind ?? 'agent_message';
      return stampAll([kind === 'reasoning' ? reasoningChunk(delta) : textChunk(delta)]);
    }

    case 'inbox_spliced': {
      // 收件箱被取走。只有 `steered`（已经进了本步上下文）对应 dsalpha 的
      // `steering_delivered`：它回滚旧气泡、开一个延续气泡。
      //
      // 已知缺口：`InboxSpliced` 帧不带正文（正文在同事件前一条
      // `item_completed(user_message)` 的 item 上），而
      // `steering_delivered.messages[]` 是行数据。这里只能发空投递（仍然开
      // 延续气泡），steer 自己那一行要后端把 text 也放进帧里。
      const disposition = asString(frame.disposition) ?? '';
      if (disposition !== 'steered') return [];
      return stampAll([{ event: 'steering_delivered', messages: [] }]);
    }

    case 'retry': {
      // A retryable failure (ADR 0023). The frame is recovery advice, not a
      // terminal fact: `turn_completed{failed}` follows it.
      return stampAll([retryNotice({
        runId,
        errorType: asString(frame.error_type),
        message: asString(frame.message) ?? '',
        autoRetry: frame.auto_retry === true,
        retryCount: asNumber(frame.retry_count),
        maxRetries: asNumber(frame.max_retries),
        recovery: asString(frame.recovery) ?? 'retry',
      })]);
    }

    case 'turn_completed': {
      const status = asString(frame.status) ?? '';
      const error = asString(frame.error);
      // 失败的回合：一条 `error` 让气泡收敛成失败（带 Retry），不再补 finish。
      if (status === 'failed' && error) return stampAll([errorEvent(error)]);
      return stampAll([{ event: 'finish', finish_reason: finishReasonFor(status), agent: 'main' }]);
    }

    default:
      // 未知通知类型：忽略（后端加通知类型是兼容变更）。
      return [];
  }
}

/**
 * 工具结果里的子代理 artifact → 主车道的 `artifact{task}` 事件。
 *
 * `spawn_agent` 在 `ToolOutput.artifact` 里带 `{task_id, action:"spawned",
 * description, prompt, type}`（issue #306）。这条事件与 dsalpa 的 Task 卡
 * 同形，前端据此建卡并按 `tool_call_id` 把 spawn 调用关联到
 * `task:<agent_id>`。
 */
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

/** `turn_completed.status` → dsalpha 的 `finish_reason` 词汇。 */
function finishReasonFor(status: string): string {
  switch (status) {
    case 'cancelled':
    case 'interrupted':
      return 'stopped';
    case 'failed':
      // 没有 error 文本的失败：仍然收尾，不假装成功。
      return 'error';
    default:
      return 'stop';
  }
}

/** 一条 item 通知 → 事件。`open` 表示还在进行中（started/updated）。 */
function projectItem(frame: RoostbotFrameWithEvent, notification: string): FrontendEvent[] {
  const item = asRecord(frame.item) as unknown as RoostbotItem | undefined;
  if (!item || typeof item.id !== 'string') return [];
  const open = notification !== 'item_completed';
  switch (itemType(item)) {
    case 'agent_message':
      // started：空文本，没有可画的内容（气泡由发消息那侧建好）。
      // completed：item 里是累积全文，再发正文会重复——只发收尾块。
      return notification === 'item_completed' ? [textFinish()] : [];
    case 'reasoning':
      // 我们的 Reasoning 是一次性快照（started + completed 都带全文，无 delta；
      // 真要流式，`item_delta` 那支靠 hint 认出 reasoning）。
      if (notification === 'item_started') {
        const text = asString(item.text) ?? '';
        return text
          ? [reasoningSignal('start'), reasoningChunk(text)]
          : [reasoningSignal('start')];
      }
      // completed：正文已经在 started 发过，这里只关闸（否则重复）。
      return notification === 'item_completed' ? [reasoningSignal('complete')] : [];
    case 'tool_call':
      // started 必发；completed 只在带参数时再发一次（handler 按 id upsert，幂等）。
      return open || item.args !== undefined ? toolCalls(item) : [];
    case 'tool_result': {
      if (open) return [];
      // `spawn_agent` 的结果带 `{task_id, action:"spawned"}` artifact：除了
      // 工具结果本身，再补一张主车道的任务卡，并把 toolCallId 关联到
      // `task:<agent_id>`（issue #306）。
      const taskCard = taskCardFromArtifact(item);
      return taskCard ? [taskCard, ...toolResult(item)] : toolResult(item);
    }
    case 'approval_request': {
      const decision = item.decision;
      // 已作答的不再发：答案由随后的 tool_call_result 落定，重复发会把卡片拨回
      // pending。待决（`decision` 是 null/缺字段）一律发——旧帧的 completed 也发，
      // 宁可多一张卡，也不要审批框丢掉。
      return typeof decision === 'string' && decision.length > 0 ? [] : [approvalInterrupt(item)];
    }
    case 'user_message':
      // 图片引用随事件走：`metadata.attachments` 是历史回放处理器恢复缩略图的
      // 字段，实时 steer 落库后刷新也要靠同一条形状（见 `events.userMessage`）。
      return open ? [] : [userMessage(item)];
    case 'error':
      return open ? [] : [errorEvent(asString(item.message) ?? '')];
    case 'plan':
      // 计划整表替换：每次更新都落一条 `todo_update`（前端按 order 追加段，
      // 卡片只显示最后一张）。
      return [todoUpdate(item)];
    case 'command_output':
      return open ? [] : [commandOutput(item)];
    case 'sub_agent_result': {
      if (open) return [];
      // 终态确认：卡片已经由实时 `subagent_*` 或历史 artifact 建好，这里
      // 只补一次状态（幂等），不重复画内容。旧 item 没有 `agent_id` 时用
      // 子线程 id 兜底（任务接口两种 id 都认）。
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
      // 图表标注（`chart_annotation`）靠这条实时事件增删：列表接口只负责
      // 打开页面时的全量对齐。`todo_update` / `command_output` 已有自己的通道，
      // 这里不重发（重复会把卡片画两遍）。
      if (open) return [];
      const artifactType = asString(item.artifact_type) ?? '';
      if (artifactType === 'todo_update' || artifactType === 'command_output') return [];
      if (!artifactType) return [];
      return [{
        event: 'artifact',
        artifact_type: artifactType,
        artifact_id: asString(item.artifact_id) ?? '',
        payload: asRecord(item.payload),
      } as unknown as FrontendEvent];
    }
    default:
      // system_message / summary / compaction / series_marker 不进对话渲染
      // （内部归因事实）；未知类型同样静默（后端加变体是兼容变更）。
      return [];
  }
}

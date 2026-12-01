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
  subagentDone,
  subagentStarted,
  subagentStatus,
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
 * | `subagent_started` | `subagent_started` | 卡片立即出现（issue #306）|
 * | `subagent_tool_call` | `tool_calls` | 任务车道：子代理的工具行 |
 * | `subagent_tool_result` | `tool_call_result` | 同上 |
 * | `subagent_message`(reasoning) | `message_chunk`（`reasoning_signal` + 正文）| 同主车道 |
 * | `subagent_message`(agent_message) | `message_chunk`（delta 正文 / 收尾）| 同主车道 |
 * | `subagent_status` | `subagent_status` | 状态卡片（running / 终态）|
 * | `subagent_done` | `subagent_done` | 终态 + 用量 |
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
  const stamp = (event: FrontendEvent): FrontendEvent => {
    if (seq !== undefined) {
      event._eventId = seq;
      event._cursor = frameCursor(runId, seq);
    }
    if (threadId) event.thread_id = threadId;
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

    // issue #306：后端把子代理的实时帧转发到**父 run 的 SSE** 上。这些帧不再
    // 携带自己的 run_id/thread_id（外面那层是父 run 的），因此路由只认 `agent`
    // ——事件必须盖上它，`processStreamEvent` 才会送进任务车道而不是主对话。
    case 'subagent_started':
    case 'subagent_tool_call':
    case 'subagent_tool_result':
    case 'subagent_message':
    case 'subagent_status':
    case 'subagent_done':
      return stampAll(projectSubagentFrame(frame, type));

    default:
      // 未知通知类型：忽略（后端加通知类型是兼容变更）。
      return [];
  }
}

/**
 * 子代理转发帧 → 前端事件（issue #306）。
 *
 * 和 `projectItem` 对主车道帧的映射**逐条对齐**：正文/推理的 start(快照)/
 * delta(增量)/complete(全文) 三态语义完全相同（见
 * `crates/roostbot-wire/src/lib.rs` 的 `WireMapper`），所以这里不再另立一套
 * 渲染词汇，只是把事件盖上 `agent` 交给任务车道。
 *
 * 没有 `agent` 的子代理帧不投影：它无法被路由，落到主对话就是把子代理的正文
 * 写进主回复。
 */
function projectSubagentFrame(frame: RoostbotFrameWithEvent, type: string): FrontendEvent[] {
  const agent = asString(frame.agent);
  if (!agent) return [];
  const withAgent = (event: FrontendEvent): FrontendEvent => ({ ...event, agent });

  switch (type) {
    case 'subagent_started':
      return [subagentStarted({
        agent,
        childThreadId: asString(frame.child_thread_id),
        childRunId: asString(frame.child_run_id),
        role: asString(frame.role),
        title: asString(frame.title),
        toolCallId: asString(frame.tool_call_id),
      })];

    case 'subagent_tool_call':
      return toolCalls(asRecord(frame.item) as unknown as RoostbotItem).map(withAgent);

    case 'subagent_tool_result':
      return toolResult(asRecord(frame.item) as unknown as RoostbotItem).map(withAgent);

    case 'subagent_message': {
      const kind = asString(frame.kind) ?? '';
      const phase = asString(frame.phase) ?? '';
      const delta = asString(frame.delta) ?? '';
      if (kind === 'reasoning') {
        // 推理是快照：start 带全文，complete 的全文不再重发（否则重复）。
        if (phase === 'start') {
          return (delta
            ? [reasoningSignal('start'), reasoningChunk(delta)]
            : [reasoningSignal('start')]).map(withAgent);
        }
        if (phase === 'delta') return delta ? [withAgent(reasoningChunk(delta))] : [];
        return phase === 'complete' ? [withAgent(reasoningSignal('complete'))] : [];
      }
      if (kind === 'agent_message') {
        // start 的正文是空串（气泡占位由卡片自己建）；delta 逐字；complete
        // 是累积全文，只用来收尾，不能再发正文。
        if (phase === 'delta') return delta ? [withAgent(textChunk(delta))] : [];
        return phase === 'complete' ? [withAgent(textFinish())] : [];
      }
      // plan / 工具之外的新 item 类型：当前卡片不画，忽略（加变体是兼容变更）。
      return [];
    }

    case 'subagent_status':
      return [subagentStatus({
        agent,
        status: asString(frame.status) ?? '',
        error: asString(frame.error),
      })];

    case 'subagent_done':
      return [subagentDone({
        agent,
        status: asString(frame.status) ?? '',
        summary: asString(frame.summary),
        usage: frame.usage !== undefined ? asRecord(frame.usage) : undefined,
      })];

    default:
      return [];
  }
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
    case 'tool_result':
      return open ? [] : toolResult(item);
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
    case 'sub_agent_result':
      return open ? [] : [workflowStatus(item)];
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

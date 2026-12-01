/**
 * 事件构造器：**实时帧与历史 items 共用的那一张形状表**。
 *
 * `projectFrame.ts`（我们的通知 → 事件）与 `projectHistory.ts`（我们的 items →
 * 同一批事件）必须画出**同一个形状**，否则刷新前后不一致。这里把每个事件的
 * 字段放在一处，两边的投影只负责「什么时候发哪一个」。
 *
 * 纯函数：输入是 JSON，输出是 JSON，无 IO、无状态。
 * 字段依据是 handler 的真实读法（见 `projectFrame.ts` 顶部的表）。
 */
import { asRecord, asString, type RoostbotItem, type RoostbotPlanStep } from './frames';

/** 前端内部事件：`processStreamEvent` 的输入形状（`{event: 事件名, ...字段}`）。 */
export interface FrontendEvent {
  event: string;
  /**
   * 排序用的序号。dsalpha 的 SSE `id:` 是 Redis stream id，`parseInt` 之后直接
   * 当 segment 的 `order` 用。我们的 `id:` 是 `run:<uuid>#<seq>`，`parseInt`
   * 得 NaN → 解析器把**字符串**塞进 `_eventId`；字符串当 `order` 会让
   * `appendTextChunk` 的「后一块比前一块新」判断退化成字典序比较
   * （`"…#10" > "…#9"` 为 false），第 10 个 chunk 起就不再合并。
   * 所以投影时把游标归一化成**数字 seq**，游标原文留在 `_cursor` 里
   * （`after=<seq>` 与 `Last-Event-ID` 在我们的路由里等价）。
   */
  _eventId?: number;
  /** `run:<run_id>#<seq>`，重连时原样回传（后端按它解析 seq）。 */
  _cursor?: string;
  [field: string]: unknown;
}

const ASSISTANT = 'assistant' as const;
const USER = 'user' as const;

/** 助手正文增量。`handleTextContent` 只认 `content_type:"text"`。 */
export function textChunk(content: string): FrontendEvent {
  return {
    event: 'message_chunk', content_type: 'text', content, role: ASSISTANT,
  };
}

/**
 * 一次模型调用的正文收尾：空正文 + `finish_reason`。
 * `handleTextContent` 拿它把 `isStreaming` 落下来（`finish_reason:"stopped"`
 * 还会给气泡盖上「⏹ Stopped」）。
 */
export function textFinish(finishReason = 'stop'): FrontendEvent {
  return {
    event: 'message_chunk', content_type: 'text', content: '', finish_reason: finishReason, role: ASSISTANT,
  };
}

/**
 * 思考的开始/结束信号。**不是** `event:"reasoning_signal"`：那个名字只在
 * `types/sse.ts` 的联合类型里，活的处理器走 `message_chunk.content_type` 分支。
 */
export function reasoningSignal(content: 'start' | 'complete'): FrontendEvent {
  return {
    event: 'message_chunk', content_type: 'reasoning_signal', content, role: ASSISTANT,
  };
}

/** 思考正文增量。`handleReasoningContent` 只认 `content_type:"reasoning"`。 */
export function reasoningChunk(content: string): FrontendEvent {
  return {
    event: 'message_chunk', content_type: 'reasoning', content, role: ASSISTANT,
  };
}

/**
 * 工具调用（我们一次给完整参数，所以**不发** `tool_call_chunks`）。
 * `handleToolCalls` 按 `id` upsert 工具行；`args` 是完整参数对象。
 */
export function toolCalls(item: RoostbotItem): FrontendEvent[] {
  const callId = asString(item.call_id);
  const name = asString(item.name);
  if (!callId || !name) return [];
  return [{
    event: 'tool_calls',
    tool_calls: [{ id: callId, name, args: asRecord(item.args) }],
    role: ASSISTANT,
  }];
}

/**
 * 工具结果。handler 用 `status` 判失败（`isToolResultFailure` 先看它），所以
 * `ok=false` 一律 `status:"error"`——取消/超时的合成结果
 * （`preview:"已取消（user）"`）也走这条，卡片因此显示成失败而不是成功。
 * 结果必须落在已经 `tool_calls` 过的那条 id 上，否则 handler 静默跳过（孤儿）。
 */
export function toolResult(item: RoostbotItem): FrontendEvent[] {
  const callId = asString(item.call_id);
  if (!callId) return [];
  // 制品（图表标注 / 行情卡）随结果透传：`buildRenderBlocks` 读
  // `proc.toolCallResult.artifact`，历史回放与实时流共用这一条形状。
  // 旧 item 没有这个字段时**不写键**，事件形状与修复前逐字节一致。
  const artifact = item.artifact;
  return [{
    event: 'tool_call_result',
    tool_call_id: callId,
    content: asString(item.preview) ?? '',
    content_type: 'text',
    status: item.ok === false ? 'error' : 'success',
    role: 'tool',
    ...(artifact !== undefined ? { artifact } : {}),
  }];
}

/** 一条用户消息携带的图片，落到用户气泡的 `attachments` 上。 */
export interface UserImageAttachment {
  /** 说明（用户/前端给的）优先，回落到文件名。 */
  name: string;
  /** `image/png` / `image/jpeg` / `image/webp`。 */
  type: string;
  /** 可按 `/api/v1/...` 读回的相对地址（后端给的空串表示没有）。 */
  url: string;
  /** 工作区相对路径；气泡用它做带鉴权的读回（`url` 直接进 `<img>` 没有 Bearer）。 */
  path: string;
  [field: string]: unknown;
}

/**
 * 用户消息 item 里的 `images` → 气泡的 `attachments`。
 *
 * 后端只存引用（`{id, media_type, path, url, description, width, height}`），
 * 前端历史回放处理器（`session/history/historyHandlers.ts`）读
 * `metadata.attachments`，形状是 `{name, type, url}`。这里把两者接上：
 * `path` 额外带上，让缩略图走工作区鉴权读回而不是裸 `<img src>`。
 */
export function userImageAttachments(item: RoostbotItem): UserImageAttachment[] {
  const images = item.images;
  if (!Array.isArray(images)) return [];
  const out: UserImageAttachment[] = [];
  for (const raw of images) {
    const image = asRecord(raw);
    const path = asString(image.path) ?? '';
    const url = asString(image.url) ?? '';
    // 没有读回地址的引用画不出来；宁可少画，也不发一个空附件。
    if (!path && !url) continue;
    const id = asString(image.id) ?? '';
    const description = asString(image.description) ?? '';
    const mediaType = asString(image.media_type) ?? 'image/png';
    const name = description || (path || url).split('/').pop() || id || 'image';
    out.push({
      name,
      type: mediaType,
      url,
      path,
      ...(id ? { id } : {}),
      ...(description ? { description } : {}),
      ...(image.width !== undefined ? { width: image.width } : {}),
      ...(image.height !== undefined ? { height: image.height } : {}),
    });
  }
  return out;
}

/**
 * 用户消息 item → `user_message`（实时 steer 落库与历史回放共用）。
 *
 * 有图时把引用放进 `metadata.attachments`：历史回放的 `handleHistoryUserMessage`
 * 就是从这个字段恢复气泡下方的缩略图；无图时保持旧形状（不带 metadata）。
 */
export function userMessage(item: RoostbotItem): FrontendEvent {
  const attachments = userImageAttachments(item);
  return {
    event: 'user_message',
    content: asString(item.text) ?? '',
    role: USER,
    ...(attachments.length > 0 ? { metadata: { attachments } } : {}),
  };
}

/**
 * 审批请求 → `interrupt`（dsalpha 的 HITL 卡片事件）。
 *
 * 形状对齐 `interrupts/fromLiveEvent.ts`（`projectLiveInterrupt`）：
 * `interrupt_id` + `action_requests[]`。`action_requests[0].type` 决定卡片分支，
 * 其余走工具审批（`isToolApprovalInterrupt`）。
 *
 * roostbot 的 `approval_request` item 现在带 `kind` / `action` / `tool_call_id`
 * （`ActionKind` + 工具名），所以工具名直接取 `action`，不再从中文 reason 反解；
 * item id 就是 approval id，`action_requests[*].approval_id` 也带上它，卡片因此
 * 能按 `POST /approvals/{id}/answer` 逐张作答。
 */
export function approvalInterrupt(item: RoostbotItem): FrontendEvent {
  const payload = asRecord(item.payload);
  const reason = asString(item.reason) ?? '';
  const type = asString(payload.type);
  // `workspace_create` 等动作 kind 不是卡片分支名；只有 payload 里的 `type`
  // 才是旧前端的分支词汇。新 item 的 `kind` 透传给 `isToolApprovalInterrupt`。
  const action = asString(item.action);
  const namedAction = !!action;
  const request = type && QUESTION_TYPES.has(type)
    ? { ...payload, type }
    : {
      type,
      name: asString(payload.name) ?? action ?? toolNameFromReason(reason),
      // A named action means the item is the new shape: `payload` IS the tool
      // arguments, not a HITL envelope that happens to carry `args`.
      args: namedAction
        ? payload
        : payload.args !== undefined ? asRecord(payload.args) : payload,
      description: reason,
      tool_call_id: asString(payload.tool_call_id) ?? asString(item.tool_call_id),
      ...(item.id ? { approval_id: item.id } : {}),
    };
  return {
    event: 'interrupt',
    interrupt_id: item.id,
    // 工具审批的卡片由 `kind === 'tool_approval'` 或 name 判据
    // （`isDirectToolName` / `attempt_id` / `order`）认领。
    kind: asString(item.kind) ?? asString(payload.kind),
    action_requests: [request],
    role: ASSISTANT,
  };
}

/** `projectLiveInterrupt` 里按 `type` 分派的几个 action。 */
const QUESTION_TYPES = new Set([
  'ask_user_question',
  'create_workspace',
  'start_question',
  'ptc_agent',
  'credit_pause',
  'delete_workspace',
  'stop_workspace',
  'delete_thread',
]);

/**
 * 从两个已知的 reason 写法里反解工具名：
 * `需要确认 {action}`（`roostbot-wire`）/ `工具 {name} 需要确认`（`approval_gate`）。
 * 反解不出来返回空串（前端因此不画卡片，而不是画错）。
 */
function toolNameFromReason(reason: string): string {
  const trimmed = reason.trim();
  const suffix = '需要确认';
  if (trimmed.startsWith(suffix)) return trimmed.slice(suffix.length).trim();
  if (trimmed.startsWith('工具') && trimmed.endsWith(suffix)) {
    return trimmed.slice(2, -suffix.length).trim();
  }
  return '';
}

/**
 * 计划 → `artifact{todo_update}`：payload 是前端 `TodoPayload` 的形状
 * （`{todos,total,completed,in_progress,pending}`，`handleTodoUpdate` 只读这几个）。
 */
export function todoUpdate(item: RoostbotItem): FrontendEvent {
  const steps = Array.isArray(item.steps) ? (item.steps as RoostbotPlanStep[]) : [];
  const todos = steps.map((step, index) => ({
    id: String(index + 1),
    content: typeof step?.step === 'string' ? step.step : '',
    status: step?.status === 'in_progress'
      ? 'in_progress'
      : step?.status === 'completed' ? 'completed' : 'pending',
  }));
  return {
    event: 'artifact',
    artifact_type: 'todo_update',
    // 同一个 plan item 反复更新：用 item id 当卡片基名，段 id 由 handler 派生。
    artifact_id: item.id,
    payload: {
      todos,
      total: todos.length,
      completed: todos.filter((todo) => todo.status === 'completed').length,
      in_progress: todos.filter((todo) => todo.status === 'in_progress').length,
      pending: todos.filter((todo) => todo.status === 'pending').length,
    },
  };
}

/** 交棒命令的输出。前端目前没有 `command_output` 制品分支（静默丢弃）。 */
export function commandOutput(item: RoostbotItem): FrontendEvent {
  return {
    event: 'artifact',
    artifact_type: 'command_output',
    artifact_id: item.id,
    payload: asRecord(item),
  };
}

/**
 * 子代理结案 → `workflow_status`（设计表里的「部分映射」）。
 *
 * 子代理是另一条 thread（ADR 0006），这条 item 只是父线程里的结案摘要；
 * issue #306 的实时卡片走父 SSE 上的 `subagent_*` 帧（见上面的构造器），
 * 本事件仍然没有处理器，**不得**再拿它建一张卡或再计一次 token。
 */
export function workflowStatus(item: RoostbotItem): FrontendEvent {
  return {
    event: 'workflow_status',
    status: asString(item.status) ?? 'completed',
    thread_id: asString(item.child_thread_id),
    summary: asString(item.summary),
    agent: 'main',
  };
}

/**
 * 子代理起跑（`subagent_started`）→ `subagent_started`。
 *
 * 后端在**父 run 的 SSE** 上转发（child 帧不需要前端再开一条 mux），`agent` 是
 * 父线程里的稳定标识 `task:<sa-id>`：`processStreamEvent` 靠它把事件路由到
 * 任务车道（`isSubagentEvent` / `taskIdFromEvent`）。空字段省略（wire 上是
 * 空串/缺省），`tool_call_id` 用来把卡片挂回父会话里那次 `spawn_agent` 调用。
 */
export function subagentStarted(fields: {
  agent: string;
  childThreadId?: string;
  childRunId?: string;
  role?: string;
  title?: string;
  toolCallId?: string;
}): FrontendEvent {
  return {
    event: 'subagent_started',
    agent: fields.agent,
    ...(fields.childThreadId ? { child_thread_id: fields.childThreadId } : {}),
    ...(fields.childRunId ? { child_run_id: fields.childRunId } : {}),
    ...(fields.role ? { role: fields.role } : {}),
    ...(fields.title ? { title: fields.title } : {}),
    ...(fields.toolCallId ? { tool_call_id: fields.toolCallId } : {}),
  };
}

/**
 * 子代理运行状态（`subagent_status`）→ `subagent_status`。
 *
 * `status` 用回合词表（`running` / `completed` / `failed` / `cancelled` /
 * `interrupted`）；终态归一化由 handler 走 `normalizeWireStatus`。
 */
export function subagentStatus(fields: {
  agent: string;
  status: string;
  error?: string;
}): FrontendEvent {
  return {
    event: 'subagent_status',
    agent: fields.agent,
    status: fields.status,
    ...(fields.error ? { error: fields.error } : {}),
  };
}

/**
 * 子代理终态（`subagent_done`）→ `subagent_done`。
 *
 * `usage` 是 core `Usage`（input/output/cache 等原始字段），映射成
 * `SubagentTokenUsage` 由任务车道做（`lib/roostbot` 不依赖页面工具层）。
 * 它**不是**增量：一次子回合的累计值，直接覆盖卡片用量。
 */
export function subagentDone(fields: {
  agent: string;
  status: string;
  summary?: string;
  usage?: Record<string, unknown>;
}): FrontendEvent {
  return {
    event: 'subagent_done',
    agent: fields.agent,
    status: fields.status,
    ...(fields.summary ? { summary: fields.summary } : {}),
    ...(fields.usage ? { usage: fields.usage } : {}),
  };
}

/** 错误 item / 失败的回合 → `error`（气泡收敛成失败，带 Retry）。 */
export function errorEvent(message: string): FrontendEvent {
  return {
    event: 'error', error: message, message, content: message, agent: 'main',
  };
}

/**
 * 可重试失败的恢复建议（ADR 0023 的 `retry` 帧）。
 *
 * `processStreamEvent` 的 retry 分支读 `auto_retry` / `retry_count` /
 * `max_retries` / `recovery`，`readRetryNotice` 决定下一次尝试是 `POST /retry`
 * 还是原样重发；`run_id` 让失败后仍能定位这次尝试。
 */
export function retryNotice(fields: {
  runId: string;
  errorType?: string;
  message: string;
  autoRetry: boolean;
  retryCount?: number;
  maxRetries?: number;
  recovery: string;
}): FrontendEvent {
  return {
    event: 'retry',
    run_id: fields.runId,
    error_type: fields.errorType,
    message: fields.message,
    error: fields.message,
    auto_retry: fields.autoRetry,
    retry_count: fields.retryCount,
    max_retries: fields.maxRetries,
    recovery: fields.recovery,
    agent: 'main',
  };
}

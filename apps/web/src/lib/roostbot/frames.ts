/**
 * 我们后端（roostbot）的线上类型，逐个照抄 `crates/roostbot-protocol`。
 *
 * 这里**只描述 JSON 形状**：不做校验、不做默认值填充、不猜字段。
 * 后端加字段是兼容变更（旧客户端忽略未知字段），所以每个结构都留了
 * 索引签名；后端加**变体**同样兼容，因此 `type` 一律用 `string` 收，
 * 未知类型在投影里落到空数组（见 `projectFrame.ts`）。
 *
 * 对照的源文件：
 * - `crates/roostbot-protocol/src/notification.rs`（`Frame` / `Notification`）
 * - `crates/roostbot-protocol/src/item.rs`（`Item` / `ItemKind`）
 * - `crates/roostbot-protocol/src/sse.rs`（`id: run:<run_id>#<seq>`）
 */

/** `ItemStatus`：item 的生命周期。 */
export type RoostbotItemStatus = 'started' | 'completed' | 'failed';

/** `TurnStatus`：回合终态（也出现在 `turn_completed` 帧上）。 */
export type RoostbotTurnStatus =
  | 'running'
  | 'completed'
  | 'failed'
  | 'cancelled'
  | 'interrupted';

/** `ItemKind` 线上字符串（`#[serde(tag = "type", rename_all = "snake_case")]`）。 */
export type RoostbotItemType =
  | 'system_message'
  | 'user_message'
  | 'agent_message'
  | 'reasoning'
  | 'tool_call'
  | 'tool_result'
  | 'approval_request'
  | 'plan'
  | 'error'
  | 'command_output'
  | 'sub_agent_result'
  | 'summary'
  | 'compaction'
  | 'series_marker';

/** 计划里的一步（`PlanStep`）。 */
export interface RoostbotPlanStep {
  step: string;
  status: 'pending' | 'in_progress' | 'completed';
}

/** 用量（`roostbot_core::Usage`），跟着 `turn_completed` 走。 */
export interface RoostbotUsage {
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens?: number;
  cache_write_tokens?: number;
  estimated?: boolean;
}

/**
 * 一条 item。`ItemKind` 是 `#[serde(flatten)]` 的，所以载荷字段与
 * `id` / `turn_id` / `status` 平铺在同一层（不是 `{kind: {...}}`）。
 *
 * 载荷按需用辅助函数读（`itemText` 等），不在这里穷举：后端加变体时
 * 这里不该跟着改。
 */
export interface RoostbotItem {
  id: string;
  turn_id: string;
  status: RoostbotItemStatus;
  /** 线程内单调递增的序号；实时帧里没有（用帧的 `seq`），读历史时才有。 */
  seq?: number | null;
  /** `ItemKind` 的判别字段。 */
  type: RoostbotItemType | (string & {});
  [field: string]: unknown;
}

/** `Notification`：7 个通知类型，与帧同层平铺。 */
export type RoostbotNotificationType =
  | 'turn_started'
  | 'item_started'
  | 'item_delta'
  | 'item_updated'
  | 'item_completed'
  | 'inbox_spliced'
  | 'subagent_started'
  | 'subagent_tool_call'
  | 'subagent_tool_result'
  | 'subagent_message'
  | 'subagent_status'
  | 'subagent_done'
  | 'turn_completed';

/**
 * 一帧（`Frame`）：`run_id` / `thread_id` / `seq` + 平铺的通知载荷。
 *
 * ```text
 * data: {"run_id":"…","thread_id":"…","seq":42,"type":"item_delta",
 *        "item_id":"…","delta":"你好"}
 * ```
 */
export interface RoostbotFrame {
  run_id: string;
  thread_id: string;
  seq: number;
  /** 通知类型名（`Notification::type_name`），与 SSE 的 `event:` 行同值。 */
  type: RoostbotNotificationType | (string & {});
  [field: string]: unknown;
}

/**
 * 解析后的帧：现有 SSE 解析器（`utils/api/transport.ts` 的 `streamFetch`）在
 * JSON 上盖两个字段——
 *
 * - `event`：`event:` 行的值，就是我们的通知类型名；
 * - `_eventId`：`id:` 行。我们的 id 是 `run:<run_id>#<seq>`，`parseInt` 得 NaN，
 *   于是它被原样留成字符串（解析器里 `parseInt(...) || ev.id`）。
 *
 * 投影时**两个都读**：`event ?? type` 取类型，`_eventId` 归一化成数字 seq
 * 再交给 handler（见 `projectFrame.ts` 的 `stamp`）。
 */
export interface RoostbotFrameWithEvent extends RoostbotFrame {
  event?: string;
  _eventId?: number | string;
}

/** 游标字面量：`run:<run_id>#<seq>`（`roostbot_protocol::frame_id`）。 */
export function frameCursor(runId: string, seq: number): string {
  return `run:${runId}#${seq}`;
}

/** 从游标字面量里解出 `{runId, seq}`；不是这个形状就返回 null。 */
export function parseFrameCursor(cursor: unknown): { runId: string; seq: number } | null {
  if (typeof cursor !== 'string') return null;
  const match = /^run:(.+)#(\d+)$/.exec(cursor);
  if (!match) return null;
  const seq = Number(match[2]);
  if (!Number.isFinite(seq)) return null;
  return { runId: match[1], seq };
}

// ------------------------------------------------------------------ 读字段
// item 的载荷是平铺的 unknown 字段（合法变更不改变这些辅助函数的签名）。

export function itemText(item: RoostbotItem): string {
  const text = item.text;
  return typeof text === 'string' ? text : '';
}

export function itemType(item: RoostbotItem): string {
  return typeof item.type === 'string' ? item.type : '';
}

export function asRecord(value: unknown): Record<string, unknown> {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : {};
}

export function asString(value: unknown): string | undefined {
  return typeof value === 'string' ? value : undefined;
}

export function asNumber(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) ? value : undefined;
}

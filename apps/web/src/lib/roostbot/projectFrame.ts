/**
 * roostbot 的 `Frame` → 前端内部事件对象。
 *
 * 前端的 `processStreamEvent` 认的是 dsalpha 的事件词汇（`text_content` /
 * `tool_call` / `tool_call_result` …）。这里把它们从我们的通知投影出来，
 * **纯函数、无 IO、不做补偿**。
 *
 * 待办（按聊天路径的优先级）：
 *   item_started(agent_message)  → {event:'start'}            // 新气泡
 *   item_delta(agent_message)    → {event:'text_content'}      // 增量文本
 *   item_completed(agent_message)→ {event:'finalize'}
 *   item_started(tool_call)      → {event:'tool_call'}
 *   item_completed(tool_result)  → {event:'tool_call_result'}
 *   item_completed(approval)     → {event:'approval_request'}
 *   turn_completed               → {event:'turn_completed'}
 */

/** 我们后端的帧（与 `roostbot-protocol` 的 `Frame` 同形）。 */
export interface RoostbotFrame {
  run_id: string;
  thread_id: string;
  seq: number;
  notification: Record<string, unknown> & { type?: string };
}

/** 前端内部事件（dsalpha `processStreamEvent` 的输入形状）。 */
export type FrontendEvent = Record<string, unknown>;

/**
 * 一帧可能产出多个前端事件（例如 `item_completed(tool_call)` 既要结束工具行、
 * 又要落结果）。返回空数组表示这一帧不影响界面。
 */
export function projectFrame(frame: RoostbotFrame): FrontendEvent[] {
  // 骨架阶段：先只做最基础的透传，具体映射在接入聊天页时逐条补齐。
  return [{ event: 'roostbot_frame', frame }];
}

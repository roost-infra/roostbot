/**
 * roostbot 的 `items` → 前端内部的 `ChatMessage[]`。
 *
 * 我们的历史真相在 `items` 表（一条 item = 用户消息 / 回复 / 思考 / 工具调用 /
 * 工具结果 / 审批 / 计划 / 错误 / 压缩记录…）。这里把它投影成前端渲染需要的形状。
 *
 * **不做补偿**：前端需要但 item 里没有的字段，先改后端把数据写进 item，
 * 而不是在这里推。
 */

/** 我们后端的 item（与 `roostbot-protocol` 的 `Item` 同形）。 */
export interface RoostbotItem {
  id: string;
  turn_id: string;
  seq: number | null;
  status: 'started' | 'completed' | 'failed';
  kind: Record<string, unknown> & { type?: string };
}

/** 骨架：先原样透出，接入消息列表时再投影成 `ChatMessage`。 */
export function projectHistory(items: RoostbotItem[]): unknown[] {
  return items;
}

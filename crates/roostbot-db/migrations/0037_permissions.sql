-- 权限与审批 P1+P2（docs/design/permissions.md §3.2 / §9）。
--
-- 本迁移只加**审批行**的字段；用户级永久允许**不加列**：
-- 它落在 `user_preferences.payload` 的两个严格布尔键
-- （`auto_approve_delegate` / `auto_approve_workspace_create`），
-- 原因见方案 §3.5（"先全局"，按工作区再加范围时不用改表）。
--
-- 三条语义：
--   1. `action_kind` 是审批的分类维度（tool_approval / workspace_create /
--      workspace_delete / thread_delete / delegate），缺省值让旧行仍可读；
--   2. `tool_call_id` 是模型那次调用的**真实** id，续跑按它物化 ToolCall/ToolResult
--      （旧行为用审批 id 冒充，历史里与模型的调用对不上）——旧行留空 = 回退旧行为；
--   3. `decision_message` 是用户作答时填的理由（拒绝理由 ≤500 字），终态行保留，
--      既进 `/answer` 的响应，也进 approval item 的 `message`。
alter table approvals
  add action_kind text not null default 'tool_approval',
  add tool_call_id text,
  add decision_message text,
  -- 订单类 keyed 决策（v1 留空，见方案 §3.1 与 P4）。
  add attempt_id uuid;

-- 决策值域扩大：`cancelled` 也是一种终态（用户取消/线程删除带走的 pending）。
-- 约束名是 0008 里 inline check 的默认命名；用 if exists 兼容手工建过的库。
alter table approvals drop constraint if exists approvals_decision_check;
alter table approvals add constraint approvals_decision_check
  check (decision in ('approve','deny','approve_always','timeout','cancelled'));

-- 按 (线程, 动作分类) 找 pending：列表页与"同类动作是否还有待决"都走它。
create index approvals_pending_by_owner_action
  on approvals (thread_id, action_kind) where status = 'pending';

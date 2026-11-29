-- issue #193（ADR 0032）：按 workspace 裁剪工具面。
--
-- 一张表，一个工作区最多一行 jsonb：
--
--   * `settings.enabled_tools`      白名单，非空时只剩这些；
--   * `settings.disabled_tools`     黑名单，永远赢；
--   * `settings.enabled_mcp_servers` MCP server 白名单，非空时只留这些 server 的工具；
--   * `settings.tool_exposure_mode` `detailed`（默认）/ `compact`（描述压成一行）。
--
-- 为什么是**独立表**而不是给 `workspaces` 加 `settings` 列（`threads.settings` 的做法）：
-- 工具配置只有"回合装配"这一个消费者，而 `workspaces` 的每一行都会被列表 / CRUD
-- 读到（`WorkspaceRow` → `Workspace` 有多个构造点）；塞进主表等于让列表查询多背
-- 一份无用 JSON。稀疏数据用主键表达形状最直接，`on delete cascade` 让"删工作区"
-- 不用记第二件事（不变量进数据库，AGENTS.md 规则 4）。
--
-- **没有行 = 全部默认**（不裁剪、`detailed`）。刻意不给 `workspaces` 补默认行：
-- "没配过"与"配成默认值"要能区分，前者不该产生任何读放大。
--
-- jsonb 的键合法性在应用层校验（`roostbot-store` 负责形状与默认值，与
-- `bots.rs` 的分工一致）：`unknown tool` / `tool_conflict` 这类判定需要看工作区
-- 可见的 MCP server 与内置工具名集合，不是数据库能独立判定的不变量。
create table workspace_tool_settings (
    workspace_id uuid primary key references workspaces (id) on delete cascade,
    settings     jsonb       not null default '{}'::jsonb,
    updated_at   timestamptz not null default now()
);

comment on table workspace_tool_settings is
    '工作区级工具面配置（ADR 0032）；没有行 = 不裁剪 + detailed';

-- 降级（手工执行，迁移本身不自动回滚）：
--   drop table workspace_tool_settings;

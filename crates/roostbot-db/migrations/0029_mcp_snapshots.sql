-- MCP 工具快照 + 绑定设置。T1（docs/design/mcp-implementation-plan.md）。
--
-- 为什么快照独立成表，而不是继续用 mcp_servers.tools jsonb：
--   1. 绑定是**每个工具**一条，需要在库层保证 unique (server_id, folded_name)
--      ——一个工具只有一条绑定，jsonb 数组做不到；
--   2. T3 overlay 生成 / T4 直接工具面按 binding 逐行查询，不必在应用层解大数组；
--   3. "零工具的快照"与"从未同步过"要能区分（表里有没有行），而
--      tools = '[]'::jsonb 两者同形。
--
-- server_id 需要稳定标识：0027 为了支持用户级行去掉了 (workspace_id, name) 主键，
-- 工作区级/用户级各有一条**部分**唯一索引，没有单列主键。这里补 `id uuid` 主键：
--   * 既有查询全部按 (scope, workspace_id/user_id, name) 走那两条索引，不受影响；
--   * 快照/绑定设置只认 id，server 改名/改作用域不会把快照接错；
--   * 新行由 default gen_random_uuid() 分配，存储层 INSERT 不需要改动。

alter table mcp_servers
    add column id uuid not null default gen_random_uuid();

alter table mcp_servers
    add constraint mcp_servers_pkey primary key (id);

-- server 行预设：只有 ptc_only 一个值；null = 未设置（组默认/兜底生效）。
alter table mcp_servers
    add column binding_preset text;

alter table mcp_servers
    add constraint mcp_servers_binding_preset_values
        check (binding_preset is null or binding_preset = 'ptc_only');

-- 每工具 override：{"工具原始拼写": "ptc"|"direct"|"both"}。
-- 键保留用户看到的原始拼写，查找时按折叠名（roostbot_core::mcp::fold_tool_name）。
alter table mcp_servers
    add column tool_binding jsonb not null default '{}'::jsonb;

alter table mcp_servers
    add constraint mcp_servers_tool_binding_object
        check (jsonb_typeof(tool_binding) = 'object');

-- 工具快照。folded_name 是 tool_name 的折叠结果（NFKC + trim + casefold，不删分隔符），
-- 由 Rust 侧写入并在写入时去重；唯一键保证一个折叠名只有一条绑定。
-- binding 是**同步时物化**的解析结果（改绑定设置时在同一事务里重算），
-- 读路径仍用同一解析函数算 source，两者不会各算一套。
create table mcp_tool_snapshots (
    server_id   uuid not null references mcp_servers (id) on delete cascade,
    tool_name   text not null,
    folded_name text not null,
    -- 工具自带的说明：tools 端点要原样透出，不能塞进 schema（那是 input_schema）。
    description text not null default '',
    schema      jsonb not null default '{}'::jsonb,
    binding     text not null default 'ptc'
                check (binding in ('ptc', 'direct', 'both')),
    synced_at   timestamptz not null default now(),
    -- 折叠为空的名字没有身份（例如只含空白的名字），写入前会被丢弃；库层再兜一次。
    constraint mcp_tool_snapshots_folded_not_empty check (folded_name <> ''),
    primary key (server_id, folded_name)
);

-- MCP P3（issue #256）：发现缓存 + 暴露模式 + 沙箱内 stdio 执行。
--
-- 本迁移落三件事：
--
-- 1. 执行位置 `placement`（host|sandbox）。stdio 的用户行只允许在沙箱里启动：
--    宿主进程会读到 vendor token，远端沙箱也看不到宿主里的进程。http/sse 仍由
--    宿主侧 probe（调用走 egress，契约 §4/§5）。builtin 行是 tombstone（定义在
--    部署清单，DB 只存"这个 workspace 禁用了它"），没有可启动配置，放行。
-- 2. `discovery_uses_secrets`：握手 `tools/list` 时是否带密钥（有些 server 不给
--    密钥就不列工具，见 docs/design/mcp-connectors.md §2.2）。
-- 3. 发现缓存 `mcp_discovery_snapshots` + 工具行 `read_only`：
--    - 每个 server 一行发现结果：成功记工具数/服务器名与版本，失败记错误分类与
--      消息。失败时工具行在同一事务里先删掉，读者不会看到"上一轮的成功工具 +
--      这一轮的错误"（不暴露半套工具）；
--    - `read_only` 来自 MCP 的 `readOnlyHint`，summary 暴露模式据此标出只读工具。
--
-- placement / discovery_uses_secrets 都是**配置变更**：改了位置或探测是否带密钥，
-- 没有新版本号的话前端/沙箱拿着旧缓存不会知道。所以下面重建 0060 的
-- `mcp_servers_touch_version()`，把两列加进比较元组；其余语义与 0060 逐行一致
-- （版本仍由同一个触发器在同一个事务里推进，100% 不会漏 bump）。

alter table mcp_servers
    add column placement text not null default 'host',
    add column discovery_uses_secrets boolean not null default false;

-- 既有 stdio 用户行的回填：本迁移之前它们都按"宿主执行"写入，但新不变量要求
-- stdio 用户行在沙箱里跑（P2 装进来的 server 大多就是 stdio）。不回填的话下面的
-- check 会在已有数据的库上直接失败。
update mcp_servers
   set placement = 'sandbox'
 where source = 'user' and transport = 'stdio';

alter table mcp_servers
    add constraint mcp_servers_placement_values
        check (placement in ('host', 'sandbox')),
    -- stdio 的用户行只能在沙箱里启动；builtin 行是 tombstone，不受此限。
    add constraint mcp_servers_stdio_sandbox check (
        source = 'builtin'
        or transport <> 'stdio'
        or placement = 'sandbox'
    );

comment on column mcp_servers.placement is
    'MCP 执行位置（issue #256）：host = 控制面，sandbox = 工作区沙箱；stdio 用户行必须 sandbox';
comment on column mcp_servers.discovery_uses_secrets is
    '探测 tools/list 时是否注入 vault 密钥（issue #256）';

alter table mcp_tool_snapshots
    add column read_only boolean not null default false;

comment on column mcp_tool_snapshots.read_only is
    '工具自报的只读提示（MCP readOnlyHint；issue #256）';

-- 一个 server 只有一条发现缓存：主键 = server_id，重复发现走 upsert（后到的赢）。
-- 错误分类是枚举而不是自由文本，观测/重试策略按它分流；`error_message` 只进日志
-- 与详情页，不参与判断。
create table mcp_discovery_snapshots (
    server_id     uuid not null primary key references mcp_servers (id) on delete cascade,
    -- 发现输入的指纹（server 版本/配置/工具面内容的 hash）；命中就不重复握手。
    fingerprint   text not null,
    status        text not null,
    error_kind    text,
    error_message text not null default '',
    server_name   text not null default '',
    server_version text not null default '',
    tool_count    integer not null default 0,
    discovered_at timestamptz not null default now(),
    constraint mcp_discovery_snapshots_status_values
        check (status in ('ok', 'error')),
    constraint mcp_discovery_snapshots_error_kind_values
        check (error_kind is null or error_kind in (
            'missing_dependency', 'credentials', 'network', 'protocol', 'timeout', 'other'
        )),
    constraint mcp_discovery_snapshots_tool_count_non_negative
        check (tool_count >= 0)
);

comment on table mcp_discovery_snapshots is
    'MCP 发现缓存（issue #256）：每个 server 一行，成功带工具数，失败带错误分类';

-- ---------------------------------------------------------------------------
-- 配置版本触发器（重建 0060 的版本，加 placement / discovery_uses_secrets）
-- ---------------------------------------------------------------------------

-- 配置列（任何一列变化 = 一次配置变更）。工具缓存 / updated_at / provider_config
-- 不在里面：它们不改变"这个 server 是什么能力"。与 0060 相比只多了 placement 与
-- discovery_uses_secrets 两列。
create or replace function mcp_servers_touch_version() returns trigger
language plpgsql
as $$
declare
    config_changed boolean := true;
    affected_workspace uuid;
    affected_user text;
begin
    if tg_op = 'UPDATE' then
        config_changed := (
            old.name, old.scope, old.workspace_id, old.user_id, old.new_workspaces,
            old.source, old.transport, old.command, old.args, old.env_refs, old.url,
            old.header_refs, old.enabled, old.description, old.instruction,
            old.tool_exposure_mode, old.placement, old.discovery_uses_secrets
        ) is distinct from (
            new.name, new.scope, new.workspace_id, new.user_id, new.new_workspaces,
            new.source, new.transport, new.command, new.args, new.env_refs, new.url,
            new.header_refs, new.enabled, new.description, new.instruction,
            new.tool_exposure_mode, new.placement, new.discovery_uses_secrets
        );
        if not config_changed then
            return new;
        end if;
        new.version := old.version + 1;
    end if;

    -- workspace 级行 bump 自己的 workspace；用户级行 bump 该用户全部 workspace
    -- （用户级 server 被 new_workspaces=true 继承到所有工作区，宁可多失效一次，
    -- 也不能漏一个还拿着旧工具面的 workspace）。
    affected_workspace := case when tg_op = 'DELETE' then old.workspace_id else new.workspace_id end;
    affected_user := case when tg_op = 'DELETE' then old.user_id else new.user_id end;

    if affected_workspace is not null then
        update workspaces
           set mcp_config_version = mcp_config_version + 1
         where id = affected_workspace;
    elsif affected_user is not null then
        update workspaces
           set mcp_config_version = mcp_config_version + 1
         where user_id = affected_user;
    end if;

    if tg_op = 'DELETE' then
        return old;
    end if;
    return new;
end;
$$;

-- 降级（sqlx 不做自动回滚，手工执行；回滚二进制前还要删台账行，见 0057 的说明）：
--   -- 1) 版本触发器恢复成 0060 的函数体：先重建 0060 的 mcp_servers_touch_version()
--   --    （比较元组里去掉 placement / discovery_uses_secrets），触发器本身不变。
--   -- 2) 再删本迁移的对象：
--   drop table if exists mcp_discovery_snapshots;
--   alter table mcp_tool_snapshots drop column if exists read_only;
--   alter table mcp_servers drop constraint if exists mcp_servers_stdio_sandbox;
--   alter table mcp_servers drop constraint if exists mcp_servers_placement_values;
--   alter table mcp_servers
--       drop column if exists placement, drop column if exists discovery_uses_secrets;
--   delete from _sqlx_migrations where version = 73;

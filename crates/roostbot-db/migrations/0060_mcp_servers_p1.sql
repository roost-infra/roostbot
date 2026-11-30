-- MCP P1（issue #254）：把 MCP server 从"启动配置"升级为**可管理的行 + 每 workspace
-- 生效**，为 P2 的上传安装器打底。
--
-- 0007/0027/0029 已经给了大部分列（id/scope/workspace_id/user_id/transport/command/
-- args/env_refs/url/header_refs/enabled/new_workspaces/tools/tools_synced_at）。
-- 本次补三件事：
--
-- 1. 行级字段：`source`（builtin|user）、`description`、`instruction`、
--    `tool_exposure_mode`、`version`。`description`/`instruction` 进 prompt，
--    `tool_exposure_mode` 决定工具描述压不压缩（与 ADR 0032 的 workspace 级
--    配置同一套词表：summary|detailed）。
-- 2. workspace 级配置版本：`workspaces.mcp_config_version`。**每次配置变更 +1**，
--    前端/沙箱按它失效缓存（"改完为什么还是旧工具面"的答案）。
-- 3. builtin 的 workspace 级 tombstone：内置 server 的定义仍来自**部署清单**
--    （0027 的既有决定：清单不是数据库行，DB 只存用户/工作区状态）。某个
--    workspace 禁用某个 builtin 时，落一行
--    `(workspace_id, name, transport, source='builtin', enabled=false)`；
--    启用 = 删掉这行，回到"跟随部署清单/账号开关"。
--    唯一性复用 0027 的 `(workspace_id, name) where scope='workspace'` 部分唯一
--    索引：一个 workspace 里同名只能有一条（用户行或 tombstone），所以
--    "同名冲突"由数据库拒绝，不靠应用层判断。
--
-- 版本号为什么用触发器：它是**所有读者共用的失效键**，应用层漏一次 += 缓存就
-- 永远旧。触发器和 mcp_servers 的写入在同一个事务里，没有"写完配置、还没来得及
-- bump"的窗口。工具清单缓存（`tools`/`tools_synced_at`）的写入**不算配置变更**，
-- 触发器按列排除。

alter table workspaces
    add column mcp_config_version bigint not null default 0;

comment on column workspaces.mcp_config_version is
    'MCP 配置版本（issue #254）：该 workspace 的 MCP 配置每次变更 +1，前端/沙箱的缓存失效键';

alter table mcp_servers
    -- 定义来源：user = 用户/插件写的行；builtin = 部署清单里的内置 server。
    -- builtin 行只可能是 workspace 级 tombstone（见下面的 check）。
    add column source text not null default 'user',
    add column description text not null default '',
    add column instruction text not null default '',
    -- 与 ADR 0032 的 workspace 级 `tool_exposure_mode` 同一套词表；
    -- `compact`/`full` 是历史拼写，落库前归一成 summary/detailed。
    add column tool_exposure_mode text not null default 'summary',
    -- 行级配置版本：配置列变化时 +1（触发器维护）。工具缓存写入不推进它。
    add column version bigint not null default 1;

alter table mcp_servers
    add constraint mcp_servers_source_values
        check (source in ('builtin', 'user')),
    add constraint mcp_servers_tool_exposure_mode_values
        check (tool_exposure_mode in ('summary', 'detailed')),
    -- builtin 定义在部署清单里，DB 不复制配置；所以 builtin 行只能是 workspace
    -- 级的禁用 tombstone。这条 check 让"builtin 行被当成可启动配置"不可能落库。
    add constraint mcp_servers_builtin_tombstone check (
        source = 'user'
        or (scope = 'workspace' and enabled = false)
    );

-- tombstone 只需要名字/transport/状态，没有 command/url：0027 的 transport 形状
-- check 要为 builtin 行放行（用户行仍按原规则校验）。
alter table mcp_servers drop constraint mcp_servers_transport_shape;
alter table mcp_servers add constraint mcp_servers_transport_shape check (
    source = 'builtin'
    or (transport = 'stdio' and command is not null)
    or (transport in ('sse', 'http') and url is not null)
);

-- tombstone 的读取路径（"这个 workspace 禁用了哪些 builtin"）走这条。
create index mcp_servers_builtin_by_workspace
    on mcp_servers (workspace_id, name) where source = 'builtin';

-- ---------------------------------------------------------------------------
-- 配置版本触发器
-- ---------------------------------------------------------------------------

-- 配置列（任何一列变化 = 一次配置变更）。工具缓存 / updated_at / provider_config
-- 不在里面：它们不改变"这个 server 是什么能力"。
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
            old.tool_exposure_mode
        ) is distinct from (
            new.name, new.scope, new.workspace_id, new.user_id, new.new_workspaces,
            new.source, new.transport, new.command, new.args, new.env_refs, new.url,
            new.header_refs, new.enabled, new.description, new.instruction,
            new.tool_exposure_mode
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

drop trigger if exists mcp_servers_touch_version on mcp_servers;
create trigger mcp_servers_touch_version
    before insert or update or delete on mcp_servers
    for each row execute function mcp_servers_touch_version();

-- 内置 server 的每用户开关也会改变 workspace 的有效 MCP 列表（账号级关闭会让
-- 该用户在**所有** workspace 里看不到它），所以同样推进版本。
create or replace function mcp_builtin_enabled_touch_version() returns trigger
language plpgsql
as $$
declare
    affected_user text;
begin
    affected_user := case when tg_op = 'DELETE' then old.user_id else new.user_id end;
    update workspaces
       set mcp_config_version = mcp_config_version + 1
     where user_id = affected_user;
    if tg_op = 'DELETE' then
        return old;
    end if;
    return new;
end;
$$;

drop trigger if exists mcp_builtin_enabled_touch_version on mcp_builtin_enabled;
create trigger mcp_builtin_enabled_touch_version
    before insert or update or delete on mcp_builtin_enabled
    for each row execute function mcp_builtin_enabled_touch_version();

-- 降级（sqlx 不做自动回滚，手工执行；回滚二进制前还要删台账行，见 0057 的说明）：
--   drop trigger if exists mcp_builtin_enabled_touch_version on mcp_builtin_enabled;
--   drop function if exists mcp_builtin_enabled_touch_version();
--   drop trigger if exists mcp_servers_touch_version on mcp_servers;
--   drop function if exists mcp_servers_touch_version();
--   drop index if exists mcp_servers_builtin_by_workspace;
--   alter table mcp_servers drop constraint if exists mcp_servers_source_values;
--   alter table mcp_servers drop constraint if exists mcp_servers_tool_exposure_mode_values;
--   alter table mcp_servers drop constraint if exists mcp_servers_builtin_tombstone;
--   alter table mcp_servers drop constraint if exists mcp_servers_transport_shape;
--   alter table mcp_servers add constraint mcp_servers_transport_shape check (
--       (transport = 'stdio' and command is not null)
--       or (transport in ('sse','http') and url is not null));
--   alter table mcp_servers
--       drop column if exists source, drop column if exists description,
--       drop column if exists instruction, drop column if exists tool_exposure_mode,
--       drop column if exists version;
--   alter table workspaces drop column if exists mcp_config_version;
--   delete from _sqlx_migrations where version = 60;

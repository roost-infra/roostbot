-- 用户级 MCP（跨工作区）+ 内置服务目录的每用户开关。批次 5b。
--
-- 背景（docs/contracts/mcp.md）：
--   0007 只有**工作区级** server（主键 (workspace_id, name)）。用户级 server 属于
--   账号，创建一次就在该用户的多个工作区可见（是否带入新工作区由 new_workspaces 决定）。
--
-- 形状选择：不新建第二张表，而是在 mcp_servers 上加 `scope` 判别式。
--   scope = 'workspace' → workspace_id 非空、user_id 为空（0007 的全部既有行为）；
--   scope = 'user'      → workspace_id 为空、user_id 非空（跨工作区，不绑任何工作区）。
-- 这样工作区级的 8 条路由与查询**逐字节不变**（它们都带 `workspace_id = $1`，
-- 用户行的 workspace_id 是 NULL，永远匹配不到），也不需要数据迁移。
--
-- 并发不变量仍在库里：
--   * 工作区级重名 → `mcp_servers_workspace_scope_name` 部分唯一索引；
--   * 用户级重名   → `mcp_servers_user_scope_name` 部分唯一索引；
-- 原来的复合主键 (workspace_id, name) 必须去掉：Postgres 的主键列不能为 NULL，
-- 而用户级行故意没有工作区。

-- 1) 加判别式与用户级列。默认值让 0007 的既有行原地变成工作区级。
alter table mcp_servers
    add column scope text not null default 'workspace',
    add column user_id text,
    -- 该用户以后新建的工作区是否自动带上这个 server。只对 scope='user' 有意义；
    -- 工作区级行必须为 false，由下面的 check 保证。
    add column new_workspaces boolean not null default false;

alter table mcp_servers
    add constraint mcp_servers_scope_values
        check (scope in ('workspace', 'user'));

-- 两个方向的形状都写进库里：漏判不会落出"无主"或"双主"的行。
alter table mcp_servers
    add constraint mcp_servers_scope_owner check (
        (scope = 'workspace' and workspace_id is not null and user_id is null
            and new_workspaces = false)
        or (scope = 'user' and workspace_id is null and user_id is not null)
    );

-- 2) 主键 → 两条部分唯一索引。
--
-- **顺序不能反**：Postgres 不允许对"主键里的列"执行 `drop not null`
-- （报 `column "workspace_id" is in a primary key`），所以必须先拆主键。
alter table mcp_servers drop constraint mcp_servers_pkey;
alter table mcp_servers alter column workspace_id drop not null;

create unique index mcp_servers_workspace_scope_name
    on mcp_servers (workspace_id, name) where scope = 'workspace';
create unique index mcp_servers_user_scope_name
    on mcp_servers (user_id, name) where scope = 'user';

-- 用户级列表 / 上限计数走这条。
create index mcp_servers_by_user_scope on mcp_servers (user_id) where scope = 'user';

-- 3) 内置服务目录的每用户开关。
--
-- 内置服务清单是**部署配置**（与 models.json 同级的 builtin_mcp.json），不是数据库行；
-- 数据库只存"这个用户把它关了没有"。没有行 = 启用（默认开），所以幂等写入用 upsert。
-- name 不在清单里时 API 返回 404，因此这里不需要外键。
create table mcp_builtin_enabled (
    user_id    text not null,
    name       text not null,
    enabled    boolean not null,
    updated_at timestamptz not null default now(),
    primary key (user_id, name)
);

-- 工作区与文件（进阶）：分片上传、文件授权、图表批注、工作区事件流，
-- 以及工作区排序用的 `workspaces.position`。
--
-- 迁移编号说明：0016（电脑）/0017（集成账号）/0018（插件）/0021（bot 身份）
-- 已被并行批次占用；批次 1b 从 0020 起编号，避开撞号。
--
-- 磁盘仍是文件内容的真相，这里只存**进程重启后还得记住的元数据**：
--   * 分片上传的进度（parts 是 `{"1": "<sha256>", ...}`）；
--   * 只读文件授权的令牌与过期时间；
--   * 图表批注（按 workspace_id + chart_id 唯一）；
--   * 工作区变更事件（客户端轮询 `?after=`，不做 SSE）。
--
-- 并发不变量（AGENTS.md 第 4 条）：
--   * `complete` 用 `update … where status='receiving'` 做 CAS，只有一个请求能合并；
--   * `chart_annotations` 用唯一索引表达"每个图表只有一条"，写入走 upsert；
--   * `workspace_events.id` 自增，分页游标就是它，天然有序。

create table file_uploads (
    id              uuid primary key,
    workspace_id    uuid not null references workspaces (id) on delete cascade,
    path            text not null,
    size_bytes      bigint not null check (size_bytes >= 0),
    part_size       integer not null check (part_size > 0),
    -- part 号（从 1 开始）→ 分片 sha256。jsonb 让"重传同号覆盖"是一次原子写。
    parts           jsonb not null default '{}'::jsonb,
    status          text not null default 'receiving'
                    check (status in ('receiving','completing','completed','canceled')),
    -- complete 成功后回填：整体 sha256 与最终字节数（重复 complete 幂等返回它们）。
    sha256          text,
    completed_bytes bigint,
    created_at      timestamptz not null default now(),
    updated_at      timestamptz not null default now()
);
create index file_uploads_by_workspace on file_uploads (workspace_id, created_at desc);

-- 文件授权：**只读、单文件、带过期**。令牌是发起端生成的不可枚举随机串。
create table file_grants (
    token        text primary key,
    workspace_id uuid not null references workspaces (id) on delete cascade,
    path         text not null,
    expires_at   timestamptz not null,
    created_at   timestamptz not null default now()
);
create index file_grants_by_workspace on file_grants (workspace_id, expires_at);

create table chart_annotations (
    id           uuid primary key,
    workspace_id uuid not null references workspaces (id) on delete cascade,
    chart_id     text not null,
    payload      jsonb not null,
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    unique (workspace_id, chart_id)
);

create table workspace_events (
    id           bigint generated always as identity primary key,
    workspace_id uuid not null references workspaces (id) on delete cascade,
    kind         text not null,
    payload      jsonb not null default '{}'::jsonb,
    created_at   timestamptz not null default now()
);
create index workspace_events_by_workspace on workspace_events (workspace_id, id);

-- 工作区排序：`POST /workspaces/reorder` 整批写。默认 null = 未排序，
-- 列表按 `position nulls last, updated_at desc` 排（未排序的仍按最近修改）。
alter table workspaces add column position integer;
create index workspaces_by_user_position on workspaces (user_id, position);

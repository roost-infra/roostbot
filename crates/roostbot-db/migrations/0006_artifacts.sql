-- 制品（artifacts）：工作区文件的"可分享视图"。
--
-- 三条不变量（见 docs/contracts/artifacts.md §2/§4）：
--   1. 内容仍在工作区磁盘上，制品只是引用；版本发布时才把快照复制到
--      `<ROOSTBOT_ARTIFACTS_DIR>/<artifact_id>/<seq>/`，之后与工作区解耦；
--   2. `(artifact_id, seq)` 是版本主键，快照不可变：同一 seq 永不覆盖；
--   3. 分享码 `code` 全局唯一，未分享时为 null；撤销分享 = 置空（再次发布生成新码）。
--
-- 迁移编号说明：0004（workspaces）与 0005（users）在其它分支，本分支基于
-- 0001–0003，因此这里 **不建 workspace_id 的外键**（外键目标表还不存在）。
-- 等 0004 合并进主干后，把下面这一行改成
--   workspace_id uuid not null references workspaces (id) on delete cascade,
-- 并在合并后的基线里补一条新迁移把约束加上；`DirWorkspaceSource` 届时也改成
-- 从 `workspaces.root_path` 取根目录（只改 root_for 一处）。
-- bound_thread_id 可以现在就引用 threads：threads 表在 0001 里。

create table artifacts (
    id              uuid primary key,
    workspace_id    uuid not null,
    path            text not null,
    name            text not null,
    title           text,
    label           text,
    code            text unique,
    shared_at       timestamptz,
    keep_updated    boolean not null default true,
    latest_seq      integer not null default 0,
    bound_thread_id uuid references threads (id) on delete set null,
    created_at      timestamptz not null default now(),
    updated_at      timestamptz not null default now()
);
create index artifacts_by_workspace on artifacts (workspace_id, updated_at desc);
create index artifacts_by_thread on artifacts (bound_thread_id);

create table artifact_versions (
    artifact_id  uuid not null references artifacts (id) on delete cascade,
    seq          integer not null,
    entry_path   text not null,
    byte_len     bigint not null,
    sha256       text not null,
    origin       text not null check (origin in ('owner', 'keep_updated', 'legacy')),
    title        text,
    label        text,
    published_at timestamptz not null default now(),
    primary key (artifact_id, seq)
);

create table artifact_comments (
    id           uuid primary key,
    artifact_id  uuid not null references artifacts (id) on delete cascade,
    version_seq  integer,
    author       text not null,
    body         text not null,
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now(),
    deleted_at   timestamptz
);
create index artifact_comments_by_artifact on artifact_comments (artifact_id, created_at);

create table artifact_reads (
    user_id      text not null,
    artifact_id  uuid not null references artifacts (id) on delete cascade,
    last_read_at timestamptz not null default now(),
    primary key (user_id, artifact_id)
);

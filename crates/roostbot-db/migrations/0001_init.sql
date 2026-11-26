-- roostbot 初始 schema。
-- 设计原则见 docs/adr/0003-events-as-truth.md：
--   1. 事件表是回放的唯一真相，不再有"图状态快照"；
--   2. 并发不变量用部分唯一索引表达，不靠应用层约定；
--   3. 延迟工作统一进 jobs 表，用 SKIP LOCKED 认领。

create table threads (
    id          uuid primary key,
    user_id     text not null,
    title       text,
    status      text not null default 'active'
                check (status in ('active', 'archived', 'deleted')),
    created_at  timestamptz not null default now(),
    updated_at  timestamptz not null default now()
);
create index threads_by_user on threads (user_id, updated_at desc);

create table runs (
    id          uuid primary key,
    thread_id   uuid not null references threads (id) on delete cascade,
    status      text not null
                check (status in ('queued', 'running', 'completed', 'failed', 'cancelled', 'interrupted')),
    error       text,
    started_at  timestamptz not null default now(),
    finished_at timestamptz
);
create index runs_by_thread on runs (thread_id, started_at desc);
-- 准入的权威：同一线程同时只能有一个 running 的 run。
-- 冲突由数据库拒绝，应用层只需要把唯一冲突翻译成 409。
create unique index runs_one_running_per_thread
    on runs (thread_id) where status = 'running';

create table events (
    run_id      uuid not null references runs (id) on delete cascade,
    seq         bigint not null,
    lane        text not null,
    payload     jsonb not null,
    created_at  timestamptz not null default now(),
    primary key (run_id, seq)
);

create table jobs (
    id          uuid primary key,
    kind        text not null,
    payload     jsonb not null default '{}'::jsonb,
    status      text not null default 'queued'
                check (status in ('queued', 'running', 'done', 'dead')),
    run_at      timestamptz not null default now(),
    locked_at   timestamptz,
    locked_by   text,
    attempts    integer not null default 0,
    last_error  text,
    created_at  timestamptz not null default now()
);
create index jobs_ready on jobs (status, run_at);

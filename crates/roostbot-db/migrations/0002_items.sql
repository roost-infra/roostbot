-- 历史事实：items 表。
--
-- 与 0001_init.sql 的设计原则一致：
--   1. item 是模型上下文的唯一来源（events 表只是 run 内回放缓存）；
--   2. 同一 (thread_id, item_id) 可以反复 upsert（plan 会整表替换）；
--   3. 线程内排序用 position，不依赖 item_id 的时间序（UUIDv7 只保证大致有序）。

-- 全局序列：保证同一线程内 position 单调递增；跨线程连续与否不影响排序。
create sequence items_position_seq;

create table items (
    thread_id uuid not null references threads (id) on delete cascade,
    item_id   uuid not null,
    run_id    uuid not null references runs (id) on delete cascade,
    turn_id   uuid not null,
    position  bigint not null default nextval('items_position_seq'),
    status    text not null check (status in ('started', 'completed', 'failed', 'cancelled')),
    kind      text not null,
    payload   jsonb not null,
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now(),
    primary key (thread_id, item_id)
);
create index items_by_thread_position on items (thread_id, position);

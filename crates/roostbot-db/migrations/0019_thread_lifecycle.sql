-- 批次 3.5：线程生命周期与回合中断。
--
-- 迁移编号说明：0015 / 0016 / 0017 / 0018 / 0021 已被并行批次（10、11、12a、
-- 12b、6b）占用，本分支从 0019 起，避免合并时撞号。
--
-- 设计原则与 0001 / 0003 / 0011 一致：
--   1. 软删、归档是**列**，不是状态机重写：`deleted_at` / `archived_at` 非空即生效，
--      「已删」由查询过滤，历史行不丢；
--   2. `runs.turn_id` 让「turn → run」可反查（契约的 interrupt 路径带 turn_id，
--      而进程内表在重启后是空的）；
--   3. 定时唤醒（wakeups）复用 automations 的调度机制：行上的 `fire_at` 是权威，
--      worker 用 `for update skip locked` 认领，进程内不放定时器；
--   4. 反馈 / 已读 / 市场观察各自一张小表，主键都带 user_id：
--      同一用户重复提交是覆盖，不同用户互不干扰；
--   5. 一个线程只有一个分享码：部分唯一索引保证，不靠应用层先查再建。

alter table threads add column archived_at timestamptz;
alter table threads add column deleted_at timestamptz;

-- 列表只扫「未删」的自己的行；带 id 让 `(updated_at, id)` 游标稳定。
create index threads_by_user_live
    on threads (user_id, updated_at desc, id desc)
    where deleted_at is null;

-- turn → run 反查（interrupt / status）。没有 turn 表的 PG 只能靠这一列。
alter table runs add column turn_id uuid;
create index runs_by_turn on runs (thread_id, turn_id) where turn_id is not null;

-- 反馈：每用户对每线程一条，重复 POST 覆盖。
create table thread_feedback (
    thread_id  uuid not null references threads (id) on delete cascade,
    user_id    text not null,
    rating     text not null check (rating in ('up', 'down')),
    comment    text,
    item_id    uuid,
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now(),
    primary key (thread_id, user_id)
);

-- 已读游标：每用户每线程一行；`last_seen_item_seq` 是线程内 item.seq。
create table thread_seen (
    thread_id           uuid not null references threads (id) on delete cascade,
    user_id             text not null,
    last_seen_item_seq  bigint not null default 0 check (last_seen_item_seq >= 0),
    updated_at          timestamptz not null default now(),
    primary key (thread_id, user_id)
);

-- 定时唤醒。worker 只认领 pending 且到期的行；cancel 只改 pending。
create table thread_wakeups (
    id          uuid primary key,
    thread_id   uuid not null references threads (id) on delete cascade,
    user_id     text not null,
    fire_at     timestamptz not null,
    prompt      text not null,
    status      text not null default 'pending'
                check (status in ('pending', 'fired', 'cancelled')),
    created_at  timestamptz not null default now(),
    fired_at    timestamptz
);
-- 只索引到期候选：已 fired / cancelled 的行不进扫描路径。
create index thread_wakeups_due on thread_wakeups (fire_at) where status = 'pending';
create index thread_wakeups_by_thread on thread_wakeups (thread_id, fire_at);

-- 市场观察（v1 只读、默认空列表；写入留给后续批次的 agent 工具）。
create table thread_market_watch (
    thread_id  uuid not null references threads (id) on delete cascade,
    user_id    text not null,
    symbols    text[] not null default '{}',
    updated_at timestamptz not null default now(),
    primary key (thread_id, user_id)
);

-- 一个线程只有一个分享码（含已撤销：重新分享复用同一个 code）。
create unique index share_links_one_per_thread
    on share_links (thread_id)
    where thread_id is not null;

-- 线程收件箱（T9：steering / queue / interrupt）。
--
-- 现在：回合在跑时再发消息 → 409 `turn_in_progress`。本迁移之后的语义是
-- **消息先进收件箱，在回合边界被原子取走**（对照 DSH 的 `ReactLoopInbox`）：
--
--   * `steer`：插进**当前回合**的下一步上下文（引擎每步组装请求前 claim）；
--   * `queue`：当前回合结束后**开新回合**（回合边界一次取一条）；
--   * `interrupt`：先取消当前回合，再按 queue 处理。
--
-- 为什么是**单表状态机**而不是 append-only 事件日志（DSH 用事件日志 + 投影）：
-- v1 只有一台 API 实例在跑一条 run，"原子 claim"用一条 `update … returning` 就是
-- 唯一的并发原语（见 `crates/roostbot-db/src/repo/inbox.rs` 的 SQL）。
-- DSH 的 append-only 日志换来的是完整审计与跨副本重放，我们 v1 不需要；
-- 需要时再加 `thread_inbox_events`，不改这张表的语义。
--
-- 状态机：`pending → claimed → delivered`，或 `pending → cancelled`。
--   * `claimed` 是"已被某个消费者取走、尚未确认落进历史/新回合"；
--   * `delivered` 是"已确认消费"（steer 已落成 UserMessage item；queue 已开新回合）；
--   * `cancelled` 是用户主动撤销（只有 pending 可以撤销）。
--
-- 列说明：
--   * `run_id`：steer 绑定到它要进入的那个 run（引擎按 run 取）；queue / interrupt
--     留空（它们属于线程，不属于某一 run）。不做外键：run 行删除后收件箱仍要能
--     读出"这条消息没送到"的审计信息。
--   * `attachments`：v1 只接受空数组（真上传走 artifact 链，见设计文档"不做"）。
--   * `idempotency_key`：`Idempotency-Key` 头。同一线程 + 同一 key 重放返回**同一行**
--     （唯一索引在下面），不是插入第二条——这是 202 重试安全的唯一权威。
create table thread_inbox (
    id             uuid primary key,
    thread_id      uuid not null references threads (id) on delete cascade,
    user_id        text not null,
    run_id         uuid,
    kind           text not null check (kind in ('steer', 'queue', 'interrupt')),
    content        text not null,
    attachments    jsonb not null default '[]'::jsonb,
    status         text not null default 'pending'
                   check (status in ('pending', 'claimed', 'delivered', 'cancelled')),
    idempotency_key text,
    claimed_at     timestamptz,
    created_at     timestamptz not null default now()
);

-- 1) pending 的到达顺序（`GET /inbox` 与 claim_next_queued 都按它取）。
create index thread_inbox_pending on thread_inbox (thread_id, created_at)
    where status = 'pending';

-- 2) "一个 run 只能 claim 一次同一条"：一旦离开 pending 就不可再被 claim。
--    对 (id) 建部分唯一索引在语义上是"非 pending 行按 id 唯一"（id 本身就是主键，
--    所以它不增加约束，只让"被 claim 过的行"有独立的索引路径）；真正的"只成功
--    一次"由 claim SQL 的 `where status = 'pending'` + `returning` 保证。
create unique index thread_inbox_claim_once on thread_inbox (id)
    where status <> 'pending';

-- 3) 幂等：同一线程 + 同一 Idempotency-Key 只允许一行。
--    `where idempotency_key is not null` 让普通消息（不带 key）互不冲突。
create unique index thread_inbox_idempotency on thread_inbox (thread_id, idempotency_key)
    where idempotency_key is not null;

-- 4) 引擎每步按 run 取 steer：没有这个索引，claim 会在 pending 索引上扫整条线程。
create index thread_inbox_steer_by_run on thread_inbox (run_id, created_at)
    where status = 'pending';

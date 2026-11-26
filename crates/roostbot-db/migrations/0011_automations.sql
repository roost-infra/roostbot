-- 自动化（automations）：到点把一条 prompt 发进已有线程。
--
-- 规格见 docs/batches/batch-07-automations.md。三条不变量写在数据库里：
--   1. 调度的权威是 `next_run_at`，不是进程内定时器：worker 用
--      `select … for update skip locked` 认领到期行，认领与推进在同一个事务里，
--      多副本同时扫也只有一行被拿到；
--   2. 每次触发落一条 `automation_executions`，并在 `jobs` 里排一条
--      `automation_fire`；触发本身不跑回合（回合由 worker 消费时起），
--      所以 API 重启、worker 崩溃都不会丢触发；
--   3. 连续失败计数与熔断（`consecutive_failures >= 3 → enabled = false`）
--      落在行上；`last_error` 保留最后一次原因，供列表与排障直接读。
--
-- 与批次文档 §2 的差异：多出 `delivery` / `last_error` / `consecutive_failures`
-- 三列。前两列是契约里 `delivery-default` 与熔断的落点，没有它们要么无法实现，
-- 要么只能把状态放进程内存（重启即丢，多副本不一致）。

create table automations (
    id                    uuid primary key,
    user_id               text not null,
    target_kind           text not null default 'thread'
                          check (target_kind in ('thread','bot')),
    target_id             uuid not null,
    cron                  text not null,
    prompt                text not null,
    -- 投递方式：v1 只有 thread（把 prompt 发进目标线程）。
    -- 取值白名单与 target_kind 保持一致，避免"能建档但永远跑不了"的配置。
    delivery              text not null default 'thread'
                          check (delivery in ('thread')),
    enabled               boolean not null default true,
    -- 下一次触发时刻。暂停/熔断时为 NULL；恢复时按 cron 从当前时刻重算。
    next_run_at           timestamptz,
    last_error            text,
    consecutive_failures  integer not null default 0,
    created_at            timestamptz not null default now(),
    updated_at            timestamptz not null default now()
);
create index automations_by_user on automations (user_id, created_at desc);
-- 部分索引：worker 只扫"启用且到期"的候选，暂停/已熔断的行不进索引。
create index automations_due on automations (next_run_at)
    where enabled and next_run_at is not null;

create table automation_executions (
    id              uuid primary key,
    automation_id   uuid not null references automations (id) on delete cascade,
    status          text not null default 'pending'
                    check (status in ('pending','fired','skipped','dismissed','failed')),
    -- 触发来源：scheduled（调度器到期）或 manual（POST /trigger）。
    trigger_kind    text not null default 'scheduled'
                    check (trigger_kind in ('scheduled','manual')),
    scheduled_for   timestamptz not null,
    run_id          uuid,
    error           text,
    created_at      timestamptz not null default now(),
    finished_at     timestamptz
);
create index automation_executions_by_automation
    on automation_executions (automation_id, scheduled_for desc);
-- 用户维度的执行记录列表（GET /automations/executions）走这条。
create index automation_executions_by_time
    on automation_executions (scheduled_for desc);

-- 每个用户一条投递默认值：新建自动化时继承它，PUT delivery-default 时全量刷新。
create table automation_delivery_defaults (
    user_id     text primary key,
    delivery    text not null default 'thread' check (delivery in ('thread')),
    updated_at  timestamptz not null default now()
);

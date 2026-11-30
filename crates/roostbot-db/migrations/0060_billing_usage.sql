-- #231：沙箱用量上报 + 回合结算重试。
--
-- Console 仍是钱包 / 价格 / 订单的唯一真相；这里只保存**待上报的用量事实**
-- 与**失败的 release**，不建账本、不算钱。
--
-- 幂等（ADR 0003：并发正确性写在数据库里）：
--   * `sandbox_runs` 主键是 `(provider, sandbox_id, started_at)`——**一段已关闭
--     区间**一行。同一个 provider 沙箱会被复用（Daytona 唤醒同名沙箱 / Docker
--     固定容器名），`(provider, sandbox_id)` 不足以标识一次运行；`started_at`
--     是控制面每次起沙箱时写下的起跑时刻，同一区间重试写入不变。上报的幂等键
--     `roostbot:<provider>:<sandbox_id>:<started_at_millis>` 与 Console 按同一区间
--     去重：resume 后的新区间必须拿到新键，否则会被上一段的"已结算"吞掉。
--   * `run_settlements.run_id` 是主键——一个回合只可能有一条待结算记录。
--   * claim 走 `for update skip locked` + 租约（`report_lease_until` / `lease_until`），
--     并发的 worker 不会同时处理同一行。
--
-- 故意**不建外键**到 users / runs：账单事实要能比用户 / 回合活得更久，
-- 不能因为删用户或归档回合把未结算的用量一起级联删掉。

create table sandbox_runs (
    sandbox_id  text not null,
    user_id     text not null,
    provider    text not null,
    cpu         double precision not null,
    memory_gb   double precision not null,
    disk_gb     integer not null,
    -- 这段区间的起跑时刻（`provider_config.sandbox_started_at`，每次 start 重写）；
    -- 与 provider / sandbox_id 一起构成区间身份。
    started_at  timestamptz not null,
    ended_at    timestamptz not null,
    tier        text not null,
    -- 上报成功时刻；非空 = 不再被 claim。
    reported_at timestamptz,
    -- 最近一次失败原因。可重试失败时 `reported_at` 仍为空，会继续重试；
    -- 不可重试 4xx 会同时写 `reported_at`（settled + error，留痕不丢）。
    report_error text,
    -- 额外的重试元数据（issue #231 的列清单之外，claim / 退避需要）。
    report_attempts    integer not null default 0,
    next_report_at     timestamptz not null default now(),
    report_lease_until timestamptz,
    created_at  timestamptz not null default now(),
    primary key (provider, sandbox_id, started_at)
);

-- 上报扫描只关心未上报的行；部分索引避免随历史增长变慢。
create index sandbox_runs_pending
    on sandbox_runs (next_report_at)
    where reported_at is null;

create table run_settlements (
    run_id     uuid primary key,
    -- release / charge 请求的完整 JSON（含稳定幂等键）。重试不再重新构造请求，
    -- 避免代码升级后字段漂移导致同一回合被当成另一笔账。
    payload    jsonb not null,
    status     text not null default 'pending'
               check (status in ('pending', 'settled')),
    attempts   integer not null default 0,
    next_at    timestamptz not null default now(),
    -- 成功结算时 Console 回执里的扣费额度；409 已结算时为空。
    charged_credits double precision,
    lease_until timestamptz,
    last_error text,
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now()
);

create index run_settlements_pending
    on run_settlements (next_at)
    where status = 'pending';

-- downgrade（sqlx 不做自动回滚，手工执行）：
-- drop index if exists run_settlements_pending;
-- drop table if exists run_settlements;
-- drop index if exists sandbox_runs_pending;
-- drop table if exists sandbox_runs;
-- delete from _sqlx_migrations where version = 60;

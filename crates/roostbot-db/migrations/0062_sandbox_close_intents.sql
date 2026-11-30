-- #231 review：沙箱关闭事实的**持久化意图**。
--
-- 原来只在 `SandboxRunRepo::insert_closed` 成功后才算记下这段用量；如果 provider.stop
-- 已经成功、而这次插入失败（随后 computers 状态更新却成功），整段可计费用量就只剩
-- 一行日志，worker 的 `claim_due` 没有任何行可重试。
--
-- 现在 `record_sandbox_closed` 先写本表（意图），再写 `sandbox_runs`（事实）：
--   * 事实写入成功 → worker 顺手删除意图；
--   * 事实写入失败 → 意图留在表里，worker 每轮把意图补写成 `sandbox_runs`，
--     再用正常的 `claim_due` 上报。
--
-- 角色与 `sandbox_runs` 相同：不建外键、不建账本；只是"必须被重试的关闭事实"。
-- 主键与 `sandbox_runs` 一致（(provider, sandbox_id, started_at) = 一段运行区间），
-- 重复关闭 / 重复补写都幂等。
create table sandbox_close_intents (
    provider    text not null,
    sandbox_id  text not null,
    user_id     text not null,
    cpu         double precision not null,
    memory_gb   double precision not null,
    disk_gb     integer not null,
    started_at  timestamptz not null,
    ended_at    timestamptz not null,
    tier        text not null,
    created_at  timestamptz not null default now(),
    primary key (provider, sandbox_id, started_at)
);

-- worker 每轮按创建时间取一批补写；历史意图很少，普通索引足够。
create index sandbox_close_intents_pending
    on sandbox_close_intents (created_at);

-- downgrade（sqlx 不做自动回滚，手工执行）：
-- drop index if exists sandbox_close_intents_pending;
-- drop table if exists sandbox_close_intents;
-- delete from _sqlx_migrations where version = 62;

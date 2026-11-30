-- bot 编辑审计（issue #240）：身份字段**真的变化**时记一行，可追溯（对齐 dsalpha
-- 的 `bot_versions`：字段级 diff，而不是整行快照）。
--
-- 为什么是一张字段级表而不是事件流：审计必须与 bot 行在**同一个事务**里写
-- （见 `roostbot-store/src/bot/pg.rs` 的 `update_bot`），而且要能按 field 过滤
-- "谁在什么时候把 persona / model / approval 改成了什么"。
--
-- 写入口径：
--   - 只有值真的变了才写（服务端对当前行做字段级 diff，同值 PATCH 不产生行）；
--   - 一次改动里每个变化的字段各一行，同一批共用**取得行锁之后**读到的
--     `clock_timestamp()`（由应用显式写入 `created_at`；列默认值只是手工插入的兜底）；
--   - `actor`：用户手改 = 该用户 `user_id`；系统维护（旧工具名修复）= `'system'`。
--
-- 为什么不能用 `default now()`：`now()` 是**事务开始时间**。并发 PATCH 里事务
-- 开始顺序与拿到行锁 / 提交顺序可能相反，按事务时间排序会把后提交的（bot 行里
-- 最新的）值排到前面，读接口与按时间重放都会得到错误的历史顺序。
--
-- 保留策略：`bots` 是**软删**（`deleted_at`），行不消失，所以版本行随 bot 行保留，
-- 审计在删除后仍然存在；只有显式的物理 delete（测试清理 / 数据清理）才 cascade。
-- 目前没有回滚接口：这张表只回答"改过什么"，回滚由运维按 field/time 重放。
create table bot_versions (
    id          uuid primary key,
    bot_id      uuid not null references bots (id) on delete cascade,
    field       text not null,
    -- 字段的新值。文本 / 枚举存 JSON 字符串，jsonb 列原样存，清空可空列存 JSON
    -- null（`jsonb 'null'`，不是 SQL NULL）——"字段被清空"和"没有这一行"是两件事。
    value       jsonb not null,
    actor       text not null,
    -- 正常写入都会显式给值（取得行锁后的 clock_timestamp）；默认值只服务手工插入。
    created_at  timestamptz not null default now()
);

-- 读接口（`GET /api/v1/bots/{bot_id}/versions`）：某 bot 最近的版本，新的在前。
-- `id` 进排序列，同一批（同一时间戳）里读出来的顺序依然确定。
create index bot_versions_by_bot on bot_versions (bot_id, created_at desc, id desc);

-- downgrade（sqlx 不做自动回滚，手工执行）：
-- drop index if exists bot_versions_by_bot;
-- drop table if exists bot_versions;
-- 回滚到**不含本迁移**的二进制时还要删台账行，否则旧二进制的 sqlx migrator 会因
-- 数据库里多出未知版本而拒绝启动（MigrateError::VersionMissing，sqlx 0.8 默认
-- ignore_missing = false）：
-- delete from _sqlx_migrations where version = 57;

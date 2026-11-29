-- issue #122：thread retry（ADR 0023）。
--
-- retry 不重写历史（ADR 0013）：它给线程新增一个 turn，从已落库的历史继续跑。
-- 这里只记「这个 run 重试的是哪个 turn」，并保证**同一个失败 turn 最多被重试一次**。
--
-- 为什么唯一索引而不是应用层检查：
--   * 两个并发 retry 请求都在「读最新 run = failed」之后通过校验时，应用层
--     的 check-then-insert 会双开；`runs_one_running_per_thread` 只在**同一时刻**
--     挡住第二个，若第一个 retry 很快结束，第二个仍会再开一个；
--   * 部分唯一索引让「一个 turn 只能有一个 retry run」成为数据库不变量，
--     撞键的一方回 409 `retry_already_started`（带已存在的 run_id）。
--
-- 为什么不是外键：turn 目前没有独立表（items 的 turn_id 只是 uuid，见
-- docs/contracts/api-v1.md §2.2 的 PG 现状），没有可引用的目标。
alter table runs add column if not exists retry_of_turn_id uuid;

-- 一个失败 turn 最多一个 retry run；普通 run 的 retry_of_turn_id 为 null，不参与。
create unique index if not exists runs_retry_of_turn
    on runs (retry_of_turn_id) where retry_of_turn_id is not null;

-- 按线程找最新 run / 找某个 turn 的 retry run：
--   select … from runs where thread_id=$1 order by started_at desc, id desc limit 1;
--   select … from runs where thread_id=$1 and retry_of_turn_id=$2;
create index if not exists runs_by_thread_started
    on runs (thread_id, started_at desc, id desc);

-- downgrade（sqlx 不做自动回滚，手工执行）：
--   drop index if exists runs_by_thread_started;
--   drop index if exists runs_retry_of_turn;
--   alter table runs drop column if exists retry_of_turn_id;

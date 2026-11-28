-- issue #55：runs 崩溃恢复——租约（心跳）+ 清扫。
--
-- 事故形状：进程在回合中途死掉（OOM / 部署 / 机器重启），`runs.status` 永远停在
-- `running`；部分唯一索引 `runs_one_running_per_thread` 让该线程此后再也起不了
-- 新回合（T9 之后表现为消息被永久 steer 进没人消费的收件箱，同样没有出口）。
--
-- 解法不是"启动时把 running 翻回 pending"（那是单进程 JSONL 的做法）：我们多进程
-- 共享 PG，同一行可能属于**另一个还活着的进程**。所以用**租约**决定谁有资格收口：
--   1. 回合运行期间定期续租（`heartbeat_at = now()`）；
--   2. 清扫只收口 `coalesce(heartbeat_at, started_at) < now() - lease` 的行，
--      且用条件 UPDATE（`where status = 'running'`）做 CAS，多进程同时扫只有一次生效。
--
-- 语义与配置见 `docs/design/run-recovery.md`。
--
-- 为什么新增列而不是复用 `started_at`：`started_at` 是"何时开始"，永不变；
-- 租约要的是"最后一次证明自己还活着"，两者混用会让长回合被误杀或短回合永不被杀。
--
-- 为什么不回填旧行：迁移时已经 `running` 的行很可能就是崩溃留下的孤儿。回填成
-- `now()` 会让它们再骗一个完整租约；留 `null` 让 `coalesce` 退回 `started_at`，
-- 首次清扫就能收口。
alter table runs add column if not exists heartbeat_at timestamptz;

-- 清扫查询的形状：`where status = 'running' and coalesce(heartbeat_at, started_at) < $cutoff`。
-- 部分索引只覆盖 running 行（永远只有极少数），表达式与查询逐字一致才会被用到。
create index if not exists runs_stale_running
    on runs (coalesce(heartbeat_at, started_at))
    where status = 'running';

-- downgrade（sqlx 不做自动回滚，手工执行）：
--   drop index if exists runs_stale_running;
--   alter table runs drop column if exists heartbeat_at;

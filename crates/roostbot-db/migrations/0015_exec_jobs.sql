-- 批次 10：交棒（hand-off）出去的命令账本。
--
-- 为什么需要它：`run_command` 等一条命令最多 `ROOSTBOT_COMMAND_WAIT_SECS`（默认 300s），
-- 到点**不杀**命令，把行写在这里、工具立刻返回 `job_id`；worker 的
-- `command_job_watch`（每 5s 自排）在命令结束后把输出回写成 thread 的一个
-- `command_output` item（item id 由 job id 派生，upsert 到同一行）。
--
-- 不变量（写在数据库里，ADR 0003「并发正确性写在数据库里」）：
--   1. 一行只在**交棒**时创建：所有 `status = 'running'` 的行都已经超过了它自己的
--      等待上限（`wait_secs`），watcher 不需要"开始时间 + 上限"的额外判定条件；
--   2. `notified_at` 是**回写 item 的认领标记**：watcher 用
--      `update … returning` 认领（多副本下同一条只写一次 item），收口时清回 null，
--      让终态再写一次（同 id upsert，前端看到的是同一行从"仍在跑"变成"结束"）；
--   3. **取消回合不杀 job**：`status` 只由进程内的等待器或 watcher 改写，
--      回合取消/线程取消都不碰这张表 —— 与 dsalpha 的 hand-off 一致。
create table command_jobs (
    id           uuid primary key,
    thread_id    uuid not null references threads (id) on delete cascade,
    run_id       uuid not null,
    -- 发起命令的回合；没有回合上下文的直接调用为 null（此时不回写 item）。
    turn_id      uuid,
    command      text not null,
    -- 交棒时的等待上限（秒）：watcher 用 `started_at + wait_secs + grace` 判断
    -- "这条跑得比等待上限还久"，于是回写一条 `still_running` 的提醒。
    wait_secs    integer not null default 300,
    status       text not null default 'running'
                 check (status in ('running', 'done', 'failed', 'killed')),
    exit_code    integer,
    stdout_tail  text not null default '',
    stderr_tail  text not null default '',
    started_at   timestamptz not null default now(),
    ended_at     timestamptz,
    notified_at  timestamptz
);

-- watcher 的两条扫描（都只走部分索引，表大了也不全表扫）。
create index command_jobs_running on command_jobs (started_at) where status = 'running';
create index command_jobs_unnotified on command_jobs (ended_at) where notified_at is null;

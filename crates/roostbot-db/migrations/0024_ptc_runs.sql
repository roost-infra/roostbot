-- 批次 13：PTC（programmatic tool calling）的运行账本。
--
-- `execute_code` 只把 **尾部 32 KiB** 的 stdout/stderr 回给模型（上下文预算），
-- 全量输出落在本表，供排障与"刚才那段脚本到底打印了什么"的回看。
--
-- 为什么不复用 `command_jobs`：那张表的不变量是"一行只在**交棒**时创建"
-- （见 0015 的注释第 1 条），PTC 是同步等待、从不交棒；把同步运行写进去会
-- 把 watcher 的 `still_running` 判定与取消语义一起弄脏。账本**机制**（start /
-- finish、状态机、尾部回传）照搬交棒账本，表另起一张。
--
-- 不变量：
--   1. 一行在**执行前**创建（`status = 'running'`），执行结束由同一个工具任务收口；
--      进程崩溃留下的 running 行不会被猜成终态（与交棒账本同一取舍）。
--   2. `stdout` / `stderr` 是**全量**（可能很大），回给模型的是截断后的尾部；
--      这也是"全量进账本"在数据库里的落点。
--   3. `code` 原样保存：能力清单（`capabilities`）与之一起，构成"这段代码被批准的是
--      什么"的可审计记录（见 docs/contracts/ptc.md §5.2 / §5.4）。
create table ptc_runs (
    id           uuid primary key,
    thread_id    uuid not null references threads (id) on delete cascade,
    run_id       uuid not null,
    -- 发起这次运行的回合；没有回合上下文的直接调用为 null。
    turn_id      uuid,
    status       text not null default 'running'
                 check (status in ('running', 'done', 'failed', 'killed')),
    code         text not null,
    code_bytes   integer not null,
    -- 本次运行**显式声明**的能力（缺省是 ["fs:read"]）。jsonb 数组。
    capabilities jsonb not null default '[]'::jsonb,
    exit_code    integer,
    -- 超时被终止（kill 进程组）→ true；此时 exit_code 可能为 null。
    killed       boolean not null default false,
    duration_ms  bigint,
    -- 全量输出（回给模型的只是尾部）。
    stdout       text not null default '',
    stderr       text not null default '',
    -- 产物清单：[{path, change, size}]，相对工作区根。
    artifacts    jsonb not null default '[]'::jsonb,
    created_at   timestamptz not null default now(),
    ended_at     timestamptz
);

-- 线程页 / 回看：按时间倒序取最近几次运行。
create index ptc_runs_thread on ptc_runs (thread_id, created_at desc);
-- 排障：还在跑的行（进程崩溃后可以人工判断，不自动猜终态）。
create index ptc_runs_running on ptc_runs (created_at) where status = 'running';

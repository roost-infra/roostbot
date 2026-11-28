-- issue #81：父 run park 在子 run 终态（wait_agent 不占进程）。
--
-- 事故形状：`wait_agent` 在进程内 await `RunHub`。等待期间一个 tokio 任务、
-- 一个准入槽位、一条 SSE 通道、一个数据库连接池里的空闲连接都被占着；
-- 进程死掉时"等待"与它等的子 run 一起消失，没有任何地方记得父回合还没收口。
--
-- 解法不是"把 wait 挪到另一个线程"，而是把**依赖关系写进数据库**：
--
--   1. 父回合调用 `wait_agent` 且子代理仍在跑 → 落一行 `run_waits`，然后
--      **结束本回合**（`Flow::Park`，终态沿用 `interrupted`），释放准入槽 /
--      心跳 / 进程；
--   2. 子 run 收口（watcher 正常结束，或崩溃后被 `run_reaper` 收口）→ 把这行
--      置为 `ready`，带上终态与摘要；
--   3. 任意进程的 waker（worker 的 `run_waker` job，或同进程的 watcher）用
--      **条件 UPDATE 认领**一行，起一个续跑回合（`StartTurn::resume`，
--      结果由 `ResumeCall::completed` 注入）——父回合因此不依赖原进程存活。
--
-- 状态机：
--   waiting ──(子 run 终态)──> ready ──(claim)──> claimed ──(起跑成功)──> done
--      │                         │                   │
--      └──(deadline 到期，直接 claim，结果按 timed_out)
--                                └──(起跑失败：release，available_at 退避)
--   claimed 超时未完成（认领进程死了）→ 可被别的 waker 重新认领。
--
-- 并发正确性在数据库里：认领是 `update … where status in ('waiting','ready') …`
-- 的条件 UPDATE；两个 waker 同时扫只有一次能拿到行（AGENTS.md 第 4 条）。
create table run_waits (
    id               uuid primary key,
    -- 发起 wait 的父 run / 回合。`parent_run_id` 一次性：一个 run 只会 park 一次。
    parent_run_id    uuid not null unique references runs (id) on delete cascade,
    parent_thread_id uuid not null references threads (id) on delete cascade,
    parent_turn_id   uuid not null,
    -- 被等待的子代理 run。父回合等的就是它的终态。
    child_run_id     uuid not null references runs (id) on delete cascade,
    child_thread_id  uuid not null references threads (id) on delete cascade,
    -- 工具调用的原样参数：续跑回合要用同一个 call_id / name / args 物化历史。
    agent_name       text not null,
    tool_call_id     text not null,
    tool_name        text not null,
    tool_args        jsonb not null default '{}'::jsonb,
    -- 等待上限（工具层的 `timeout_ms`，默认 120s）。到点后 waker 也会唤醒，
    -- 结果按 `timed_out = true` 注入——与旧的阻塞 wait 语义一致。
    deadline_at      timestamptz not null,
    status           text not null default 'waiting'
                     check (status in ('waiting', 'ready', 'claimed', 'done')),
    -- 子 run 的终态（ready 时写）：completed / failed / cancelled / interrupted。
    -- 为空 = 只可能是 deadline 到期，waker 按 timed_out 处理。
    outcome          text,
    summary          text,
    -- 下次可被认领的时间：release 失败重试的退避，也是 waiting/ready 的闸门。
    available_at     timestamptz not null default now(),
    claimed_at       timestamptz,
    claimed_by       text,
    -- 续跑成功后写回的 run（`GET /runs/{id}` 可从这里追到"被谁唤醒"）。
    resumed_run_id   uuid references runs (id) on delete set null,
    created_at       timestamptz not null default now(),
    updated_at       timestamptz not null default now()
);

-- waker 的扫描形状：`status in ('waiting','ready') and available_at <= now`。
create index run_waits_claimable on run_waits (available_at, created_at)
    where status in ('waiting', 'ready');

-- 子 run 收口时按 child_run_id 反查活跃等待（watcher / 清扫各一条）。
create index run_waits_by_child_run on run_waits (child_run_id)
    where status in ('waiting', 'ready', 'claimed');

-- 父线程维度的排查（"这个线程为什么没有动静"）。
create index run_waits_by_parent_thread on run_waits (parent_thread_id, created_at desc);

-- downgrade（sqlx 不做自动回滚，手工执行）：
--   drop table if exists run_waits;

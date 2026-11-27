-- 批次 6c：真实的子代理运行层。
--
-- ADR 0006 的模型不变：**子代理就是另一个 thread**（`threads.parent_thread_id`
-- 一列已经有了），这里不复制线程、不复制 items。本迁移只补线程列表达不了的
-- 三件事：
--
--   1. 短名字（`sa-xxxxxxxx`）：工具与模型只认这个名字，不暴露 UUID；
--   2. 并发槽位：同一父线程同时最多 N 个在跑的子代理。上限是配置项
--      （`ROOSTBOT_SUBAGENT_MAX_CONCURRENCY`，默认 3），所以不写进 check；
--      真正的硬约束是 `subagents_running_slot` 这个**部分唯一索引**：
--      同一父线程 + 同一槽位 + `status = 'running'` 只能有一行。多副本部署下
--      也不会超卖（应用层撞唯一键后换槽重试）。
--   3. 递归深度与终态：`depth` 挡住"子代理再派子代理超过 2 层"，
--      `status` 让 `PUT /subagents/{name}` 对已结束的子代理幂等地回 finished。
--
-- 删除语义：`DELETE /subagents/{name}` 只删这一行 + 把
-- `threads.parent_thread_id` 置空（解除关联），**不删子线程**——子代理的对话
-- 历史仍然是用户可读的事实（ADR 0013）。
create table subagents (
    -- 工具/模型看到的名字：`sa-` + 8 位十六进制（`SubAgentHub::next_id`）。
    name             text primary key,
    -- 子代理线程：一个线程最多登记一次。
    child_thread_id  uuid not null unique references threads (id) on delete cascade,
    parent_thread_id uuid not null references threads (id) on delete cascade,
    -- 归属：跨用户列出/操作子代理一律 404（不泄露存在性）。
    user_id          text not null,
    -- 发起 spawn 的父回合：完成通知要写进这个 turn（线程可能已经推进到下一回合）。
    parent_turn_id   uuid not null,
    -- 递归深度：根线程直接派生的是 1。应用层按 `ROOSTBOT_SUBAGENT_MAX_DEPTH`
    -- （默认 2）拒绝更深的 spawn；这里只保证非负。
    depth            integer not null check (depth >= 1),
    -- 并发槽位，1..=N。终态后行保留（历史可查），槽位由部分唯一索引自然释放。
    slot             integer not null check (slot >= 1),
    status           text not null default 'running'
                     check (status in ('running', 'completed', 'failed', 'cancelled')),
    -- spawn 时的角色名（`SubAgentSpec::role`）；会话模型/工具面仍由父线程的
    -- bot 身份决定（批次 6b 的窄化），这里只存展示与审计用。
    role             text,
    -- 当前（或最后一个）回合；`wait` 靠它订阅 RunHub 的终态。
    run_id           uuid not null references runs (id) on delete cascade,
    turn_id          uuid not null,
    -- 最后一次 agent_message 的文本（完成通知与 `result` 的摘要）。
    summary          text,
    created_at       timestamptz not null default now(),
    updated_at       timestamptz not null default now()
);

-- 并发上限的唯一权威：同一父线程的 running 行不能占同一个槽位。
create unique index subagents_running_slot
    on subagents (parent_thread_id, slot) where status = 'running';
-- 父线程的"我的子代理"列表（按创建时间）。
create index subagents_by_parent on subagents (parent_thread_id, created_at desc);
-- 按子线程反查登记行（`wait` / `result` / 完成通知）。
create index subagents_by_child_thread on subagents (child_thread_id);

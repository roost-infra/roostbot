-- issue #190：子代理的断点（resume）与结案报告（report）。
--
-- 一名字一行，挂在 `subagents` 上（`on delete cascade`：`DELETE /subagents/{name}`
-- 已经删了登记行，断点跟着走，不留孤儿）。
--
-- ## 为什么不存 messages
--
-- ADR 0006 / 0008：子代理**就是另一个 thread**，对话历史在 `items` 里，而且是
-- 唯一的真相。把 messages 复制进这张表会出现两份必然漂移的事实。所以断点记的是
-- **水位**（`turn_id` + `item_seq`：历史读到哪）与**产物路径**，`resume` 时靠水位
-- 告诉子代理"上次到哪儿"，历史本身仍从 items 投影。
--
-- ## 为什么是"一列一写入者"
--
-- 三个写入者各管一列，读取永远是并集：
--   - `report_to`（子代理主动交报告）→ `report` / `artifacts`；
--   - watcher 收口（回合终态）→ `turn_id` / `item_seq`；
--   - `update_agent`（父代理改目标/约束）→ `goal` / `constraints`。
-- 存储层的写入是**列级 patch**（`coalesce`），后写的不会抹掉先写的。
create table subagent_checkpoints (
    -- 与 `subagents.name` 一一对应。
    name        text primary key references subagents (name) on delete cascade,
    -- 水位：子代理最后一次真正跑完的回合，以及该回合读到的 item seq。
    turn_id     uuid,
    item_seq    bigint not null default 0 check (item_seq >= 0),
    -- 产物路径（相对工作区根），jsonb 数组。给列表页 / `resume` 的提示用。
    artifacts   jsonb not null default '[]'::jsonb,
    -- 结构化报告 `{summary, artifacts, findings, status}`。
    --
    -- 整份存 jsonb 而不是拆列：它是**跨进程的不透明载荷**（工具输出 + 通知 item
    -- 都带同一份），拆列只会让三层各写一遍映射。
    report      jsonb,
    -- 目标与约束（`update_agent` 的落点；`resume` 时并进提示词）。
    goal        text,
    constraints jsonb not null default '[]'::jsonb,
    updated_at  timestamptz not null default now()
);

-- 父线程按子线程反查断点（`report_to` 只知道自己的 thread_id）：
-- `subagents_child_thread_id`（0026）已经覆盖这条路径，这里不再重复建索引。

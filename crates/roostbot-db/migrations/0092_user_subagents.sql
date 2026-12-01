-- 用户级子代理模版（issue #315，P0）。
--
-- `/api/v1/subagents` 是 **subagent 模版目录**，不是"已经 spawn 的子线程列表"：
--   * builtin 模版来自 `assets/subagent-roles/catalog.json`（编进二进制，不落库）；
--   * 用户层两件事：`kind = custom` 是自己新建的完整定义，
--     `kind = override` 覆盖某个 base（`base_key`）的部分字段；
--   * `fields` 存 SubagentView 里可被覆盖的字段（description / model / tools …），
--     `instructions` 与 `roles` 单独成列，因为它们在 dsalpa 的模型里也是独立字段。
--
-- `version` 是乐观并发令牌：有效字段 + base 内容 hash（API 计算后传入）。
-- 写入是单语句 CAS（`insert … on conflict` / `update … where version = $n`），
-- 并发冲突在数据库里变成 0 行受影响，而不是应用层先查再写（AGENTS.md 第 4 条）。
--
-- `updated_thread_id` 记录是哪条线程里的 agent 改了这份模版（P1 文件层用）；
-- P0 只有 pane 写入，所以通常是 null。

create table user_subagents (
    user_id           text not null,
    name              text not null,
    -- custom | override
    kind              text not null check (kind in ('custom', 'override')),
    -- override 指向的 builtin base；custom 为 null。
    base_key          text,
    fields            jsonb not null default '{}'::jsonb,
    instructions      text not null default '',
    roles             jsonb not null default '[]'::jsonb,
    version           text not null,
    updated_by        text,
    updated_thread_id uuid,
    updated_at        timestamptz not null default now(),
    primary key (user_id, name),
    -- kind=override 必须有 base_key，custom 不能有：把不变式写进数据库。
    constraint user_subagents_base_key_matches_kind check (
        (kind = 'override' and base_key is not null)
        or (kind = 'custom' and base_key is null)
    )
);

create index user_subagents_user_updated on user_subagents (user_id, updated_at desc);

-- Workflow 模块（issue #180）：定义、运行账本与步骤账本。
--
-- 设计见 docs/design/workflow.md §6。要点：
--   * 定义是 JSONB 数据，没有 JS/eval；保存时与 run 前各校验一次；
--   * 内置 workflow 不落库，从 assets/workflows/*.json 加载；用户同名覆盖；
--   * 运行是后台 job（worker 的 workflow_run），状态机
--     queued -> running -> completed | failed | cancelled；
--   * 取消是数据库 CAS（queued/running -> cancelled），worker 轮询感知；
--   * 步骤输出落盘，DB 只记 output_ref / error / 状态。

create table workflows (
    id              uuid primary key,
    owner_id        text not null,
    org_id          uuid,
    name            text not null,
    description     text,
    -- builtin | user。v1 只写 user；列保留是为了将来把内置定义同步进库时不用迁移。
    source          text not null default 'user',
    definition      jsonb not null,
    definition_hash text not null,
    version         bigint not null default 1,
    enabled         boolean not null default true,
    created_at      timestamptz not null default now(),
    updated_at      timestamptz not null default now(),
    -- 同一个 owner 下名字唯一；并发保存靠这个唯一索引兜底。
    unique (owner_id, name)
);

create index workflows_owner_updated on workflows (owner_id, updated_at desc);

create table workflow_runs (
    id             uuid primary key,
    workflow_id    uuid references workflows (id) on delete set null,
    name           text not null,
    owner_id       text not null,
    org_id         uuid,
    -- 子 agent 的父线程：归属 / 工作区 / 身份都从这里继承。
    thread_id      uuid not null,
    parent_run_id  uuid,
    -- queued | running | completed | failed | cancelled
    status         text not null,
    params         jsonb not null default '{}'::jsonb,
    result_ref     text,
    error          text,
    tokens         jsonb,
    current_step   text,
    started_at     timestamptz,
    ended_at       timestamptz,
    created_at     timestamptz not null default now()
);

create index workflow_runs_owner_created on workflow_runs (owner_id, created_at desc);
create index workflow_runs_status on workflow_runs (status) where status in ('queued', 'running');

create table workflow_run_steps (
    run_id     uuid not null references workflow_runs (id) on delete cascade,
    step_id    text not null,
    attempt    integer not null default 1,
    -- running | completed | failed | cancelled
    status     text not null,
    output_ref text,
    error      text,
    started_at timestamptz,
    ended_at   timestamptz,
    primary key (run_id, step_id, attempt)
);

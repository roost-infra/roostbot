-- 审批（approvals）：agent 想动手，人先点头。
--
-- 规格见 docs/contracts/approvals.md §2。两条不变量写在数据库里：
--   1. `approvals_one_pending_per_item`：同一个 approval_request item 最多一条 pending；
--      重复作答靠 CAS（`where status = 'pending'`），不靠应用层"先查再写"；
--   2. 过期由 worker 的 `approval_timeout_sweep` job 以数据库为权威标记，
--      不用进程内定时器（API 重启就丢、多副本会重复）。
--
-- 与契约 §2 的一处差异：多一列 `decision`。契约的列里只有
-- status / decided_by / decided_at，但 §4 的幂等 409 要回"上一次的结论"，
-- §5 又要求超时记成 "timeout"，仅凭 status 无法区分 approve / approve_always，
-- 也表达不了 timeout。显式存一列，读接口与服务端都能原样回放。
create table approvals (
    id          uuid primary key,
    thread_id   uuid not null references threads (id) on delete cascade,
    run_id      uuid not null,
    turn_id     uuid not null,
    item_id     uuid not null,              -- 对应的 approval_request item（= approval id）
    tool        text not null,
    arguments   jsonb not null default '{}'::jsonb,
    risk        text,                       -- 可选：策略层给的风险标签
    status      text not null default 'pending'
                check (status in ('pending','approved','denied','expired')),
    decision    text check (decision in ('approve','deny','approve_always','timeout')),
    decided_by  text,
    decided_at  timestamptz,
    expires_at  timestamptz not null,
    created_at  timestamptz not null default now()
);
-- 一个 item 只能有一条待决审批：重复请求由数据库拒绝，不靠应用层去重。
create unique index approvals_one_pending_per_item
    on approvals (item_id) where status = 'pending';
create index approvals_pending_by_thread
    on approvals (thread_id, created_at) where status = 'pending';

-- 线程级"永久放行"规则（approve_always 的落点）。
-- 作用域是**线程**而不是全局：换线程 = 换上下文，"永远允许"不跟着人走。
create table approval_rules (
    thread_id   uuid not null references threads (id) on delete cascade,
    tool        text not null,
    created_by  text not null,
    created_at  timestamptz not null default now(),
    primary key (thread_id, tool)
);

-- 组织（租户）与成员（#232）。
--
-- 形状对齐 dsalpa / Console：org 持有套餐与钱包，user 通过 `org_members`
-- 加入 org；角色先只有 owner/admin/member（读写判定在后续路由批次接线）。
--
-- 为什么 org id 用 text：Console 的 org id 与 Supabase JWT 的 `org_id` claim
-- 原样透传，不在本地另造 id（否则每次对账都要维护一张映射表）。`orgs` 的行由
-- Console 推送 / 首访创建；本迁移只负责创建表，存量数据回填在 0071。
--
-- user_id 故意不建到 users 的外键：threads / workspaces 的 user_id 本来就允许
-- 早于用户中心建行（契约测试直接用 `user-alice-token` 造线程），身份权威在 JWT
-- 的 sub；在这里加外键会让既有数据/测试无法迁移。org 删除时成员级联清理。

create table orgs (
    id          text primary key,
    name        text,
    created_at  timestamptz not null default now(),
    updated_at  timestamptz not null default now()
);

create table org_members (
    org_id      text not null references orgs (id) on delete cascade,
    user_id     text not null,
    role        text not null check (role in ('owner', 'admin', 'member')),
    created_at  timestamptz not null default now(),
    primary key (org_id, user_id)
);
create index org_members_by_user on org_members (user_id, org_id);

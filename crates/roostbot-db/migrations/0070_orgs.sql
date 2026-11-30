-- 组织（租户）与成员（#232）。
--
-- 形状对齐 dsalpa / Console：org 持有套餐与钱包，user 通过 `org_members`
-- 加入 org；角色先只有 owner/admin/member（读写判定在后续路由批次接线）。
--
-- 为什么 org id 用 text：Console 的 org id 与 Supabase JWT 的 `org_id` claim
-- 原样透传，不在本地另造 id（否则每次对账都要维护一张映射表）。`orgs` 的行由
-- Console 推送 / 首访创建；本迁移只负责把**已有数据**先归到一个可归属的个人 org。
--
-- 个人 org 的 id 口径 `org-<user_id>` 与 0071 的回填、以及 identity 的占位模式
-- 一致；这是"迁移兜底"，不是长期身份规则（长期以 JWT/Console 的 org_id 为准）。
--
-- 幂等：`on conflict do nothing` 让手工补跑与多源 UNION 都安全。

create table orgs (
    id          text primary key,
    name        text,
    created_at  timestamptz not null default now(),
    updated_at  timestamptz not null default now()
);

-- user_id 故意不建到 users 的外键：threads / workspaces 的 user_id 本来就允许
-- 早于用户中心建行（契约测试直接用 `user-alice-token` 造线程），身份权威在 JWT
-- 的 sub；在这里加外键会让既有数据/测试无法迁移。org 删除时成员级联清理。
create table org_members (
    org_id      text not null references orgs (id) on delete cascade,
    user_id     text not null,
    role        text not null check (role in ('owner', 'admin', 'member')),
    created_at  timestamptz not null default now(),
    primary key (org_id, user_id)
);
create index org_members_by_user on org_members (user_id, org_id);

-- 回填：threads / workspaces / users 里出现过的 user 各建一个个人 org。
insert into orgs (id)
select id
from (
    select distinct 'org-' || user_id as id from threads
    union
    select distinct 'org-' || user_id as id from workspaces
    union
    select distinct 'org-' || id as id from users
) existing_users
on conflict (id) do nothing;

insert into org_members (org_id, user_id, role)
select 'org-' || user_id, user_id, 'owner'
from (
    select user_id from threads
    union
    select user_id from workspaces
    union
    select id as user_id from users
) existing_users
on conflict (org_id, user_id) do nothing;

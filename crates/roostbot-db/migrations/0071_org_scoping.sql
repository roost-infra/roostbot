-- 给 harness 资源加 org 维度（#232，第一阶段只落库、不切查询）。
--
-- 本批写范围限定在 identity / auth / migrations：routes 的读写仍按 `user_id`
-- 隔离，因此 `org_id` 先**可空**。既有写入路径还没盖章，强行 NOT NULL 会让所有
-- 建线程 / 建工作区的请求立刻失败；等路由接线（下一步）后单独一条迁移收紧。
--
-- 回填口径：存量数据归到个人 org（`org-<user_id>`）。
--
-- 并发安全（CodeRabbit review 指出）：迁移执行期间旧版本实例仍在写。Postgres
-- 默认 READ COMMITTED，每条语句各拿一个快照；如果"先插 org、再 update 资源"
-- 拆成两条语句，两条语句之间新提交的 user 可能被后一条看到、但它的 org 行
-- 不存在，外键失败；且 0071 重试会一直撞同一条件。这里把**创建 org 与回填
-- 资源放在同一条语句**里（data-modifying CTE + 主 UPDATE），两者共用同一快照，
-- 被更新的每一行的 org 都由这条语句创建或已存在，外键必然满足。
-- 快照之后新提交的行本语句看不到、保持 NULL（等后续批次/首访补），不会失败。
-- 成员关系从 `orgs` 反查，同样不会引用不存在的 org。

alter table threads add column org_id text references orgs (id) on delete set null;
alter table workspaces add column org_id text references orgs (id) on delete set null;
alter table artifacts add column org_id text references orgs (id) on delete set null;
alter table runs add column org_id text references orgs (id) on delete set null;

-- threads：同一快照内建 org + 回填。
with needed as (
    select distinct 'org-' || user_id as org_id
    from threads
    where org_id is null
), created as (
    insert into orgs (id)
    select org_id from needed
    on conflict (id) do nothing
    returning id
)
update threads
   set org_id = 'org-' || user_id
 where org_id is null;

-- workspaces：同上。
with needed as (
    select distinct 'org-' || user_id as org_id
    from workspaces
    where org_id is null
), created as (
    insert into orgs (id)
    select org_id from needed
    on conflict (id) do nothing
    returning id
)
update workspaces
   set org_id = 'org-' || user_id
 where org_id is null;

-- users 表里还没有资源行的存量用户也要有自己的个人 org。这条没有依赖语句，
-- 并发新增用户由首访/后续批次补。
insert into orgs (id)
select distinct 'org-' || id from users
on conflict (id) do nothing;

-- 成员关系从 orgs 反查（不是从用户集合直接拼 id），外键一定命中；并发窗口内
-- 还没有 org 的新用户不会让迁移失败。
insert into org_members (org_id, user_id, role)
select o.id, u.user_id, 'owner'
from orgs o
join (
    select user_id from threads
    union
    select user_id from workspaces
    union
    select id as user_id from users
) u on o.id = 'org-' || u.user_id
on conflict (org_id, user_id) do nothing;

-- artifacts 没有 user_id：经 workspace 归属；孤儿行（历史遗留、经 NOT VALID
-- 外键放过）保持 NULL——宁可显式缺失，也不按猜测来源塞一个错误的租户。
update artifacts a
   set org_id = w.org_id
  from workspaces w
 where a.workspace_id = w.id
   and a.org_id is null
   and w.org_id is not null;

-- runs 经 thread 归属。
update runs r
   set org_id = t.org_id
  from threads t
 where r.thread_id = t.id
   and r.org_id is null
   and t.org_id is not null;

-- 按 org 列列表的索引。partial 只索引已盖章的行：可空阶段未接线的新写入不占
-- 索引，接线后把列收紧为 NOT NULL 时这些索引仍然可用（条件恒真）。
create index threads_by_org on threads (org_id, updated_at desc) where org_id is not null;
create index workspaces_by_org on workspaces (org_id, updated_at desc) where org_id is not null;
create index artifacts_by_org on artifacts (org_id, updated_at desc) where org_id is not null;
create index runs_by_org on runs (org_id, started_at desc) where org_id is not null;

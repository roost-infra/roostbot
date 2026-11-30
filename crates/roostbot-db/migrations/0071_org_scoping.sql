-- 给 harness 资源加 org 维度（#232，第一阶段只落库、不切查询）。
--
-- 本批写范围限定在 identity / auth / migrations：routes 的读写仍按 `user_id`
-- 隔离，因此 `org_id` 先**可空**。既有写入路径还没盖章，强行 NOT NULL 会让所有
-- 建线程 / 建工作区的请求立刻失败；等路由接线（下一步）后单独一条迁移收紧。
--
-- 回填口径：存量数据归到迁移时创建的个人 org（`org-<user_id>`，见 0070）。
-- 资源与 org 的对应关系：
--   threads     → 自己的 user_id
--   workspaces  → 自己的 user_id
--   artifacts   → 所属 workspace（制品没有 user_id）
--   runs        → 所属 thread
-- 查不到父行的孤儿（artifacts 的 workspace 历史遗留、经 NOT VALID 外键放过）
-- 保持 NULL：宁可显式缺失，也不按猜测来源塞一个错误的租户。

alter table threads add column org_id text references orgs (id) on delete set null;
alter table workspaces add column org_id text references orgs (id) on delete set null;
alter table artifacts add column org_id text references orgs (id) on delete set null;
alter table runs add column org_id text references orgs (id) on delete set null;

update threads set org_id = 'org-' || user_id where org_id is null;
update workspaces set org_id = 'org-' || user_id where org_id is null;

update artifacts a
   set org_id = w.org_id
  from workspaces w
 where a.workspace_id = w.id
   and a.org_id is null;

update runs r
   set org_id = t.org_id
  from threads t
 where r.thread_id = t.id
   and r.org_id is null;

-- 按 org 列列表的索引。partial 只索引已盖章的行：可空阶段未接线的新写入不占
-- 索引，接线后把列收紧为 NOT NULL 时这些索引仍然可用（条件恒真）。
create index threads_by_org on threads (org_id, updated_at desc) where org_id is not null;
create index workspaces_by_org on workspaces (org_id, updated_at desc) where org_id is not null;
create index artifacts_by_org on artifacts (org_id, updated_at desc) where org_id is not null;
create index runs_by_org on runs (org_id, started_at desc) where org_id is not null;

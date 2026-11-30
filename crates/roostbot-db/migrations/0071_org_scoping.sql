-- 给 harness 资源加 org 维度（#232，第一阶段只落库、不切查询）。
--
-- 本迁移只做 DDL（加列）；存量回填与索引在 0072。原因：`ADD COLUMN` 拿的是
-- ACCESS EXCLUSIVE 锁，而 sqlx 把整个迁移包在一个事务里——把回填塞进同一
-- 事务会让四张资源表的读写一直等到回填结束。拆开后 DDL 先提交、锁立即释放，
-- 0072 的回填在普通读写下进行。
--
-- `org_id` 本批保持**可空**：routes 仍按 `user_id` 读写，没接线；既有写入路径
-- 还没盖章，强行 NOT NULL 会让所有建线程 / 建工作区的请求立刻失败。等路由
-- 接线（下一步）后单独一条迁移收紧。

alter table threads add column org_id text references orgs (id) on delete set null;
alter table workspaces add column org_id text references orgs (id) on delete set null;
alter table artifacts add column org_id text references orgs (id) on delete set null;
alter table runs add column org_id text references orgs (id) on delete set null;

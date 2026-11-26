-- bot 身份层（批次 6b）：把 bot 从"产品对象"纠正成**会话层的身份**。
--
-- 口径对齐 dsalpha `112_bots_rooms.py`：bot 是 over threads 的身份层
-- （name / persona / model / tools / approval / memory scope），**线程属于它**；
-- 一个回合以哪个 bot 的身份跑由 resolver 决定（线程带的 → 地方的默认）。
--
-- 为什么编号是 0021：0015–0020 已被其它批次占用（各自分支先合入），本批不争号。
-- sqlx 按版本号排序应用，跳号不影响正确性。
--
-- 回填口径（与 112 一致，差异写在注释里）：
--   1. 每个**有线程的非 Home 工作区**建一个 `role='analyst'` 的默认 bot；
--   2. 这些工作区的线程 `bot_id` 指向它（线程是 bot 的会话）；
--   3. **Home 不建 analyst**：Home 的 bot 是 `chief_of_staff`，由 resolver 懒创建
--      （见 `roostbot-api/src/bot_resolver.rs`），所以 Home 的线程保持 bot_id 为空，
--      第一次发消息时被盖一次。给 Home 回填 analyst 是角色回归，也会和 CoS 打架。
--
-- 命名空间：`bots.workspace_id` 可空，只为**存量行**（0010 的 bots 只有 user_id）。
-- 新写入一律有值（HTTP 建 bot 落在 Home 或指定的工作区，见 `routes/bots.rs`）。
-- 因此下面的部分唯一索引都带 `workspace_id is not null` 之类的前置条件，
-- 存量 NULL 行不受约束，也不会让迁移失败。

-- ---------------------------------------------------------------- bots 补列

alter table bots
    add column if not exists workspace_id uuid references workspaces (id) on delete cascade;
alter table bots add column if not exists persona text not null default '';
alter table bots add column if not exists avatar jsonb not null default '{}'::jsonb;
alter table bots add column if not exists provider text;
alter table bots add column if not exists skills jsonb not null default '[]'::jsonb;
alter table bots add column if not exists tools_allow jsonb not null default '[]'::jsonb;
alter table bots add column if not exists tools_deny jsonb not null default '[]'::jsonb;
alter table bots add column if not exists approval text not null default 'ask'
    check (approval in ('ask', 'edits', 'auto', 'full'));
alter table bots add column if not exists memory_scopes jsonb not null default '["workspace"]'::jsonb;
alter table bots add column if not exists status text not null default 'active'
    check (status in ('active', 'paused'));
alter table bots add column if not exists primary_thread_id uuid;
alter table bots add column if not exists created_by text not null default '';

-- 一个用户最多一个**活的** CoS（Home 的 bot 是派生的，只能有一行）。
-- 部分唯一索引同时是 `ensure_home_bot` 的 `on conflict` 目标：并发懒创建由数据库收敛。
create unique index if not exists bots_one_chief_of_staff
    on bots (user_id) where role = 'chief_of_staff' and deleted_at is null;

-- 名字唯一性只约束**用户命名的 analyst**：CoS 由服务端命名（"Chief of Staff"），
-- 若与用户自己的 bot 同名会被无谓地拒掉。重建索引（不是新加）以保持旧名字，
-- 语义上只是把 CoS 行排除在外——存量数据里没有 CoS，行为不变。
drop index if exists bots_name_per_user;
create unique index bots_name_per_user
    on bots (user_id, name) where deleted_at is null and role = 'analyst';

-- 默认 bot 的查找键：一个工作区的 analyst 按 created_at 取最老的那个。
create index if not exists bots_by_workspace
    on bots (workspace_id, role, created_at) where deleted_at is null;

-- --------------------------------------------------------------- threads 补列

alter table threads
    add column if not exists bot_id uuid references bots (id) on delete set null;
create index if not exists threads_by_bot on threads (bot_id);

-- ------------------------------------------------------------------- 回填

-- 存量 bot 没有地方归属：能落到 Home 的落过去（唯一确定的归属）。
-- 落不进去（用户还没有 home 工作区）的保持 NULL，resolver 不因 NULL 拒绝——
-- 它是 0010 的遗留行，不是"没有地方"的错误。
update bots b
   set workspace_id = w.id
  from workspaces w
 where b.workspace_id is null
   and w.user_id = b.user_id
   and w.name = 'home';

-- 1) 每个有线程的非 Home 工作区一个 analyst。
--    重名冲突（同用户两个同名工作区）由 `on conflict do nothing` 跳过：
--    那个工作区没有默认 bot，线程按 legacy 跑（resolver 返回 None，不报错）。
insert into bots (id, user_id, workspace_id, name, role, runtime, created_by)
select gen_random_uuid(),
       w.user_id,
       w.id,
       left(coalesce(nullif(btrim(w.name), ''), '分析师'), 64),
       'analyst',
       'harness',
       w.user_id
  from workspaces w
 where w.name <> 'home'
   and exists (select 1 from threads t where t.workspace_id = w.id)
on conflict do nothing;

-- 2) 这些工作区的线程指向各自的默认 bot（最老的那个 analyst）。
--    Home 的线程刻意不动：它们的身份由 resolver 懒创建 CoS 时盖上。
update threads t
   set bot_id = sub.id
  from (
        select distinct on (workspace_id) workspace_id, id
          from bots
         where role = 'analyst'
           and deleted_at is null
           and workspace_id is not null
         order by workspace_id, created_at, id
       ) sub
 where sub.workspace_id = t.workspace_id
   and t.bot_id is null
   and exists (
        select 1 from workspaces w where w.id = t.workspace_id and w.name <> 'home'
       );

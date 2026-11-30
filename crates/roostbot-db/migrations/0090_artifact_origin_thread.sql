-- 制品来源线程（issue #239 的 `creator` 评论目标）。
--
-- 前端 `ArtifactDestinations.creator` 是"生成该文件的 run/thread"：agent 用
-- `publish_artifact` 工具发布时，把当前线程记在这里。之后文件查看器打开同一
-- 路径（`POST /workspaces/{id}/artifacts` 复用已有记录）也能拿到这个来源，
-- 所以投票/解析 creator 不依赖"记录是谁先建的"。
--
-- HTTP 工作区发布（前端 `ensureArtifact`）没有线程上下文，保持 null = 来源未知；
-- 目的地解析不猜（退到 beside / new），也不从制品版本或工作区反推。
--
-- `on delete set null`：线程删了只是"来源不可用"，制品本身仍要可读。
alter table artifacts
    add column origin_thread_id uuid references threads (id) on delete set null;

-- 解析 destinations 时按来源线程查；量小，但列上有索引避免全表扫。
create index artifacts_by_origin_thread on artifacts (origin_thread_id);

comment on column artifacts.origin_thread_id is
    '生成该制品的 agent 线程（issue #239 creator 目的地）；null = 来源未知（HTTP 发布 / 迁移前记录）';

-- downgrade（sqlx 不做自动回滚，手工执行）：
-- drop index if exists artifacts_by_origin_thread;
-- alter table artifacts drop column if exists origin_thread_id;

-- 评论锚点与投递（issue #198）：一条评论钉在文件哪里，以及它是留给文件的、
-- 等某个线程来取的、还是已经送进那轮对话的。
--
-- 形状由前端 `apps/web/src/types/artifacts.ts` 的 `ArtifactCommentAnchor` 与
-- `ArtifactCommentDelivery` 定义；后端在 `roostbot_api::routes::artifacts` 入口校验
-- 后落库，读回时原样返回，不重新解释、不补字段。
--
-- 全部可空/带默认值：迁移前的评论只存了正文（`anchor` 为空、`delivery='note'`），
-- 前端把 null 当作"没有位置"，与旧行为一致。
--
-- `delivery` 的语义（对齐 dsalpha）：
--   note   —— 留在文件上，不进任何对话；
--   queued —— 等 `thread_id` 那个线程的下一次 send 带给 agent；
--   sent   —— 已经带过去了（发出去后置位，避免重复注入）。
-- 同一行只会在这三态之间走，check 约束把它钉在数据库里（不写在应用层）。
--
-- 默认值是 `queued` 而不是 `note`：迁移前的评论没有这个字段，而旧行为就是
-- "绑定了线程的制品上、没读的评论都是待发送队列"（`GET /threads/{id}/queued-comments`
-- 的口径）。默认成 `note` 会让所有老评论静默退出队列；默认 `queued` 保持旧行为，
-- 由前端显式写 `note` 表示"留在文件上"。

alter table artifact_comments
    add column anchor jsonb,
    add column delivery text not null default 'queued',
    add column thread_id uuid references threads (id) on delete set null,
    add column file_sha256 text,
    add column title text,
    add constraint artifact_comments_delivery_check
        check (delivery in ('note', 'queued', 'sent'));

comment on column artifact_comments.anchor is
    '评论锚点（issue #198）：ArtifactCommentAnchor 的 JSON，按 7 种 kind 校验后原样存，null = 老评论没有位置';
comment on column artifact_comments.delivery is
    'note（留在文件）/ queued（等 thread_id 的下一次 send）/ sent（已带进对话）';
comment on column artifact_comments.thread_id is
    '排队的目标线程；delivery = queued 时有值，其余为 null';
comment on column artifact_comments.file_sha256 is
    '这条评论说的那版文件内容（前端 file_sha256）；null = 没给';
comment on column artifact_comments.title is
    '评论时文件的标题，供队列/消息气泡显示；null = 没给';

-- 取值的一侧只有一种：某线程排队中的评论。部分索引让"下一次 send 取队列"
-- 不必扫整张评论表（`deleted_at` 也进条件，软删的不取）。
create index artifact_comments_queued
    on artifact_comments (thread_id, created_at)
    where delivery = 'queued' and deleted_at is null;

-- downgrade（sqlx 不做自动回滚，手工执行）：
-- drop index if exists artifact_comments_queued;
-- alter table artifact_comments drop constraint if exists artifact_comments_delivery_check;
-- alter table artifact_comments
--     drop column if exists anchor,
--     drop column if exists delivery,
--     drop column if exists thread_id,
--     drop column if exists file_sha256,
--     drop column if exists title;

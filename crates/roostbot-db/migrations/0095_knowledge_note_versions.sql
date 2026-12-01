-- 知识库笔记版本历史（#107 P3）。
--
-- 文件仍是唯一真相；这里保存每次写入 / 删除 / 改名时见过的完整正文，用于
-- 历史查看与恢复。版本表**不设外键**：笔记删除后历史仍要能查看和恢复，
-- 所以它不能随 `knowledge_notes` 一起级联清理。
--
-- 主键 `(workspace_id, path, content_hash)`：
--   - 同一工作区同一路径的同一份内容只存一次（重复保存是幂等的）；
--   - 恢复旧版本不会因为内容相同再长出一行；
--   - `path` 命名为**当时**的路径；rename 会把旧路径的历史复制到新路径。

create table knowledge_note_versions (
    workspace_id uuid not null,
    -- 相对 knowledge/ 根目录的路径（与 knowledge_notes.path 同口径）。
    path         text not null,
    -- 整篇 markdown 的 sha256（十六进制），同时是版本标识。
    content_hash text not null,
    -- 整篇 markdown（含 frontmatter）：恢复时必须逐字节写回。
    body         text not null default '',
    frontmatter  jsonb not null default '{}'::jsonb,
    created_at   timestamptz not null default now(),
    -- 触发这次写入的主体（用户 id）；后台任务可为空。
    actor        text,
    primary key (workspace_id, path, content_hash)
);

-- 历史面板：某篇笔记按时间倒序。
create index knowledge_note_versions_by_created
    on knowledge_note_versions (workspace_id, path, created_at desc);

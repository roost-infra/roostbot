-- 批次 P2.2（阶段 1）：工作区目录名 = 工作区名的规范化拼写。
--
-- `0016_computers.sql` 已经给当时存在的行回填过 `dir_name = split_part(root_path, '/', -1)`
-- （老行 = id）。这条迁移兜住两类行：
--   1. 0016 之后、P2.2 之前创建的（旧代码从不写 `dir_name` → null）；
--   2. 手工/历史数据里的空串。
-- 统一按 `id` 回填：**旧工作区路径不变**（`<data_dir>/workspaces/<id>`），
-- 这样"改名即搬目录"只对新建/改过名的工作区生效。
update workspaces
   set dir_name = id::text
 where dir_name is null
    or btrim(dir_name) = '';

alter table workspaces alter column dir_name set not null;

-- 同一用户内目录名大小写不敏感唯一：Docker bind mount 在 macOS 上不区分大小写，
-- `Research` 与 `research` 会是同一个目录；两行共用目录会让清理一方时带走另一方。
--
-- 为什么是 `lower()` 而不是完整 casefold：Postgres 没有 Unicode casefold。应用层
-- 用 `workspace_names::dir_name_key`（完整 casefold）先判一次，这条索引是并发下
-- 的兜底（覆盖 ASCII 大小写与绝大多数真实输入）；两者判据不一致时以应用层为准。
create unique index workspaces_user_dir_name on workspaces (user_id, lower(dir_name));

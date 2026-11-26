-- 技能（skills）：用户级与工作区级两层。
--
-- 为什么记忆**不在这里建表**：记忆的真相是磁盘（`docs/design/memory.md` §4），
-- 模型用普通 read/write 访问 `.agents/user/` 与 `.agents/workspace/`；再建一张
-- `memory_entries` 会变成"文件一份、DB 一份"的双真相。批次文档里的
-- `memory_entries(...)（或对象存储）` 走的就是"磁盘/对象存储"这一支。
--
-- 技能相反：要按名字去重、按层级归属、还要算容量配额，这些用唯一索引表达最可靠。
-- `content` 存在 DB 里，`.agents/skills/` 是它的**只读投影**（API 层投影，不落第二份）。

create table skills (
    id           uuid primary key,
    user_id      text not null references users (id) on delete cascade,
    -- NULL = 用户级（跨工作区）；非 NULL = 该工作区级
    workspace_id uuid references workspaces (id) on delete cascade,
    name         text not null check (char_length(name) between 1 and 80),
    description  text,
    content      text not null,                 -- 单条上限由 API 层检查（64 KiB）
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now()
);

-- 每个作用域内名字唯一（大小写不敏感）。
-- 两条**部分唯一索引**而不是一条 (user_id, workspace_id, lower(name))：
-- Postgres 的唯一索引把 NULL 当作互不相等，一条索引管不住用户级的重名。
create unique index skills_user_scope_name
    on skills (user_id, lower(name)) where workspace_id is null;
create unique index skills_workspace_scope_name
    on skills (workspace_id, lower(name)) where workspace_id is not null;

-- 列一个作用域（用户级 / 某工作区）走这条索引。
create index skills_by_scope on skills (user_id, workspace_id);

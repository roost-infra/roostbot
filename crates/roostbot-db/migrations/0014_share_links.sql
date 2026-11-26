-- 批次 9a：分享链接（匿名只读入口）+ 子代理只读查询需要的线程父子列。
--
-- 一个文件两件事的原因：本批次占用的迁移编号是 0014，而子代理只需要
-- `threads.parent_thread_id` 一列（ADR 0006「threads.parent_thread_id 一列就够」），
-- 单独再开 0015 会和并行批次撞号。两件事都属于「批次 9a 的只读集成」。
--
-- 不变量（写在数据库里，ADR 0003）：
--   1. `code` 是主键：分享码由服务端从 40 bit 随机源生成
--      （`roostbot-api::artifacts::share`，8 位 base32、无取模偏置），
--      不靠自增 / 序号，**无法枚举**；
--   2. `revoked_at` 非空 = 已撤销：公开访问每次都读库判定，撤销是一条 update，
--      **立即 404**，不靠缓存过期；
--   3. `permissions` 只允许 `read`：写权限被 check 约束挡在数据库外
--      （「匿名可读、写操作永不开放」是硬约束，不靠 handler 自觉）。
create table share_links (
    code         text primary key,
    -- 分享链接属于某个工作区；工作区删掉，链接随之失效（公开访问 404）。
    workspace_id uuid not null references workspaces (id) on delete cascade,
    -- 分享的是某个对话时非空；workspace 级分享为 null。
    thread_id    uuid references threads (id) on delete cascade,
    -- 谁创建的（数据库 user_id），用于「只能改自己的链接」判定。
    created_by   text not null,
    title        text,
    -- v1 只有读：写权限没有对应的写入路径，先在约束层拒绝。
    permissions  text not null default 'read' check (permissions = 'read'),
    shared_at    timestamptz not null default now(),
    revoked_at   timestamptz,
    created_at   timestamptz not null default now(),
    updated_at   timestamptz not null default now()
);
create index share_links_by_workspace on share_links (workspace_id, created_at desc);
create index share_links_by_thread on share_links (thread_id) where thread_id is not null;

-- 子代理 = 另一个 thread（ADR 0006），因此「子代理」不需要新表：
-- `parent_thread_id is not null` 的行就是子代理线程，父线程删掉时级联删子线程。
alter table threads
    add column parent_thread_id uuid references threads (id) on delete cascade;
create index threads_by_parent on threads (parent_thread_id) where parent_thread_id is not null;

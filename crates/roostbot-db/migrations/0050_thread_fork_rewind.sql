-- 对话分叉 / 回溯（issue #195）。
--
-- fork 不新建表：复制 `threads` 行的元数据 + 截至 `from_item.seq` 的 `items`
-- 行到新线程。item 的 `payload` 原样复制，所以 tool result / artifact 只是
-- **引用**被复制，大文件仍留在工作区（ADR 0031）。
--
-- rewind 是危险操作：物理删除 `seq > to_seq` 的 items，并把线程的 `next_seq`
-- 退回收割点（否则后续写入会在唯一索引 `items_thread_seq` 上留下空洞）。
-- 历史事实不保留副本；审计只记录"谁在什么时候把线程截断到哪里、删了多少条"。
-- 需要回看的旧内容应由客户端在截断前自行确认（ADR 0031「代价」）。
create table thread_rewinds (
    id             uuid primary key,
    thread_id      uuid not null references threads (id) on delete cascade,
    user_id        text not null,
    to_item_id     uuid not null,
    to_seq         bigint not null check (to_seq >= 0),
    removed_items  bigint not null check (removed_items >= 0),
    created_at     timestamptz not null default now()
);
create index thread_rewinds_by_thread on thread_rewinds (thread_id, created_at desc);

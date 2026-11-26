-- 补两条跨批次外键。
--
-- 为什么现在才补：0003 建 threads.workspace_id 时 0004（workspaces 表）还不存在；
-- 0006 建 artifacts.workspace_id 时同样只有裸 uuid。两个分支各自独立合并，
-- 谁都无法在自己的迁移里写这条外键。
--
-- artifacts 用 NOT VALID：dev 库里可能已有引用不存在工作区的行（批次 4 的
-- 测试数据），直接加约束会让迁移失败。NOT VALID 只校验**今后**的写入；
-- 存量清理后再单独 `ALTER TABLE … VALIDATE CONSTRAINT`。

alter table threads
    add constraint threads_workspace_id_fkey
    foreign key (workspace_id) references workspaces (id) on delete set null;

alter table artifacts
    add constraint artifacts_workspace_id_fkey
    foreign key (workspace_id) references workspaces (id) on delete cascade
    not valid;

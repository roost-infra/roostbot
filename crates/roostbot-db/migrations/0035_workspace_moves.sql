-- 批次 P2.2（阶段 2）：工作区跨电脑迁移。
--
-- 一次迁移是一行：`claimed → copying → committing → done`，失败 `failed`，
-- 取消 `cancelled`。设计要点：
--   1. **同一工作区同时只有一个未结束的 move**：部分唯一索引（claimed /
--      copying / committing）；重复 `POST /move` 由数据库拒绝（应用翻成
--      409 move_in_progress），不靠先查后插；
--   2. **phase 是状态机，不是进度**：runner 用 `where phase = 'copying'` 的 CAS
--      推进，lease 过期后的第二个 runner 抢不到就退出（幂等，见 workers）；
--   3. `source_computer_id` 可空：控制面本地（无执行面）的工作区没有电脑，
--      不能迁移（API 回 409 workspace_not_bound），但历史行允许为空；
--   4. 机器删除用 `on delete restrict`：有 move 引用时不能删机器（与
--      `workspaces.computer_id` 同一套约束）。
create table workspace_moves (
    move_id uuid primary key,
    workspace_id uuid not null references workspaces (id) on delete cascade,
    user_id text not null,
    source_computer_id uuid references computers (computer_id) on delete restrict,
    target_computer_id uuid not null references computers (computer_id) on delete restrict,
    phase text not null default 'claimed'
        check (phase in ('claimed','copying','committing','done','failed','cancelled')),
    error_code text,
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now()
);

create unique index workspace_moves_one_active on workspace_moves (workspace_id)
    where phase in ('claimed','copying','committing');
create index workspace_moves_by_workspace on workspace_moves (workspace_id, created_at desc);

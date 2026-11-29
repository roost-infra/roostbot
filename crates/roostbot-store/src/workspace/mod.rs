//! 工作区存储接口与内存 / Postgres 两套实现。

pub mod memory;
pub mod pg;

pub use memory::MemoryWorkspaceStore;
pub use pg::PgWorkspaceStore;

use roostbot_core::{ComputerId, WorkspaceId};
use roostbot_protocol::Workspace;
use roostbot_protocol::tool_surface::WorkspaceToolSettings;
use uuid::Uuid;

use crate::StoreError;

/// 一次迁移的状态机（`workspace_moves.phase`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceMovePhase {
    Claimed,
    Copying,
    Committing,
    Done,
    Failed,
    Cancelled,
}

impl WorkspaceMovePhase {
    /// 数据库 `check` 的取值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Claimed => "claimed",
            Self::Copying => "copying",
            Self::Committing => "committing",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "claimed" => Some(Self::Claimed),
            "copying" => Some(Self::Copying),
            "committing" => Some(Self::Committing),
            "done" => Some(Self::Done),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            _ => None,
        }
    }

    /// 已结束（不会再变）。
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Cancelled)
    }

    /// 还能被取消（`committing` 之前）。
    #[must_use]
    pub const fn is_cancellable(self) -> bool {
        matches!(self, Self::Claimed | Self::Copying)
    }
}

/// 库里的一行 `workspace_moves`。
#[derive(Debug, Clone, PartialEq)]
pub struct WorkspaceMove {
    pub id: Uuid,
    pub workspace_id: WorkspaceId,
    pub user_id: String,
    /// 源电脑；`None` = 控制面本地（没有执行面，不可迁移）。
    pub source_computer_id: Option<ComputerId>,
    pub target_computer_id: ComputerId,
    pub phase: WorkspaceMovePhase,
    /// `failed` / `cancelled` 的机器可读原因。
    pub error_code: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// 建一次迁移的草稿。`id` 由调用方生成（与 job payload 一致）。
#[derive(Debug, Clone, PartialEq)]
pub struct NewWorkspaceMove {
    pub id: Uuid,
    pub workspace_id: WorkspaceId,
    pub user_id: String,
    pub source_computer_id: Option<ComputerId>,
    pub target_computer_id: ComputerId,
}

/// 工作区存储接口。形状照 [`crate::ThreadStore`]：只读写事实，不管 HTTP 与文件系统。
///
/// 两条不变量由实现保证（对应迁移 `0004_workspaces.sql`）：
/// 1. 每个用户最多一间 `home`——`ensure_home` 幂等，Postgres 靠部分唯一索引，
///    内存实现靠内部锁；
/// 2. `root_path` 一旦写定就不在 update 里改（它是文件的边界，改它等于换工作区）。
#[async_trait::async_trait]
pub trait WorkspaceStore: Send + Sync + std::fmt::Debug {
    /// 建工作区，返回**落库后**的事实（含服务端时间戳）。同用户重复 `home` → `Conflict`。
    async fn create(&self, workspace: Workspace) -> Result<Workspace, StoreError>;
    async fn get(&self, workspace_id: WorkspaceId) -> Result<Option<Workspace>, StoreError>;
    /// 只返回该用户的（归属过滤在存储层做，不靠调用方拼）。
    async fn list(&self, user_id: &str, limit: usize) -> Result<Vec<Workspace>, StoreError>;
    /// 改 name/description/access，刷新 `updated_at`。不存在 → `NotFound`。
    async fn update(&self, workspace: Workspace) -> Result<Workspace, StoreError>;
    /// 删元数据（不删 `root_path`）。`false` = 不存在或不属于该用户。
    async fn delete(&self, workspace_id: WorkspaceId, user_id: &str) -> Result<bool, StoreError>;
    /// 幂等取/建该用户的 `home`：已存在时返回已有的（传入的 id 被丢弃）。
    async fn ensure_home(&self, workspace: Workspace) -> Result<Workspace, StoreError>;
    /// 整批写 `position`（0 基，按 `ids` 顺序）。不属于该用户的 id 被忽略。
    ///
    /// 列表排序是 `position nulls last, updated_at desc`：没参与重排的工作区
    /// 仍按"最近修改"排在后面。顺序由存储层决定，不靠调用方回读。
    async fn reorder(&self, user_id: &str, ids: &[WorkspaceId]) -> Result<(), StoreError>;

    // ------------------------------------------------------------ 工具面（ADR 0032）

    /// 该工作区的工具面配置；**从没保存过时返回默认值**（不裁剪 + `detailed`）。
    ///
    /// 「没有行」与「保存了默认值」在这一层已经不可区分，行为上等价（见 ADR 0032
    /// §2.1）。工作区不存在也返回默认值：调用方（handler）先查工作区再决定 404，
    /// 读路径不该因为一次竞态把正常回合打挂。
    async fn tool_settings(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<WorkspaceToolSettings, StoreError>;

    /// 整份覆盖写工具面配置；工作区不存在 → `WorkspaceNotFound`（API 翻成 404）。
    ///
    /// 合法性（未知名 / 黑白名单冲突）由 API 层校验，存储层不替用户改主意。
    async fn set_tool_settings(
        &self,
        workspace_id: WorkspaceId,
        settings: WorkspaceToolSettings,
    ) -> Result<WorkspaceToolSettings, StoreError>;

    // ------------------------------------------------------------ 迁移（P2.2 阶段 2）

    /// 建一行 `workspace_moves`。同一工作区已有未结束的 move → `Conflict`
    /// （API 翻成 409 `move_in_progress`）。
    async fn create_move(&self, new: NewWorkspaceMove) -> Result<WorkspaceMove, StoreError>;
    async fn get_move(&self, move_id: Uuid) -> Result<Option<WorkspaceMove>, StoreError>;
    /// 最新一次（含已结束的）。
    async fn latest_move(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Option<WorkspaceMove>, StoreError>;
    /// 未结束的那一条（claimed / copying / committing）。
    async fn active_move(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Option<WorkspaceMove>, StoreError>;
    /// 认领执行：`claimed → copying`；`copying` 超过 `stale_secs` 才允许接管。
    async fn claim_move(
        &self,
        move_id: Uuid,
        stale_secs: i64,
    ) -> Result<Option<WorkspaceMove>, StoreError>;
    /// `copying → committing`（提交窗口开始，之后不可取消）。
    async fn begin_commit(&self, move_id: Uuid) -> Result<Option<WorkspaceMove>, StoreError>;
    /// 提交：同一事务里更新工作区的 `computer_id` + move 置 `done`。
    /// `false` = 已被取消 / 不是 committing（事务回滚）。
    async fn finish_commit(
        &self,
        move_id: Uuid,
        workspace_id: WorkspaceId,
        target_computer_id: ComputerId,
    ) -> Result<bool, StoreError>;
    /// 置终态（failed / cancelled / done）。只从未结束的 phase 推进。
    async fn finish_move(
        &self,
        move_id: Uuid,
        phase: WorkspaceMovePhase,
        error_code: Option<&str>,
    ) -> Result<Option<WorkspaceMove>, StoreError>;
    /// 取消：只取消 `committing` 之前的；`None` = 没有可取消的。
    async fn cancel_move(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Option<WorkspaceMove>, StoreError>;
    /// 心跳（并发 runner 的 stale 判定）。
    async fn touch_move(&self, move_id: Uuid) -> Result<bool, StoreError>;
}

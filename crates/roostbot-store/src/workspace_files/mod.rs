//! 工作区文件进阶能力的元数据存储：分片上传、只读文件授权、工作区事件，
//! 以及 issue #20 的**备份清单**（`workspace_files`）与每工作区备份状态。
//!
//! 文件内容仍然在磁盘上（`<data_dir>/uploads/<upload_id>/` 是临时片，
//! 工作区根目录是最终文件，备份字节在 `<data_dir>/blobs/`）；这里只回答
//! "进程重启后还得记住什么"。
//!
//! 与其它模块一样是**存储中立 trait**：实现见 [`MemoryWorkspaceFilesStore`] 与
//! [`PgWorkspaceFilesStore`]。权限与 HTTP 状态码不在这里。
//!
//! 三条不变量：
//! 1. `complete` 是 CAS（`receiving → completing → completed`），重复 complete 幂等返回
//!    已记录的 `sha256` / `completed_bytes`；
//! 2. 分片按 part 号幂等覆盖（`parts` 是一次原子 map 更新）；
//! 3. 图表批注已迁到 [`crate::chart_annotation`]（`0040` 起逐条存储）；
//! 4. 备份清单的 `(workspace_id, path)` 是主键，扫描租约是一条原子的
//!    `on conflict … where 租约到期` 更新（`0045`，见 [`WorkspaceFilesStore`]）。

pub mod memory;
pub mod pg;

pub use memory::MemoryWorkspaceFilesStore;
pub use pg::PgWorkspaceFilesStore;

use std::collections::BTreeMap;

use async_trait::async_trait;
use roostbot_core::WorkspaceId;
use uuid::Uuid;

use crate::StoreError;

/// 分片上传状态。`Completing` 是 CAS 的中间态：只有一个请求能进入。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadStatus {
    Receiving,
    Completing,
    Completed,
    Canceled,
}

impl UploadStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Receiving => "receiving",
            Self::Completing => "completing",
            Self::Completed => "completed",
            Self::Canceled => "canceled",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "receiving" => Some(Self::Receiving),
            "completing" => Some(Self::Completing),
            "completed" => Some(Self::Completed),
            "canceled" => Some(Self::Canceled),
            _ => None,
        }
    }
}

/// 一次分片上传的元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileUpload {
    pub id: Uuid,
    pub workspace_id: WorkspaceId,
    /// 目标路径（相对工作区根，分隔符统一 `/`）。
    pub path: String,
    pub size_bytes: u64,
    pub part_size: u64,
    /// part 号（1 基）→ 该片 sha256。
    pub parts: BTreeMap<i32, String>,
    pub status: UploadStatus,
    /// complete 成功后的整体 sha256（重复 complete 幂等返回）。
    pub sha256: Option<String>,
    pub completed_bytes: Option<u64>,
    pub created_at: String,
    pub updated_at: String,
}

impl FileUpload {
    /// 期望的分片数：0 字节文件是 0 片（complete 直接建空文件）。
    #[must_use]
    pub fn parts_expected(&self) -> i32 {
        if self.size_bytes == 0 || self.part_size == 0 {
            return 0;
        }
        i32::try_from(self.size_bytes.div_ceil(self.part_size)).unwrap_or(i32::MAX)
    }

    /// 已收到的 part 号（升序）。
    #[must_use]
    pub fn received_parts(&self) -> Vec<i32> {
        self.parts.keys().copied().collect()
    }

    /// 还缺哪些 part（只按元数据算；磁盘上缺片由 API 层补判）。
    #[must_use]
    pub fn missing_parts(&self) -> Vec<i32> {
        let expected = self.parts_expected();
        (1..=expected)
            .filter(|part| !self.parts.contains_key(part))
            .collect()
    }
}

/// 只读、单文件、带过期的文件授权。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileGrant {
    pub token: String,
    pub workspace_id: WorkspaceId,
    pub path: String,
    /// RFC 3339（UTC，毫秒）。
    pub expires_at: String,
    pub created_at: String,
}

/// 工作区变更事件。`id` 自增，分页游标就是它。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceEvent {
    pub id: i64,
    pub workspace_id: WorkspaceId,
    pub kind: String,
    pub payload: serde_json::Value,
    pub created_at: String,
}

/// 追加事件的输入（`id` 由存储分配，客户端不能指定游标）。
#[derive(Debug, Clone)]
pub struct NewWorkspaceEvent {
    pub workspace_id: WorkspaceId,
    pub kind: String,
    pub payload: serde_json::Value,
}

// ------------------------------------------------------------ 备份清单（#20）

/// `workspace_files` 的一行：一个用户文件上次备份时的 size / mtime / 摘要。
///
/// `backed_up` 是"这份内容的字节已经落到 blob 存储"的事实，不是"这次扫描
/// 见过它"：blob 写失败的行会以 `false` 落下，下次 sync 重试，
/// `backup-status` 据此把它报成 `modified`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceFile {
    /// 相对工作区根，分隔符统一 `/`。
    pub path: String,
    pub size_bytes: u64,
    pub mtime_ns: i64,
    pub sha256: String,
    pub backed_up: bool,
}

/// 一次清单 upsert 的输入（没有 `workspace_id`：它由调用参数给）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewWorkspaceFile {
    pub path: String,
    pub size_bytes: u64,
    pub mtime_ns: i64,
    pub sha256: String,
    pub backed_up: bool,
}

/// 每工作区一行的备份状态（`workspace_backup_state`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkspaceBackupState {
    /// 最近一次完整扫描（无错误、没跳过 prune）的时间，RFC 3339。
    pub last_backed_up_at: Option<String>,
    /// 工作区目录整块不见了时置位；`restore-choice` 消费它。
    pub restore_offered_at: Option<String>,
    /// 上次快照恢复有文件没写回去。为真时 sync 不 prune。
    pub restore_incomplete: bool,
}

#[async_trait]
pub trait WorkspaceFilesStore: Send + Sync + std::fmt::Debug {
    // ------------------------------------------------------------ 分片上传

    /// 新建上传行（`receiving`，parts 为空）。同 id 重复 → [`StoreError::Conflict`]。
    async fn create_upload(&self, upload: FileUpload) -> Result<FileUpload, StoreError>;
    /// 按工作区限定读取（跨工作区一律 `None`）。
    async fn get_upload(
        &self,
        workspace_id: WorkspaceId,
        upload_id: Uuid,
    ) -> Result<Option<FileUpload>, StoreError>;
    /// 按 part 号幂等覆盖；上传不在 `receiving` 时返回 `None`。
    async fn set_upload_part(
        &self,
        workspace_id: WorkspaceId,
        upload_id: Uuid,
        part_number: i32,
        sha256: &str,
    ) -> Result<Option<FileUpload>, StoreError>;
    /// CAS `receiving → completing`：只有一个请求能进入合并阶段。
    async fn claim_upload_complete(
        &self,
        workspace_id: WorkspaceId,
        upload_id: Uuid,
    ) -> Result<Option<FileUpload>, StoreError>;
    /// 校验失败时把 CAS 放回 `receiving`（客户端补齐分片后可重试）。
    async fn reopen_upload(
        &self,
        workspace_id: WorkspaceId,
        upload_id: Uuid,
    ) -> Result<(), StoreError>;
    /// CAS `completing → completed`，回填整体 sha256 与字节数。
    async fn finish_upload(
        &self,
        workspace_id: WorkspaceId,
        upload_id: Uuid,
        sha256: &str,
        bytes: u64,
    ) -> Result<Option<FileUpload>, StoreError>;
    /// 删除上传行（任何状态）；临时片由 API 层清理。
    async fn delete_upload(
        &self,
        workspace_id: WorkspaceId,
        upload_id: Uuid,
    ) -> Result<Option<FileUpload>, StoreError>;

    // ------------------------------------------------------------ 文件授权

    async fn create_grant(&self, grant: FileGrant) -> Result<FileGrant, StoreError>;
    async fn get_grant(&self, token: &str) -> Result<Option<FileGrant>, StoreError>;

    // ------------------------------------------------------------ 事件流

    /// 追加事件，返回带自增 id 与时间戳的行。
    async fn append_event(&self, event: NewWorkspaceEvent) -> Result<WorkspaceEvent, StoreError>;
    /// `after` 是上一次拿到的最大 id（0 = 从头）；按 id 升序。
    async fn list_events(
        &self,
        workspace_id: WorkspaceId,
        after: i64,
        limit: usize,
    ) -> Result<Vec<WorkspaceEvent>, StoreError>;

    // -------------------------------------------------------- 备份清单（#20）

    /// 整个清单，按 `path` 升序。
    async fn list_files(&self, workspace_id: WorkspaceId)
    -> Result<Vec<WorkspaceFile>, StoreError>;

    /// 批量 upsert（主键 `(workspace_id, path)`）。返回写入行数。
    async fn upsert_files(
        &self,
        workspace_id: WorkspaceId,
        files: &[NewWorkspaceFile],
    ) -> Result<u64, StoreError>;

    /// 删掉指定路径的清单行。返回删除行数。
    async fn delete_files(
        &self,
        workspace_id: WorkspaceId,
        paths: &[String],
    ) -> Result<u64, StoreError>;

    /// 只保留 `keep` 里的行（扫描后的 prune）。返回删除行数。
    ///
    /// **传空数组会清空清单**：调用方必须先确认扫描完整（没有读错误、
    /// 恢复没中断），否则会把"恢复失败的文件"当成用户删除。
    async fn prune_files(
        &self,
        workspace_id: WorkspaceId,
        keep: &[String],
    ) -> Result<u64, StoreError>;

    /// 备份状态；没有状态行时返回默认值（`None` 字段 = 从未发生）。
    async fn backup_state(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<WorkspaceBackupState, StoreError>;

    /// 拿扫描租约：同工作区同时只允许一个扫描。返回 `false` = 已被别人持有。
    ///
    /// `ttl_secs` 让崩溃的扫描自动过期；每次拿租约都会刷新开始时间。
    async fn claim_backup_scan(
        &self,
        workspace_id: WorkspaceId,
        token: &str,
        ttl_secs: u64,
    ) -> Result<bool, StoreError>;

    /// 释放扫描租约（只释放自己持有且 token 相同的那个）。
    async fn release_backup_scan(
        &self,
        workspace_id: WorkspaceId,
        token: &str,
    ) -> Result<(), StoreError>;

    /// 置"恢复待选择"标记；已有标记时不覆盖时间。
    async fn offer_restore(&self, workspace_id: WorkspaceId) -> Result<(), StoreError>;

    /// 消费"恢复待选择"标记；`true` = 这次调用真的消费到了（只有一个赢家）。
    async fn take_restore_offer(&self, workspace_id: WorkspaceId) -> Result<bool, StoreError>;

    /// 记一次完整备份：更新 `last_backed_up_at`，清掉待选择与"恢复不完整"。
    async fn mark_backed_up(&self, workspace_id: WorkspaceId) -> Result<(), StoreError>;

    /// 快照恢复是否完整；为真时 sync 不 prune。
    async fn set_restore_incomplete(
        &self,
        workspace_id: WorkspaceId,
        incomplete: bool,
    ) -> Result<(), StoreError>;
}

//! 工作区文件进阶能力的元数据存储：分片上传、只读文件授权、图表批注、工作区事件。
//!
//! 文件内容仍然在磁盘上（`<data_dir>/uploads/<upload_id>/` 是临时片，
//! 工作区根目录是最终文件）；这里只回答"进程重启后还得记住什么"。
//!
//! 与其它模块一样是**存储中立 trait**：实现见 [`MemoryWorkspaceFilesStore`] 与
//! [`PgWorkspaceFilesStore`]。权限与 HTTP 状态码不在这里。
//!
//! 三条不变量：
//! 1. `complete` 是 CAS（`receiving → completing → completed`），重复 complete 幂等返回
//!    已记录的 `sha256` / `completed_bytes`；
//! 2. 分片按 part 号幂等覆盖（`parts` 是一次原子 map 更新）；
//! 3. 图表批注对 `(workspace_id, chart_id)` 唯一，`POST` 是整条替换。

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

/// 一条图表批注。`payload` 是前端自定义 JSON（整条替换）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChartAnnotation {
    pub id: Uuid,
    pub workspace_id: WorkspaceId,
    pub chart_id: String,
    pub payload: serde_json::Value,
    pub created_at: String,
    pub updated_at: String,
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

    // ------------------------------------------------------------ 图表批注

    async fn list_annotations(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Vec<ChartAnnotation>, StoreError>;
    /// 按 `(workspace_id, chart_id)` upsert；返回值带原始 `created_at`。
    async fn upsert_annotation(
        &self,
        id: Uuid,
        workspace_id: WorkspaceId,
        chart_id: &str,
        payload: serde_json::Value,
    ) -> Result<ChartAnnotation, StoreError>;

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
}

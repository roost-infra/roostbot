//! 制品存储：分享码、版本快照的元数据、评论与已读。
//!
//! 与 [`crate::ThreadStore`] 一样是**存储中立 trait**：实现见
//! [`crate::MemoryArtifactStore`] 与 [`crate::PgArtifactStore`]。
//!
//! 快照内容本身不进这里：`publish` 把字节复制到磁盘/对象存储后，只把
//! `entry_path / sha256 / byte_len` 记进来。所以这里删掉版本行不会删快照。
//!
//! 时间戳统一是 RFC 3339 字符串（PG 实现直接 `::text`）；内存实现只在
//! 同一进程内比较，格式一致即可。
pub mod memory;
pub mod pg;

pub use memory::MemoryArtifactStore;
pub use pg::PgArtifactStore;

use async_trait::async_trait;
use roostbot_core::ThreadId;
use uuid::Uuid;

use crate::StoreError;

/// `origin` 的取值：用户发布 / 保留更新自动发布 / 迁移脚本。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactOrigin {
    Owner,
    KeepUpdated,
    Legacy,
}

impl ArtifactOrigin {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::KeepUpdated => "keep_updated",
            Self::Legacy => "legacy",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "owner" => Some(Self::Owner),
            "keep_updated" => Some(Self::KeepUpdated),
            "legacy" => Some(Self::Legacy),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Artifact {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub path: String,
    pub name: String,
    pub title: Option<String>,
    pub label: Option<String>,
    pub code: Option<String>,
    pub shared_at: Option<String>,
    pub keep_updated: bool,
    pub latest_seq: i32,
    pub bound_thread_id: Option<Uuid>,
    pub created_at: String,
    pub updated_at: String,
}

/// 建制品时的输入。**没有 `latest_seq`/`code`**：新制品一定是未分享、0 版本。
#[derive(Debug, Clone)]
pub struct NewArtifact {
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub path: String,
    pub name: String,
    pub title: Option<String>,
    pub label: Option<String>,
    pub keep_updated: bool,
}

#[derive(Debug, Clone, Default)]
pub struct ArtifactPatch {
    /// `None` = 不改；`Some(None)` = 清空。
    pub title: Option<Option<String>>,
    pub label: Option<Option<String>>,
    pub keep_updated: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactVersion {
    pub artifact_id: Uuid,
    pub seq: i32,
    pub entry_path: String,
    pub byte_len: i64,
    pub sha256: String,
    pub origin: ArtifactOrigin,
    pub title: Option<String>,
    pub label: Option<String>,
    pub published_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactComment {
    pub id: Uuid,
    pub artifact_id: Uuid,
    pub version_seq: Option<i32>,
    pub author: String,
    pub body: String,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: Option<String>,
}

/// 制品存储接口。
///
/// 权限（谁能改、谁能发布）不在这里：存储层只回答"有没有 / 是什么"，
/// 鉴权与 403 由 API 层决定。
#[async_trait]
pub trait ArtifactStore: Send + Sync + std::fmt::Debug {
    /// 新建制品（种子数据 / 批次 4b 的发布工具用）。id 冲突返回 [`StoreError::Conflict`]。
    async fn create(&self, artifact: NewArtifact) -> Result<Artifact, StoreError>;
    async fn get(&self, artifact_id: Uuid) -> Result<Artifact, StoreError>;
    /// 该工作区下的全部制品（含未发布版本的），按 `updated_at desc` 排序。
    ///
    /// 工作区级制品列表（批次 1b）用它；归属过滤由 API 层做
    /// （`workspace_for` 已经保证工作区属于调用方）。
    async fn list_by_workspace(&self, workspace_id: Uuid) -> Result<Vec<Artifact>, StoreError>;
    async fn update(&self, artifact_id: Uuid, patch: ArtifactPatch)
    -> Result<Artifact, StoreError>;
    /// 绑定线程；`None` 解绑（覆盖式，一个制品只绑一个线程）。
    async fn set_binding(
        &self,
        artifact_id: Uuid,
        thread_id: Option<ThreadId>,
    ) -> Result<Artifact, StoreError>;
    /// 设置/清空分享码。`Some` 时刷新 `shared_at`；`None` 时两者一起清空。
    async fn set_share(
        &self,
        artifact_id: Uuid,
        code: Option<String>,
    ) -> Result<Artifact, StoreError>;
    /// 追加一个不可变版本，并同时写入新的分享码。
    ///
    /// `version.seq` 必须是 `latest_seq + 1`，否则返回 [`StoreError::Conflict`]
    /// （并发发布不会覆盖已有快照）。
    async fn append_version(
        &self,
        version: ArtifactVersion,
        code: String,
    ) -> Result<Artifact, StoreError>;
    async fn latest_version(
        &self,
        artifact_id: Uuid,
    ) -> Result<Option<ArtifactVersion>, StoreError>;
    async fn versions(&self, artifact_id: Uuid) -> Result<Vec<ArtifactVersion>, StoreError>;

    async fn open_comment_count(&self, artifact_id: Uuid) -> Result<u32, StoreError>;
    async fn unread_count(&self, artifact_id: Uuid, user_id: &str) -> Result<u32, StoreError>;

    /// 未删除的评论，按创建时间升序。
    async fn comments(&self, artifact_id: Uuid) -> Result<Vec<ArtifactComment>, StoreError>;
    /// 含已删除的评论：403/404 判定要能看到它。
    async fn comment(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
    ) -> Result<Option<ArtifactComment>, StoreError>;
    /// 新建评论。时间戳由存储实现打（内存与 PG 都用各自时钟）。
    async fn add_comment(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
        version_seq: Option<i32>,
        author: &str,
        body: &str,
    ) -> Result<ArtifactComment, StoreError>;
    async fn update_comment(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
        body: &str,
    ) -> Result<Option<ArtifactComment>, StoreError>;
    async fn delete_comment(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
    ) -> Result<Option<ArtifactComment>, StoreError>;
    async fn mark_read(&self, artifact_id: Uuid, user_id: &str) -> Result<(), StoreError>;
}

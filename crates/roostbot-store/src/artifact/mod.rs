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
pub mod anchor;
pub mod memory;
pub mod pg;

pub use anchor::{AnchorError, CommentAnchor};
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
    /// 生成该制品的 agent 线程（issue #239 的 `creator` 评论目标）。
    ///
    /// `None` = 来源未知：工作区 HTTP 发布没有线程上下文，或记录来自迁移之前。
    /// 解析目的地时不猜，直接退到 beside / new。
    pub origin_thread_id: Option<Uuid>,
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
    /// 建记录的那条 agent 线程；`None` = 不记录来源。
    pub origin_thread_id: Option<Uuid>,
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

/// 评论怎么送到 agent 那里（issue #198，对齐前端 `ArtifactCommentDelivery`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CommentDelivery {
    /// 留在文件上：只是给人看的注记，不进任何对话。
    Note,
    /// 等 `thread_id` 那个线程的下一次 send 带给 agent。
    #[default]
    Queued,
    /// 已经进过一轮对话（注入后置位，避免重复注入）。
    Sent,
}

impl CommentDelivery {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Note => "note",
            Self::Queued => "queued",
            Self::Sent => "sent",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "note" => Some(Self::Note),
            "queued" => Some(Self::Queued),
            "sent" => Some(Self::Sent),
            _ => None,
        }
    }
}

// 锚点带 `f64`（归一化坐标），所以这条只有 `PartialEq`：不存在"逐字节相等"的
// 语义，比较几何位置本来就是浮点比较。
#[derive(Debug, Clone, PartialEq)]
pub struct ArtifactComment {
    pub id: Uuid,
    pub artifact_id: Uuid,
    pub version_seq: Option<i32>,
    pub author: String,
    pub body: String,
    /// 这条评论钉在文件哪儿；`None` = 迁移前的评论没有位置。
    pub anchor: Option<CommentAnchor>,
    pub delivery: CommentDelivery,
    /// 排队的目标线程（`delivery = Queued` 时有值）。
    pub thread_id: Option<ThreadId>,
    /// 评论时那版文件的内容地址（前端 `file_sha256`）。
    pub file_sha256: Option<String>,
    /// 评论时文件的标题，供队列/气泡显示。
    pub title: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    pub deleted_at: Option<String>,
}

/// 新建一条评论要落库的东西（issue #198 的 `CreateCommentRequest`）。
#[derive(Debug, Clone)]
pub struct NewArtifactComment {
    pub id: Uuid,
    pub version_seq: Option<i32>,
    pub author: String,
    pub body: String,
    pub anchor: Option<CommentAnchor>,
    pub delivery: CommentDelivery,
    pub thread_id: Option<ThreadId>,
    pub file_sha256: Option<String>,
    pub title: Option<String>,
}

/// 评论线程里的一条消息（批次 4b）。
///
/// `seq` 是评论内的 1-based 序号；根评论正文仍在 [`ArtifactComment::body`]，
/// 这里只存"回复"。序号由存储实现在同一条 SQL 里分配（`max(seq) + 1`），
/// `unique (comment_id, seq)` 兜住并发。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactCommentMessage {
    pub id: Uuid,
    pub artifact_id: Uuid,
    pub comment_id: Uuid,
    pub seq: i32,
    pub author: String,
    pub body: String,
    pub created_at: String,
}

/// 发布时被排除的文件，及其原因（批次 4b 的 left-out）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeftOutReason {
    /// `.agents/` 下的 agent 状态，永远不是制品内容。
    AgentState,
    /// 单文件超过上限。
    TooLarge,
    /// 含 NUL 的二进制文件。
    Binary,
}

impl LeftOutReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AgentState => "agent_state",
            Self::TooLarge => "too_large",
            Self::Binary => "binary",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "agent_state" => Some(Self::AgentState),
            "too_large" => Some(Self::TooLarge),
            "binary" => Some(Self::Binary),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeftOutFile {
    pub path: String,
    pub reason: LeftOutReason,
}

/// 只读、带过期的制品授权（批次 4b）。
///
/// `permission` 在数据库里被 check 约束钉死成 `read`，领域类型里也就不再
/// 用枚举表达"写"——v1 没有可写的外部目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactGrant {
    pub id: Uuid,
    pub artifact_id: Uuid,
    /// `None` = 匿名授权（只发码，不绑用户）。
    pub user_id: Option<String>,
    pub code: String,
    pub permission: &'static str,
    pub expires_at: String,
    pub created_at: String,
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
    /// 记下生成制品的 agent 线程（issue #239 的 `creator` 目的地）。
    ///
    /// **只在还没有来源时写**（`origin_thread_id is null`）：第一个看到它的
    /// 线程是事实，后到的发布不应该改写历史。已有来源 / 记录不存在都不算错误，
    /// 调用方按"保持原值"处理（返回更新后的制品，便于同一响应回读）。
    async fn set_origin_thread(
        &self,
        artifact_id: Uuid,
        thread_id: ThreadId,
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
        comment: NewArtifactComment,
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

    /// 改一条评论的投递去向：留在文件上（`note`）或排到某个线程（`queued`）。
    ///
    /// 已软删的评论返回 `None`；`thread_id` 只在 `Queued` 时有意义，
    /// 其余状态存储实现会一起清空（delivery 与 thread_id 必须自洽）。
    async fn set_comment_delivery(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
        delivery: CommentDelivery,
        thread_id: Option<ThreadId>,
    ) -> Result<Option<ArtifactComment>, StoreError>;

    /// 某线程排队中、该用户还没读的评论（issue #198），按创建时间升序，最多 `limit` 条。
    ///
    /// 队列口径（[`docs/contracts/artifacts.md`] 的 queued-comments）：
    /// `delivery = Queued`，且线程是它自己排的那个线程、或者没指定线程而制品
    /// 绑在这个线程上（迁移前的评论没有 `thread_id`）。只读，不动状态。
    async fn queued_comments(
        &self,
        thread_id: ThreadId,
        user_id: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ArtifactComment>, StoreError>;

    /// 领走某线程下一批排队中的评论（issue #198）：按创建时间升序取最多 `limit` 条，
    /// **同一个存储动作里**把它们置成 `Sent` 并给 `user_id` 记已读，所以并发两次
    /// send 不会重复带同一批。
    ///
    /// 返回 `(评论, 制品路径, 追问正文)`：路径与追问都在领取时一次取好——否则
    /// "已经置 sent、却查不到路径/追问"会让评论被静默吞掉，或让模型只看到
    /// 已经被追问撤销的旧要求。
    async fn deliver_queued_comments(
        &self,
        thread_id: ThreadId,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<(ArtifactComment, String, Vec<String>)>, StoreError>;

    /// 领走调用方**点名**的评论（"立即发送"，issue #239）：只取 `comment_ids`
    /// 里、作者是 `user_id`、未软删、且 `delivery` 还是 `queued` / `note` 的评论，
    /// **同一个存储动作里**置成 `Sent` 并给 `user_id` 记已读（与排队领取一致，
    /// `Sent` 时 `thread_id` 清空）。
    ///
    /// 目标线程由 API 层校验（必须是调用方自己的），存储层只认"谁写的"——评论
    /// 正文会进模型上下文，能点名别人写在别人制品上的评论，等于绕过制品写权限
    /// 往对话里塞话。`note` 也允许：前端的"立即发送"就是这样，先以 `note` 落一条
    /// 评论，再用这条 send 把它投出去。
    ///
    /// 返回形状与 [`Self::deliver_queued_comments`] 相同（评论、制品路径、追问），
    /// 顺序按创建时间升序；不在 `comment_ids` 里的、属于别人的、已删的、已经
    /// `sent` 的都不返回（不静默改写状态）。
    async fn deliver_comments(
        &self,
        user_id: &str,
        comment_ids: &[Uuid],
    ) -> Result<Vec<(ArtifactComment, String, Vec<String>)>, StoreError>;

    // ------------------------------------------------------------ 批次 4b

    /// 绑定了该线程的全部制品（`bound_thread_id = thread_id`）。
    async fn list_by_thread(&self, thread_id: ThreadId) -> Result<Vec<Artifact>, StoreError>;

    /// 某条评论下的消息，按 `seq` 升序。
    async fn comment_messages(
        &self,
        artifact_id: Uuid,
    ) -> Result<Vec<ArtifactCommentMessage>, StoreError>;

    /// 往评论线程追加一条消息。评论不存在或已软删返回 `None`。
    ///
    /// `seq` 由存储分配；并发追加撞上唯一约束时返回 [`StoreError::Conflict`]。
    async fn add_comment_message(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
        message_id: Uuid,
        author: &str,
        body: &str,
    ) -> Result<Option<ArtifactCommentMessage>, StoreError>;

    /// 标记单条评论已读（幂等）。评论不存在或已软删返回 `false`。
    async fn mark_comment_read(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
        user_id: &str,
    ) -> Result<bool, StoreError>;

    /// 该用户在某制品上还没读的评论，按创建时间升序。
    ///
    /// "已读"有两条途径：制品级批量已读（`artifact_reads.last_read_at`）与
    /// 单条已读（`artifact_comment_reads`）。两者任一成立就算读过。
    /// `after` 是 RFC 3339 游标（严格大于），用于 `queued-comments` 轮询。
    async fn unread_comments(
        &self,
        artifact_id: Uuid,
        user_id: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ArtifactComment>, StoreError>;

    /// 记录一次发布产生的排除清单（写入 `artifact_left_out`）。
    async fn record_left_out(
        &self,
        artifact_id: Uuid,
        version_seq: i32,
        files: &[LeftOutFile],
    ) -> Result<(), StoreError>;

    /// 读某个版本的排除清单；版本不存在时返回空列表（不编造）。
    async fn left_out(
        &self,
        artifact_id: Uuid,
        version_seq: i32,
    ) -> Result<Vec<LeftOutFile>, StoreError>;

    /// 幂等授予只读访问：同一 `(artifact_id, user_id)` 已存在就原样返回。
    ///
    /// 返回 `(授权, 是否本次新建)`；`code` 由调用方生成（与分享码同一字符集）。
    async fn grant(
        &self,
        artifact_id: Uuid,
        user_id: Option<&str>,
        code: String,
        expires_at: String,
    ) -> Result<(ArtifactGrant, bool), StoreError>;
}

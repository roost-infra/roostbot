//! Git review 的存储中立层（迁移 `0041_code_reviews.sql`）。
pub mod memory;
pub mod pg;
use crate::StoreError;
use async_trait::async_trait;
pub use memory::MemoryCodeReviewStore;
pub use pg::PgCodeReviewStore;
use roostbot_core::{ThreadId, WorkspaceId};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReviewStatus {
    Open,
    Sent,
    Closed,
}
impl ReviewStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Sent => "sent",
            Self::Closed => "closed",
        }
    }
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "open" => Some(Self::Open),
            "sent" => Some(Self::Sent),
            "closed" => Some(Self::Closed),
            _ => None,
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CommentSide {
    Old,
    New,
}
impl CommentSide {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Old => "old",
            Self::New => "new",
        }
    }
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "old" => Some(Self::Old),
            "new" => Some(Self::New),
            _ => None,
        }
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeReview {
    pub id: Uuid,
    pub workspace_id: WorkspaceId,
    pub thread_id: ThreadId,
    pub bot_id: Option<Uuid>,
    pub repo_path: String,
    pub base_ref: String,
    pub base_sha: String,
    pub head_sha: String,
    pub status: ReviewStatus,
    pub created_by: String,
    pub created_at: String,
    pub sent_at: Option<String>,
    pub closed_at: Option<String>,
}
#[derive(Debug, Clone)]
pub struct NewCodeReview {
    pub id: Uuid,
    pub workspace_id: WorkspaceId,
    pub thread_id: ThreadId,
    pub bot_id: Option<Uuid>,
    pub repo_path: String,
    pub base_ref: String,
    pub base_sha: String,
    pub head_sha: String,
    pub created_by: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeReviewComment {
    pub id: Uuid,
    pub review_id: Uuid,
    pub path: String,
    pub side: Option<CommentSide>,
    pub line: Option<i32>,
    pub blob_sha: Option<String>,
    pub body: String,
    pub author: String,
    pub resolved_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}
#[derive(Debug, Clone)]
pub struct NewCodeReviewComment {
    pub id: Uuid,
    pub review_id: Uuid,
    pub path: String,
    pub side: Option<CommentSide>,
    pub line: Option<i32>,
    pub blob_sha: Option<String>,
    pub body: String,
    pub author: String,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeReviewCommentMessage {
    pub id: Uuid,
    pub review_id: Uuid,
    pub comment_id: Uuid,
    pub seq: i32,
    pub author: String,
    pub body: String,
    pub created_at: String,
}

#[async_trait]
pub trait CodeReviewStore: Send + Sync + std::fmt::Debug {
    async fn create(&self, review: NewCodeReview) -> Result<CodeReview, StoreError>;
    async fn get(
        &self,
        review_id: Uuid,
        workspace_id: WorkspaceId,
    ) -> Result<Option<CodeReview>, StoreError>;
    async fn list_for_thread(&self, thread_id: ThreadId) -> Result<Vec<CodeReview>, StoreError>;
    async fn mark_sent(
        &self,
        review_id: Uuid,
        workspace_id: WorkspaceId,
    ) -> Result<Option<CodeReview>, StoreError>;
    async fn comments(&self, review_id: Uuid) -> Result<Vec<CodeReviewComment>, StoreError>;
    async fn add_comment(
        &self,
        comment: NewCodeReviewComment,
    ) -> Result<CodeReviewComment, StoreError>;
    async fn update_comment(
        &self,
        review_id: Uuid,
        comment_id: Uuid,
        author: &str,
        body: &str,
    ) -> Result<Option<CodeReviewComment>, StoreError>;
    async fn set_comment_resolved(
        &self,
        review_id: Uuid,
        comment_id: Uuid,
        author: &str,
        resolved: bool,
    ) -> Result<Option<CodeReviewComment>, StoreError>;
    async fn messages(&self, review_id: Uuid) -> Result<Vec<CodeReviewCommentMessage>, StoreError>;
    async fn add_message(
        &self,
        review_id: Uuid,
        comment_id: Uuid,
        message_id: Uuid,
        author: &str,
        body: &str,
    ) -> Result<Option<CodeReviewCommentMessage>, StoreError>;
    async fn mark_read(
        &self,
        review_id: Uuid,
        comment_id: Uuid,
        user_id: &str,
    ) -> Result<bool, StoreError>;
    async fn read_comment_ids(
        &self,
        review_id: Uuid,
        user_id: &str,
    ) -> Result<Vec<Uuid>, StoreError>;
}

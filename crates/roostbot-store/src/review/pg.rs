#![allow(
    // review 存储的实现直接照表列与 SQL 参数书写；单字符名与通配导入是刻意的紧凑写法。
    clippy::many_single_char_names,
    clippy::wildcard_imports
)]

use crate::StoreError;
use crate::review::*;
use async_trait::async_trait;
use roostbot_core::{ThreadId, WorkspaceId};
use roostbot_db::{
    NewReviewCommentRow, NewReviewRow, ReviewCommentMessageRow, ReviewCommentRow, ReviewRepo,
    ReviewRow,
};
use sqlx::PgPool;
use uuid::Uuid;
#[derive(Debug, Clone)]
pub struct PgCodeReviewStore {
    pool: PgPool,
}
impl PgCodeReviewStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}
fn err(e: &sqlx::Error) -> StoreError {
    StoreError::Unavailable(e.to_string())
}
fn review(x: ReviewRow) -> CodeReview {
    CodeReview {
        id: x.id,
        workspace_id: WorkspaceId::from_uuid(x.workspace_id),
        thread_id: ThreadId::from_uuid(x.thread_id),
        bot_id: x.bot_id,
        repo_path: x.repo_path,
        base_ref: x.base_ref,
        base_sha: x.base_sha,
        head_sha: x.head_sha,
        status: ReviewStatus::parse(&x.status).unwrap_or(ReviewStatus::Open),
        created_by: x.created_by,
        created_at: x.created_at,
        sent_at: x.sent_at,
        closed_at: x.closed_at,
    }
}
fn comment(x: ReviewCommentRow) -> CodeReviewComment {
    CodeReviewComment {
        id: x.id,
        review_id: x.review_id,
        path: x.path,
        side: x.side.as_deref().and_then(CommentSide::parse),
        line: x.line,
        blob_sha: x.blob_sha,
        body: x.body,
        author: x.author,
        resolved_at: x.resolved_at,
        created_at: x.created_at,
        updated_at: x.updated_at,
    }
}
fn message(x: ReviewCommentMessageRow) -> CodeReviewCommentMessage {
    CodeReviewCommentMessage {
        id: x.id,
        review_id: x.review_id,
        comment_id: x.comment_id,
        seq: x.seq,
        author: x.author,
        body: x.body,
        created_at: x.created_at,
    }
}
#[async_trait]
impl CodeReviewStore for PgCodeReviewStore {
    async fn create(&self, r: NewCodeReview) -> Result<CodeReview, StoreError> {
        Ok(review(
            ReviewRepo::create(
                &self.pool,
                &NewReviewRow {
                    id: r.id,
                    workspace_id: r.workspace_id.as_uuid(),
                    thread_id: r.thread_id.as_uuid(),
                    bot_id: r.bot_id,
                    repo_path: &r.repo_path,
                    base_ref: &r.base_ref,
                    base_sha: &r.base_sha,
                    head_sha: &r.head_sha,
                    created_by: &r.created_by,
                },
            )
            .await
            .map_err(|e| err(&e))?,
        ))
    }
    async fn get(&self, id: Uuid, w: WorkspaceId) -> Result<Option<CodeReview>, StoreError> {
        Ok(ReviewRepo::get(&self.pool, id, w.as_uuid())
            .await
            .map_err(|e| err(&e))?
            .map(review))
    }
    async fn list_for_thread(&self, t: ThreadId) -> Result<Vec<CodeReview>, StoreError> {
        Ok(ReviewRepo::list_for_thread(&self.pool, t.as_uuid())
            .await
            .map_err(|e| err(&e))?
            .into_iter()
            .map(review)
            .collect())
    }
    async fn mark_sent(&self, id: Uuid, w: WorkspaceId) -> Result<Option<CodeReview>, StoreError> {
        Ok(ReviewRepo::mark_sent(&self.pool, id, w.as_uuid())
            .await
            .map_err(|e| err(&e))?
            .map(review))
    }
    async fn comments(&self, id: Uuid) -> Result<Vec<CodeReviewComment>, StoreError> {
        Ok(ReviewRepo::list_comments(&self.pool, id)
            .await
            .map_err(|e| err(&e))?
            .into_iter()
            .map(comment)
            .collect())
    }
    async fn add_comment(&self, c: NewCodeReviewComment) -> Result<CodeReviewComment, StoreError> {
        Ok(comment(
            ReviewRepo::add_comment(
                &self.pool,
                &NewReviewCommentRow {
                    id: c.id,
                    review_id: c.review_id,
                    path: &c.path,
                    side: c.side.map(CommentSide::as_str),
                    line: c.line,
                    blob_sha: c.blob_sha.as_deref(),
                    body: &c.body,
                    author: &c.author,
                },
            )
            .await
            .map_err(|e| err(&e))?,
        ))
    }
    async fn update_comment(
        &self,
        r: Uuid,
        c: Uuid,
        a: &str,
        b: &str,
    ) -> Result<Option<CodeReviewComment>, StoreError> {
        Ok(ReviewRepo::update_comment(&self.pool, r, c, a, b)
            .await
            .map_err(|e| err(&e))?
            .map(comment))
    }
    async fn set_comment_resolved(
        &self,
        r: Uuid,
        c: Uuid,
        a: &str,
        resolved: bool,
    ) -> Result<Option<CodeReviewComment>, StoreError> {
        Ok(
            ReviewRepo::set_comment_resolved(&self.pool, r, c, a, resolved)
                .await
                .map_err(|e| err(&e))?
                .map(comment),
        )
    }
    async fn messages(&self, r: Uuid) -> Result<Vec<CodeReviewCommentMessage>, StoreError> {
        Ok(ReviewRepo::list_messages(&self.pool, r)
            .await
            .map_err(|e| err(&e))?
            .into_iter()
            .map(message)
            .collect())
    }
    async fn add_message(
        &self,
        r: Uuid,
        c: Uuid,
        m: Uuid,
        a: &str,
        b: &str,
    ) -> Result<Option<CodeReviewCommentMessage>, StoreError> {
        Ok(ReviewRepo::add_message(&self.pool, r, c, m, a, b)
            .await
            .map_err(|e| err(&e))?
            .map(message))
    }
    async fn mark_read(&self, r: Uuid, c: Uuid, u: &str) -> Result<bool, StoreError> {
        ReviewRepo::mark_read(&self.pool, r, c, u)
            .await
            .map_err(|e| err(&e))
    }
    async fn read_comment_ids(&self, r: Uuid, u: &str) -> Result<Vec<Uuid>, StoreError> {
        ReviewRepo::read_comment_ids(&self.pool, r, u)
            .await
            .map_err(|e| err(&e))
    }
}

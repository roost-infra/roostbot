#![allow(
    // review 存储的实现直接照表列与 SQL 参数书写；单字符名与通配导入是刻意的紧凑写法。
    clippy::many_single_char_names,
    clippy::wildcard_imports
)]

use crate::StoreError;
use crate::review::*;
use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use roostbot_core::{ThreadId, WorkspaceId};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use uuid::Uuid;
fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}
#[derive(Debug, Default)]
struct Inner {
    reviews: HashMap<Uuid, CodeReview>,
    comments: HashMap<Uuid, CodeReviewComment>,
    messages: HashMap<Uuid, CodeReviewCommentMessage>,
    reads: HashSet<(String, Uuid)>,
}
#[derive(Debug, Default)]
pub struct MemoryCodeReviewStore {
    inner: Mutex<Inner>,
}
impl MemoryCodeReviewStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}
#[async_trait]
impl CodeReviewStore for MemoryCodeReviewStore {
    async fn create(&self, r: NewCodeReview) -> Result<CodeReview, StoreError> {
        let mut i = self.inner.lock().unwrap();
        if let Some(x) = i.reviews.values().find(|x| {
            x.thread_id == r.thread_id && x.base_sha == r.base_sha && x.head_sha == r.head_sha
        }) {
            return Ok(x.clone());
        }
        let t = now();
        let x = CodeReview {
            id: r.id,
            workspace_id: r.workspace_id,
            thread_id: r.thread_id,
            bot_id: r.bot_id,
            repo_path: r.repo_path,
            base_ref: r.base_ref,
            base_sha: r.base_sha,
            head_sha: r.head_sha,
            status: ReviewStatus::Open,
            created_by: r.created_by,
            created_at: t,
            sent_at: None,
            closed_at: None,
        };
        i.reviews.insert(x.id, x.clone());
        Ok(x)
    }
    async fn get(&self, id: Uuid, w: WorkspaceId) -> Result<Option<CodeReview>, StoreError> {
        Ok(self
            .inner
            .lock()
            .unwrap()
            .reviews
            .get(&id)
            .filter(|x| x.workspace_id == w)
            .cloned())
    }
    async fn list_for_thread(&self, t: ThreadId) -> Result<Vec<CodeReview>, StoreError> {
        let i = self.inner.lock().unwrap();
        let mut v: Vec<_> = i
            .reviews
            .values()
            .filter(|x| x.thread_id == t)
            .cloned()
            .collect();
        v.sort_by(|a, b| {
            b.created_at
                .cmp(&a.created_at)
                .then_with(|| b.id.cmp(&a.id))
        });
        Ok(v)
    }
    async fn mark_sent(&self, id: Uuid, w: WorkspaceId) -> Result<Option<CodeReview>, StoreError> {
        let mut i = self.inner.lock().unwrap();
        let Some(x) = i.reviews.get_mut(&id) else {
            return Ok(None);
        };
        if x.workspace_id != w {
            return Ok(None);
        }
        x.status = ReviewStatus::Sent;
        x.sent_at.get_or_insert_with(now);
        Ok(Some(x.clone()))
    }
    async fn comments(&self, id: Uuid) -> Result<Vec<CodeReviewComment>, StoreError> {
        let i = self.inner.lock().unwrap();
        let mut v: Vec<_> = i
            .comments
            .values()
            .filter(|x| x.review_id == id)
            .cloned()
            .collect();
        v.sort_by(|a, b| {
            a.created_at
                .cmp(&b.created_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        Ok(v)
    }
    async fn add_comment(&self, c: NewCodeReviewComment) -> Result<CodeReviewComment, StoreError> {
        let mut i = self.inner.lock().unwrap();
        let t = now();
        let x = CodeReviewComment {
            id: c.id,
            review_id: c.review_id,
            path: c.path,
            side: c.side,
            line: c.line,
            blob_sha: c.blob_sha,
            body: c.body,
            author: c.author,
            resolved_at: None,
            created_at: t.clone(),
            updated_at: t,
        };
        i.comments.insert(x.id, x.clone());
        Ok(x)
    }
    async fn update_comment(
        &self,
        r: Uuid,
        c: Uuid,
        a: &str,
        b: &str,
    ) -> Result<Option<CodeReviewComment>, StoreError> {
        let mut i = self.inner.lock().unwrap();
        let Some(x) = i.comments.get_mut(&c) else {
            return Ok(None);
        };
        if x.review_id != r || x.author != a {
            return Ok(None);
        }
        x.body = b.into();
        x.updated_at = now();
        Ok(Some(x.clone()))
    }
    async fn set_comment_resolved(
        &self,
        r: Uuid,
        c: Uuid,
        a: &str,
        resolved: bool,
    ) -> Result<Option<CodeReviewComment>, StoreError> {
        let mut i = self.inner.lock().unwrap();
        let Some(x) = i.comments.get_mut(&c) else {
            return Ok(None);
        };
        if x.review_id != r || x.author != a {
            return Ok(None);
        }
        x.resolved_at = resolved.then(now);
        x.updated_at = now();
        Ok(Some(x.clone()))
    }
    async fn messages(&self, r: Uuid) -> Result<Vec<CodeReviewCommentMessage>, StoreError> {
        let i = self.inner.lock().unwrap();
        let mut v: Vec<_> = i
            .messages
            .values()
            .filter(|x| x.review_id == r)
            .cloned()
            .collect();
        v.sort_by_key(|x| (x.comment_id, x.seq));
        Ok(v)
    }
    async fn add_message(
        &self,
        r: Uuid,
        c: Uuid,
        m: Uuid,
        a: &str,
        b: &str,
    ) -> Result<Option<CodeReviewCommentMessage>, StoreError> {
        let mut i = self.inner.lock().unwrap();
        if i.comments.get(&c).is_none_or(|x| x.review_id != r) {
            return Ok(None);
        }
        let seq = i
            .messages
            .values()
            .filter(|x| x.comment_id == c)
            .map(|x| x.seq)
            .max()
            .unwrap_or(0)
            + 1;
        let x = CodeReviewCommentMessage {
            id: m,
            review_id: r,
            comment_id: c,
            seq,
            author: a.into(),
            body: b.into(),
            created_at: now(),
        };
        i.messages.insert(x.id, x.clone());
        Ok(Some(x))
    }
    async fn mark_read(&self, r: Uuid, c: Uuid, u: &str) -> Result<bool, StoreError> {
        let mut i = self.inner.lock().unwrap();
        if i.comments.get(&c).is_none_or(|x| x.review_id != r) {
            return Ok(false);
        }
        i.reads.insert((u.into(), c));
        Ok(true)
    }
    async fn read_comment_ids(&self, r: Uuid, u: &str) -> Result<Vec<Uuid>, StoreError> {
        let i = self.inner.lock().unwrap();
        let mut v: Vec<Uuid> = i
            .reads
            .iter()
            .filter(|(user, c)| user == u && i.comments.get(c).is_some_and(|x| x.review_id == r))
            .map(|(_, c)| *c)
            .collect();
        v.sort_unstable();
        Ok(v)
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn review(w: WorkspaceId, t: ThreadId) -> NewCodeReview {
        NewCodeReview {
            id: Uuid::now_v7(),
            workspace_id: w,
            thread_id: t,
            bot_id: None,
            repo_path: ".".into(),
            base_ref: "main".into(),
            base_sha: "a".repeat(40),
            head_sha: "b".repeat(40),
            created_by: "u".into(),
        }
    }
    #[tokio::test]
    async fn round_trip() {
        let s = MemoryCodeReviewStore::new();
        let w = WorkspaceId::now();
        let t = ThreadId::now();
        let r = s.create(review(w, t)).await.unwrap();
        assert_eq!(s.create(review(w, t)).await.unwrap().id, r.id);
        let c = s
            .add_comment(NewCodeReviewComment {
                id: Uuid::now_v7(),
                review_id: r.id,
                path: "a.rs".into(),
                side: Some(CommentSide::New),
                line: Some(1),
                blob_sha: None,
                body: "x".into(),
                author: "u".into(),
            })
            .await
            .unwrap();
        assert!(
            s.add_message(r.id, c.id, Uuid::now_v7(), "u", "y")
                .await
                .unwrap()
                .is_some()
        );
        assert!(s.mark_read(r.id, c.id, "u").await.unwrap());
        assert_eq!(
            s.mark_sent(r.id, w).await.unwrap().unwrap().status,
            ReviewStatus::Sent
        );
    }
}

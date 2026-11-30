//! 制品存储的内存实现：契约测试与无数据库模式。
//!
//! 语义与 Postgres 实现保持一致：
//! - `append_version` 只接受 `latest_seq + 1`；
//! - 评论软删：行还在，列表过滤 `deleted_at`；
//! - `unread_count` 比较 `created_at > last_read_at`，没有读取记录时全部未读。

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use async_trait::async_trait;
use chrono::{DateTime, SecondsFormat, Utc};
use roostbot_core::ThreadId;
use uuid::Uuid;

use crate::StoreError;
use crate::artifact::{
    Artifact, ArtifactComment, ArtifactCommentMessage, ArtifactGrant, ArtifactPatch, ArtifactStore,
    ArtifactVersion, CommentDelivery, LeftOutFile, NewArtifact, NewArtifactComment,
};

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

/// 与 SQL 的 `created_at > $after` 一致：解析失败按"没有游标"处理，
/// 路由层已经先校验过格式，这里只是兜底。
fn after_cursor(created_at: &str, after: Option<&str>) -> bool {
    let Some(after) = after else {
        return true;
    };
    let parsed = |raw: &str| DateTime::parse_from_rfc3339(raw).ok();
    match (parsed(created_at), parsed(after)) {
        (Some(created_at), Some(after)) => created_at > after,
        _ => created_at > after,
    }
}

/// 某线程排队中、该用户没读的评论（issue #198）。与 PG 的 `QUEUED_PREDICATE` 同一口径：
/// `delivery = queued` 且（排给这个线程，或没指定线程而制品绑在这个线程上）。
fn queued(
    inner: &Inner,
    thread_id: ThreadId,
    user_id: &str,
    after: Option<&str>,
    limit: usize,
) -> Vec<ArtifactComment> {
    let mut queued: Vec<ArtifactComment> = inner
        .comments
        .values()
        .flatten()
        .filter(|comment| comment.deleted_at.is_none())
        .filter(|comment| comment.delivery == CommentDelivery::Queued)
        .filter(|comment| {
            comment.thread_id == Some(thread_id)
                || (comment.thread_id.is_none()
                    && inner
                        .artifacts
                        .get(&comment.artifact_id)
                        .is_some_and(|artifact| {
                            artifact.bound_thread_id == Some(thread_id.as_uuid())
                        }))
        })
        // 已读只看"老口径"那一支（没写 thread_id、制品绑在这个线程上）：
        // 显式排队的评论是"要不要送"的意图，与"人看没看过"无关。
        .filter(|comment| {
            if comment.thread_id == Some(thread_id) {
                return true;
            }
            let unread_since = inner
                .reads
                .get(&(comment.artifact_id, user_id.to_owned()))
                .map(String::as_str)
                .is_none_or(|last_read| comment.created_at.as_str() > last_read);
            unread_since
                && !inner
                    .comment_reads
                    .contains_key(&(comment.id, user_id.to_owned()))
        })
        .filter(|comment| after_cursor(&comment.created_at, after))
        .cloned()
        .collect();
    queued.sort_by(|left, right| {
        left.created_at
            .cmp(&right.created_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    queued.truncate(limit);
    queued
}

#[derive(Debug, Default)]
pub struct MemoryArtifactStore {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    artifacts: HashMap<Uuid, Artifact>,
    versions: HashMap<Uuid, Vec<ArtifactVersion>>,
    comments: HashMap<Uuid, Vec<ArtifactComment>>,
    /// 评论线程里的回复（根评论正文仍在 `comments` 的 `body`）。
    messages: Vec<ArtifactCommentMessage>,
    /// `(artifact_id, user_id)` → `last_read_at`（批量已读）。
    reads: HashMap<(Uuid, String), String>,
    /// 单条已读：`(comment_id, user_id)`。
    comment_reads: HashMap<(Uuid, String), String>,
    /// `(artifact_id, version_seq)` → 发布时的排除清单。
    left_out: HashMap<(Uuid, i32), Vec<LeftOutFile>>,
    /// `(artifact_id, user_id)` → 授权；匿名用空串占位（与 PG 的 coalesce 一致）。
    grants: HashMap<(Uuid, String), ArtifactGrant>,
}

impl MemoryArtifactStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn artifact(inner: &Inner, artifact_id: Uuid) -> Result<Artifact, StoreError> {
        inner
            .artifacts
            .get(&artifact_id)
            .cloned()
            .ok_or(StoreError::ArtifactNotFound(artifact_id))
    }
}

#[async_trait]
impl ArtifactStore for MemoryArtifactStore {
    async fn create(&self, artifact: NewArtifact) -> Result<Artifact, StoreError> {
        let mut inner = self.inner.lock().expect("制品存储锁未被毒化");
        if inner.artifacts.contains_key(&artifact.id) {
            return Err(StoreError::Conflict(format!("制品已存在: {}", artifact.id)));
        }
        let timestamp = now();
        let stored = Artifact {
            id: artifact.id,
            workspace_id: artifact.workspace_id,
            path: artifact.path,
            name: artifact.name,
            title: artifact.title,
            label: artifact.label,
            code: None,
            shared_at: None,
            keep_updated: artifact.keep_updated,
            latest_seq: 0,
            bound_thread_id: None,
            origin_thread_id: artifact.origin_thread_id,
            created_at: timestamp.clone(),
            updated_at: timestamp,
        };
        inner.artifacts.insert(stored.id, stored.clone());
        inner.versions.insert(stored.id, Vec::new());
        inner.comments.insert(stored.id, Vec::new());
        Ok(stored)
    }

    async fn get(&self, artifact_id: Uuid) -> Result<Artifact, StoreError> {
        let inner = self.inner.lock().expect("制品存储锁未被毒化");
        Self::artifact(&inner, artifact_id)
    }

    async fn list_by_workspace(&self, workspace_id: Uuid) -> Result<Vec<Artifact>, StoreError> {
        let inner = self.inner.lock().expect("制品存储锁未被毒化");
        let mut found: Vec<Artifact> = inner
            .artifacts
            .values()
            .filter(|artifact| artifact.workspace_id == workspace_id)
            .cloned()
            .collect();
        // 与 SQL 的 `order by updated_at desc, id desc` 一致。
        found.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        Ok(found)
    }

    async fn update(
        &self,
        artifact_id: Uuid,
        patch: ArtifactPatch,
    ) -> Result<Artifact, StoreError> {
        let mut inner = self.inner.lock().expect("制品存储锁未被毒化");
        let artifact = inner
            .artifacts
            .get_mut(&artifact_id)
            .ok_or(StoreError::ArtifactNotFound(artifact_id))?;
        if let Some(title) = patch.title {
            artifact.title = title;
        }
        if let Some(label) = patch.label {
            artifact.label = label;
        }
        if let Some(keep_updated) = patch.keep_updated {
            artifact.keep_updated = keep_updated;
        }
        artifact.updated_at = now();
        Ok(artifact.clone())
    }

    async fn set_binding(
        &self,
        artifact_id: Uuid,
        thread_id: Option<ThreadId>,
    ) -> Result<Artifact, StoreError> {
        let mut inner = self.inner.lock().expect("制品存储锁未被毒化");
        let artifact = inner
            .artifacts
            .get_mut(&artifact_id)
            .ok_or(StoreError::ArtifactNotFound(artifact_id))?;
        artifact.bound_thread_id = thread_id.map(|id| id.as_uuid());
        artifact.updated_at = now();
        Ok(artifact.clone())
    }

    async fn set_origin_thread(
        &self,
        artifact_id: Uuid,
        thread_id: ThreadId,
    ) -> Result<Artifact, StoreError> {
        let mut inner = self.inner.lock().expect("制品存储锁未被毒化");
        let artifact = inner
            .artifacts
            .get_mut(&artifact_id)
            .ok_or(StoreError::ArtifactNotFound(artifact_id))?;
        if artifact.origin_thread_id.is_none() {
            artifact.origin_thread_id = Some(thread_id.as_uuid());
            artifact.updated_at = now();
        }
        Ok(artifact.clone())
    }

    async fn set_share(
        &self,
        artifact_id: Uuid,
        code: Option<String>,
    ) -> Result<Artifact, StoreError> {
        let mut inner = self.inner.lock().expect("制品存储锁未被毒化");
        if let Some(code) = &code
            && inner
                .artifacts
                .values()
                .any(|other| other.id != artifact_id && other.code.as_ref() == Some(code))
        {
            return Err(StoreError::Conflict("分享码冲突".to_owned()));
        }
        let artifact = inner
            .artifacts
            .get_mut(&artifact_id)
            .ok_or(StoreError::ArtifactNotFound(artifact_id))?;
        artifact.shared_at = code.as_ref().map(|_| now());
        artifact.code = code;
        artifact.updated_at = now();
        Ok(artifact.clone())
    }

    async fn append_version(
        &self,
        version: ArtifactVersion,
        code: String,
    ) -> Result<Artifact, StoreError> {
        let mut inner = self.inner.lock().expect("制品存储锁未被毒化");
        if inner
            .artifacts
            .values()
            .any(|other| other.id != version.artifact_id && other.code.as_deref() == Some(&code))
        {
            return Err(StoreError::Conflict("分享码冲突".to_owned()));
        }
        let latest_seq = inner
            .artifacts
            .get(&version.artifact_id)
            .map(|artifact| artifact.latest_seq)
            .ok_or(StoreError::ArtifactNotFound(version.artifact_id))?;
        if version.seq != latest_seq + 1 {
            return Err(StoreError::Conflict(format!(
                "版本号不连续: 期望 {}，收到 {}",
                latest_seq + 1,
                version.seq
            )));
        }
        let versions = inner.versions.entry(version.artifact_id).or_default();
        if versions.iter().any(|existing| existing.seq == version.seq) {
            return Err(StoreError::Conflict(format!("版本已存在: {}", version.seq)));
        }
        let mut version = version;
        version.published_at = now();
        versions.push(version.clone());
        let artifact = inner
            .artifacts
            .get_mut(&version.artifact_id)
            .ok_or(StoreError::ArtifactNotFound(version.artifact_id))?;
        artifact.latest_seq = version.seq;
        artifact.code = Some(code);
        artifact.shared_at = Some(version.published_at.clone());
        artifact.updated_at = now();
        Ok(artifact.clone())
    }

    async fn latest_version(
        &self,
        artifact_id: Uuid,
    ) -> Result<Option<ArtifactVersion>, StoreError> {
        let inner = self.inner.lock().expect("制品存储锁未被毒化");
        Ok(inner
            .versions
            .get(&artifact_id)
            .and_then(|versions| versions.iter().max_by_key(|version| version.seq))
            .cloned())
    }

    async fn versions(&self, artifact_id: Uuid) -> Result<Vec<ArtifactVersion>, StoreError> {
        let inner = self.inner.lock().expect("制品存储锁未被毒化");
        let mut versions = inner
            .versions
            .get(&artifact_id)
            .cloned()
            .unwrap_or_default();
        versions.sort_by_key(|version| version.seq);
        Ok(versions)
    }

    async fn open_comment_count(&self, artifact_id: Uuid) -> Result<u32, StoreError> {
        let inner = self.inner.lock().expect("制品存储锁未被毒化");
        let count = inner.comments.get(&artifact_id).map_or(0, |comments| {
            comments
                .iter()
                .filter(|comment| comment.deleted_at.is_none())
                .count()
        });
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    async fn unread_count(&self, artifact_id: Uuid, user_id: &str) -> Result<u32, StoreError> {
        let inner = self.inner.lock().expect("制品存储锁未被毒化");
        let last_read = inner
            .reads
            .get(&(artifact_id, user_id.to_owned()))
            .map(String::as_str);
        let count = inner.comments.get(&artifact_id).map_or(0, |comments| {
            comments
                .iter()
                .filter(|comment| comment.deleted_at.is_none())
                .filter(|comment| {
                    last_read.is_none_or(|last_read| comment.created_at.as_str() > last_read)
                })
                .filter(|comment| {
                    !inner
                        .comment_reads
                        .contains_key(&(comment.id, user_id.to_owned()))
                })
                .count()
        });
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    async fn comments(&self, artifact_id: Uuid) -> Result<Vec<ArtifactComment>, StoreError> {
        let inner = self.inner.lock().expect("制品存储锁未被毒化");
        let mut comments: Vec<_> = inner
            .comments
            .get(&artifact_id)
            .map(|comments| {
                comments
                    .iter()
                    .filter(|comment| comment.deleted_at.is_none())
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        comments.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        Ok(comments)
    }

    async fn comment(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
    ) -> Result<Option<ArtifactComment>, StoreError> {
        let inner = self.inner.lock().expect("制品存储锁未被毒化");
        Ok(inner.comments.get(&artifact_id).and_then(|comments| {
            comments
                .iter()
                .find(|comment| comment.id == comment_id)
                .cloned()
        }))
    }

    async fn add_comment(
        &self,
        artifact_id: Uuid,
        comment: NewArtifactComment,
    ) -> Result<ArtifactComment, StoreError> {
        let mut inner = self.inner.lock().expect("制品存储锁未被毒化");
        if !inner.artifacts.contains_key(&artifact_id) {
            return Err(StoreError::ArtifactNotFound(artifact_id));
        }
        let timestamp = now();
        // `thread_id` 只在排队态有意义：别的投递方式带线程是自相矛盾的，
        // 存进去只会让下一次 send 取到一条"不该排队"的评论。
        let thread_id = if comment.delivery == CommentDelivery::Queued {
            comment.thread_id
        } else {
            None
        };
        let comment = ArtifactComment {
            id: comment.id,
            artifact_id,
            version_seq: comment.version_seq,
            author: comment.author,
            body: comment.body,
            anchor: comment.anchor,
            delivery: comment.delivery,
            thread_id,
            file_sha256: comment.file_sha256,
            title: comment.title,
            created_at: timestamp.clone(),
            updated_at: timestamp,
            deleted_at: None,
        };
        inner
            .comments
            .entry(artifact_id)
            .or_default()
            .push(comment.clone());
        Ok(comment)
    }

    async fn set_comment_delivery(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
        delivery: CommentDelivery,
        thread_id: Option<ThreadId>,
    ) -> Result<Option<ArtifactComment>, StoreError> {
        let mut inner = self.inner.lock().expect("制品存储锁未被毒化");
        let Some(comment) = inner.comments.get_mut(&artifact_id).and_then(|comments| {
            comments
                .iter_mut()
                .find(|comment| comment.id == comment_id && comment.deleted_at.is_none())
        }) else {
            return Ok(None);
        };
        comment.delivery = delivery;
        comment.thread_id = if delivery == CommentDelivery::Queued {
            thread_id
        } else {
            None
        };
        comment.updated_at = now();
        Ok(Some(comment.clone()))
    }

    async fn queued_comments(
        &self,
        thread_id: ThreadId,
        user_id: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ArtifactComment>, StoreError> {
        let inner = self.inner.lock().expect("制品存储锁未被毒化");
        Ok(queued(&inner, thread_id, user_id, after, limit))
    }

    async fn deliver_queued_comments(
        &self,
        thread_id: ThreadId,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<(ArtifactComment, String, Vec<String>)>, StoreError> {
        let mut inner = self.inner.lock().expect("制品存储锁未被毒化");
        let queued = queued(&inner, thread_id, user_id, None, limit);
        let timestamp = now();
        for taken in &queued {
            if let Some(comment) = inner
                .comments
                .get_mut(&taken.artifact_id)
                .and_then(|comments| comments.iter_mut().find(|comment| comment.id == taken.id))
            {
                comment.delivery = CommentDelivery::Sent;
                comment.thread_id = None;
                comment.updated_at.clone_from(&timestamp);
            }
            inner
                .comment_reads
                .insert((taken.id, user_id.to_owned()), timestamp.clone());
        }
        // 路径与追问跟着评论一起返回：注入方不再单独查（那一步失败会吞掉评论，
        // 或让模型看到已经被追问撤销的旧要求）。
        Ok(queued
            .into_iter()
            .map(|comment| {
                let path = inner
                    .artifacts
                    .get(&comment.artifact_id)
                    .map(|artifact| artifact.path.clone())
                    .unwrap_or_default();
                let replies = inner
                    .messages
                    .iter()
                    .filter(|message| message.comment_id == comment.id)
                    .map(|message| message.body.clone())
                    .collect();
                (comment, path, replies)
            })
            .collect())
    }

    async fn deliver_comments(
        &self,
        user_id: &str,
        comment_ids: &[Uuid],
    ) -> Result<Vec<(ArtifactComment, String, Vec<String>)>, StoreError> {
        let mut inner = self.inner.lock().expect("制品存储锁未被毒化");
        let wanted: HashSet<Uuid> = comment_ids.iter().copied().collect();
        let mut picked: Vec<ArtifactComment> = inner
            .comments
            .values()
            .flatten()
            .filter(|comment| {
                wanted.contains(&comment.id)
                    && comment.author == user_id
                    && comment.deleted_at.is_none()
                    && matches!(
                        comment.delivery,
                        CommentDelivery::Queued | CommentDelivery::Note
                    )
            })
            .cloned()
            .collect();
        picked.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        let timestamp = now();
        for taken in &picked {
            if let Some(comment) = inner
                .comments
                .get_mut(&taken.artifact_id)
                .and_then(|comments| comments.iter_mut().find(|comment| comment.id == taken.id))
            {
                comment.delivery = CommentDelivery::Sent;
                comment.thread_id = None;
                comment.updated_at.clone_from(&timestamp);
            }
            inner
                .comment_reads
                .insert((taken.id, user_id.to_owned()), timestamp.clone());
        }
        // 与 `deliver_queued_comments` 一样，路径与追问随评论一起返回。
        Ok(picked
            .into_iter()
            .map(|comment| {
                let path = inner
                    .artifacts
                    .get(&comment.artifact_id)
                    .map(|artifact| artifact.path.clone())
                    .unwrap_or_default();
                let replies = inner
                    .messages
                    .iter()
                    .filter(|message| message.comment_id == comment.id)
                    .map(|message| message.body.clone())
                    .collect();
                (comment, path, replies)
            })
            .collect())
    }

    async fn update_comment(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
        body: &str,
    ) -> Result<Option<ArtifactComment>, StoreError> {
        let mut inner = self.inner.lock().expect("制品存储锁未被毒化");
        let Some(comment) = inner.comments.get_mut(&artifact_id).and_then(|comments| {
            comments
                .iter_mut()
                .find(|comment| comment.id == comment_id && comment.deleted_at.is_none())
        }) else {
            return Ok(None);
        };
        body.clone_into(&mut comment.body);
        comment.updated_at = now();
        Ok(Some(comment.clone()))
    }

    async fn delete_comment(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
    ) -> Result<Option<ArtifactComment>, StoreError> {
        let mut inner = self.inner.lock().expect("制品存储锁未被毒化");
        let Some(comment) = inner.comments.get_mut(&artifact_id).and_then(|comments| {
            comments
                .iter_mut()
                .find(|comment| comment.id == comment_id && comment.deleted_at.is_none())
        }) else {
            return Ok(None);
        };
        let timestamp = now();
        comment.deleted_at = Some(timestamp.clone());
        comment.updated_at = timestamp;
        Ok(Some(comment.clone()))
    }

    async fn mark_read(&self, artifact_id: Uuid, user_id: &str) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().expect("制品存储锁未被毒化");
        inner.reads.insert((artifact_id, user_id.to_owned()), now());
        Ok(())
    }

    // ------------------------------------------------------------ 批次 4b

    async fn list_by_thread(&self, thread_id: ThreadId) -> Result<Vec<Artifact>, StoreError> {
        let inner = self.inner.lock().expect("制品存储锁未被毒化");
        let mut found: Vec<Artifact> = inner
            .artifacts
            .values()
            .filter(|artifact| artifact.bound_thread_id == Some(thread_id.as_uuid()))
            .cloned()
            .collect();
        found.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| right.id.cmp(&left.id))
        });
        Ok(found)
    }

    async fn comment_messages(
        &self,
        artifact_id: Uuid,
    ) -> Result<Vec<ArtifactCommentMessage>, StoreError> {
        let inner = self.inner.lock().expect("制品存储锁未被毒化");
        let mut messages: Vec<_> = inner
            .messages
            .iter()
            .filter(|message| message.artifact_id == artifact_id)
            .cloned()
            .collect();
        messages.sort_by(|left, right| {
            left.comment_id
                .cmp(&right.comment_id)
                .then_with(|| left.seq.cmp(&right.seq))
        });
        Ok(messages)
    }

    async fn add_comment_message(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
        message_id: Uuid,
        author: &str,
        body: &str,
    ) -> Result<Option<ArtifactCommentMessage>, StoreError> {
        let mut inner = self.inner.lock().expect("制品存储锁未被毒化");
        let open = inner.comments.get(&artifact_id).is_some_and(|comments| {
            comments
                .iter()
                .any(|comment| comment.id == comment_id && comment.deleted_at.is_none())
        });
        if !open {
            return Ok(None);
        }
        let seq = inner
            .messages
            .iter()
            .filter(|message| message.comment_id == comment_id)
            .map(|message| message.seq)
            .max()
            .unwrap_or(0)
            + 1;
        let message = ArtifactCommentMessage {
            id: message_id,
            artifact_id,
            comment_id,
            seq,
            author: author.to_owned(),
            body: body.to_owned(),
            created_at: now(),
        };
        inner.messages.push(message.clone());
        Ok(Some(message))
    }

    async fn mark_comment_read(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
        user_id: &str,
    ) -> Result<bool, StoreError> {
        let mut inner = self.inner.lock().expect("制品存储锁未被毒化");
        let open = inner.comments.get(&artifact_id).is_some_and(|comments| {
            comments
                .iter()
                .any(|comment| comment.id == comment_id && comment.deleted_at.is_none())
        });
        if !open {
            return Ok(false);
        }
        // `insert ... on conflict do update`：重复标记只刷新时间，仍然幂等。
        inner
            .comment_reads
            .insert((comment_id, user_id.to_owned()), now());
        Ok(true)
    }

    async fn unread_comments(
        &self,
        artifact_id: Uuid,
        user_id: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ArtifactComment>, StoreError> {
        let inner = self.inner.lock().expect("制品存储锁未被毒化");
        let last_read = inner
            .reads
            .get(&(artifact_id, user_id.to_owned()))
            .map(String::as_str);
        let mut comments: Vec<_> = inner
            .comments
            .get(&artifact_id)
            .map(|comments| {
                comments
                    .iter()
                    .filter(|comment| comment.deleted_at.is_none())
                    .filter(|comment| {
                        last_read.is_none_or(|last_read| comment.created_at.as_str() > last_read)
                    })
                    .filter(|comment| {
                        !inner
                            .comment_reads
                            .contains_key(&(comment.id, user_id.to_owned()))
                    })
                    .filter(|comment| after_cursor(&comment.created_at, after))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        comments.sort_by(|left, right| {
            left.created_at
                .cmp(&right.created_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        comments.truncate(limit);
        Ok(comments)
    }

    async fn record_left_out(
        &self,
        artifact_id: Uuid,
        version_seq: i32,
        files: &[LeftOutFile],
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().expect("制品存储锁未被毒化");
        inner
            .left_out
            .insert((artifact_id, version_seq), files.to_vec());
        Ok(())
    }

    async fn left_out(
        &self,
        artifact_id: Uuid,
        version_seq: i32,
    ) -> Result<Vec<LeftOutFile>, StoreError> {
        let inner = self.inner.lock().expect("制品存储锁未被毒化");
        let mut files = inner
            .left_out
            .get(&(artifact_id, version_seq))
            .cloned()
            .unwrap_or_default();
        files.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(files)
    }

    async fn grant(
        &self,
        artifact_id: Uuid,
        user_id: Option<&str>,
        code: String,
        expires_at: String,
    ) -> Result<(ArtifactGrant, bool), StoreError> {
        let mut inner = self.inner.lock().expect("制品存储锁未被毒化");
        if !inner.artifacts.contains_key(&artifact_id) {
            return Err(StoreError::ArtifactNotFound(artifact_id));
        }
        let key = (artifact_id, user_id.unwrap_or_default().to_owned());
        if let Some(existing) = inner.grants.get(&key) {
            return Ok((existing.clone(), false));
        }
        if inner.grants.values().any(|grant| grant.code == code) {
            return Err(StoreError::Conflict("授权码冲突".to_owned()));
        }
        let grant = ArtifactGrant {
            id: Uuid::now_v7(),
            artifact_id,
            user_id: user_id.map(str::to_owned),
            code,
            permission: "read",
            expires_at,
            created_at: now(),
        };
        inner.grants.insert(key, grant.clone());
        Ok((grant, true))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::artifact::{ArtifactOrigin, ArtifactVersion};

    fn new_artifact() -> NewArtifact {
        NewArtifact {
            id: Uuid::now_v7(),
            workspace_id: Uuid::now_v7(),
            path: "reports/a.md".to_owned(),
            name: "a.md".to_owned(),
            title: None,
            label: None,
            keep_updated: true,
            origin_thread_id: None,
        }
    }

    fn version(artifact_id: Uuid, seq: i32) -> ArtifactVersion {
        ArtifactVersion {
            artifact_id,
            seq,
            entry_path: "a.md".to_owned(),
            byte_len: 3,
            sha256: "abc".to_owned(),
            origin: ArtifactOrigin::Owner,
            title: None,
            label: None,
            published_at: String::new(),
        }
    }

    #[tokio::test]
    async fn append_version_requires_next_seq() {
        let store = MemoryArtifactStore::new();
        let artifact = store.create(new_artifact()).await.unwrap();
        store
            .append_version(version(artifact.id, 1), "ABC".to_owned())
            .await
            .unwrap();
        let conflict = store
            .append_version(version(artifact.id, 1), "DEF".to_owned())
            .await;
        assert!(matches!(conflict, Err(StoreError::Conflict(_))));
        let updated = store.get(artifact.id).await.unwrap();
        assert_eq!(updated.latest_seq, 1);
        assert_eq!(updated.code.as_deref(), Some("ABC"));
    }
}

//! Postgres 制品存储：薄薄一层把 `roostbot-db` 的行映射成领域类型。
//!
//! 版本号分配、分享码唯一性、软删的过滤条件都在 SQL 里，
//! 这里不重复实现并发规则。

use async_trait::async_trait;
use roostbot_core::ThreadId;
use roostbot_db::{
    AppendOutcome, ArtifactRepo, ArtifactRow, ArtifactUpdateRow, CommentMessageRow, CommentRow,
    GrantRow, LeftOutRow, NewArtifactRow, NewCommentRow, NewVersionRow, QueuedCommentRow,
    VersionRow,
};
use sqlx::PgPool;
use uuid::Uuid;

use crate::StoreError;
use crate::artifact::{
    Artifact, ArtifactComment, ArtifactCommentMessage, ArtifactGrant, ArtifactOrigin,
    ArtifactPatch, ArtifactStore, ArtifactVersion, CommentAnchor, CommentDelivery, LeftOutFile,
    LeftOutReason, NewArtifact, NewArtifactComment,
};

#[derive(Debug, Clone)]
pub struct PgArtifactStore {
    pool: PgPool,
}

impl PgArtifactStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db_error(err: &sqlx::Error) -> StoreError {
    if let sqlx::Error::Database(database) = err
        && database.code().as_deref() == Some("23505")
    {
        return StoreError::Conflict(err.to_string());
    }
    StoreError::Unavailable(err.to_string())
}

async fn load_artifact(store: &PgArtifactStore, artifact_id: Uuid) -> Result<Artifact, StoreError> {
    ArtifactRepo::get(&store.pool, artifact_id)
        .await
        .map_err(|err| db_error(&err))?
        .map(artifact_from_row)
        .ok_or(StoreError::ArtifactNotFound(artifact_id))
}

fn artifact_from_row(row: ArtifactRow) -> Artifact {
    Artifact {
        id: row.id,
        workspace_id: row.workspace_id,
        path: row.path,
        name: row.name,
        title: row.title,
        label: row.label,
        code: row.code,
        shared_at: row.shared_at,
        keep_updated: row.keep_updated,
        latest_seq: row.latest_seq,
        bound_thread_id: row.bound_thread_id,
        origin_thread_id: row.origin_thread_id,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

fn version_from_row(row: VersionRow) -> ArtifactVersion {
    ArtifactVersion {
        artifact_id: row.artifact_id,
        seq: row.seq,
        entry_path: row.entry_path,
        byte_len: row.byte_len,
        sha256: row.sha256,
        origin: ArtifactOrigin::parse(&row.origin).unwrap_or(ArtifactOrigin::Owner),
        title: row.title,
        label: row.label,
        published_at: row.published_at,
    }
}

fn comment_from_row(row: CommentRow) -> ArtifactComment {
    // 落库的锚点一定是校验过的（API 入口把关）；这里读到坏形状不该整页 500，
    // 也不该把评论藏起来：记一条 warn，当成"没有锚点"返回。
    let anchor = row.anchor.as_ref().and_then(|value| {
        CommentAnchor::from_json(value)
            .inspect_err(|err| {
                tracing::warn!(comment_id = %row.id, error = %err, "落库的评论锚点无法解析，按无锚点返回");
            })
            .ok()
    });
    ArtifactComment {
        id: row.id,
        artifact_id: row.artifact_id,
        version_seq: row.version_seq,
        author: row.author,
        body: row.body,
        anchor,
        delivery: CommentDelivery::parse(&row.delivery).unwrap_or_default(),
        thread_id: row.thread_id.map(ThreadId::from_uuid),
        file_sha256: row.file_sha256,
        title: row.title,
        created_at: row.created_at,
        updated_at: row.updated_at,
        deleted_at: row.deleted_at,
    }
}

fn queued_from_row(row: QueuedCommentRow) -> (ArtifactComment, String, Vec<String>) {
    let replies = match row.replies.as_array() {
        Some(replies) => replies
            .iter()
            .filter_map(|reply| reply.as_str().map(str::to_owned))
            .collect(),
        None => Vec::new(),
    };
    (comment_from_row(row.comment), row.artifact_path, replies)
}

fn message_from_row(row: CommentMessageRow) -> ArtifactCommentMessage {
    ArtifactCommentMessage {
        id: row.id,
        artifact_id: row.artifact_id,
        comment_id: row.comment_id,
        seq: row.seq,
        author: row.author,
        body: row.body,
        created_at: row.created_at,
    }
}

fn left_out_from_row(row: LeftOutRow) -> LeftOutFile {
    LeftOutFile {
        reason: LeftOutReason::parse(&row.reason).unwrap_or(LeftOutReason::Binary),
        path: row.path,
    }
}

fn grant_from_row(row: GrantRow) -> ArtifactGrant {
    ArtifactGrant {
        id: row.id,
        artifact_id: row.artifact_id,
        user_id: row.user_id,
        code: row.code,
        // check 约束保证只有 `read`；读取时仍按领域常量收敛。
        permission: "read",
        expires_at: row.expires_at,
        created_at: row.created_at,
    }
}

#[async_trait]
impl ArtifactStore for PgArtifactStore {
    async fn create(&self, artifact: NewArtifact) -> Result<Artifact, StoreError> {
        let row = NewArtifactRow {
            id: artifact.id,
            workspace_id: artifact.workspace_id,
            path: artifact.path,
            name: artifact.name,
            title: artifact.title,
            label: artifact.label,
            keep_updated: artifact.keep_updated,
            origin_thread_id: artifact.origin_thread_id,
        };
        let inserted = ArtifactRepo::create(&self.pool, &row)
            .await
            .map_err(|err| db_error(&err))?;
        if !inserted {
            return Err(StoreError::Conflict(format!("制品已存在: {}", artifact.id)));
        }
        load_artifact(self, artifact.id).await
    }

    async fn get(&self, artifact_id: Uuid) -> Result<Artifact, StoreError> {
        load_artifact(self, artifact_id).await
    }

    async fn list_by_workspace(&self, workspace_id: Uuid) -> Result<Vec<Artifact>, StoreError> {
        let rows = ArtifactRepo::list_by_workspace(&self.pool, workspace_id)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(rows.into_iter().map(artifact_from_row).collect())
    }

    async fn update(
        &self,
        artifact_id: Uuid,
        patch: ArtifactPatch,
    ) -> Result<Artifact, StoreError> {
        let row = ArtifactUpdateRow {
            title: patch.title,
            label: patch.label,
            keep_updated: patch.keep_updated,
        };
        ArtifactRepo::update(&self.pool, artifact_id, &row)
            .await
            .map_err(|err| db_error(&err))?
            .map(artifact_from_row)
            .ok_or(StoreError::ArtifactNotFound(artifact_id))
    }

    async fn set_binding(
        &self,
        artifact_id: Uuid,
        thread_id: Option<ThreadId>,
    ) -> Result<Artifact, StoreError> {
        ArtifactRepo::set_binding(&self.pool, artifact_id, thread_id.map(|id| id.as_uuid()))
            .await
            .map_err(|err| db_error(&err))?
            .map(artifact_from_row)
            .ok_or(StoreError::ArtifactNotFound(artifact_id))
    }

    async fn set_origin_thread(
        &self,
        artifact_id: Uuid,
        thread_id: ThreadId,
    ) -> Result<Artifact, StoreError> {
        if let Some(row) =
            ArtifactRepo::set_origin_thread(&self.pool, artifact_id, thread_id.as_uuid())
                .await
                .map_err(|err| db_error(&err))?
        {
            return Ok(artifact_from_row(row));
        }
        // 已有来源（`origin is null` 条件不成立）或记录不存在：保持原值。
        load_artifact(self, artifact_id).await
    }

    async fn set_share(
        &self,
        artifact_id: Uuid,
        code: Option<String>,
    ) -> Result<Artifact, StoreError> {
        ArtifactRepo::set_share(&self.pool, artifact_id, code.as_deref())
            .await
            .map_err(|err| db_error(&err))?
            .map(artifact_from_row)
            .ok_or(StoreError::ArtifactNotFound(artifact_id))
    }

    async fn append_version(
        &self,
        version: ArtifactVersion,
        code: String,
    ) -> Result<Artifact, StoreError> {
        let row = NewVersionRow {
            artifact_id: version.artifact_id,
            seq: version.seq,
            entry_path: version.entry_path,
            byte_len: version.byte_len,
            sha256: version.sha256,
            origin: version.origin.as_str().to_owned(),
            title: version.title,
            label: version.label,
        };
        match ArtifactRepo::append_version(&self.pool, &row, &code)
            .await
            .map_err(|err| db_error(&err))?
        {
            AppendOutcome::Applied => load_artifact(self, version.artifact_id).await,
            AppendOutcome::Missing => Err(StoreError::ArtifactNotFound(version.artifact_id)),
            AppendOutcome::NotNext => Err(StoreError::Conflict("版本号不连续".to_owned())),
        }
    }

    async fn latest_version(
        &self,
        artifact_id: Uuid,
    ) -> Result<Option<ArtifactVersion>, StoreError> {
        Ok(ArtifactRepo::latest_version(&self.pool, artifact_id)
            .await
            .map_err(|err| db_error(&err))?
            .map(version_from_row))
    }

    async fn versions(&self, artifact_id: Uuid) -> Result<Vec<ArtifactVersion>, StoreError> {
        Ok(ArtifactRepo::versions(&self.pool, artifact_id)
            .await
            .map_err(|err| db_error(&err))?
            .into_iter()
            .map(version_from_row)
            .collect())
    }

    async fn open_comment_count(&self, artifact_id: Uuid) -> Result<u32, StoreError> {
        let count = ArtifactRepo::open_comment_count(&self.pool, artifact_id)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    async fn unread_count(&self, artifact_id: Uuid, user_id: &str) -> Result<u32, StoreError> {
        let count = ArtifactRepo::unread_count(&self.pool, artifact_id, user_id)
            .await
            .map_err(|err| db_error(&err))?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    async fn comments(&self, artifact_id: Uuid) -> Result<Vec<ArtifactComment>, StoreError> {
        Ok(ArtifactRepo::comments(&self.pool, artifact_id)
            .await
            .map_err(|err| db_error(&err))?
            .into_iter()
            .map(comment_from_row)
            .collect())
    }

    async fn comment(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
    ) -> Result<Option<ArtifactComment>, StoreError> {
        Ok(ArtifactRepo::comment(&self.pool, artifact_id, comment_id)
            .await
            .map_err(|err| db_error(&err))?
            .map(comment_from_row))
    }

    async fn add_comment(
        &self,
        artifact_id: Uuid,
        comment: NewArtifactComment,
    ) -> Result<ArtifactComment, StoreError> {
        let comment_id = comment.id;
        let row = NewCommentRow {
            id: comment.id,
            artifact_id,
            version_seq: comment.version_seq,
            author: comment.author,
            body: comment.body,
            anchor: comment.anchor.as_ref().map(CommentAnchor::to_json),
            delivery: comment.delivery.as_str().to_owned(),
            thread_id: comment
                .thread_id
                .filter(|_| comment.delivery == CommentDelivery::Queued)
                .map(|thread_id| thread_id.as_uuid()),
            file_sha256: comment.file_sha256,
            title: comment.title,
        };
        ArtifactRepo::insert_comment(&self.pool, &row)
            .await
            .map_err(|err| db_error(&err))?;
        ArtifactRepo::comment(&self.pool, artifact_id, comment_id)
            .await
            .map_err(|err| db_error(&err))?
            .map(comment_from_row)
            .ok_or(StoreError::ArtifactNotFound(artifact_id))
    }

    async fn set_comment_delivery(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
        delivery: CommentDelivery,
        thread_id: Option<ThreadId>,
    ) -> Result<Option<ArtifactComment>, StoreError> {
        Ok(ArtifactRepo::set_comment_delivery(
            &self.pool,
            artifact_id,
            comment_id,
            delivery.as_str(),
            thread_id.map(|thread_id| thread_id.as_uuid()),
        )
        .await
        .map_err(|err| db_error(&err))?
        .map(comment_from_row))
    }

    async fn queued_comments(
        &self,
        thread_id: ThreadId,
        user_id: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ArtifactComment>, StoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        Ok(
            ArtifactRepo::queued_comments(&self.pool, thread_id.as_uuid(), user_id, after, limit)
                .await
                .map_err(|err| db_error(&err))?
                .into_iter()
                .map(comment_from_row)
                .collect(),
        )
    }

    async fn deliver_queued_comments(
        &self,
        thread_id: ThreadId,
        user_id: &str,
        limit: usize,
    ) -> Result<Vec<(ArtifactComment, String, Vec<String>)>, StoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        Ok(
            ArtifactRepo::deliver_queued_comments(&self.pool, thread_id.as_uuid(), user_id, limit)
                .await
                .map_err(|err| db_error(&err))?
                .into_iter()
                .map(queued_from_row)
                .collect(),
        )
    }

    async fn deliver_comments(
        &self,
        user_id: &str,
        comment_ids: &[Uuid],
    ) -> Result<Vec<(ArtifactComment, String, Vec<String>)>, StoreError> {
        if comment_ids.is_empty() {
            return Ok(Vec::new());
        }
        Ok(
            ArtifactRepo::deliver_comments(&self.pool, user_id, comment_ids)
                .await
                .map_err(|err| db_error(&err))?
                .into_iter()
                .map(queued_from_row)
                .collect(),
        )
    }

    async fn update_comment(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
        body: &str,
    ) -> Result<Option<ArtifactComment>, StoreError> {
        Ok(
            ArtifactRepo::update_comment(&self.pool, artifact_id, comment_id, body)
                .await
                .map_err(|err| db_error(&err))?
                .map(comment_from_row),
        )
    }

    async fn delete_comment(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
    ) -> Result<Option<ArtifactComment>, StoreError> {
        Ok(
            ArtifactRepo::delete_comment(&self.pool, artifact_id, comment_id)
                .await
                .map_err(|err| db_error(&err))?
                .map(comment_from_row),
        )
    }

    async fn mark_read(&self, artifact_id: Uuid, user_id: &str) -> Result<(), StoreError> {
        ArtifactRepo::mark_read(&self.pool, artifact_id, user_id)
            .await
            .map_err(|err| db_error(&err))
    }

    // ------------------------------------------------------------ 批次 4b

    async fn list_by_thread(&self, thread_id: ThreadId) -> Result<Vec<Artifact>, StoreError> {
        let rows = ArtifactRepo::list_by_thread(&self.pool, thread_id.as_uuid())
            .await
            .map_err(|err| db_error(&err))?;
        Ok(rows.into_iter().map(artifact_from_row).collect())
    }

    async fn comment_messages(
        &self,
        artifact_id: Uuid,
    ) -> Result<Vec<ArtifactCommentMessage>, StoreError> {
        Ok(ArtifactRepo::comment_messages(&self.pool, artifact_id)
            .await
            .map_err(|err| db_error(&err))?
            .into_iter()
            .map(message_from_row)
            .collect())
    }

    async fn add_comment_message(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
        message_id: Uuid,
        author: &str,
        body: &str,
    ) -> Result<Option<ArtifactCommentMessage>, StoreError> {
        Ok(ArtifactRepo::insert_comment_message(
            &self.pool,
            artifact_id,
            comment_id,
            message_id,
            author,
            body,
        )
        .await
        .map_err(|err| db_error(&err))?
        .map(message_from_row))
    }

    async fn mark_comment_read(
        &self,
        artifact_id: Uuid,
        comment_id: Uuid,
        user_id: &str,
    ) -> Result<bool, StoreError> {
        ArtifactRepo::mark_comment_read(&self.pool, artifact_id, comment_id, user_id)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn unread_comments(
        &self,
        artifact_id: Uuid,
        user_id: &str,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ArtifactComment>, StoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        Ok(
            ArtifactRepo::unread_comments(&self.pool, artifact_id, user_id, after, limit)
                .await
                .map_err(|err| db_error(&err))?
                .into_iter()
                .map(comment_from_row)
                .collect(),
        )
    }

    async fn record_left_out(
        &self,
        artifact_id: Uuid,
        version_seq: i32,
        files: &[LeftOutFile],
    ) -> Result<(), StoreError> {
        let paths: Vec<String> = files.iter().map(|file| file.path.clone()).collect();
        let reasons: Vec<String> = files
            .iter()
            .map(|file| file.reason.as_str().to_owned())
            .collect();
        ArtifactRepo::record_left_out(&self.pool, artifact_id, version_seq, &paths, &reasons)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn left_out(
        &self,
        artifact_id: Uuid,
        version_seq: i32,
    ) -> Result<Vec<LeftOutFile>, StoreError> {
        Ok(ArtifactRepo::left_out(&self.pool, artifact_id, version_seq)
            .await
            .map_err(|err| db_error(&err))?
            .into_iter()
            .map(left_out_from_row)
            .collect())
    }

    async fn grant(
        &self,
        artifact_id: Uuid,
        user_id: Option<&str>,
        code: String,
        expires_at: String,
    ) -> Result<(ArtifactGrant, bool), StoreError> {
        if let Some(existing) = ArtifactRepo::grant_by_target(&self.pool, artifact_id, user_id)
            .await
            .map_err(|err| db_error(&err))?
        {
            return Ok((grant_from_row(existing), false));
        }
        let grant_id = Uuid::now_v7();
        let inserted = ArtifactRepo::insert_grant(
            &self.pool,
            grant_id,
            artifact_id,
            user_id,
            &code,
            &expires_at,
        )
        .await
        .map_err(|err| db_error(&err))?;
        if !inserted {
            // 并发下另一个请求先插入了同一目标：读回来，仍然幂等。
            if let Some(existing) = ArtifactRepo::grant_by_target(&self.pool, artifact_id, user_id)
                .await
                .map_err(|err| db_error(&err))?
            {
                return Ok((grant_from_row(existing), false));
            }
            return Err(StoreError::Conflict("授权码冲突".to_owned()));
        }
        ArtifactRepo::grant_by_id(&self.pool, grant_id)
            .await
            .map_err(|err| db_error(&err))?
            .map(|row| (grant_from_row(row), true))
            .ok_or_else(|| StoreError::Conflict("授权写入后读不到".to_owned()))
    }
}

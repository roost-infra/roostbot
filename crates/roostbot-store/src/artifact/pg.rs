//! Postgres 制品存储：薄薄一层把 `roostbot-db` 的行映射成领域类型。
//!
//! 版本号分配、分享码唯一性、软删的过滤条件都在 SQL 里，
//! 这里不重复实现并发规则。

use async_trait::async_trait;
use roostbot_core::ThreadId;
use roostbot_db::{
    AppendOutcome, ArtifactRepo, ArtifactRow, ArtifactUpdateRow, CommentRow, NewArtifactRow,
    NewCommentRow, NewVersionRow, VersionRow,
};
use sqlx::PgPool;
use uuid::Uuid;

use crate::StoreError;
use crate::artifact::{
    Artifact, ArtifactComment, ArtifactOrigin, ArtifactPatch, ArtifactStore, ArtifactVersion,
    NewArtifact,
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
    ArtifactComment {
        id: row.id,
        artifact_id: row.artifact_id,
        version_seq: row.version_seq,
        author: row.author,
        body: row.body,
        created_at: row.created_at,
        updated_at: row.updated_at,
        deleted_at: row.deleted_at,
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
        comment_id: Uuid,
        version_seq: Option<i32>,
        author: &str,
        body: &str,
    ) -> Result<ArtifactComment, StoreError> {
        let row = NewCommentRow {
            id: comment_id,
            artifact_id,
            version_seq,
            author: author.to_owned(),
            body: body.to_owned(),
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
}

//! 工作区存储的 Postgres 实现：薄薄一层把 `roostbot-db` 的行映射成领域类型。

use async_trait::async_trait;
use roostbot_core::WorkspaceId;
use roostbot_db::{NewWorkspace, WorkspaceRepo};
use roostbot_protocol::{Workspace, WorkspaceAccess, WorkspaceStatus};
use sqlx::PgPool;

use super::WorkspaceStore;
use crate::StoreError;

fn db_error(err: &sqlx::Error) -> StoreError {
    if let sqlx::Error::Database(database) = &err
        && database.code().as_deref() == Some("23505")
    {
        return StoreError::Conflict(err.to_string());
    }
    StoreError::Unavailable(err.to_string())
}

#[derive(Debug, Clone)]
pub struct PgWorkspaceStore {
    pool: PgPool,
}

impl PgWorkspaceStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn workspace_from_row(row: &roostbot_db::WorkspaceRow) -> Result<Workspace, StoreError> {
    let access: WorkspaceAccess = row
        .access
        .parse()
        .map_err(|reason: String| StoreError::Unavailable(reason))?;
    let status: WorkspaceStatus = row
        .status
        .parse()
        .map_err(|reason: String| StoreError::Unavailable(reason))?;
    Ok(Workspace {
        id: WorkspaceId::from_uuid(row.id),
        owner_id: row.user_id.clone(),
        name: row.name.clone(),
        description: row.description.clone(),
        access,
        status,
        computer_id: row.computer_id.map(roostbot_core::ComputerId::from_uuid),
        dir_name: row.dir_name.clone(),
        root_path: row.root_path.clone(),
        created_at: row.created_at.clone(),
        updated_at: row.updated_at.clone(),
    })
}

#[async_trait]
impl WorkspaceStore for PgWorkspaceStore {
    async fn create(&self, workspace: Workspace) -> Result<Workspace, StoreError> {
        let new = NewWorkspace {
            id: workspace.id,
            user_id: &workspace.owner_id,
            name: &workspace.name,
            description: workspace.description.as_deref(),
            access: workspace.access.as_str(),
            dir_name: &workspace.dir_name,
            computer_id: workspace.computer_id.map(|id| id.as_uuid()),
            root_path: &workspace.root_path,
        };
        let row = WorkspaceRepo::create(&self.pool, &new)
            .await
            .map_err(|err| db_error(&err))?;
        workspace_from_row(&row)
    }

    async fn get(&self, workspace_id: WorkspaceId) -> Result<Option<Workspace>, StoreError> {
        let row = WorkspaceRepo::get(&self.pool, workspace_id)
            .await
            .map_err(|err| db_error(&err))?;
        row.as_ref().map(workspace_from_row).transpose()
    }

    async fn list(&self, user_id: &str, limit: usize) -> Result<Vec<Workspace>, StoreError> {
        let rows = WorkspaceRepo::list_by_user(&self.pool, user_id, limit)
            .await
            .map_err(|err| db_error(&err))?;
        rows.iter().map(workspace_from_row).collect()
    }

    async fn update(&self, workspace: Workspace) -> Result<Workspace, StoreError> {
        let row = WorkspaceRepo::update(
            &self.pool,
            workspace.id,
            &workspace.owner_id,
            &workspace.name,
            workspace.description.as_deref(),
            workspace.access.as_str(),
            &workspace.dir_name,
            workspace.computer_id.map(|id| id.as_uuid()),
            &workspace.root_path,
        )
        .await
        .map_err(|err| db_error(&err))?;
        let row = row.ok_or(StoreError::WorkspaceNotFound(workspace.id))?;
        workspace_from_row(&row)
    }

    async fn delete(&self, workspace_id: WorkspaceId, user_id: &str) -> Result<bool, StoreError> {
        WorkspaceRepo::delete(&self.pool, workspace_id, user_id)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn reorder(&self, user_id: &str, ids: &[WorkspaceId]) -> Result<(), StoreError> {
        let raw: Vec<uuid::Uuid> = ids.iter().map(WorkspaceId::as_uuid).collect();
        WorkspaceRepo::reorder(&self.pool, user_id, &raw)
            .await
            .map_err(|err| db_error(&err))
    }

    async fn ensure_home(&self, workspace: Workspace) -> Result<Workspace, StoreError> {
        let new = NewWorkspace {
            id: workspace.id,
            user_id: &workspace.owner_id,
            name: "home",
            description: workspace.description.as_deref(),
            access: workspace.access.as_str(),
            dir_name: &workspace.dir_name,
            computer_id: workspace.computer_id.map(|id| id.as_uuid()),
            root_path: &workspace.root_path,
        };
        let row = WorkspaceRepo::ensure_home(&self.pool, &new)
            .await
            .map_err(|err| db_error(&err))?;
        workspace_from_row(&row)
    }
}

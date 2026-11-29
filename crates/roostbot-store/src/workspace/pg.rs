//! 工作区存储的 Postgres 实现：薄薄一层把 `roostbot-db` 的行映射成领域类型。

use async_trait::async_trait;
use roostbot_core::{ComputerId, WorkspaceId};
use roostbot_db::{NewWorkspace, WorkspaceMoveRepo, WorkspaceRepo, WorkspaceToolSettingsRepo};
use roostbot_protocol::tool_surface::WorkspaceToolSettings;
use roostbot_protocol::{Workspace, WorkspaceAccess, WorkspaceStatus};
use sqlx::PgPool;
use uuid::Uuid;

use super::{NewWorkspaceMove, WorkspaceMove, WorkspaceMovePhase, WorkspaceStore};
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

fn move_from_row(row: roostbot_db::WorkspaceMoveRow) -> Result<WorkspaceMove, StoreError> {
    let phase = WorkspaceMovePhase::parse(&row.phase)
        .ok_or_else(|| StoreError::Unavailable(format!("未知的 move phase: {}", row.phase)))?;
    Ok(WorkspaceMove {
        id: row.move_id,
        workspace_id: WorkspaceId::from_uuid(row.workspace_id),
        user_id: row.user_id,
        source_computer_id: row.source_computer_id.map(ComputerId::from_uuid),
        target_computer_id: ComputerId::from_uuid(row.target_computer_id),
        phase,
        error_code: row.error_code,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

/// jsonb → 领域类型。
///
/// **解析失败按默认处理并 WARN**，不让一次写坏的行把回合打挂：读路径的可用性
/// 优先于"配置严格性"，而写入侧的强校验（API 层）已经挡住了绝大多数坏值。
fn settings_from_json(workspace_id: WorkspaceId, raw: &serde_json::Value) -> WorkspaceToolSettings {
    match serde_json::from_value::<WorkspaceToolSettings>(raw.clone()) {
        Ok(settings) => settings,
        Err(err) => {
            tracing::warn!(
                %workspace_id,
                error = %err,
                "工作区工具面配置解析失败；按默认（不裁剪 + detailed）处理"
            );
            WorkspaceToolSettings::default()
        }
    }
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

    async fn create_move(&self, new: NewWorkspaceMove) -> Result<WorkspaceMove, StoreError> {
        let new = roostbot_db::NewWorkspaceMove {
            move_id: new.id,
            workspace_id: new.workspace_id,
            user_id: &new.user_id,
            source_computer_id: new.source_computer_id.map(|id| id.as_uuid()),
            target_computer_id: new.target_computer_id.as_uuid(),
        };
        let row = WorkspaceMoveRepo::create(&self.pool, &new)
            .await
            .map_err(|err| db_error(&err))?;
        move_from_row(row)
    }

    async fn get_move(&self, move_id: Uuid) -> Result<Option<WorkspaceMove>, StoreError> {
        WorkspaceMoveRepo::get(&self.pool, move_id)
            .await
            .map_err(|err| db_error(&err))?
            .map(move_from_row)
            .transpose()
    }

    async fn latest_move(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Option<WorkspaceMove>, StoreError> {
        WorkspaceMoveRepo::latest(&self.pool, workspace_id)
            .await
            .map_err(|err| db_error(&err))?
            .map(move_from_row)
            .transpose()
    }

    async fn active_move(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Option<WorkspaceMove>, StoreError> {
        WorkspaceMoveRepo::active(&self.pool, workspace_id)
            .await
            .map_err(|err| db_error(&err))?
            .map(move_from_row)
            .transpose()
    }

    async fn claim_move(
        &self,
        move_id: Uuid,
        stale_secs: i64,
    ) -> Result<Option<WorkspaceMove>, StoreError> {
        WorkspaceMoveRepo::claim(&self.pool, move_id, stale_secs)
            .await
            .map_err(|err| db_error(&err))?
            .map(move_from_row)
            .transpose()
    }

    async fn begin_commit(&self, move_id: Uuid) -> Result<Option<WorkspaceMove>, StoreError> {
        WorkspaceMoveRepo::begin_commit(&self.pool, move_id)
            .await
            .map_err(|err| db_error(&err))?
            .map(move_from_row)
            .transpose()
    }

    async fn finish_commit(
        &self,
        move_id: Uuid,
        workspace_id: WorkspaceId,
        target_computer_id: ComputerId,
    ) -> Result<bool, StoreError> {
        WorkspaceMoveRepo::finish_commit(
            &self.pool,
            move_id,
            workspace_id,
            target_computer_id.as_uuid(),
        )
        .await
        .map_err(|err| db_error(&err))
    }

    async fn finish_move(
        &self,
        move_id: Uuid,
        phase: WorkspaceMovePhase,
        error_code: Option<&str>,
    ) -> Result<Option<WorkspaceMove>, StoreError> {
        WorkspaceMoveRepo::finish(&self.pool, move_id, phase.as_str(), error_code)
            .await
            .map_err(|err| db_error(&err))?
            .map(move_from_row)
            .transpose()
    }

    async fn cancel_move(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Option<WorkspaceMove>, StoreError> {
        WorkspaceMoveRepo::cancel(&self.pool, workspace_id)
            .await
            .map_err(|err| db_error(&err))?
            .map(move_from_row)
            .transpose()
    }

    async fn touch_move(&self, move_id: Uuid) -> Result<bool, StoreError> {
        WorkspaceMoveRepo::touch(&self.pool, move_id)
            .await
            .map_err(|err| db_error(&err))
    }

    // ---------------------------------------------------------------- 工具面（ADR 0032）

    async fn tool_settings(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<WorkspaceToolSettings, StoreError> {
        let row = WorkspaceToolSettingsRepo::get(&self.pool, workspace_id)
            .await
            .map_err(|err| db_error(&err))?;
        // 没有行 = 默认（ADR 0032 §2.1：不写默认行，"没配过"不产生读放大）。
        Ok(row
            .map(|row| settings_from_json(workspace_id, &row.settings))
            .unwrap_or_default())
    }

    async fn set_tool_settings(
        &self,
        workspace_id: WorkspaceId,
        settings: WorkspaceToolSettings,
    ) -> Result<WorkspaceToolSettings, StoreError> {
        let json = serde_json::to_value(&settings)
            .map_err(|err| StoreError::Unavailable(format!("序列化工具面配置失败: {err}")))?;
        let row = WorkspaceToolSettingsRepo::put(&self.pool, workspace_id, &json)
            .await
            .map_err(|err| db_error(&err))?
            // 外键拒绝：查完工作区到写之间被删了。翻成 404 比 500 诚实。
            .ok_or(StoreError::WorkspaceNotFound(workspace_id))?;
        Ok(settings_from_json(workspace_id, &row.settings))
    }
}

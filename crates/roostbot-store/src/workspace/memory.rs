//! 工作区存储的内存实现。
//!
//! `ensure_home` 用一把锁串行化"查 → 插"，对应数据库的
//! `workspaces_one_home_per_user` 部分唯一索引。

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use roostbot_core::WorkspaceId;
use roostbot_core::text::casefold;
use roostbot_protocol::Workspace;
use roostbot_protocol::tool_surface::WorkspaceToolSettings;
use uuid::Uuid;

use super::{NewWorkspaceMove, WorkspaceMove, WorkspaceMovePhase, WorkspaceStore};
use crate::StoreError;

/// 契约要求 RFC 3339（UTC，毫秒）。Postgres 实现由 SQL 产出同样的形状。
fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// `Updated_at` 是否早于 `stale_secs` 秒（RFC 3339 解析失败按"不 stale"处理：
/// 宁可不接管，也不要两个 runner 同时搬同一份目录）。
fn is_stale(updated_at: &str, stale_secs: i64) -> bool {
    let Ok(updated) = chrono::DateTime::parse_from_rfc3339(updated_at) else {
        return false;
    };
    let age = chrono::Utc::now().signed_duration_since(updated.with_timezone(&chrono::Utc));
    age.num_seconds() >= stale_secs
}

#[derive(Debug, Default)]
pub struct MemoryWorkspaceStore {
    workspaces: Mutex<HashMap<WorkspaceId, Workspace>>,
    /// `POST /workspaces/reorder` 写入的顺序；`None` = 未排序。
    ///
    /// 与 Postgres 的 `workspaces.position` 对应，排序规则见 [`Self::sort_owned`]。
    positions: Mutex<HashMap<WorkspaceId, i32>>,
    /// `workspace_moves` 的内存等价物（P2.2 阶段 2）。
    moves: Mutex<HashMap<Uuid, WorkspaceMove>>,
    /// `workspace_tool_settings` 的内存等价物（ADR 0032）：没有键 = 默认配置。
    tool_settings: Mutex<HashMap<WorkspaceId, WorkspaceToolSettings>>,
}

impl MemoryWorkspaceStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 该用户是否已经有 `home`（部分唯一索引的内存等价物）。
    fn home_of(workspaces: &HashMap<WorkspaceId, Workspace>, user_id: &str) -> Option<Workspace> {
        workspaces
            .values()
            .find(|workspace| workspace.owner_id == user_id && workspace.name == "home")
            .cloned()
    }

    /// 同用户内目录名（casefold 后）是否已被别的工作区占用。
    ///
    /// 对应 Postgres 的 `workspaces_user_dir_name` 唯一索引；`exclude` 用于改名时
    /// 放过自己那行。
    fn dir_name_taken(
        workspaces: &HashMap<WorkspaceId, Workspace>,
        owner_id: &str,
        dir_name: &str,
        exclude: Option<WorkspaceId>,
    ) -> bool {
        let key = casefold(dir_name);
        workspaces.values().any(|workspace| {
            workspace.owner_id == owner_id
                && Some(workspace.id) != exclude
                && casefold(&workspace.dir_name) == key
        })
    }

    /// `position nulls last, updated_at desc, id desc` 的内存等价物。
    fn sort_owned(owned: &mut [Workspace], positions: &HashMap<WorkspaceId, i32>) {
        owned.sort_by(|left, right| {
            match (positions.get(&left.id), positions.get(&right.id)) {
                (Some(left), Some(right)) => left.cmp(right),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            }
            .then_with(|| right.updated_at.cmp(&left.updated_at))
            .then_with(|| right.id.cmp(&left.id))
        });
    }
}

#[async_trait]
impl WorkspaceStore for MemoryWorkspaceStore {
    async fn create(&self, workspace: Workspace) -> Result<Workspace, StoreError> {
        let mut workspaces = self.workspaces.lock().expect("工作区存储锁未被毒化");
        if workspaces.contains_key(&workspace.id) {
            return Err(StoreError::Conflict(format!(
                "工作区已存在: {}",
                workspace.id
            )));
        }
        if workspace.name == "home" && Self::home_of(&workspaces, &workspace.owner_id).is_some() {
            return Err(StoreError::Conflict(format!(
                "用户 {} 已经有 home 工作区",
                workspace.owner_id
            )));
        }
        if Self::dir_name_taken(&workspaces, &workspace.owner_id, &workspace.dir_name, None) {
            return Err(StoreError::Conflict(format!(
                "目录名已被占用: {}",
                workspace.dir_name
            )));
        }
        let now = now_rfc3339();
        let stored = Workspace {
            created_at: now.clone(),
            updated_at: now,
            ..workspace
        };
        workspaces.insert(stored.id, stored.clone());
        Ok(stored)
    }

    async fn get(&self, workspace_id: WorkspaceId) -> Result<Option<Workspace>, StoreError> {
        let workspaces = self.workspaces.lock().expect("工作区存储锁未被毒化");
        Ok(workspaces.get(&workspace_id).cloned())
    }

    async fn list(&self, user_id: &str, limit: usize) -> Result<Vec<Workspace>, StoreError> {
        let workspaces = self.workspaces.lock().expect("工作区存储锁未被毒化");
        let mut owned: Vec<Workspace> = workspaces
            .values()
            .filter(|workspace| workspace.owner_id == user_id)
            .cloned()
            .collect();
        // 与 SQL 的 `order by position nulls last, updated_at desc, id desc` 一致。
        let positions = self.positions.lock().expect("工作区排序锁未被毒化");
        Self::sort_owned(&mut owned, &positions);
        owned.truncate(limit);
        Ok(owned)
    }

    async fn update(&self, workspace: Workspace) -> Result<Workspace, StoreError> {
        let mut workspaces = self.workspaces.lock().expect("工作区存储锁未被毒化");
        // 先做归属 + 唯一性检查（只读借用），再拿可变借用：同一把锁里不能同时
        // 借 &mut map 和 &map。
        let owner = workspaces
            .get(&workspace.id)
            .filter(|existing| existing.owner_id == workspace.owner_id)
            .map(|existing| existing.owner_id.clone())
            .ok_or(StoreError::WorkspaceNotFound(workspace.id))?;
        if Self::dir_name_taken(&workspaces, &owner, &workspace.dir_name, Some(workspace.id)) {
            return Err(StoreError::Conflict(format!(
                "目录名已被占用: {}",
                workspace.dir_name
            )));
        }
        let existing = workspaces
            .get_mut(&workspace.id)
            .ok_or(StoreError::WorkspaceNotFound(workspace.id))?;
        // created_at 是事实，不可改；root_path / dir_name / computer_id 可改：
        // 改名 = 改目录（`routes::workspaces::update_workspace` 先挪目录再写行）。
        existing.name = workspace.name;
        existing.description = workspace.description;
        existing.access = workspace.access;
        existing.status = workspace.status;
        existing.dir_name = workspace.dir_name;
        existing.computer_id = workspace.computer_id;
        existing.root_path = workspace.root_path;
        existing.updated_at = now_rfc3339();
        Ok(existing.clone())
    }

    async fn delete(&self, workspace_id: WorkspaceId, user_id: &str) -> Result<bool, StoreError> {
        let mut workspaces = self.workspaces.lock().expect("工作区存储锁未被毒化");
        let owns = workspaces
            .get(&workspace_id)
            .is_some_and(|workspace| workspace.owner_id == user_id);
        if owns {
            workspaces.remove(&workspace_id);
            drop(workspaces);
            self.positions
                .lock()
                .expect("工作区排序锁未被毒化")
                .remove(&workspace_id);
            // 对应 Postgres 的 `on delete cascade`：删工作区不留孤儿的配置行。
            self.tool_settings
                .lock()
                .expect("工作区工具面配置锁未被毒化")
                .remove(&workspace_id);
        }
        Ok(owns)
    }

    async fn ensure_home(&self, workspace: Workspace) -> Result<Workspace, StoreError> {
        let mut workspaces = self.workspaces.lock().expect("工作区存储锁未被毒化");
        if let Some(existing) = Self::home_of(&workspaces, &workspace.owner_id) {
            return Ok(existing);
        }
        let now = now_rfc3339();
        let stored = Workspace {
            name: "home".to_owned(),
            created_at: now.clone(),
            updated_at: now,
            ..workspace
        };
        workspaces.insert(stored.id, stored.clone());
        Ok(stored)
    }

    async fn create_move(&self, new: NewWorkspaceMove) -> Result<WorkspaceMove, StoreError> {
        let mut moves = self.moves.lock().expect("迁移存储锁未被毒化");
        if moves
            .values()
            .any(|item| item.workspace_id == new.workspace_id && !item.phase.is_terminal())
        {
            return Err(StoreError::Conflict(format!(
                "工作区 {} 已有未结束的迁移",
                new.workspace_id
            )));
        }
        let now = now_rfc3339();
        let stored = WorkspaceMove {
            id: new.id,
            workspace_id: new.workspace_id,
            user_id: new.user_id,
            source_computer_id: new.source_computer_id,
            target_computer_id: new.target_computer_id,
            phase: WorkspaceMovePhase::Claimed,
            error_code: None,
            created_at: now.clone(),
            updated_at: now,
        };
        moves.insert(stored.id, stored.clone());
        Ok(stored)
    }

    async fn get_move(&self, move_id: Uuid) -> Result<Option<WorkspaceMove>, StoreError> {
        Ok(self
            .moves
            .lock()
            .expect("迁移存储锁未被毒化")
            .get(&move_id)
            .cloned())
    }

    async fn latest_move(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Option<WorkspaceMove>, StoreError> {
        let moves = self.moves.lock().expect("迁移存储锁未被毒化");
        Ok(moves
            .values()
            .filter(|item| item.workspace_id == workspace_id)
            .max_by(|left, right| {
                left.created_at
                    .cmp(&right.created_at)
                    .then_with(|| left.id.cmp(&right.id))
            })
            .cloned())
    }

    async fn active_move(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Option<WorkspaceMove>, StoreError> {
        let moves = self.moves.lock().expect("迁移存储锁未被毒化");
        Ok(moves
            .values()
            .find(|item| item.workspace_id == workspace_id && !item.phase.is_terminal())
            .cloned())
    }

    async fn claim_move(
        &self,
        move_id: Uuid,
        stale_secs: i64,
    ) -> Result<Option<WorkspaceMove>, StoreError> {
        let mut moves = self.moves.lock().expect("迁移存储锁未被毒化");
        let Some(item) = moves.get_mut(&move_id) else {
            return Ok(None);
        };
        if !item.phase.is_cancellable() {
            return Ok(None);
        }
        let takeover =
            item.phase == WorkspaceMovePhase::Claimed || is_stale(&item.updated_at, stale_secs);
        if !takeover {
            return Ok(None);
        }
        item.phase = WorkspaceMovePhase::Copying;
        item.updated_at = now_rfc3339();
        Ok(Some(item.clone()))
    }

    async fn begin_commit(&self, move_id: Uuid) -> Result<Option<WorkspaceMove>, StoreError> {
        let mut moves = self.moves.lock().expect("迁移存储锁未被毒化");
        let Some(item) = moves.get_mut(&move_id) else {
            return Ok(None);
        };
        if item.phase != WorkspaceMovePhase::Copying {
            return Ok(None);
        }
        item.phase = WorkspaceMovePhase::Committing;
        item.updated_at = now_rfc3339();
        Ok(Some(item.clone()))
    }

    async fn finish_commit(
        &self,
        move_id: Uuid,
        workspace_id: WorkspaceId,
        target_computer_id: roostbot_core::ComputerId,
    ) -> Result<bool, StoreError> {
        let mut moves = self.moves.lock().expect("迁移存储锁未被毒化");
        let Some(item) = moves.get_mut(&move_id) else {
            return Ok(false);
        };
        if item.phase != WorkspaceMovePhase::Committing {
            return Ok(false);
        }
        // 与 Postgres 的事务等价：两处改动要么都成，要么都不成（这里先把工作区
        // 校验完再一起写）。
        let mut workspaces = self.workspaces.lock().expect("工作区存储锁未被毒化");
        let Some(workspace) = workspaces.get_mut(&workspace_id) else {
            return Ok(false);
        };
        workspace.computer_id = Some(target_computer_id);
        workspace.updated_at = now_rfc3339();
        item.phase = WorkspaceMovePhase::Done;
        item.updated_at = now_rfc3339();
        Ok(true)
    }

    async fn finish_move(
        &self,
        move_id: Uuid,
        phase: WorkspaceMovePhase,
        error_code: Option<&str>,
    ) -> Result<Option<WorkspaceMove>, StoreError> {
        let mut moves = self.moves.lock().expect("迁移存储锁未被毒化");
        let Some(item) = moves.get_mut(&move_id) else {
            return Ok(None);
        };
        if item.phase.is_terminal() {
            return Ok(None);
        }
        item.phase = phase;
        item.error_code = error_code.map(str::to_owned);
        item.updated_at = now_rfc3339();
        Ok(Some(item.clone()))
    }

    async fn cancel_move(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<Option<WorkspaceMove>, StoreError> {
        let mut moves = self.moves.lock().expect("迁移存储锁未被毒化");
        let Some(item) = moves
            .values_mut()
            .find(|item| item.workspace_id == workspace_id && item.phase.is_cancellable())
        else {
            return Ok(None);
        };
        item.phase = WorkspaceMovePhase::Cancelled;
        item.updated_at = now_rfc3339();
        Ok(Some(item.clone()))
    }

    async fn touch_move(&self, move_id: Uuid) -> Result<bool, StoreError> {
        let mut moves = self.moves.lock().expect("迁移存储锁未被毒化");
        let Some(item) = moves.get_mut(&move_id) else {
            return Ok(false);
        };
        if item.phase.is_terminal() {
            return Ok(false);
        }
        item.updated_at = now_rfc3339();
        Ok(true)
    }

    async fn reorder(&self, user_id: &str, ids: &[WorkspaceId]) -> Result<(), StoreError> {
        let workspaces = self.workspaces.lock().expect("工作区存储锁未被毒化");
        let mut positions = self.positions.lock().expect("工作区排序锁未被毒化");
        for (index, id) in ids.iter().enumerate() {
            // 不属于该用户的 id 直接忽略：与 SQL 的 `where user_id = $2` 一致。
            if workspaces
                .get(id)
                .is_some_and(|workspace| workspace.owner_id == user_id)
            {
                positions.insert(*id, i32::try_from(index).unwrap_or(i32::MAX));
            }
        }
        Ok(())
    }

    async fn tool_settings(
        &self,
        workspace_id: WorkspaceId,
    ) -> Result<WorkspaceToolSettings, StoreError> {
        Ok(self
            .tool_settings
            .lock()
            .expect("工作区工具面配置锁未被毒化")
            .get(&workspace_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn set_tool_settings(
        &self,
        workspace_id: WorkspaceId,
        settings: WorkspaceToolSettings,
    ) -> Result<WorkspaceToolSettings, StoreError> {
        // 工作区不存在 → 404（与 Postgres 的外键拒绝同一语义）。
        if !self
            .workspaces
            .lock()
            .expect("工作区存储锁未被毒化")
            .contains_key(&workspace_id)
        {
            return Err(StoreError::WorkspaceNotFound(workspace_id));
        }
        self.tool_settings
            .lock()
            .expect("工作区工具面配置锁未被毒化")
            .insert(workspace_id, settings.clone());
        Ok(settings)
    }
}

#[cfg(test)]
mod tests {
    use roostbot_protocol::tool_surface::{ToolExposureMode, WorkspaceToolSettings};

    use super::*;

    fn workspace(owner: &str) -> Workspace {
        Workspace {
            id: WorkspaceId::now(),
            owner_id: owner.to_owned(),
            name: "研究".to_owned(),
            description: None,
            access: roostbot_protocol::workspace::WorkspaceAccess::WorkspaceWrite,
            computer_id: None,
            root_path: "/tmp/研究".to_owned(),
            dir_name: "研究".to_owned(),
            status: roostbot_protocol::workspace::WorkspaceStatus::Ready,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    /// ADR 0032：没有配置行 = 默认（不裁剪 + detailed）。
    #[tokio::test]
    async fn missing_row_reads_as_default() {
        let store = MemoryWorkspaceStore::new();
        let workspace = store.create(workspace("user-a")).await.expect("建工作区");
        assert_eq!(
            store.tool_settings(workspace.id).await.expect("读配置"),
            WorkspaceToolSettings::default()
        );
    }

    #[tokio::test]
    async fn put_then_get_round_trips() {
        let store = MemoryWorkspaceStore::new();
        let workspace = store.create(workspace("user-a")).await.expect("建工作区");
        let settings = WorkspaceToolSettings {
            disabled_tools: vec!["execute_code".to_owned()],
            tool_exposure_mode: ToolExposureMode::Compact,
            ..WorkspaceToolSettings::default()
        };
        let stored = store
            .set_tool_settings(workspace.id, settings.clone())
            .await
            .expect("写配置");
        assert_eq!(stored, settings);
        assert_eq!(
            store.tool_settings(workspace.id).await.expect("读配置"),
            settings
        );
    }

    /// 对应 Postgres 的 `on delete cascade`：删工作区不留孤儿的配置行。
    #[tokio::test]
    async fn deleting_the_workspace_drops_the_settings() {
        let store = MemoryWorkspaceStore::new();
        let workspace = store.create(workspace("user-a")).await.expect("建工作区");
        store
            .set_tool_settings(
                workspace.id,
                WorkspaceToolSettings {
                    disabled_tools: vec!["execute_code".to_owned()],
                    ..WorkspaceToolSettings::default()
                },
            )
            .await
            .expect("写配置");
        assert!(
            store
                .delete(workspace.id, "user-a")
                .await
                .expect("删工作区")
        );
        assert_eq!(
            store.tool_settings(workspace.id).await.expect("读配置"),
            WorkspaceToolSettings::default(),
            "删工作区必须把配置一起带走"
        );
    }

    /// 工作区不存在 → `WorkspaceNotFound`（HTTP 层翻成 404，与 Postgres 的外键拒绝同语义）。
    #[tokio::test]
    async fn writing_to_a_missing_workspace_is_not_found() {
        let store = MemoryWorkspaceStore::new();
        let missing = WorkspaceId::now();
        let err = store
            .set_tool_settings(missing, WorkspaceToolSettings::default())
            .await
            .expect_err("不存在的工作区不能写配置");
        assert!(matches!(err, StoreError::WorkspaceNotFound(id) if id == missing));
    }
}

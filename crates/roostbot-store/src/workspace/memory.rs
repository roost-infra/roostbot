//! 工作区存储的内存实现。
//!
//! `ensure_home` 用一把锁串行化"查 → 插"，对应数据库的
//! `workspaces_one_home_per_user` 部分唯一索引。

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use roostbot_core::WorkspaceId;
use roostbot_protocol::Workspace;

use super::WorkspaceStore;
use crate::StoreError;

/// 契约要求 RFC 3339（UTC，毫秒）。Postgres 实现由 SQL 产出同样的形状。
fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[derive(Debug, Default)]
pub struct MemoryWorkspaceStore {
    workspaces: Mutex<HashMap<WorkspaceId, Workspace>>,
    /// `POST /workspaces/reorder` 写入的顺序；`None` = 未排序。
    ///
    /// 与 Postgres 的 `workspaces.position` 对应，排序规则见 [`Self::sort_owned`]。
    positions: Mutex<HashMap<WorkspaceId, i32>>,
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
        let existing = workspaces
            .get_mut(&workspace.id)
            .ok_or(StoreError::WorkspaceNotFound(workspace.id))?;
        if existing.owner_id != workspace.owner_id {
            return Err(StoreError::WorkspaceNotFound(workspace.id));
        }
        // root_path / created_at 不可改：前者是文件边界，后者是事实。
        existing.name = workspace.name;
        existing.description = workspace.description;
        existing.access = workspace.access;
        existing.status = workspace.status;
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
}

//! 内存实现：契约测试与无数据库开发用。
//!
//! 语义与 Postgres 对齐：
//! - 名字在用户内唯一（tombstone 除外）；
//! - 第一个 / 已无主机器时的 `create` 自动成为主机器；
//! - `make_primary` 先清旧主、再认领目标；目标已是主机器 → `AlreadyPrimary`
//!   （与数据库的 CAS 行数判定一致）；
//! - tombstone（`deleted`）不占名字、不占 always-on 配额、不出现在列表里。
//!
//! 差异：没有 `workspaces` 表，[`ComputerStore::bound_workspaces`] 读的是本实现的
//! 显式绑定表，用 [`MemoryComputerStore::bind_workspace`] 登记（测试/开发用）。

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};

use async_trait::async_trait;
use roostbot_core::{ComputerId, WorkspaceId};

use super::{
    BoundWorkspace, ComputerRecord, ComputerStatus, ComputerStore, ComputerStoreError, NewComputer,
    NewSshPairing, PrimaryOutcome, SshClientKey, SshPairing, SshPairingStatus, StoredSshKey,
    now_rfc3339,
};

#[derive(Debug, Default)]
pub struct MemoryComputerStore {
    inner: Mutex<Inner>,
}

#[derive(Debug, Default)]
struct Inner {
    computers: HashMap<ComputerId, ComputerRecord>,
    /// 显式登记的工作区绑定（Postgres 读 `workspaces.computer_id`）。
    bindings: HashMap<ComputerId, Vec<BoundWorkspace>>,
    ssh_keys: HashMap<String, StoredSshKey>,
    pairings: HashMap<String, SshPairing>,
}

impl MemoryComputerStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().expect("电脑存储锁未被毒化")
    }

    /// 登记一个工作区绑定（测试/开发用；生产走 `workspaces.computer_id`）。
    ///
    /// 这是内存实现的**补充入口**，不属于 [`ComputerStore`] trait：
    /// 工作区归属的写入路径是批次 1 的 `move` 语义。
    pub fn bind_workspace(
        &self,
        computer_id: ComputerId,
        workspace_id: WorkspaceId,
        dir_name: &str,
    ) {
        let mut inner = self.lock();
        inner
            .bindings
            .entry(computer_id)
            .or_default()
            .push(BoundWorkspace {
                id: workspace_id,
                dir_name: Some(dir_name.to_owned()),
            });
    }
}

/// 该用户是否有活着的同名机器。
fn name_taken(inner: &Inner, user_id: &str, name: &str, exclude: Option<ComputerId>) -> bool {
    inner.computers.values().any(|computer| {
        computer.user_id == user_id
            && computer.status != ComputerStatus::Deleted
            && computer.name == name
            && Some(computer.id) != exclude
    })
}

#[async_trait]
impl ComputerStore for MemoryComputerStore {
    async fn create(&self, new: NewComputer) -> Result<ComputerRecord, ComputerStoreError> {
        let mut inner = self.lock();
        if name_taken(&inner, &new.user_id, &new.name, None) {
            return Err(ComputerStoreError::NameTaken(new.name));
        }
        // 建行时 `provider_ref` 还是空的（契约 §3.2「建行先落库」），
        // `unique (kind, provider_ref)` 只在后面回填 ref 时才可能撞。
        let has_primary = inner.computers.values().any(|computer| {
            computer.user_id == new.user_id
                && computer.is_primary
                && computer.status != ComputerStatus::Deleted
        });
        let now = now_rfc3339();
        let record = ComputerRecord {
            id: new.id,
            user_id: new.user_id,
            kind: new.kind,
            provider_ref: None,
            name: new.name,
            description: new.description,
            is_primary: !has_primary,
            status: ComputerStatus::Creating,
            resource_tier: new.resource_tier,
            is_always_on: new.is_always_on,
            os_platform: new.os_platform,
            os_image: new.os_image,
            region: new.region,
            root_dir: new.root_dir,
            provider_config: new.provider_config,
            last_error: None,
            last_activity_at: None,
            stopped_at: None,
            created_at: now.clone(),
            updated_at: now,
        };
        inner.computers.insert(record.id, record.clone());
        Ok(record)
    }

    async fn list(&self, user_id: &str) -> Result<Vec<ComputerRecord>, ComputerStoreError> {
        let inner = self.lock();
        let mut owned: Vec<ComputerRecord> = inner
            .computers
            .values()
            .filter(|computer| {
                computer.user_id == user_id && computer.status != ComputerStatus::Deleted
            })
            .cloned()
            .collect();
        owned.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then(right.id.cmp(&left.id))
        });
        Ok(owned)
    }

    async fn get(
        &self,
        user_id: &str,
        computer_id: ComputerId,
    ) -> Result<Option<ComputerRecord>, ComputerStoreError> {
        let inner = self.lock();
        Ok(inner
            .computers
            .get(&computer_id)
            .filter(|computer| {
                computer.user_id == user_id && computer.status != ComputerStatus::Deleted
            })
            .cloned())
    }

    async fn update(&self, record: &ComputerRecord) -> Result<ComputerRecord, ComputerStoreError> {
        let mut inner = self.lock();
        let existing = inner
            .computers
            .get_mut(&record.id)
            .filter(|existing| {
                existing.user_id == record.user_id && existing.status != ComputerStatus::Deleted
            })
            .ok_or(ComputerStoreError::NotFound(record.id))?;
        existing.name.clone_from(&record.name);
        existing.description.clone_from(&record.description);
        existing.provider_ref.clone_from(&record.provider_ref);
        existing.status = record.status;
        existing.resource_tier = record.resource_tier;
        existing.is_always_on = record.is_always_on;
        existing.provider_config = record.provider_config.clone();
        // 与 Postgres 实现对齐：整行更新包含 `root_dir`（自托管/测试要能改根目录）。
        existing.root_dir.clone_from(&record.root_dir);
        existing.last_error.clone_from(&record.last_error);
        existing
            .last_activity_at
            .clone_from(&record.last_activity_at);
        existing.stopped_at.clone_from(&record.stopped_at);
        existing.updated_at = now_rfc3339();
        Ok(existing.clone())
    }

    async fn soft_delete(
        &self,
        user_id: &str,
        computer_id: ComputerId,
    ) -> Result<bool, ComputerStoreError> {
        let mut inner = self.lock();
        let Some(computer) = inner.computers.get_mut(&computer_id) else {
            return Ok(false);
        };
        if computer.user_id != user_id || computer.status == ComputerStatus::Deleted {
            return Ok(false);
        }
        computer.status = ComputerStatus::Deleted;
        computer.is_primary = false;
        computer.updated_at = now_rfc3339();
        Ok(true)
    }

    async fn make_primary(
        &self,
        user_id: &str,
        computer_id: ComputerId,
    ) -> Result<PrimaryOutcome, ComputerStoreError> {
        let mut inner = self.lock();
        let Some(target) = inner.computers.get(&computer_id) else {
            return Ok(PrimaryOutcome::NotFound);
        };
        if target.user_id != user_id || target.status == ComputerStatus::Deleted {
            return Ok(PrimaryOutcome::NotFound);
        }
        if target.is_primary {
            return Ok(PrimaryOutcome::AlreadyPrimary);
        }
        let ids: Vec<ComputerId> = inner.computers.keys().copied().collect();
        for id in ids {
            if let Some(computer) = inner.computers.get_mut(&id)
                && computer.user_id == user_id
                && computer.is_primary
                && computer.status != ComputerStatus::Deleted
            {
                computer.is_primary = false;
                computer.updated_at = now_rfc3339();
            }
        }
        let target = inner
            .computers
            .get_mut(&computer_id)
            .expect("目标在上面的循环里仍然存在");
        target.is_primary = true;
        target.updated_at = now_rfc3339();
        Ok(PrimaryOutcome::Claimed(Box::new(target.clone())))
    }

    async fn count_always_on(&self, user_id: &str) -> Result<usize, ComputerStoreError> {
        let inner = self.lock();
        Ok(inner
            .computers
            .values()
            .filter(|computer| {
                computer.user_id == user_id
                    && computer.is_always_on
                    && computer.status != ComputerStatus::Deleted
            })
            .count())
    }

    async fn set_always_on(
        &self,
        user_id: &str,
        computer_id: ComputerId,
        enabled: bool,
    ) -> Result<ComputerRecord, ComputerStoreError> {
        let mut inner = self.lock();
        let computer = inner
            .computers
            .get_mut(&computer_id)
            .filter(|computer| {
                computer.user_id == user_id && computer.status != ComputerStatus::Deleted
            })
            .ok_or(ComputerStoreError::NotFound(computer_id))?;
        computer.is_always_on = enabled;
        computer.updated_at = now_rfc3339();
        Ok(computer.clone())
    }

    async fn bound_workspaces(
        &self,
        computer_id: ComputerId,
    ) -> Result<Vec<BoundWorkspace>, ComputerStoreError> {
        let inner = self.lock();
        Ok(inner
            .bindings
            .get(&computer_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn get_ssh_key(&self, user_id: &str) -> Result<Option<StoredSshKey>, ComputerStoreError> {
        let inner = self.lock();
        Ok(inner.ssh_keys.get(user_id).cloned())
    }

    async fn put_ssh_key(
        &self,
        user_id: &str,
        ciphertext: &[u8],
        fingerprint: &str,
        public_key: &str,
    ) -> Result<SshClientKey, ComputerStoreError> {
        let mut inner = self.lock();
        let created_at = inner
            .ssh_keys
            .get(user_id)
            .map_or_else(now_rfc3339, |key| key.view.created_at.clone());
        let view = SshClientKey {
            user_id: user_id.to_owned(),
            fingerprint: fingerprint.to_owned(),
            public_key: public_key.to_owned(),
            created_at,
        };
        inner.ssh_keys.insert(
            user_id.to_owned(),
            StoredSshKey::new(view.clone(), ciphertext.to_vec()),
        );
        Ok(view)
    }

    async fn create_pairing(&self, new: NewSshPairing) -> Result<SshPairing, ComputerStoreError> {
        let mut inner = self.lock();
        let now = now_rfc3339();
        let pairing = SshPairing {
            token: new.token.clone(),
            user_id: new.user_id,
            status: SshPairingStatus::Pending,
            host_fingerprint: None,
            payload: new.payload,
            expires_at: new.expires_at,
            created_at: now.clone(),
            updated_at: now,
        };
        inner.pairings.insert(new.token, pairing.clone());
        Ok(pairing)
    }

    async fn get_pairing(
        &self,
        user_id: &str,
        token: &str,
    ) -> Result<Option<SshPairing>, ComputerStoreError> {
        let inner = self.lock();
        Ok(inner
            .pairings
            .get(token)
            .filter(|pairing| pairing.user_id == user_id)
            .cloned())
    }

    async fn update_pairing(
        &self,
        user_id: &str,
        token: &str,
        status: SshPairingStatus,
        host_fingerprint: Option<&str>,
    ) -> Result<Option<SshPairing>, ComputerStoreError> {
        let mut inner = self.lock();
        let Some(pairing) = inner
            .pairings
            .get_mut(token)
            .filter(|pairing| pairing.user_id == user_id)
        else {
            return Ok(None);
        };
        pairing.status = status;
        if let Some(fingerprint) = host_fingerprint {
            pairing.host_fingerprint = Some(fingerprint.to_owned());
        }
        pairing.updated_at = now_rfc3339();
        Ok(Some(pairing.clone()))
    }
}

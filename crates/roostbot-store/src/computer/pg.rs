//! 电脑存储的 Postgres 实现：把 `roostbot-db` 的行映射成领域类型。
//!
//! 唯一约束触发的 23505 在这里翻译成领域错误，API 层只据错误类型选状态码。

use async_trait::async_trait;
use roostbot_core::{ComputerId, WorkspaceId};
use roostbot_db::{
    ComputerRepo, ComputerRow, NewComputerRow, PrimaryOutcome as RepoOutcome, SshPairingRow,
};
use sqlx::PgPool;

use super::{
    BoundWorkspace, ComputerKind, ComputerRecord, ComputerStatus, ComputerStore,
    ComputerStoreError, NewComputer, NewSshPairing, PrimaryOutcome, ResourceTier, SshClientKey,
    SshPairing, SshPairingStatus, StoredSshKey,
};

#[derive(Debug, Clone)]
pub struct PgComputerStore {
    pool: PgPool,
}

impl PgComputerStore {
    #[must_use]
    pub const fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db_error(err: &sqlx::Error) -> ComputerStoreError {
    if let sqlx::Error::Database(database) = &err
        && database.code().as_deref() == Some("23505")
    {
        let constraint = database.constraint().unwrap_or_default();
        if constraint == "computers_one_primary_per_user" {
            return ComputerStoreError::PrimaryConflict;
        }
        return ComputerStoreError::Conflict(err.to_string());
    }
    ComputerStoreError::Unavailable(err.to_string())
}

fn parse_status(raw: &str) -> Result<ComputerStatus, ComputerStoreError> {
    ComputerStatus::parse(raw)
        .ok_or_else(|| ComputerStoreError::Unavailable(format!("未知的 machine status: {raw}")))
}

fn parse_kind(raw: &str) -> Result<ComputerKind, ComputerStoreError> {
    ComputerKind::parse(raw)
        .ok_or_else(|| ComputerStoreError::Unavailable(format!("未知的 machine kind: {raw}")))
}

fn parse_tier(raw: &str) -> Result<ResourceTier, ComputerStoreError> {
    ResourceTier::parse(raw)
        .ok_or_else(|| ComputerStoreError::Unavailable(format!("未知的 resource_tier: {raw}")))
}

fn record_from_row(row: ComputerRow) -> Result<ComputerRecord, ComputerStoreError> {
    Ok(ComputerRecord {
        id: ComputerId::from_uuid(row.computer_id),
        user_id: row.user_id,
        kind: parse_kind(&row.kind)?,
        provider_ref: row.provider_ref,
        name: row.name,
        description: row.description,
        is_primary: row.is_primary,
        status: parse_status(&row.status)?,
        resource_tier: parse_tier(&row.resource_tier)?,
        is_always_on: row.is_always_on,
        os_platform: row.os_platform,
        os_image: row.os_image,
        region: row.region,
        root_dir: row.root_dir,
        provider_config: row.provider_config,
        last_error: row.last_error,
        last_activity_at: row.last_activity_at,
        stopped_at: row.stopped_at,
        created_at: row.created_at,
        updated_at: row.updated_at,
    })
}

fn row_from_record(record: &ComputerRecord) -> ComputerRow {
    ComputerRow {
        computer_id: record.id.as_uuid(),
        user_id: record.user_id.clone(),
        kind: record.kind.as_str().to_owned(),
        provider_ref: record.provider_ref.clone(),
        name: record.name.clone(),
        description: record.description.clone(),
        is_primary: record.is_primary,
        status: record.status.as_str().to_owned(),
        resource_tier: record.resource_tier.as_str().to_owned(),
        is_always_on: record.is_always_on,
        os_platform: record.os_platform.clone(),
        os_image: record.os_image.clone(),
        region: record.region.clone(),
        root_dir: record.root_dir.clone(),
        provider_config: record.provider_config.clone(),
        last_error: record.last_error.clone(),
        last_activity_at: record.last_activity_at.clone(),
        stopped_at: record.stopped_at.clone(),
        created_at: record.created_at.clone(),
        updated_at: record.updated_at.clone(),
    }
}

fn pairing_from_row(row: SshPairingRow) -> SshPairing {
    SshPairing {
        token: row.token,
        user_id: row.user_id,
        status: SshPairingStatus::parse(&row.status).unwrap_or(SshPairingStatus::Expired),
        host_fingerprint: row.host_fingerprint,
        payload: row.payload,
        expires_at: row.expires_at,
        created_at: row.created_at,
        updated_at: row.updated_at,
    }
}

#[async_trait]
impl ComputerStore for PgComputerStore {
    async fn create(&self, new: NewComputer) -> Result<ComputerRecord, ComputerStoreError> {
        // 名字唯一没有数据库索引（契约 §7 只列了 5 个索引），先查后插；
        // 并发下仍可能重复，接口层把它当 409 处理。
        let taken: bool = sqlx::query_scalar(
            "select exists (select 1 from computers \
             where user_id = $1 and name = $2 and status <> 'deleted')",
        )
        .bind(&new.user_id)
        .bind(&new.name)
        .fetch_one(&self.pool)
        .await
        .map_err(|error| db_error(&error))?;
        if taken {
            return Err(ComputerStoreError::NameTaken(new.name));
        }

        let row = NewComputerRow {
            computer_id: new.id,
            user_id: &new.user_id,
            kind: new.kind.as_str(),
            provider_ref: None,
            name: &new.name,
            description: new.description.as_deref(),
            resource_tier: new.resource_tier.as_str(),
            is_always_on: new.is_always_on,
            os_platform: new.os_platform.as_deref(),
            os_image: new.os_image.as_deref(),
            region: new.region.as_deref(),
            root_dir: &new.root_dir,
            provider_config: &new.provider_config,
        };
        let row = ComputerRepo::create(&self.pool, &row)
            .await
            .map_err(|error| db_error(&error))?;
        record_from_row(row)
    }

    async fn list(&self, user_id: &str) -> Result<Vec<ComputerRecord>, ComputerStoreError> {
        let rows = ComputerRepo::list_by_user(&self.pool, user_id)
            .await
            .map_err(|error| db_error(&error))?;
        rows.into_iter().map(record_from_row).collect()
    }

    async fn get(
        &self,
        user_id: &str,
        computer_id: ComputerId,
    ) -> Result<Option<ComputerRecord>, ComputerStoreError> {
        let row = ComputerRepo::get(&self.pool, user_id, computer_id)
            .await
            .map_err(|error| db_error(&error))?;
        row.map(record_from_row).transpose()
    }

    async fn update(&self, record: &ComputerRecord) -> Result<ComputerRecord, ComputerStoreError> {
        let row = row_from_record(record);
        let updated = ComputerRepo::update(&self.pool, &row)
            .await
            .map_err(|error| db_error(&error))?
            .ok_or(ComputerStoreError::NotFound(record.id))?;
        record_from_row(updated)
    }

    async fn soft_delete(
        &self,
        user_id: &str,
        computer_id: ComputerId,
    ) -> Result<bool, ComputerStoreError> {
        ComputerRepo::soft_delete(&self.pool, user_id, computer_id)
            .await
            .map_err(|error| db_error(&error))
    }

    async fn soft_delete_with_close_intent(
        &self,
        user_id: &str,
        computer_id: ComputerId,
        run: &roostbot_db::NewSandboxRun,
    ) -> Result<bool, ComputerStoreError> {
        ComputerRepo::soft_delete_with_close_intent(&self.pool, user_id, computer_id, run)
            .await
            .map_err(|error| db_error(&error))
    }

    async fn make_primary(
        &self,
        user_id: &str,
        computer_id: ComputerId,
    ) -> Result<PrimaryOutcome, ComputerStoreError> {
        match ComputerRepo::make_primary(&self.pool, user_id, computer_id)
            .await
            .map_err(|error| db_error(&error))?
        {
            RepoOutcome::Claimed(row) => {
                Ok(PrimaryOutcome::Claimed(Box::new(record_from_row(*row)?)))
            }
            RepoOutcome::AlreadyPrimary => Ok(PrimaryOutcome::AlreadyPrimary),
            RepoOutcome::NotFound => Ok(PrimaryOutcome::NotFound),
        }
    }

    async fn count_always_on(&self, user_id: &str) -> Result<usize, ComputerStoreError> {
        let count = ComputerRepo::count_always_on(&self.pool, user_id)
            .await
            .map_err(|error| db_error(&error))?;
        usize::try_from(count).map_err(|_| ComputerStoreError::Unavailable("计数溢出".to_owned()))
    }

    async fn set_always_on(
        &self,
        user_id: &str,
        computer_id: ComputerId,
        enabled: bool,
    ) -> Result<ComputerRecord, ComputerStoreError> {
        let row = ComputerRepo::set_always_on(&self.pool, user_id, computer_id, enabled)
            .await
            .map_err(|error| db_error(&error))?
            .ok_or(ComputerStoreError::NotFound(computer_id))?;
        record_from_row(row)
    }

    async fn bound_workspaces(
        &self,
        computer_id: ComputerId,
    ) -> Result<Vec<BoundWorkspace>, ComputerStoreError> {
        let rows = ComputerRepo::bound_workspaces(&self.pool, computer_id)
            .await
            .map_err(|error| db_error(&error))?;
        Ok(rows
            .into_iter()
            .map(|(id, dir_name)| BoundWorkspace {
                id: WorkspaceId::from_uuid(id),
                dir_name,
            })
            .collect())
    }

    async fn get_ssh_key(&self, user_id: &str) -> Result<Option<StoredSshKey>, ComputerStoreError> {
        let row = ComputerRepo::get_ssh_key(&self.pool, user_id)
            .await
            .map_err(|error| db_error(&error))?;
        Ok(row.map(|row| {
            StoredSshKey::new(
                SshClientKey {
                    user_id: row.user_id,
                    fingerprint: row.fingerprint,
                    public_key: row.public_key,
                    created_at: row.created_at,
                },
                row.ciphertext,
            )
        }))
    }

    async fn put_ssh_key(
        &self,
        user_id: &str,
        ciphertext: &[u8],
        fingerprint: &str,
        public_key: &str,
    ) -> Result<SshClientKey, ComputerStoreError> {
        let row =
            ComputerRepo::put_ssh_key(&self.pool, user_id, ciphertext, fingerprint, public_key)
                .await
                .map_err(|error| db_error(&error))?;
        Ok(SshClientKey {
            user_id: row.user_id,
            fingerprint: row.fingerprint,
            public_key: row.public_key,
            created_at: row.created_at,
        })
    }

    async fn create_pairing(&self, new: NewSshPairing) -> Result<SshPairing, ComputerStoreError> {
        let row = ComputerRepo::create_pairing(
            &self.pool,
            &new.token,
            &new.user_id,
            &new.payload,
            &new.expires_at,
        )
        .await
        .map_err(|error| db_error(&error))?;
        Ok(pairing_from_row(row))
    }

    async fn get_pairing(
        &self,
        user_id: &str,
        token: &str,
    ) -> Result<Option<SshPairing>, ComputerStoreError> {
        let row = ComputerRepo::get_pairing(&self.pool, user_id, token)
            .await
            .map_err(|error| db_error(&error))?;
        Ok(row.map(pairing_from_row))
    }

    async fn update_pairing(
        &self,
        user_id: &str,
        token: &str,
        status: SshPairingStatus,
        host_fingerprint: Option<&str>,
    ) -> Result<Option<SshPairing>, ComputerStoreError> {
        let row = ComputerRepo::update_pairing(
            &self.pool,
            user_id,
            token,
            status.as_str(),
            host_fingerprint,
        )
        .await
        .map_err(|error| db_error(&error))?;
        Ok(row.map(pairing_from_row))
    }
}

//! 电脑（Computer）存储接口与内存 / Postgres 两套实现。
//!
//! 契约见 `docs/contracts/computers.md`，关系见 ADR 0014：
//! `users → computers → workspaces → threads`。
//!
//! 三条边界：
//! 1. **归属过滤在存储层**：`get` / `list` / `update` 都带 `user_id`，
//!    不存在与不是本人返回同一个结果（API 统一 404，不泄露存在性）；
//! 2. **内部列不外流**：[`ComputerRecord`] 故意**不实现 `Serialize`**，
//!    `provider_ref` / `provider_config` 只供控制面使用，响应视图在 API 层单独构造；
//! 3. **不变量在数据库里**：两个部分唯一索引 + 主机器 CAS 见迁移 `0016_computers.sql`。
//!
//! v1 的已知限制：`workspaces.computer_id` 的写入路径属于批次 1 的 `move` 语义，
//! 本批只读它（删除前的 409、files-backup 的目录清单）。内存实现没有 `workspaces`
//! 表，因此测试/开发用 [`MemoryComputerStore::bind_workspace`] 显式登记绑定。

pub mod memory;
pub mod pg;

pub use memory::MemoryComputerStore;
pub use pg::PgComputerStore;

use std::fmt;

use async_trait::async_trait;
use roostbot_core::{ComputerId, WorkspaceId};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

/// 机器的后端类型。与迁移里的 `kind` check 一一对应。
///
/// `Local` 不在产品层：自托管/开发用 `workspaces.computer_id = null` 表达（契约 §5.1）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComputerKind {
    Docker,
    Daytona,
    E2b,
    Ssh,
}

impl ComputerKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Docker => "docker",
            Self::Daytona => "daytona",
            Self::E2b => "e2b",
            Self::Ssh => "ssh",
        }
    }

    /// 严格解析：只接受迁移 check 里的四个值。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "docker" => Some(Self::Docker),
            "daytona" => Some(Self::Daytona),
            "e2b" => Some(Self::E2b),
            "ssh" => Some(Self::Ssh),
            _ => None,
        }
    }
}

impl fmt::Display for ComputerKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 状态机（契约 §2.1）。`Deleted` 是终态（tombstone）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ComputerStatus {
    Creating,
    Starting,
    Running,
    Stopping,
    Stopped,
    Error,
    Deleted,
}

impl ComputerStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Creating => "creating",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
            Self::Error => "error",
            Self::Deleted => "deleted",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "creating" => Some(Self::Creating),
            "starting" => Some(Self::Starting),
            "running" => Some(Self::Running),
            "stopping" => Some(Self::Stopping),
            "stopped" => Some(Self::Stopped),
            "error" => Some(Self::Error),
            "deleted" => Some(Self::Deleted),
            _ => None,
        }
    }

    /// 可启动集合 = `stopped` ∪ `creating`（契约 §2.1）。
    #[must_use]
    pub const fn can_start(self) -> bool {
        matches!(self, Self::Stopped | Self::Creating)
    }
}

impl fmt::Display for ComputerStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 资源档位。哪些 kind 支持哪些档位见 API 层的 `tiers_for`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResourceTier {
    Standard,
    Performance,
    Max,
    Xlarge,
}

impl ResourceTier {
    /// 全部档位（契约 §2.3 的顺序）。
    pub const ALL: [Self; 4] = [Self::Standard, Self::Performance, Self::Max, Self::Xlarge];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Performance => "performance",
            Self::Max => "max",
            Self::Xlarge => "xlarge",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "standard" => Some(Self::Standard),
            "performance" => Some(Self::Performance),
            "max" => Some(Self::Max),
            "xlarge" => Some(Self::Xlarge),
            _ => None,
        }
    }
}

impl fmt::Display for ResourceTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 库里的一台机器。**不派生 `Serialize`**：这是内部形状，响应视图由 API 层构造。
#[derive(Debug, Clone, PartialEq)]
pub struct ComputerRecord {
    pub id: ComputerId,
    pub user_id: String,
    pub kind: ComputerKind,
    /// 供应商沙箱 id。内部列，**永不出现在响应里**。
    pub provider_ref: Option<String>,
    pub name: String,
    pub description: Option<String>,
    pub is_primary: bool,
    pub status: ComputerStatus,
    pub resource_tier: ResourceTier,
    pub is_always_on: bool,
    pub os_platform: Option<String>,
    pub os_image: Option<String>,
    pub region: Option<String>,
    pub root_dir: String,
    /// 含凭据引用的内部配置（ssh 连接信息、`history`…）。**永不出现在响应里**。
    pub provider_config: Value,
    /// 最近一次失败的原因（只用于诊断与 reconnect/reinstall）。
    pub last_error: Option<String>,
    pub last_activity_at: Option<String>,
    pub stopped_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

/// 建行用的草稿。`is_primary` 由存储决定（该用户还没有主机器时自动成为主机器）。
#[derive(Debug, Clone, PartialEq)]
pub struct NewComputer {
    pub id: ComputerId,
    pub user_id: String,
    pub kind: ComputerKind,
    pub name: String,
    pub description: Option<String>,
    pub resource_tier: ResourceTier,
    pub is_always_on: bool,
    pub os_platform: Option<String>,
    pub os_image: Option<String>,
    pub region: Option<String>,
    pub root_dir: String,
    pub provider_config: Value,
}

/// 绑定在这台机器上的工作区。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundWorkspace {
    pub id: WorkspaceId,
    /// 机器内目录名（`<root_dir>/<dir_name>`）。老行为 `null` 时备份只能跳过。
    pub dir_name: Option<String>,
}

/// 用户的 SSH 客户端公钥（对外视图）：**没有私钥，也没有密文**。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SshClientKey {
    pub user_id: String,
    pub fingerprint: String,
    pub public_key: String,
    pub created_at: String,
}

/// 库里的一把客户端密钥。
///
/// `ciphertext` 手写 `Debug` 脱敏，且本类型**不实现 `Serialize`**：
/// 存储层之外拿不到它，任何响应都不可能带出私钥。
#[derive(Clone, PartialEq, Eq)]
pub struct StoredSshKey {
    pub view: SshClientKey,
    ciphertext: Vec<u8>,
}

impl StoredSshKey {
    #[must_use]
    pub fn new(view: SshClientKey, ciphertext: Vec<u8>) -> Self {
        Self { view, ciphertext }
    }

    /// 只给"未来真正拨 SSH"的代码用；当前 API 没有调用点。
    #[must_use]
    pub fn ciphertext(&self) -> &[u8] {
        &self.ciphertext
    }
}

impl fmt::Debug for StoredSshKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredSshKey")
            .field("view", &self.view)
            .field(
                "ciphertext",
                &format_args!("<redacted {} bytes>", self.ciphertext.len()),
            )
            .finish()
    }
}

/// 配对状态。`connected` 后不再变化（v1 没有断开语义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SshPairingStatus {
    Pending,
    Connected,
    Expired,
}

impl SshPairingStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Connected => "connected",
            Self::Expired => "expired",
        }
    }

    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "pending" => Some(Self::Pending),
            "connected" => Some(Self::Connected),
            "expired" => Some(Self::Expired),
            _ => None,
        }
    }
}

impl fmt::Display for SshPairingStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 新建一次配对。`token` 由 API 生成（一次性，带过期时间）。
#[derive(Debug, Clone, PartialEq)]
pub struct NewSshPairing {
    pub token: String,
    pub user_id: String,
    pub payload: Value,
    pub expires_at: String,
}

/// 一次配对。
#[derive(Debug, Clone, PartialEq)]
pub struct SshPairing {
    pub token: String,
    pub user_id: String,
    pub status: SshPairingStatus,
    pub host_fingerprint: Option<String>,
    pub payload: Value,
    pub expires_at: String,
    pub created_at: String,
    pub updated_at: String,
}

/// `make_primary` 的结果：CAS 赢 / 输 / 不存在（404）。
#[derive(Debug, Clone, PartialEq)]
pub enum PrimaryOutcome {
    /// 认领成功。装箱：`ComputerRecord` 很大，避免整个 enum 撑到 368 字节。
    Claimed(Box<ComputerRecord>),
    AlreadyPrimary,
    NotFound,
}

#[derive(Debug, Error)]
pub enum ComputerStoreError {
    #[error("机器不存在: {0}")]
    NotFound(ComputerId),
    #[error("机器名已存在: {0}")]
    NameTaken(String),
    #[error("供应商沙箱已绑定其它机器: {kind}/{provider_ref}")]
    ProviderRefTaken {
        kind: &'static str,
        provider_ref: String,
    },
    #[error("主机器名额冲突")]
    PrimaryConflict,
    #[error("并发冲突: {0}")]
    Conflict(String),
    #[error("存储不可用: {0}")]
    Unavailable(String),
}

/// 电脑存储接口。实现可以是 Postgres（生产）或内存（契约测试 / 无数据库开发）。
#[async_trait]
pub trait ComputerStore: Send + Sync + fmt::Debug {
    /// 建行。名字在用户内唯一；`is_primary` 由实现决定。
    async fn create(&self, new: NewComputer) -> Result<ComputerRecord, ComputerStoreError>;

    /// 该用户的全部机器（tombstone 不返回），`updated_at` 倒序。
    async fn list(&self, user_id: &str) -> Result<Vec<ComputerRecord>, ComputerStoreError>;

    /// 取一台：不存在与不属于该用户都是 `None`。
    async fn get(
        &self,
        user_id: &str,
        computer_id: ComputerId,
    ) -> Result<Option<ComputerRecord>, ComputerStoreError>;

    /// 整行更新可变列（状态机、provider_ref、配置、时间戳）。
    async fn update(&self, record: &ComputerRecord) -> Result<ComputerRecord, ComputerStoreError>;

    /// 软删：`status=deleted` 并让出主机器名额。`false` = 不存在 / 非本人 / 已删。
    async fn soft_delete(
        &self,
        user_id: &str,
        computer_id: ComputerId,
    ) -> Result<bool, ComputerStoreError>;

    /// #231：软删与关闭意图原子提交（见 `ComputerRepo::soft_delete_with_close_intent`）。
    ///
    /// 没有数据库的存储实现（内存单测）只软删；关闭意图在 Pg 实现里与软删同事务。
    async fn soft_delete_with_close_intent(
        &self,
        user_id: &str,
        computer_id: ComputerId,
        run: &roostbot_db::NewSandboxRun,
    ) -> Result<bool, ComputerStoreError> {
        let _ = run;
        self.soft_delete(user_id, computer_id).await
    }

    /// CAS 切换主机器（事务内清旧主 + 认领，输家见 [`PrimaryOutcome`]）。
    async fn make_primary(
        &self,
        user_id: &str,
        computer_id: ComputerId,
    ) -> Result<PrimaryOutcome, ComputerStoreError>;

    /// always-on 配额：只数活着的机器。
    async fn count_always_on(&self, user_id: &str) -> Result<usize, ComputerStoreError>;

    async fn set_always_on(
        &self,
        user_id: &str,
        computer_id: ComputerId,
        enabled: bool,
    ) -> Result<ComputerRecord, ComputerStoreError>;

    /// 绑定在这台机器上的工作区（删除前 409 与 files-backup 共用）。
    async fn bound_workspaces(
        &self,
        computer_id: ComputerId,
    ) -> Result<Vec<BoundWorkspace>, ComputerStoreError>;

    /// 用户的 SSH 客户端密钥；没有就是 `None`（API 首次生成）。
    async fn get_ssh_key(&self, user_id: &str) -> Result<Option<StoredSshKey>, ComputerStoreError>;

    /// 写入（覆写）用户的 SSH 客户端密钥。同一用户只有一把。
    async fn put_ssh_key(
        &self,
        user_id: &str,
        ciphertext: &[u8],
        fingerprint: &str,
        public_key: &str,
    ) -> Result<SshClientKey, ComputerStoreError>;

    async fn create_pairing(&self, new: NewSshPairing) -> Result<SshPairing, ComputerStoreError>;

    async fn get_pairing(
        &self,
        user_id: &str,
        token: &str,
    ) -> Result<Option<SshPairing>, ComputerStoreError>;

    async fn update_pairing(
        &self,
        user_id: &str,
        token: &str,
        status: SshPairingStatus,
        host_fingerprint: Option<&str>,
    ) -> Result<Option<SshPairing>, ComputerStoreError>;
}

/// 统一 RFC 3339（UTC，毫秒），与 Postgres 实现的 `to_char` 形状一致。
pub(crate) fn now_rfc3339() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_and_tiers_round_trip_through_db_strings() {
        for kind in [
            ComputerKind::Docker,
            ComputerKind::Daytona,
            ComputerKind::E2b,
            ComputerKind::Ssh,
        ] {
            assert_eq!(ComputerKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(ComputerKind::parse("local"), None, "local 不在产品层");
        for tier in ResourceTier::ALL {
            assert_eq!(ResourceTier::parse(tier.as_str()), Some(tier));
        }
        assert_eq!(ResourceTier::parse("huge"), None);
    }

    #[test]
    fn only_stopped_and_creating_can_start() {
        assert!(ComputerStatus::Stopped.can_start());
        assert!(
            ComputerStatus::Creating.can_start(),
            "creating 卡死必须能被 start 拉起"
        );
        for status in [
            ComputerStatus::Starting,
            ComputerStatus::Running,
            ComputerStatus::Stopping,
            ComputerStatus::Error,
            ComputerStatus::Deleted,
        ] {
            assert!(!status.can_start(), "{status} 不该被 start 接受");
        }
    }
}

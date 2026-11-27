//! Workspace —— 工作区：文件与配额的边界。
//!
//! 只放**跨进程可见的形状**（前端按此渲染），不含存储细节：
//! - `root_path` 由服务端决定（`<data_dir>/workspaces/<id>`），客户端只读；
//! - `access` 是内部 `SandboxPolicy` 的简化（见 `docs/design/layering.md`），
//!   决定文件接口能不能写；
//! - `status` 目前只有目录这一种"运行时"：没有沙箱时恒为 `ready`，
//!   `starting/stopped/error` 留给后续接容器的批次（ADR 0011）。
//!
//! 新增字段是兼容变更；改已有字段名/含义是破坏性变更。

use roostbot_core::{ComputerId, WorkspaceId};
use serde::{Deserialize, Serialize};

/// 工作区访问级别，映射到 `roostbot_policy::SandboxPolicy`：
///
/// | access | SandboxPolicy |
/// |---|---|
/// | `read_only` | `ReadOnly { network_access: false }` |
/// | `workspace_write` | `WorkspaceWrite { writable_roots: [root_path] }` |
/// | `full` | `DangerFullAccess` |
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceAccess {
    ReadOnly,
    #[default]
    WorkspaceWrite,
    Full,
}

impl WorkspaceAccess {
    /// 数据库 `workspaces.access` 列的取值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::WorkspaceWrite => "workspace_write",
            Self::Full => "full",
        }
    }
}

impl std::str::FromStr for WorkspaceAccess {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "read_only" => Ok(Self::ReadOnly),
            "workspace_write" => Ok(Self::WorkspaceWrite),
            "full" => Ok(Self::Full),
            other => Err(format!("未知的 access: {other}")),
        }
    }
}

/// 工作区状态。
///
/// 目前创建即可用，所以恒为 `ready`；`starting/stopped/error` 是给
/// 后续"沙箱容器"批次预留的取值，数据库 `check` 也已允许。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceStatus {
    Starting,
    #[default]
    Ready,
    Stopped,
    Error,
}

impl WorkspaceStatus {
    /// 数据库 `workspaces.status` 列的取值。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Ready => "ready",
            Self::Stopped => "stopped",
            Self::Error => "error",
        }
    }
}

impl std::str::FromStr for WorkspaceStatus {
    type Err = String;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "starting" => Ok(Self::Starting),
            "ready" => Ok(Self::Ready),
            "stopped" => Ok(Self::Stopped),
            "error" => Ok(Self::Error),
            other => Err(format!("未知的 status: {other}")),
        }
    }
}

/// 配额。v1 是**固定值**：接计费前不做真实统计（见 `docs/batches/README.md`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceQuota {
    /// 每用户可用空间（5 GiB）。
    pub storage_bytes: u64,
    /// 已用字节。v1 恒为 0（不统计）。
    pub used_bytes: u64,
}

impl Default for WorkspaceQuota {
    fn default() -> Self {
        Self {
            storage_bytes: FIXED_STORAGE_BYTES,
            used_bytes: 0,
        }
    }
}

/// 5 GiB。
pub const FIXED_STORAGE_BYTES: u64 = 5 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: WorkspaceId,
    /// 归属：`workspaces.user_id`。契约里叫 `owner_id`。
    pub owner_id: String,
    pub name: String,
    pub description: Option<String>,
    pub access: WorkspaceAccess,
    pub status: WorkspaceStatus,
    /// 工作区跑在哪台电脑上（`workspaces.computer_id`）。
    ///
    /// `None` = 没有执行面的部署（本地 / 测试）或尚未绑定的旧行。**有执行面的
    /// 部署创建时必定绑定**（见 `docs/design/workspace-binding.md`）。
    #[serde(default)]
    pub computer_id: Option<ComputerId>,
    /// 电脑内的目录名；实际路径 = `<computer.root_dir>/<dir_name>`
    /// （控制面本地 = `<data_dir>/workspaces/<dir_name>`）。
    ///
    /// 旧行等于工作区 id（`0016_computers.sql` 的回填规则），所以"改名即搬目录"
    /// 不会意外触发。空串 = 未知（调用方按 id 处理）。
    #[serde(default)]
    pub dir_name: String,
    /// `root_path` 下的所有文件都由文件接口按 `access` 访问。
    pub root_path: String,
    /// RFC 3339（UTC，毫秒精度）。
    pub created_at: String,
    /// RFC 3339（UTC，毫秒精度）。
    pub updated_at: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_serde_matches_db_check_values() {
        for (raw, access) in [
            ("read_only", WorkspaceAccess::ReadOnly),
            ("workspace_write", WorkspaceAccess::WorkspaceWrite),
            ("full", WorkspaceAccess::Full),
        ] {
            assert_eq!(access.as_str(), raw);
            assert_eq!(raw.parse::<WorkspaceAccess>().unwrap(), access);
            assert_eq!(serde_json::to_value(access).unwrap(), raw);
        }
        assert!("admin".parse::<WorkspaceAccess>().is_err());
    }

    #[test]
    fn status_serde_matches_db_check_values() {
        for (raw, status) in [
            ("starting", WorkspaceStatus::Starting),
            ("ready", WorkspaceStatus::Ready),
            ("stopped", WorkspaceStatus::Stopped),
            ("error", WorkspaceStatus::Error),
        ] {
            assert_eq!(status.as_str(), raw);
            assert_eq!(raw.parse::<WorkspaceStatus>().unwrap(), status);
            assert_eq!(serde_json::to_value(status).unwrap(), raw);
        }
        assert!("idle".parse::<WorkspaceStatus>().is_err());
    }

    #[test]
    fn default_quota_is_five_gib() {
        let quota = WorkspaceQuota::default();
        assert_eq!(quota.storage_bytes, 5 * 1024 * 1024 * 1024);
        assert_eq!(quota.used_bytes, 0);
    }
}

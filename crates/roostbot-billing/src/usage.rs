//! 服务间用量上报的线上类型与稳定幂等键（issue #231）。
//!
//! Console 的 `POST /internal/v1/usage/{sandbox,charge,release}` 是账单的唯一入口：
//! 本模块只定义请求形状与幂等键口径，不建账本、不算钱。
//!
//! 幂等键是 Console 去重的唯一依据，必须**纯函数派生**：同一笔用量重试时重算
//! 得到同一个键；不同来源（沙箱区间 / 回合 / 子代理）互不冲突。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 沙箱用量上报路径。
pub const SANDBOX_USAGE_PATH: &str = "/internal/v1/usage/sandbox";
/// 子 agent / task 的独立 charge 路径。
pub const CHARGE_PATH: &str = "/internal/v1/usage/charge";
/// 回合 release 路径。
pub const USAGE_RELEASE_PATH: &str = "/internal/v1/usage/release";
/// 幂等键头。body 里也有同一份键（Console 任取其一都能去重）。
pub const IDEMPOTENCY_KEY_HEADER: &str = "Idempotency-Key";

/// 沙箱资源。单位：cpu 核、内存 GB、磁盘 GB。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SandboxResources {
    /// CPU 核数。
    pub cpu: f64,
    /// 内存 GB。
    pub memory_gb: f64,
    /// 磁盘 GB。
    pub disk_gb: u32,
}

/// `POST /internal/v1/usage/sandbox` 的请求体。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SandboxUsageRequest {
    /// 账单幂等键（见 [`sandbox_usage_key`]）。
    pub idempotency_key: String,
    /// 用户 ID。
    pub user_id: String,
    /// 供应商名（docker / daytona / ...）。
    pub provider: String,
    /// 供应商侧沙箱 ID。
    pub sandbox_id: String,
    /// 资源规格。
    pub resources: SandboxResources,
    /// 沙箱存续秒数（负值按 0）。
    pub seconds: f64,
    /// 机器档位（可选）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<String>,
    /// 起跑时刻（RFC3339）。
    pub started_at: String,
    /// 关闭时刻（RFC3339）。
    pub ended_at: String,
}

/// 子 agent / task 的独立 charge。
///
/// **不并进父 release**：子 run 有自己的 `run_id`，用 [`subagent_charge_key`] 单独
/// 计费，父 release 不再携带这批用量，避免重复扣。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChargeRequest {
    /// 账单幂等键（见 [`subagent_charge_key`]）。
    pub idempotency_key: String,
    /// 用户 ID。
    pub user_id: String,
    /// 子 run ID。
    pub run_id: String,
    /// 父 run ID（可选，仅审计）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_run_id: Option<String>,
    /// `roostbot_core::Usage` 的 JSON。
    pub usage: Value,
}

/// 回合 release 请求（服务间 usage 口径，**不是**租约 release）。
///
/// 失败时整份 JSON 落 `run_settlements.payload`，worker 用同一个幂等键重试。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunReleaseRequest {
    /// 账单幂等键（见 [`run_release_key`]）。
    pub idempotency_key: String,
    /// 用户 ID。
    pub user_id: String,
    /// 回合所属 run ID。
    pub run_id: String,
    /// `roostbot_core::Usage` 的 JSON。
    pub usage: Value,
}

/// Console 对 charge / release 的回执。沙箱上报不关心正文。
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
pub struct UsageReceipt {
    /// Console 实际扣掉的额度；`None` = 上游没回这个字段。
    pub charged_credits: Option<f64>,
}

/// 一段沙箱运行区间的稳定幂等键：
/// `roostbot:<provider>:<sandbox_id>:<started_at_millis>`。
///
/// 与 issue #231 原文（`roostbot:<provider>:<sandbox_id>`）的差异、以及
/// Console 侧需要接受该后缀的部署前置条件，见 `contract/billing-sandbox-usage.md`。
///
/// 同一个 provider 沙箱会被复用（Daytona 唤醒同名沙箱 / Docker 固定容器名），
/// 单靠 `(provider, sandbox_id)` 无法区分"同一沙箱的第几段运行"。`started_at`
/// 是控制面每次起沙箱时写下的起跑时刻：同一区间重试上报不变，resume 后的新区间
/// 会得到新键。与 `sandbox_runs` 的主键 `(provider, sandbox_id, started_at)`
/// 一一对应，两处不要各自换口径。
#[must_use]
pub fn sandbox_usage_key(provider: &str, sandbox_id: &str, started_at_millis: i64) -> String {
    format!("roostbot:{provider}:{sandbox_id}:{started_at_millis}")
}

/// 回合 release 的稳定幂等键：`roostbot:run:<run_id>`。
#[must_use]
pub fn run_release_key(run_id: impl std::fmt::Display) -> String {
    format!("roostbot:run:{run_id}")
}

/// 子 agent / task charge 的稳定幂等键：`roostbot:subagent:<run_id>`。
///
/// 子 run 有独立 `run_id`，所以与父 release 的键天然不同；同时它只出现在
/// charge 路径，不会和父 release 合并成两次扣费。
#[must_use]
pub fn subagent_charge_key(run_id: impl std::fmt::Display) -> String {
    format!("roostbot:subagent:{run_id}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// issue #231：幂等键必须稳定、按来源命名空间隔离。
    #[test]
    fn idempotency_keys_are_stable_and_namespaced() {
        assert_eq!(
            sandbox_usage_key("daytona", "sb-123", 1_700_000_000_000),
            "roostbot:daytona:sb-123:1700000000000"
        );
        assert_eq!(
            run_release_key("0190a000-0000-7000-8000-000000000001"),
            "roostbot:run:0190a000-0000-7000-8000-000000000001"
        );
        assert_eq!(
            subagent_charge_key("0190a000-0000-7000-8000-000000000001"),
            "roostbot:subagent:0190a000-0000-7000-8000-000000000001"
        );
        assert_ne!(
            sandbox_usage_key("docker", "sb-1", 1_700_000_000_000),
            sandbox_usage_key("daytona", "sb-1", 1_700_000_000_000),
            "同一 id 在不同 provider 下不是同一个沙箱"
        );
        // resume：同一个 provider 沙箱的下一段运行必须是新键，否则会被上一段吞掉。
        assert_ne!(
            sandbox_usage_key("docker", "sb-1", 1_700_000_000_000),
            sandbox_usage_key("docker", "sb-1", 1_700_000_600_000)
        );
        // 同一区间重试：键是纯函数，重算必须一致。
        assert_eq!(
            sandbox_usage_key("docker", "sb-1", 1_700_000_000_000),
            "roostbot:docker:sb-1:1700000000000"
        );
    }

    #[test]
    fn sandbox_request_serializes_the_console_shape() {
        let request = SandboxUsageRequest {
            idempotency_key: sandbox_usage_key("docker", "sb-1", 1_700_000_000_000),
            user_id: "user-1".to_owned(),
            provider: "docker".to_owned(),
            sandbox_id: "sb-1".to_owned(),
            resources: SandboxResources {
                cpu: 2.0,
                memory_gb: 4.0,
                disk_gb: 10,
            },
            seconds: 60.0,
            tier: Some("standard".to_owned()),
            started_at: "2026-01-01T00:00:00.000Z".to_owned(),
            ended_at: "2026-01-01T00:01:00.000Z".to_owned(),
        };
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            serde_json::json!({
                "idempotency_key": "roostbot:docker:sb-1:1700000000000",
                "user_id": "user-1",
                "provider": "docker",
                "sandbox_id": "sb-1",
                "resources": {"cpu": 2.0, "memory_gb": 4.0, "disk_gb": 10},
                "seconds": 60.0,
                "tier": "standard",
                "started_at": "2026-01-01T00:00:00.000Z",
                "ended_at": "2026-01-01T00:01:00.000Z",
            })
        );
    }

    #[test]
    fn charge_omits_absent_parent() {
        let request = ChargeRequest {
            idempotency_key: subagent_charge_key("run-child"),
            user_id: "user-1".to_owned(),
            run_id: "run-child".to_owned(),
            parent_run_id: None,
            usage: serde_json::json!({"input_tokens": 10}),
        };
        assert_eq!(
            serde_json::to_value(&request).unwrap(),
            serde_json::json!({
                "idempotency_key": "roostbot:subagent:run-child",
                "user_id": "user-1",
                "run_id": "run-child",
                "usage": {"input_tokens": 10},
            })
        );
    }
}

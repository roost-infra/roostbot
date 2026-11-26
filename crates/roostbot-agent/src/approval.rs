//! 审批（骨架）。
//!
//! 参考 Codex `protocol/src/approvals.rs` 的形状：审批是**有 id 的请求-响应对**，
//! 可以并发多个，回答走普通输入通道，且有超时。
//!
//! 我们线上已经有 `approval_request` item（展示用）；这里补的是"回答怎么回来"。

use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ApprovalId(Uuid);

impl ApprovalId {
    #[must_use]
    pub fn now() -> Self {
        Self(Uuid::now_v7())
    }

    #[must_use]
    pub const fn as_uuid(&self) -> Uuid {
        self.0
    }
}

impl std::fmt::Display for ApprovalId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum ApprovalDecision {
    Approve,
    Deny {
        reason: String,
    },
    /// 本会话内同类动作不再询问。
    ApproveAlways,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalRequest {
    pub id: ApprovalId,
    /// 动作的机器可读标识（例如工具名、命令首词）。
    pub action: String,
    /// 为什么要问（给用户看的理由）。
    pub reason: String,
    /// 动作参数，供 UI 渲染。
    pub payload: serde_json::Value,
    /// 超时后自动按 Deny 处理（秒）。
    pub timeout_secs: u64,
}

#[derive(Debug, Error)]
pub enum ApprovalError {
    #[error("没有审批者在线: {0}")]
    NoApprover(String),
    #[error("审批超时: {0}")]
    Timeout(ApprovalId),
    #[error("审批通道不可用: {0}")]
    Unavailable(String),
}

/// 谁来收审批请求并给出决定。实现可以是"等前端 POST /answer"、"命令行提示"，或自动拒绝。
#[async_trait::async_trait]
pub trait ApprovalBroker: Send + Sync + std::fmt::Debug {
    async fn request(&self, request: ApprovalRequest) -> Result<ApprovalDecision, ApprovalError>;
}

/// 默认实现：一律拒绝。**没有审批者时宁可拒绝，也不要默默放行。**
#[derive(Debug, Default, Clone, Copy)]
pub struct DenyAllBroker;

#[async_trait::async_trait]
impl ApprovalBroker for DenyAllBroker {
    async fn request(&self, _request: ApprovalRequest) -> Result<ApprovalDecision, ApprovalError> {
        Ok(ApprovalDecision::Deny {
            reason: "未配置审批者，默认拒绝".to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request() -> ApprovalRequest {
        ApprovalRequest {
            id: ApprovalId::now(),
            action: "place_order".to_owned(),
            reason: "下单需要确认".to_owned(),
            payload: serde_json::json!({"symbol": "AAPL"}),
            timeout_secs: 300,
        }
    }

    #[tokio::test]
    async fn deny_all_is_the_safe_default() {
        let decision = DenyAllBroker.request(request()).await.unwrap();
        assert!(matches!(decision, ApprovalDecision::Deny { .. }));
    }

    #[test]
    fn decision_serializes_with_tag() {
        let json = serde_json::to_value(ApprovalDecision::Deny {
            reason: "no".to_owned(),
        })
        .unwrap();
        assert_eq!(json["decision"], "deny");
        assert_eq!(json["reason"], "no");

        let json = serde_json::to_value(ApprovalDecision::Approve).unwrap();
        assert_eq!(json["decision"], "approve");
    }

    #[test]
    fn ids_are_unique() {
        assert_ne!(ApprovalId::now(), ApprovalId::now());
    }
}

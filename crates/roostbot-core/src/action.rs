//! 审批的**动作分类**（`ActionKind`）。
//!
//! 为什么放在 core 而不是 protocol：domain 层（`roostbot-agent` 的
//! `ApprovalGate` / `Tool`）要在**提出调用时**就判定"这类动作要不要问人"，
//! 而 `protocol` 依赖 `agent` 是反向的。core 是唯一所有人都能依赖的层，
//! `roostbot-protocol::item` 再把它原样 re-export 给前端契约
//! （线上判别值是这里 `as_str` 的稳定字符串）。
//!
//! 值域与 `docs/design/permissions.md` §2 一一对应：
//!
//! | kind | 触发者 | 默认弹卡 |
//! |---|---|---|
//! | `tool_approval` | 工具层标记为危险的工具 | ✅ |
//! | `workspace_create` | `manage_workspaces` 建工作区 | ✅ |
//! | `workspace_delete` | `manage_workspaces` 删工作区 | ✅ |
//! | `thread_delete` | `manage_threads` 删会话 | ✅ |
//! | `delegate` | 交棒给别的分析师 | ✅ |
//!
//! `egress`（出网目的地）与订单不走通用审批，见方案 §8，不在这里。

use serde::{Deserialize, Serialize};

/// 审批的唯一分类维度：写进 item、审批行与 interrupt payload。
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ActionKind {
    /// 工具层标记为危险的工具（默认只有 `publish_artifact` 与自声明审批的 MCP 工具）。
    #[default]
    ToolApproval,
    /// 建工作区（结构变更）。
    WorkspaceCreate,
    /// 删工作区（不可逆）。
    WorkspaceDelete,
    /// 删会话。
    ThreadDelete,
    /// 把活交给别的分析师（交棒）。
    Delegate,
}

impl ActionKind {
    /// 默认弹卡的 kind 集合（`ROOSTBOT_GUARDED_ACTIONS` 未配置时的值）。
    pub const DEFAULT_GUARDED: [Self; 5] = [
        Self::ToolApproval,
        Self::WorkspaceCreate,
        Self::WorkspaceDelete,
        Self::ThreadDelete,
        Self::Delegate,
    ];

    /// 全部取值（配置解析用）。
    pub const ALL: [Self; 5] = Self::DEFAULT_GUARDED;

    /// 线上 / 落库的稳定字符串。改它 = 破坏性变更。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ToolApproval => "tool_approval",
            Self::WorkspaceCreate => "workspace_create",
            Self::WorkspaceDelete => "workspace_delete",
            Self::ThreadDelete => "thread_delete",
            Self::Delegate => "delegate",
        }
    }

    /// 严格解析：未知值返回 `None`（由配置/HTTP 层翻成明确的错误）。
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "tool_approval" => Some(Self::ToolApproval),
            "workspace_create" => Some(Self::WorkspaceCreate),
            "workspace_delete" => Some(Self::WorkspaceDelete),
            "thread_delete" => Some(Self::ThreadDelete),
            "delegate" => Some(Self::Delegate),
            _ => None,
        }
    }
}

impl std::fmt::Display for ActionKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn action_kind_labels_are_stable_and_parse_back() {
        for kind in ActionKind::ALL {
            assert_eq!(ActionKind::parse(kind.as_str()), Some(kind));
            assert_eq!(kind.to_string(), kind.as_str());
        }
        assert_eq!(ActionKind::parse("nope"), None);
        assert_eq!(ActionKind::default(), ActionKind::ToolApproval);
    }

    #[test]
    fn action_kind_serializes_snake_case() {
        let json = serde_json::to_value(ActionKind::WorkspaceCreate).unwrap();
        assert_eq!(json, "workspace_create");
        assert_eq!(
            serde_json::from_value::<ActionKind>(json).unwrap(),
            ActionKind::WorkspaceCreate
        );
    }
}

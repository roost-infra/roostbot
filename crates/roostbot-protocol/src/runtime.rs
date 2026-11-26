//! 运行时能力的线上形状 —— `GET /v1/runtimes` 的响应。
//!
//! 这是 capabilities 的**唯一出口**：前端的选择器、UI 分支（要不要审批卡片、
//! 要不要"恢复会话"按钮）全靠它，所以形状要小而稳定。
//!
//! 与内部 `roostbot_runtime::AgentCapabilities` 刻意分开：
//! 内部有 `models` / `max_context_tokens` 等，线上的取舍见 docs/contracts/agent-runtime.md §8。

use serde::{Deserialize, Serialize};

/// harness 种类。加新值是兼容变更。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeKind {
    /// 平台自带的 agent loop（`roostbot-agent`）。差异化能力都在这里。
    Native,
    Dsh,
    ClaudeCode,
    Codex,
    GrokBuild,
    Hermes,
    /// 未内置的实现（自托管者可以注册自己的 ACP harness）。
    #[serde(untagged)]
    Other(String),
}

impl RuntimeKind {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Native => "native",
            Self::Dsh => "dsh",
            Self::ClaudeCode => "claude-code",
            Self::Codex => "codex",
            Self::GrokBuild => "grok-build",
            Self::Hermes => "hermes",
            Self::Other(name) => name,
        }
    }
}

/// 登录/凭据状态。**没有 "ok" 的 harness 不应出现在选择器里**（或显示为需登录）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeAuth {
    Ok,
    Missing,
    Unknown,
}

/// 工具能力：原生工具 / 只有平台注入的工具 / 没有。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolsCapability {
    Native,
    Platform,
    None,
}

/// 审批能力：
/// - `native`：harness 自己弹审批，平台不介入；
/// - `bridge`：平台接管（`approval_request` item）；
/// - `none`：没有审批概念，UI 不显示。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionsCapability {
    Native,
    Bridge,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagesCapability {
    pub input: bool,
    pub output: bool,
}

/// 前端需要的全部能力，**只有这些**。
///
/// 多个 bool 是**线上契约的形状**（对齐 roost-cloud 的 `AgentCapabilities`）；
/// 改成枚举会让前后端序列化对不上，所以这里刻意保留 bool。
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeCapabilities {
    /// 是否逐字流式。false 时只有最终文本，UI 不要显示打字机效果。
    pub streaming: bool,
    pub tools: ToolsCapability,
    pub permissions: PermissionsCapability,
    pub resume: bool,
    pub subagents: bool,
    pub mcp: bool,
    pub images: ImagesCapability,
    /// 上下文窗口（可选）。UI 用它算"还剩多少"，缺省表示未知。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_context_tokens: Option<u32>,
}

/// 一个 harness 的探测结果。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimeSummary {
    pub kind: RuntimeKind,
    /// 展示名（"DSH" / "Claude Code"）。
    pub label: String,
    /// 能不能用：二进制在、能握手。`false` 时看 `problems` 与 `install_hint`。
    pub available: bool,
    pub auth: RuntimeAuth,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub capabilities: RuntimeCapabilities,
    /// 该 harness 明确支持的模型；空数组 = "由 harness 自己决定，平台不枚举"。
    #[serde(default)]
    pub models: Vec<String>,
    /// 不可用时给人看的安装指引（**不包含服务器文件系统路径**）。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub install_hint: Option<String>,
    /// 探测发现的问题（脱敏，避免暴露内网地址与凭据）。
    #[serde(default)]
    pub problems: Vec<String>,
}

/// 探测作用域：控制面本机，还是某个工作区容器内。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuntimeScope {
    ControlPlane,
    Workspace { workspace_id: String },
}

/// `GET /v1/runtimes` 的响应体。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimesResponse {
    pub runtimes: Vec<RuntimeSummary>,
    /// 该账号新建线程时默认用哪个（用户可在账号设置里改）。
    pub default: RuntimeKind,
    /// 探测是在哪里做的 —— 决定"这个答案对哪个工作区成立"。
    pub scope: RuntimeScope,
    /// 探测时间。前端可据 `stale` 决定要不要提示"重新检测"。
    pub checked_at: String,
    /// 是否来自缓存（客户端可以传 `?refresh=true` 强制重探）。
    pub stale: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn summary(kind: RuntimeKind) -> RuntimeSummary {
        RuntimeSummary {
            kind,
            label: "DSH".to_owned(),
            available: true,
            auth: RuntimeAuth::Ok,
            version: Some("1.4.2".to_owned()),
            capabilities: RuntimeCapabilities {
                streaming: true,
                tools: ToolsCapability::Native,
                permissions: PermissionsCapability::Bridge,
                resume: true,
                subagents: false,
                mcp: true,
                images: ImagesCapability {
                    input: true,
                    output: false,
                },
                max_context_tokens: Some(128_000),
            },
            models: vec!["deepseek-chat".to_owned()],
            install_hint: None,
            problems: Vec::new(),
        }
    }

    #[test]
    fn kinds_serialize_as_kebab_case() {
        assert_eq!(
            serde_json::to_string(&RuntimeKind::ClaudeCode).unwrap(),
            "\"claude-code\""
        );
        assert_eq!(
            serde_json::to_string(&RuntimeKind::GrokBuild).unwrap(),
            "\"grok-build\""
        );
    }

    #[test]
    fn response_round_trips() {
        let body = RuntimesResponse {
            runtimes: vec![summary(RuntimeKind::Dsh)],
            default: RuntimeKind::Dsh,
            scope: RuntimeScope::ControlPlane,
            checked_at: "2026-11-26T21:30:00.000+08:00".to_owned(),
            stale: false,
        };
        let json = serde_json::to_string(&body).unwrap();
        let back: RuntimesResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(back, body);
    }

    #[test]
    fn workspace_scope_is_tagged() {
        let scope = RuntimeScope::Workspace {
            workspace_id: "ws-1".to_owned(),
        };
        let json = serde_json::to_value(&scope).unwrap();
        assert_eq!(json["type"], "workspace");
        assert_eq!(json["workspace_id"], "ws-1");
    }

    #[test]
    fn optional_fields_are_omitted_not_null() {
        let json = serde_json::to_value(summary(RuntimeKind::Codex)).unwrap();
        assert!(json.get("install_hint").is_none());
        // max_context_tokens 缺省时也不出现（前端按"未知"处理）
        let mut s = summary(RuntimeKind::Codex);
        s.capabilities.max_context_tokens = None;
        let json = serde_json::to_value(&s).unwrap();
        assert!(json["capabilities"].get("max_context_tokens").is_none());
    }

    #[test]
    fn unavailable_runtime_carries_actionable_hint() {
        let mut s = summary(RuntimeKind::Codex);
        s.available = false;
        s.auth = RuntimeAuth::Missing;
        s.install_hint = Some("安装 codex-cli 后重试".to_owned());
        s.problems = vec!["binary not found".to_owned()];
        let json = serde_json::to_value(&s).unwrap();
        assert_eq!(json["available"], false);
        assert_eq!(json["auth"], "missing");
        assert!(json["install_hint"].as_str().unwrap().contains("codex-cli"));
    }
}

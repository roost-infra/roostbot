//! 沙箱拒绝的建模与「拒绝 → 升级审批」分类。
//!
//! 形状照 Codex 的 `sandboxing/src/denial.rs`：执行失败后先判断"这是不是沙箱拒绝"，
//! 是的话**不是直接报错，而是问用户要不要在放宽的策略下重试**。
//!
//! 关键不变量：`PolicyForbidden`（命令策略明确禁止）与 `ApprovalTimeout`（等审批超时）
//! **永远不能升级**——重试只会再被拒绝一次，或者把用户拖进无限等待。

use serde::{Deserialize, Serialize};

/// 拒绝的类别。决定"能不能靠用户审批绕过"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DenialKind {
    /// 想写工作区之外（或 `workspace-write` 的排除路径）。
    SandboxWriteDenied,
    /// 想联网，但当前策略关闭了网络。
    SandboxNetworkDenied,
    /// 想跑被沙箱禁止执行的命令。
    SandboxExecDenied,
    /// `ExecPolicy` 明确禁止。不可升级：批了也不行。
    PolicyForbidden,
    /// 等了审批但超时。不可升级：重试只会再等一次。
    ApprovalTimeout,
}

impl DenialKind {
    /// 是否可能通过"用户批准后重试"解决。
    #[must_use]
    pub const fn is_escalatable(self) -> bool {
        matches!(
            self,
            Self::SandboxWriteDenied | Self::SandboxNetworkDenied | Self::SandboxExecDenied
        )
    }
}

/// 一次结构化拒绝。
///
/// `detail` 是给人看的补充（要写的路径 / 要连的地址 / 拒绝原因），
/// `argv` 是被拒绝的命令（若这次拒绝与命令无关则为空）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Denial {
    pub kind: DenialKind,
    pub detail: String,
    /// 被拒绝的命令；与命令无关时为空。
    #[serde(default)]
    pub argv: Vec<String>,
}

impl Denial {
    #[must_use]
    pub fn new(kind: DenialKind, detail: impl Into<String>) -> Self {
        Self {
            kind,
            detail: detail.into(),
            argv: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_argv(mut self, argv: Vec<String>) -> Self {
        self.argv = argv;
        self
    }
}

/// 对拒绝的处置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Escalation {
    /// 用户可能批准：放宽策略后重试同一条命令。
    RetryWithApproval { reason: String },
    /// 批了也没用：策略禁止，或审批超时。
    Fail { reason: String },
}

impl Escalation {
    /// 是否要进入审批流。
    #[must_use]
    pub const fn needs_approval(&self) -> bool {
        matches!(self, Self::RetryWithApproval { .. })
    }

    #[must_use]
    pub fn reason(&self) -> &str {
        match self {
            Self::RetryWithApproval { reason } | Self::Fail { reason } => reason,
        }
    }
}

/// 把一次拒绝分类为「重试并审批」或「直接失败」。
///
/// 决策表：
///
/// | `DenialKind` | `Escalation` |
/// |---|---|
/// | `PolicyForbidden` | `Fail` |
/// | `ApprovalTimeout` | `Fail` |
/// | `SandboxWriteDenied` | `RetryWithApproval` |
/// | `SandboxNetworkDenied` | `RetryWithApproval` |
/// | `SandboxExecDenied` | `RetryWithApproval` |
///
/// `RetryWithApproval.reason` 会带上"要写哪里 / 连哪里 / 跑什么"。
#[must_use]
pub fn classify(denial: &Denial) -> Escalation {
    match denial.kind {
        DenialKind::PolicyForbidden => Escalation::Fail {
            reason: format!(
                "命令策略明确禁止，审批也不能放行：{}{}",
                subject(denial, "该命令"),
                command_note(&denial.argv)
            ),
        },
        DenialKind::ApprovalTimeout => Escalation::Fail {
            reason: format!(
                "等待审批超时（{}），不能靠重试绕过{}",
                subject(denial, "未收到用户决定"),
                command_note(&denial.argv)
            ),
        },
        DenialKind::SandboxWriteDenied => Escalation::RetryWithApproval {
            reason: format!(
                "沙箱拒绝写入 {}；需要用户批准后重试{}",
                subject(denial, "工作区之外的路径"),
                command_note(&denial.argv)
            ),
        },
        DenialKind::SandboxNetworkDenied => Escalation::RetryWithApproval {
            reason: format!(
                "沙箱禁止联网 {}；需要用户批准后重试{}",
                subject(denial, "（目标地址未提供）"),
                command_note(&denial.argv)
            ),
        },
        DenialKind::SandboxExecDenied => {
            let command = if denial.argv.is_empty() {
                subject(denial, "被禁命令").to_owned()
            } else {
                denial.argv.join(" ")
            };
            Escalation::RetryWithApproval {
                reason: format!("沙箱拒绝执行 `{command}`；需要用户批准后重试"),
            }
        }
    }
}

/// 取 `detail`；为空时退回 `fallback`，保证 reason 永远非空。
fn subject<'a>(denial: &'a Denial, fallback: &'a str) -> &'a str {
    let detail = denial.detail.trim();
    if detail.is_empty() { fallback } else { detail }
}

/// 把命令附在 reason 后面；没有命令时返回空串。
fn command_note(argv: &[String]) -> String {
    if argv.is_empty() {
        String::new()
    } else {
        format!("（命令：{}）", argv.join(" "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn denial(kind: DenialKind, detail: &str) -> Denial {
        Denial::new(kind, detail)
    }

    #[test]
    fn policy_forbidden_always_fails() {
        let escalation = classify(&denial(DenialKind::PolicyForbidden, "rm -rf /"));
        let Escalation::Fail { reason } = escalation else {
            panic!("PolicyForbidden 必须 Fail");
        };
        assert!(reason.contains("不能放行"), "reason = {reason}");
        assert!(!reason.is_empty());
    }

    #[test]
    fn approval_timeout_always_fails() {
        let escalation = classify(&denial(DenialKind::ApprovalTimeout, "30s"));
        let Escalation::Fail { reason } = escalation else {
            panic!("ApprovalTimeout 必须 Fail");
        };
        assert!(reason.contains("超时"), "reason = {reason}");
    }

    #[test]
    fn sandbox_denials_escalate_with_specific_reason() {
        let write = denial(DenialKind::SandboxWriteDenied, "/etc/passwd");
        let Escalation::RetryWithApproval { reason } = classify(&write) else {
            panic!("写拒绝应可升级");
        };
        assert!(reason.contains("/etc/passwd"), "reason = {reason}");

        let network = denial(DenialKind::SandboxNetworkDenied, "api.example.com:443");
        let Escalation::RetryWithApproval { reason } = classify(&network) else {
            panic!("网络拒绝应可升级");
        };
        assert!(reason.contains("api.example.com:443"), "reason = {reason}");

        let exec = Denial::new(DenialKind::SandboxExecDenied, "seccomp")
            .with_argv(vec!["curl".into(), "https://example.com".into()]);
        let Escalation::RetryWithApproval { reason } = classify(&exec) else {
            panic!("执行拒绝应可升级");
        };
        assert!(reason.contains("curl"), "reason = {reason}");
        assert!(reason.contains("https://example.com"), "reason = {reason}");

        for kind in [
            DenialKind::SandboxWriteDenied,
            DenialKind::SandboxNetworkDenied,
            DenialKind::SandboxExecDenied,
        ] {
            assert!(kind.is_escalatable());
            assert!(classify(&denial(kind, "")).needs_approval());
        }
    }

    #[test]
    fn empty_detail_still_produces_non_empty_reason() {
        for kind in [
            DenialKind::SandboxWriteDenied,
            DenialKind::SandboxNetworkDenied,
            DenialKind::SandboxExecDenied,
            DenialKind::PolicyForbidden,
            DenialKind::ApprovalTimeout,
        ] {
            let escalation = classify(&denial(kind, "   "));
            assert!(!escalation.reason().trim().is_empty(), "kind = {kind:?}");
        }
        assert!(!DenialKind::PolicyForbidden.is_escalatable());
        assert!(!DenialKind::ApprovalTimeout.is_escalatable());
    }

    #[test]
    fn denial_round_trips_through_json() {
        let denial = Denial::new(DenialKind::SandboxWriteDenied, "/etc/passwd")
            .with_argv(vec!["tee".into(), "/etc/passwd".into()]);
        let json = serde_json::to_string(&denial).unwrap();
        assert!(json.contains("\"sandbox_write_denied\""), "json = {json}");
        let parsed: Denial = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, denial);
    }
}

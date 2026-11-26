//! 策略层（骨架）。
//!
//! 三块，全部照 Codex 的形状：
//! 1. `SandboxPolicy`：可序列化、可随回合覆盖的沙箱策略（不是布尔开关）；
//! 2. `ExecPolicy`：命令前缀规则 `allow / prompt / forbidden`，带 justification；
//! 3. `Guardian`：对"已判定危险"的动作做二次复核（trait 先留空实现）。
//!
//! 实现全部留白：`ExecPolicy::evaluate` 只做前缀匹配，够跑测试与演示；
//! 真规则语言（Starlark 子集、`match`/`not_match` 自测）留待后续。

use serde::{Deserialize, Serialize};
use thiserror::Error;

// ---------------------------------------------------------------- 沙箱策略

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SandboxPolicy {
    /// 完全不限制。只应出现在本地开发。
    DangerFullAccess,
    /// 只读；可选允许出网。
    ReadOnly {
        #[serde(default)]
        network_access: bool,
    },
    /// 只允许写指定目录。
    WorkspaceWrite {
        writable_roots: Vec<String>,
        #[serde(default)]
        network_access: bool,
        /// 明确排除的路径（优先级高于 writable_roots）。
        #[serde(default)]
        excluded: Vec<String>,
    },
}

impl SandboxPolicy {
    /// 该策略是否允许写 `path`。骨架实现：只做前缀判断，不解析符号链接。
    #[must_use]
    pub fn allows_write(&self, path: &str) -> bool {
        match self {
            Self::DangerFullAccess => true,
            Self::ReadOnly { .. } => false,
            Self::WorkspaceWrite {
                writable_roots,
                excluded,
                ..
            } => {
                if excluded.iter().any(|ex| path.starts_with(ex.as_str())) {
                    return false;
                }
                writable_roots
                    .iter()
                    .any(|root| path.starts_with(root.as_str()))
            }
        }
    }

    #[must_use]
    pub const fn allows_network(&self) -> bool {
        match self {
            Self::DangerFullAccess => true,
            Self::ReadOnly { network_access } | Self::WorkspaceWrite { network_access, .. } => {
                *network_access
            }
        }
    }
}

// ---------------------------------------------------------------- 命令策略

/// 一条前缀规则的判定。`Prompt` 表示"要问用户"。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Decision {
    Allow,
    Prompt,
    Forbidden,
}

/// 规则：命令的前 N 个 token 匹配 `pattern` 即命中。
///
/// `pattern` 的每个元素是一组候选（对应 Codex 的 `["cmd", ["alt1","alt2"]]`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrefixRule {
    pub pattern: Vec<Vec<String>>,
    pub decision: Decision,
    pub justification: Option<String>,
}

impl PrefixRule {
    /// 从简写构造：字符串 = 唯一候选，数组 = 择一。
    #[must_use]
    pub fn new(pattern: Vec<Vec<String>>, decision: Decision) -> Self {
        Self {
            pattern,
            decision,
            justification: None,
        }
    }

    #[must_use]
    pub fn with_justification(mut self, text: impl Into<String>) -> Self {
        self.justification = Some(text.into());
        self
    }

    #[must_use]
    fn matches(&self, command: &[String]) -> bool {
        if command.len() < self.pattern.len() {
            return false;
        }
        self.pattern
            .iter()
            .zip(command)
            .all(|(candidates, token)| candidates.iter().any(|c| c == token))
    }
}

/// 命中结果：判定 + 命中的规则（用于在 UI 上解释"为什么被拦"）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyVerdict {
    pub decision: Decision,
    pub justification: Option<String>,
    pub matched_rule: Option<usize>,
}

impl PolicyVerdict {
    #[must_use]
    pub fn allowed() -> Self {
        Self {
            decision: Decision::Allow,
            justification: None,
            matched_rule: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExecPolicy {
    rules: Vec<PrefixRule>,
}

impl ExecPolicy {
    #[must_use]
    pub fn new(rules: Vec<PrefixRule>) -> Self {
        Self { rules }
    }

    /// 逐条匹配，**第一条命中的规则胜出**；都没命中则默认允许。
    ///
    /// 骨架取舍：Codex 的默认值也是 allow，但真实系统通常应该在"没有规则"时
    /// 落到 `Prompt`。这条等到接真实命令执行时再定。
    #[must_use]
    pub fn evaluate(&self, command: &[String]) -> PolicyVerdict {
        for (index, rule) in self.rules.iter().enumerate() {
            if rule.matches(command) {
                return PolicyVerdict {
                    decision: rule.decision,
                    justification: rule.justification.clone(),
                    matched_rule: Some(index),
                };
            }
        }
        PolicyVerdict::allowed()
    }
}

// ---------------------------------------------------------------- Guardian

/// 需要复核的动作。骨架只覆盖"执行命令"与"调用工具"两类。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Exec {
        command: Vec<String>,
    },
    ToolCall {
        name: String,
        args: serde_json::Value,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardianVerdict {
    Allow,
    Deny { reason: String },
}

#[derive(Debug, Error)]
pub enum GuardianError {
    #[error("复核不可用: {0}")]
    Unavailable(String),
}

/// 二次复核者。实现可以是另一个 agent、一个规则引擎，或者什么都不做。
#[async_trait::async_trait]
pub trait Guardian: Send + Sync + std::fmt::Debug {
    async fn review(&self, action: &Action) -> Result<GuardianVerdict, GuardianError>;
}

/// 默认实现：一律放行。用于没有配置 guardian 的部署。
#[derive(Debug, Default, Clone, Copy)]
pub struct PermissiveGuardian;

#[async_trait::async_trait]
impl Guardian for PermissiveGuardian {
    async fn review(&self, _action: &Action) -> Result<GuardianVerdict, GuardianError> {
        Ok(GuardianVerdict::Allow)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(raw: &str) -> Vec<String> {
        raw.split_whitespace().map(ToOwned::to_owned).collect()
    }

    #[test]
    fn workspace_write_allows_roots_and_respects_exclusions() {
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec!["/repo".to_owned()],
            network_access: false,
            excluded: vec!["/repo/.git".to_owned()],
        };
        assert!(policy.allows_write("/repo/src/main.rs"));
        assert!(!policy.allows_write("/repo/.git/config"));
        assert!(!policy.allows_write("/etc/passwd"));
        assert!(!policy.allows_network());
    }

    #[test]
    fn first_matching_rule_wins() {
        let policy = ExecPolicy::new(vec![
            PrefixRule::new(
                vec![vec!["rm".into()], vec!["-rf".into()]],
                Decision::Forbidden,
            )
            .with_justification("禁止递归删除"),
            PrefixRule::new(vec![vec!["rm".into()]], Decision::Prompt),
        ]);
        let verdict = policy.evaluate(&tokens("rm -rf /"));
        assert_eq!(verdict.decision, Decision::Forbidden);
        assert_eq!(verdict.justification.as_deref(), Some("禁止递归删除"));
        assert_eq!(verdict.matched_rule, Some(0));

        assert_eq!(
            policy.evaluate(&tokens("rm file.txt")).decision,
            Decision::Prompt
        );
        assert_eq!(policy.evaluate(&tokens("ls -la")).decision, Decision::Allow);
    }

    #[test]
    fn alternation_in_pattern() {
        let policy = ExecPolicy::new(vec![PrefixRule::new(
            vec![vec!["git".into()], vec!["push".into(), "commit".into()]],
            Decision::Prompt,
        )]);
        assert_eq!(
            policy.evaluate(&tokens("git push")).decision,
            Decision::Prompt
        );
        assert_eq!(
            policy.evaluate(&tokens("git commit")).decision,
            Decision::Prompt
        );
        assert_eq!(
            policy.evaluate(&tokens("git status")).decision,
            Decision::Allow
        );
    }

    #[test]
    fn shorter_command_does_not_match() {
        let policy = ExecPolicy::new(vec![PrefixRule::new(
            vec![vec!["rm".into()], vec!["-rf".into()]],
            Decision::Forbidden,
        )]);
        assert_eq!(policy.evaluate(&tokens("rm")).decision, Decision::Allow);
    }

    #[tokio::test]
    async fn permissive_guardian_allows() {
        let verdict = PermissiveGuardian
            .review(&Action::Exec {
                command: tokens("ls"),
            })
            .await
            .unwrap();
        assert_eq!(verdict, GuardianVerdict::Allow);
    }
}

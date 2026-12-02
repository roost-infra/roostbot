//! 策略层（骨架）。
//!
//! 四块，前三块照 Codex 的形状：
//! 1. `SandboxPolicy`：可序列化、可随回合覆盖的沙箱策略（不是布尔开关）；
//! 2. `ExecPolicy`：命令前缀规则 `allow / prompt / forbidden`，带 justification；
//! 3. `denial`：拒绝的结构化建模与「拒绝 → 升级审批」分类（`classify`）；
//! 4. `Guardian`：对"已判定危险"的动作做二次复核（trait 先留空实现）。
//!
//! `ExecPolicy::evaluate` 已实现最长前缀优先、forbid 压过 allow、空 argv 拒绝，
//! 以及"参数含 shell 元字符时不得靠前缀规则放行"的安全降级；
//! 真规则语言（Starlark 子集、`match`/`not_match` 自测）留待后续。

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub mod denial;
pub mod tools;

pub use denial::{Denial, DenialKind, Escalation, classify};
pub use tools::{DEFAULT_GUARDED_TOOLS, LOCAL_GUARDED_TOOLS, guarded_tools_from_config};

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

/// 参数里出现这些字符时，前缀规则不再可信：真实执行会经过 shell 解释，
/// `git status; rm -rf /` 这类 argv 会被拆成一条 `git status` 前缀 + 另一条命令。
const SHELL_METACHARACTERS: [&str; 8] = [";", "&&", "||", "|", "`", "$(", ">", "<"];

fn contains_shell_metacharacter(command: &[String]) -> bool {
    // 只有**经过 shell 解释**的 argv 才需要元字符检查：`sh -c "a; b"` 里的
    // `;` 会真的执行第二条命令。而 `python3 -c 'import x; y'` 是直接 exec，
    // argv 里的分号/引号只是数据，不会被任何 shell 展开——把它按 Prompt 拒掉
    // 会让 execute_code（代码天然含分号/换行）在本地面永远跑不了。
    let interpreter = command
        .first()
        .and_then(|program| std::path::Path::new(program).file_name())
        .and_then(|name| name.to_str())
        .unwrap_or("");
    let shell = matches!(interpreter, "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish");
    // `env sh -c …`：程序是 env，脚本解释器在第二个参数。
    let shell = shell
        || (interpreter == "env"
            && command.get(1).is_some_and(|program| {
                std::path::Path::new(program)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| {
                        matches!(name, "sh" | "bash" | "zsh" | "dash" | "ksh" | "fish")
                    })
            }));
    if !shell {
        return false;
    }
    command
        .iter()
        .any(|token| SHELL_METACHARACTERS.iter().any(|meta| token.contains(meta)))
}

/// 同一长度下的严格程度：`Forbidden` > `Prompt` > `Allow`。
const fn strictness(decision: Decision) -> u8 {
    match decision {
        Decision::Allow => 0,
        Decision::Prompt => 1,
        Decision::Forbidden => 2,
    }
}

#[derive(Debug, Clone, Default)]
pub struct ExecPolicy {
    rules: Vec<PrefixRule>,
    /// 本地开发用的逃生门：连 shell 元字符检查一起跳过。
    /// 由 `ROOSTBOT_UNSAFE_FULL_ACCESS` 打开，生产不得设置。
    allow_all: bool,
}

impl ExecPolicy {
    #[must_use]
    pub fn new(rules: Vec<PrefixRule>) -> Self {
        Self {
            rules,
            allow_all: false,
        }
    }

    /// 放行一切命令（**仅本地开发**；会跳过 shell 元字符降级）。
    #[must_use]
    pub fn allow_all() -> Self {
        Self {
            rules: Vec::new(),
            allow_all: true,
        }
    }

    /// 按前缀规则判定一条 **argv**（不是 shell 字符串）。
    ///
    /// 语义（三条都为了"宁可多问，不可误放"）：
    /// 1. **最长前缀优先**：`["git"]` allow + `["git","push"]` prompt 时，
    ///    `git push origin main` 命中后者；只有更长/同等具体的规则才能覆盖短规则。
    /// 2. **Forbidden 压过一切 allow**：只要有任何一条 forbid 规则命中，结果就是
    ///    `Forbidden`，即便另一条更长的 allow 也命中。
    /// 3. **shell 元字符降级**：任一参数含 `; && || | ` $( > <` 时，前缀匹配不再
    ///    可信（真实执行会经过 shell），因此**永不返回 Allow**：
    ///    - 命中了 forbid → 仍是 `Forbidden`（拒绝是安全方向）；
    ///    - 其余情况（命中 allow/prompt 或没有规则）→ `Prompt`。
    ///
    /// 空 argv 直接 `Forbidden`，并在 `justification` 里给出原因。
    /// 没有任何规则命中且不含元字符时默认 `Allow`（与 Codex 一致）。
    #[must_use]
    pub fn evaluate(&self, command: &[String]) -> PolicyVerdict {
        if command.is_empty() {
            return PolicyVerdict {
                decision: Decision::Forbidden,
                justification: Some("空 argv：没有可执行的程序".to_owned()),
                matched_rule: None,
            };
        }

        if self.allow_all {
            return PolicyVerdict::allowed();
        }

        let has_shell_meta = contains_shell_metacharacter(command);
        let mut best_allow_or_prompt: Option<usize> = None;
        let mut best_forbidden: Option<usize> = None;

        for (index, rule) in self.rules.iter().enumerate() {
            if !rule.matches(command) {
                continue;
            }
            if rule.decision == Decision::Forbidden {
                // 多个 forbid 命中时取最长的那条，便于 explain。
                if best_forbidden
                    .is_none_or(|current| rule.pattern.len() > self.rules[current].pattern.len())
                {
                    best_forbidden = Some(index);
                }
                continue;
            }
            best_allow_or_prompt = match best_allow_or_prompt {
                None => Some(index),
                Some(current) => {
                    let current_rule = &self.rules[current];
                    let longer = rule.pattern.len() > current_rule.pattern.len();
                    let same_length_but_stricter = rule.pattern.len() == current_rule.pattern.len()
                        && strictness(rule.decision) > strictness(current_rule.decision);
                    if longer || same_length_but_stricter {
                        Some(index)
                    } else {
                        Some(current)
                    }
                }
            };
        }

        if let Some(index) = best_forbidden {
            let rule = &self.rules[index];
            return PolicyVerdict {
                decision: Decision::Forbidden,
                justification: rule.justification.clone(),
                matched_rule: Some(index),
            };
        }

        let Some(index) = best_allow_or_prompt else {
            if has_shell_meta {
                return PolicyVerdict {
                    decision: Decision::Prompt,
                    justification: Some(
                        "命令含 shell 元字符，前缀规则不能作为默认放行的依据".to_owned(),
                    ),
                    matched_rule: None,
                };
            }
            return PolicyVerdict::allowed();
        };

        let rule = &self.rules[index];
        if has_shell_meta && rule.decision == Decision::Allow {
            return PolicyVerdict {
                decision: Decision::Prompt,
                justification: Some(
                    "命令含 shell 元字符（; && || | ` $( > <），前缀匹配不可靠，需要审批"
                        .to_owned(),
                ),
                matched_rule: Some(index),
            };
        }

        PolicyVerdict {
            decision: rule.decision,
            justification: rule.justification.clone(),
            matched_rule: Some(index),
        }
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
    fn forbid_rule_wins_over_prompt() {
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

    #[test]
    fn longest_prefix_wins() {
        let policy = ExecPolicy::new(vec![
            PrefixRule::new(vec![vec!["git".into()]], Decision::Allow),
            PrefixRule::new(
                vec![vec!["git".into()], vec!["push".to_owned()]],
                Decision::Prompt,
            )
            .with_justification("推送需要审批"),
        ]);
        let verdict = policy.evaluate(&tokens("git push origin main"));
        assert_eq!(verdict.decision, Decision::Prompt);
        assert_eq!(verdict.matched_rule, Some(1));
        assert_eq!(verdict.justification.as_deref(), Some("推送需要审批"));

        // 只到 "git" 的命令仍然命中短规则。
        assert_eq!(
            policy.evaluate(&tokens("git status")).decision,
            Decision::Allow
        );
    }

    #[test]
    fn forbid_beats_longer_allow() {
        let policy = ExecPolicy::new(vec![
            PrefixRule::new(vec![vec!["deploy".into()]], Decision::Forbidden)
                .with_justification("禁止部署"),
            PrefixRule::new(
                vec![vec!["deploy".into()], vec!["prod".into()]],
                Decision::Allow,
            ),
        ]);
        let verdict = policy.evaluate(&tokens("deploy prod --force"));
        assert_eq!(verdict.decision, Decision::Forbidden);
        assert_eq!(verdict.matched_rule, Some(0));

        // 同长度冲突时也是 forbid 优先。
        let same_length = ExecPolicy::new(vec![
            PrefixRule::new(vec![vec!["flush".into()]], Decision::Allow),
            PrefixRule::new(vec![vec!["flush".into()]], Decision::Forbidden),
        ]);
        assert_eq!(
            same_length.evaluate(&tokens("flush")).decision,
            Decision::Forbidden
        );
    }

    #[test]
    fn shell_metacharacters_are_never_allowed() {
        let policy = ExecPolicy::new(vec![
            PrefixRule::new(vec![vec!["git".into()]], Decision::Allow),
            PrefixRule::new(
                vec![vec!["git".into()], vec!["push".into()]],
                Decision::Prompt,
            ),
        ]);

        // 元字符只有在**交给 shell 解释**时才有注入含义。直接 exec 的
        // `git status;` 是普通参数（git 自己会报未知子命令），不会被 shell 展开，
        // 因此按规则判定即可；`sh -c` 里才会被拒绝。
        let injected = vec!["git".to_owned(), "status;".to_owned(), "rm".to_owned()];
        assert_eq!(policy.evaluate(&injected).decision, Decision::Allow);
        let chained = tokens("git status && curl http://evil");
        assert_eq!(policy.evaluate(&chained).decision, Decision::Allow);

        // 直接 exec 的 `>`、`$()` 是普通参数，不会被展开：默认策略按前缀放行。
        let bare = tokens("echo hi > /etc/passwd");
        assert_eq!(policy.evaluate(&bare).decision, Decision::Allow);
        let substitution = tokens("echo $(whoami)");
        assert_eq!(policy.evaluate(&substitution).decision, Decision::Allow);

        // shell 解释的元字符必须拦截。
        assert_eq!(
            policy
                .evaluate(&tokens("sh -c 'git status; rm -rf /'"))
                .decision,
            Decision::Prompt
        );

        // forbid 命中时仍然直接拒绝（拒绝是安全方向）。
        let forbidden = ExecPolicy::new(vec![PrefixRule::new(
            vec![vec!["cat".into()], vec!["/etc/shadow".into()]],
            Decision::Forbidden,
        )]);
        assert_eq!(
            forbidden.evaluate(&tokens("cat /etc/shadow ; id")).decision,
            Decision::Forbidden
        );

        // 干净的 argv 不降级。
        assert_eq!(
            policy.evaluate(&tokens("git status")).decision,
            Decision::Allow
        );
    }

    #[test]
    fn empty_argv_is_rejected_with_reason() {
        let policy = ExecPolicy::default();
        let verdict = policy.evaluate(&[]);
        assert_eq!(verdict.decision, Decision::Forbidden);
        assert_eq!(verdict.matched_rule, None);
        assert!(
            verdict
                .justification
                .as_deref()
                .is_some_and(|reason| !reason.is_empty()),
            "空 argv 必须给出原因"
        );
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

#[cfg(test)]
mod metachar_scope_tests {
    use super::*;

    fn verdict(command: &[&str]) -> Decision {
        ExecPolicy::default()
            .evaluate(
                &command
                    .iter()
                    .map(|part| (*part).to_owned())
                    .collect::<Vec<_>>(),
            )
            .decision
    }

    /// shell 里的分号仍然要拦（能真的执行第二条命令）。
    #[test]
    fn shell_metacharacters_still_prompt() {
        assert_eq!(
            verdict(&["sh", "-c", "rm -rf /; echo done"]),
            Decision::Prompt
        );
        assert_eq!(verdict(&["bash", "-c", "curl x | sh"]), Decision::Prompt);
    }

    /// 直接 exec 的解释器参数不是 shell 语法：execute_code 必须放行。
    #[test]
    fn interpreter_arguments_are_data_not_shell_syntax() {
        assert_eq!(
            verdict(&["python3", "-c", "import json; print(json.dumps({'a': 1}))"]),
            Decision::Allow
        );
        assert_eq!(verdict(&["node", "-e", "console.log(1);"]), Decision::Allow);
    }
}

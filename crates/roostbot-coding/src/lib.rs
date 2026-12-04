//! Coding 领域：GitHub 连接器 + agent 工具 + 写闭环。
//!
//! - **读 + 评论**（issue #181，`docs/adr/0045-github-coding-connector.md`）：
//!   列出 PR、读 diff / review 评论 / CI 状态，把行内评论写回 GitHub。
//! - **写闭环**（issue #340，`docs/adr/0053-coding-write-loop.md`）：clone、
//!   任务级 worktree / branch、commit、push、开 PR。git 命令在 [`git`] 模块，
//!   凭据只经 [`GitHubTokenProvider`] 取到后传入，不落盘、不进 argv。
//! - **GitHub 是 PR / 评论的 source of truth**：平台不另存评论副本。
//! - **凭据不落在这里**：本 crate 只接受调用方给的 token，存储/加解密在 API 层
//!   （`integration_accounts` + `SecretBox`）。
//!
//! 公开形状：
//! - [`GitHubApi`]：可注入的传输层，契约测试用它离网跑成功路径；
//! - [`HttpGitHubApi`]：真实 REST 实现；
//! - [`GitHubTokenProvider`]：PAT / GitHub App 安装 token 的统一取用抽象；
//! - [`git::GitWorkspace`]：本地 clone / worktree / commit / push；
//! - [`GitHubPullRequestTool`] / [`GitHubCommentTool`]：注册进 agent 的两个工具。

pub mod app;
pub mod git;
pub mod verify;
pub mod github;
pub mod tool;

use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use app::{
    Clock, GitHubAppAuth, GitHubAppConfig, GitHubAppTransport, HttpGitHubAppTransport,
    Installation, InstallationToken, SystemClock,
};
pub use github::HttpGitHubApi;
pub use tool::{
    GITHUB_COMMENT_TOOL, GITHUB_PULL_REQUEST_TOOL, GitHubCommentTool, GitHubPullRequestTool,
    RepoScope,
};

/// GitHub 仓库的稳定引用（`owner/repo`）。
///
/// 校验只允许 GitHub 实际会出现的字符集，并且拒绝 `..` / 斜杠，因此可以直接
/// 拼进 REST 路径而不需要再做 URL 编码（也不给路径注入留口子）。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RepoSlug {
    owner: String,
    name: String,
}

impl RepoSlug {
    /// 解析 `owner/repo`。只接受一个斜杠；两段都必须是安全字符。
    pub fn parse(raw: &str) -> Result<Self, CodingError> {
        let raw = raw.trim();
        let Some((owner, name)) = raw.split_once('/') else {
            return Err(CodingError::InvalidRepo(
                "仓库格式应为 owner/repo".to_owned(),
            ));
        };
        if name.contains('/') {
            return Err(CodingError::InvalidRepo(
                "仓库格式应为 owner/repo（只允许一个斜杠）".to_owned(),
            ));
        }
        for (role, part) in [("owner", owner), ("repo", name)] {
            validate_segment(role, part)?;
        }
        Ok(Self {
            owner: owner.to_owned(),
            name: name.to_owned(),
        })
    }

    #[must_use]
    pub fn owner(&self) -> &str {
        &self.owner
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    #[must_use]
    pub fn as_string(&self) -> String {
        format!("{}/{}", self.owner, self.name)
    }
}

fn validate_segment(role: &str, part: &str) -> Result<(), CodingError> {
    if part.is_empty() || part.len() > 100 {
        return Err(CodingError::InvalidRepo(format!(
            "{role} 长度必须在 1..=100 之间"
        )));
    }
    if part == "." || part == ".." {
        return Err(CodingError::InvalidRepo(format!("{role} 不能是 . 或 ..")));
    }
    if !part
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(CodingError::InvalidRepo(format!(
            "{role} 只能包含字母、数字、-、_、."
        )));
    }
    Ok(())
}

impl fmt::Display for RepoSlug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.owner, self.name)
    }
}

/// GitHub 连接器的错误分类。
///
/// API 层把它翻成稳定的 HTTP `detail.code`（`error/coding.rs`）；工具层把它翻成
/// [`roostbot_agent::tool::ToolError`]。分开分类是为了让"token 失效""权限不足"
/// "限流"在两边都能被机器识别，而不是靠字符串。
#[derive(Debug, Error)]
pub enum CodingError {
    #[error("仓库名无效: {0}")]
    InvalidRepo(String),
    #[error("参数无效: {0}")]
    InvalidRequest(String),
    #[error("GitHub token 无效或已过期")]
    Unauthorized,
    #[error("GitHub 权限不足: {0}")]
    Forbidden(String),
    #[error("GitHub 资源不存在")]
    NotFound,
    #[error("目标已存在: {0}")]
    Conflict(String),
    #[error("这个工作区还没有连接 GitHub")]
    NotConnected,
    #[error("GitHub 上游限流，{retry_after_secs} 秒后重试")]
    RateLimited { retry_after_secs: u64 },
    #[error("GitHub 上游不可用: {0}")]
    Unavailable(String),
    #[error("GitHub 回包无法解析: {0}")]
    InvalidResponse(String),
    #[error("GitHub App 配置无效: {0}")]
    AppConfig(String),
    /// 本地凭据存储读失败（不是上游故障，不能伪装成 502）。
    #[error("本地凭据存储不可用: {0}")]
    LocalUnavailable(String),
    /// 本地凭据解封 / 处理失败（不是上游故障）。
    #[error("本地凭据处理失败: {0}")]
    LocalInternal(String),
}

/// `GET /user` 的最小形状。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Viewer {
    pub login: String,
}

/// PR 列表 / 详情共用的摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub title: String,
    pub state: String,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub body: Option<String>,
    pub head_ref: String,
    pub head_sha: String,
    pub base_ref: String,
    pub html_url: String,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub updated_at: Option<String>,
    #[serde(default)]
    pub merged_at: Option<String>,
}

/// PR 改动的单个文件（`GET /pulls/{n}/files`）。
///
/// `patch` 是 GitHub 给的 unified diff 片段；二进制或过大时 GitHub 不返回它，
/// 所以这里是 `Option`（前端据此显示"不可预览"而不是空的 diff）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PullRequestFile {
    pub path: String,
    #[serde(default)]
    pub previous_path: Option<String>,
    pub status: String,
    pub additions: u32,
    pub deletions: u32,
    pub changes: u32,
    #[serde(default)]
    pub patch: Option<String>,
}

/// PR review 的行内评论 / 会话评论。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewComment {
    pub id: u64,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub original_line: Option<u32>,
    #[serde(default)]
    pub side: Option<String>,
    pub body: String,
    #[serde(default)]
    pub author: Option<String>,
    #[serde(default)]
    pub html_url: Option<String>,
    #[serde(default)]
    pub created_at: Option<String>,
    #[serde(default)]
    pub in_reply_to_id: Option<u64>,
}

/// 单个 check run（`GET /commits/{sha}/check-runs`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRun {
    pub name: String,
    pub status: String,
    #[serde(default)]
    pub conclusion: Option<String>,
    #[serde(default)]
    pub details_url: Option<String>,
    #[serde(default)]
    pub html_url: Option<String>,
}

/// PR 头提交的 CI 汇总。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckRuns {
    /// `success` / `pending` / `failure` / `neutral`。
    pub state: String,
    pub total_count: u64,
    pub checks: Vec<CheckRun>,
}

impl CheckRuns {
    /// 由 check runs 推导整体状态。
    ///
    /// 规则刻意保守：任一失败即 `failure`；否则任一未完成即 `pending`；
    /// 全成功才 `success`；没有 check 是 `neutral`（不是 `success`——"没跑 CI"
    /// 不能伪装成"CI 通过"）。
    #[must_use]
    pub fn from_checks(total_count: u64, checks: Vec<CheckRun>) -> Self {
        let state = if checks.iter().any(|check| {
            matches!(
                check.conclusion.as_deref(),
                Some("failure" | "timed_out" | "cancelled" | "action_required")
            )
        }) {
            "failure"
        } else if checks
            .iter()
            .any(|check| matches!(check.status.as_str(), "queued" | "in_progress" | "waiting"))
        {
            "pending"
        } else if checks.is_empty() {
            "neutral"
        } else {
            "success"
        };
        Self {
            state: state.to_owned(),
            total_count,
            checks,
        }
    }
}

/// 新评论的输入。`path` + `line` 同时给出时是行内评论，否则是 PR 会话评论。
#[derive(Debug, Clone, Copy)]
pub struct NewComment<'a> {
    pub body: &'a str,
    pub path: Option<&'a str>,
    pub line: Option<u32>,
    pub side: Option<&'a str>,
    pub commit_id: Option<&'a str>,
}

/// 新建 PR 的输入（写闭环终点）。
#[derive(Debug, Clone, Copy)]
pub struct NewPullRequest<'a> {
    pub title: &'a str,
    pub body: Option<&'a str>,
    pub base: &'a str,
    pub head: &'a str,
}

/// 写回 GitHub 后的评论形状。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PostedComment {
    #[serde(default)]
    pub id: Option<u64>,
    #[serde(default)]
    pub html_url: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub line: Option<u32>,
    pub body: String,
}

/// GitHub REST 的最小可注入接口。
///
/// 每个方法都显式收 `token`：token 的生命周期属于调用方（API 层按工作区解封），
/// 这里不缓存凭据。契约测试实现这个 trait 就能完全离网。
#[async_trait::async_trait]
pub trait GitHubApi: Send + Sync + fmt::Debug {
    async fn viewer(&self, token: &str) -> Result<Viewer, CodingError>;

    async fn list_pull_requests(
        &self,
        token: &str,
        repo: &RepoSlug,
        state: &str,
        limit: usize,
    ) -> Result<Vec<PullRequest>, CodingError>;

    async fn pull_request(
        &self,
        token: &str,
        repo: &RepoSlug,
        number: u64,
    ) -> Result<PullRequest, CodingError>;

    async fn pull_request_files(
        &self,
        token: &str,
        repo: &RepoSlug,
        number: u64,
    ) -> Result<Vec<PullRequestFile>, CodingError>;

    async fn review_comments(
        &self,
        token: &str,
        repo: &RepoSlug,
        number: u64,
    ) -> Result<Vec<ReviewComment>, CodingError>;

    async fn check_runs(
        &self,
        token: &str,
        repo: &RepoSlug,
        sha: &str,
    ) -> Result<CheckRuns, CodingError>;

    async fn create_comment(
        &self,
        token: &str,
        repo: &RepoSlug,
        number: u64,
        input: NewComment<'_>,
    ) -> Result<PostedComment, CodingError>;

    /// 新建 PR。默认实现显式失败：只读传输（如契约测试的假实现）不该假装支持。
    async fn create_pull_request(
        &self,
        _token: &str,
        _repo: &RepoSlug,
        _input: NewPullRequest<'_>,
    ) -> Result<PullRequest, CodingError> {
        Err(CodingError::Unavailable(
            "当前 GitHub 客户端不支持创建 PR".to_owned(),
        ))
    }
}

/// 取 token 的抽象：PAT 连接（当前）与 GitHub App 安装 token（后续）共用同一套
/// clone / push 代码。实现方负责短期凭据的获取与刷新，**不得**把 token 打进日志。
#[async_trait::async_trait]
pub trait GitHubTokenProvider: Send + Sync + fmt::Debug {
    async fn token(&self, repo: &RepoSlug) -> Result<String, CodingError>;
}

/// PR 列表允许的 `state` 取值。未知值按 400 拒绝，不静默发上游。
pub fn validate_pr_state(raw: &str) -> Result<&str, CodingError> {
    match raw {
        "open" | "closed" | "all" => Ok(raw),
        other => Err(CodingError::InvalidRequest(format!(
            "state 只能是 open / closed / all，收到 {other}"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_slug_accepts_github_shaped_names() {
        let repo = RepoSlug::parse("roost-infra/roostbot.rs").expect("合法仓库");
        assert_eq!(repo.owner(), "roost-infra");
        assert_eq!(repo.name(), "roostbot.rs");
        assert_eq!(repo.as_string(), "roost-infra/roostbot.rs");
    }

    #[test]
    fn repo_slug_rejects_path_tricks() {
        for raw in [
            "", "owner", "owner/", "/repo", "owner/..", "../repo", "a/b/c",
        ] {
            assert!(RepoSlug::parse(raw).is_err(), "{raw} 应该被拒绝");
        }
    }

    #[test]
    fn check_state_is_conservative() {
        let failing = CheckRun {
            name: "ci".to_owned(),
            status: "completed".to_owned(),
            conclusion: Some("failure".to_owned()),
            details_url: None,
            html_url: None,
        };
        assert_eq!(
            CheckRuns::from_checks(1, vec![failing]).state,
            "failure",
            "任一失败即 failure"
        );
        assert_eq!(
            CheckRuns::from_checks(0, Vec::new()).state,
            "neutral",
            "没有 check 不能伪装成 success"
        );
    }
}

//! 注册给 agent 的两个 GitHub 工具。
//!
//! - [`GitHubPullRequestTool`]（`github_pr_read`）：列 PR / 读详情 / 读 diff /
//!   读 review 评论 / 读 CI 状态。只读 + 网络，可并行。
//! - [`GitHubCommentTool`]（`github_pr_comment`）：把评论写回 GitHub。
//!   对外发送且不可撤回，声明 `IRREVERSIBLE`（审批门据此要求人工确认）。
//!
//! 两者都显式接收 `repo`：一个工作区可以连多个仓库。PAT 连接的可见范围由
//! GitHub token 决定；App 连接由部署的受信 installation + 工作区 `meta.repos`
//! 收窄，工具调用与 REST 路径用**同一份 [`RepoScope`]**（空 = 不限制），
//! 不能只靠"token 在 GitHub 侧的范围"——同一个 installation token 能看到该
//! 安装下的全部仓库，模型必须不能绕过工作区的仓库范围。

use std::fmt;
use std::fmt::Write as _;
use std::sync::Arc;

use async_trait::async_trait;
use roostbot_agent::tool::{Tool, ToolCtx, ToolEffects, ToolError, ToolOutput, ToolSpec};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::{CodingError, GitHubApi, NewComment, RepoSlug};

/// 只读工具的注册名。
pub const GITHUB_PULL_REQUEST_TOOL: &str = "github_pr_read";
/// 写评论工具的注册名。
pub const GITHUB_COMMENT_TOOL: &str = "github_pr_comment";

/// 工作区 GitHub 连接的仓库范围。
///
/// 空 = 不限制（PAT，或 installation 装了全部仓库）；非空时只允许列出的
/// `owner/repo`（大小写不敏感，与 GitHub 的仓库名口径一致）。REST 路径与
/// agent 工具共用这一份规则：agent 不能通过 `repo` 参数绕出工作区范围。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoScope {
    allowed: Vec<String>,
}

impl RepoScope {
    #[must_use]
    pub fn new(allowed: impl IntoIterator<Item = String>) -> Self {
        let mut scope = Self::default();
        for repo in allowed {
            let repo = repo.trim();
            if !repo.is_empty() && !scope.allows_slug(repo) {
                scope.allowed.push(repo.to_owned());
            }
        }
        scope
    }

    /// 空范围 = 不限制。
    #[must_use]
    pub fn is_unrestricted(&self) -> bool {
        self.allowed.is_empty()
    }

    #[must_use]
    pub fn allows(&self, repo: &RepoSlug) -> bool {
        // 空范围 = 不限制（PAT / installation 全仓）：必须先短路，否则
        // `allows_slug` 在空列表上恒为 false，会把正常连接全部拒掉。
        self.is_unrestricted() || self.allows_slug(&repo.as_string())
    }

    fn allows_slug(&self, repo: &str) -> bool {
        let repo = repo.trim();
        self.allowed
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(repo))
    }
}

/// `repo` 不在工作区连接范围内时拒绝，错误码与 REST 路径的 409
/// `github_not_connected` 语义对齐（工具面不能直接回 HTTP，用 coded error）。
fn ensure_repo_in_scope(scope: &RepoScope, repo: &RepoSlug) -> Result<(), ToolError> {
    if scope.allows(repo) {
        return Ok(());
    }
    Err(ToolError::Coded {
        code: "github_repo_out_of_scope".to_owned(),
        message: format!(
            "仓库 {} 不在这个工作区的 GitHub 安装范围内",
            repo.as_string()
        ),
    })
}

const READ_DESCRIPTION: &str = "\
读取 GitHub 仓库的 Pull Request（只读）。

action:
- list：列出 PR（可按 state=open/closed/all 过滤，默认 open）
- get：读单个 PR 的标题、分支、正文与链接
- diff：读 PR 改动的文件列表与 unified patch（含新增/删除行数）
- comments：读 PR 的 review 评论（行内评论带 path/line/side）
- checks：读 PR 头提交的 CI 状态

repo 用 owner/repo。get/diff/comments/checks 必须给 number。
GitHub 是 PR 与评论的 source of truth；不要凭记忆编造评论内容。\
";

const COMMENT_DESCRIPTION: &str = "\
在 GitHub PR 上写一条评论（会真实发到 GitHub，不可撤回）。

给 path + line 时是行内评论（line 是 diff 右侧的新文件行号，side 默认 RIGHT）；
不给 path/line 时是 PR 会话评论。body 必填。

这是对外发送动作，调用前会要求人工批准；批准后才会发到 GitHub。\
";

/// `github_pr_read` 的 action。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestAction {
    List,
    Get,
    Diff,
    Comments,
    Checks,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct PullRequestArgs {
    /// 操作：list / get / diff / comments / checks。
    pub action: PullRequestAction,
    /// 仓库（owner/repo）。
    pub repo: String,
    /// PR 编号；除 list 外必填。
    #[serde(default)]
    pub number: Option<u64>,
    /// list 的状态过滤：open / closed / all。
    #[serde(default)]
    pub state: Option<String>,
    /// list 返回条数（默认 20，最多 100）。
    #[serde(default)]
    pub limit: Option<usize>,
}

/// 只读 GitHub PR 工具。
pub struct GitHubPullRequestTool {
    api: Arc<dyn GitHubApi>,
    token: String,
    repo_scope: RepoScope,
}

impl GitHubPullRequestTool {
    #[must_use]
    pub fn new(api: Arc<dyn GitHubApi>, token: impl Into<String>) -> Self {
        Self {
            api,
            token: token.into(),
            repo_scope: RepoScope::default(),
        }
    }

    /// 收窄到工作区连接允许的仓库；不调用 = 不限制（PAT / installation 全仓）。
    #[must_use]
    pub fn with_repo_scope(mut self, scope: RepoScope) -> Self {
        self.repo_scope = scope;
        self
    }
}

impl fmt::Debug for GitHubPullRequestTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitHubPullRequestTool")
            .field("api", &self.api)
            .field("token", &"<redacted>")
            .field("repo_scope", &self.repo_scope)
            .finish()
    }
}

#[async_trait]
impl Tool for GitHubPullRequestTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<PullRequestArgs>(GITHUB_PULL_REQUEST_TOOL, READ_DESCRIPTION)
    }

    fn effects(&self) -> ToolEffects {
        ToolEffects::READ_ONLY.union(ToolEffects::NETWORK)
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let args: PullRequestArgs = serde_json::from_value(args)
            .map_err(|err| ToolError::InvalidArgs(format!("参数不符合 schema: {err}")))?;
        let repo = RepoSlug::parse(&args.repo).map_err(tool_error)?;
        ensure_repo_in_scope(&self.repo_scope, &repo)?;
        let token = self.token.as_str();

        match args.action {
            PullRequestAction::List => {
                let state = args.state.as_deref().unwrap_or("open");
                let limit = args.limit.unwrap_or(20).clamp(1, 100);
                let prs = self
                    .api
                    .list_pull_requests(token, &repo, state, limit)
                    .await
                    .map_err(tool_error)?;
                let mut content = format!("{repo} 的 PR（state={state}，{} 条）：", prs.len());
                if prs.is_empty() {
                    content.push_str("\n（没有匹配的 PR）");
                }
                for pr in &prs {
                    write!(
                        content,
                        "\n- #{} [{}] {} — @{} ({})",
                        pr.number,
                        if pr.draft { "draft" } else { pr.state.as_str() },
                        pr.title,
                        pr.author.as_deref().unwrap_or("unknown"),
                        pr.html_url
                    )
                    .expect("写入 String 不会失败");
                }
                Ok(ToolOutput::text(content).with_artifact(json!({
                    "kind": "github_pr_list",
                    "repo": repo.as_string(),
                    "state": state,
                    "pull_requests": prs,
                })))
            }
            PullRequestAction::Get => {
                let number = required_number(args.number)?;
                let pr = self
                    .api
                    .pull_request(token, &repo, number)
                    .await
                    .map_err(tool_error)?;
                let body = pr
                    .body
                    .as_deref()
                    .map(|body| truncate(body, 4_000))
                    .unwrap_or_default();
                let content = format!(
                    "#{} {}\nstate: {}{}\n分支: {} -> {}\nhead: {}\nURL: {}\n\n{}",
                    pr.number,
                    pr.title,
                    pr.state,
                    if pr.draft { " (draft)" } else { "" },
                    pr.head_ref,
                    pr.base_ref,
                    pr.head_sha,
                    pr.html_url,
                    body
                );
                Ok(ToolOutput::text(content).with_artifact(json!({
                    "kind": "github_pr",
                    "repo": repo.as_string(),
                    "pull_request": pr,
                })))
            }
            PullRequestAction::Diff => {
                let number = required_number(args.number)?;
                let files = self
                    .api
                    .pull_request_files(token, &repo, number)
                    .await
                    .map_err(tool_error)?;
                let mut content = format!("{repo}#{number} 改动 {} 个文件：", files.len());
                for file in &files {
                    write!(
                        content,
                        "\n- {} [{}] +{} -{}",
                        file.path, file.status, file.additions, file.deletions
                    )
                    .expect("写入 String 不会失败");
                }
                if files.iter().any(|file| file.patch.is_none()) {
                    content.push_str("\n（部分文件没有 patch：二进制或改动过大）");
                }
                Ok(ToolOutput::text(content).with_artifact(json!({
                    "kind": "github_pr_diff",
                    "repo": repo.as_string(),
                    "number": number,
                    "files": files,
                })))
            }
            PullRequestAction::Comments => {
                let number = required_number(args.number)?;
                let comments = self
                    .api
                    .review_comments(token, &repo, number)
                    .await
                    .map_err(tool_error)?;
                let mut content = format!("{repo}#{number} 的 review 评论 {} 条：", comments.len());
                for comment in &comments {
                    let location = match (&comment.path, comment.line) {
                        (Some(path), Some(line)) => format!("{path}:{line}"),
                        (Some(path), None) => path.clone(),
                        _ => "(会话评论)".to_owned(),
                    };
                    write!(
                        content,
                        "\n- {location} @{}: {}",
                        comment.author.as_deref().unwrap_or("unknown"),
                        truncate(&comment.body, 500)
                    )
                    .expect("写入 String 不会失败");
                }
                Ok(ToolOutput::text(content).with_artifact(json!({
                    "kind": "github_pr_comments",
                    "repo": repo.as_string(),
                    "number": number,
                    "comments": comments,
                })))
            }
            PullRequestAction::Checks => {
                let number = required_number(args.number)?;
                let pr = self
                    .api
                    .pull_request(token, &repo, number)
                    .await
                    .map_err(tool_error)?;
                let checks = self
                    .api
                    .check_runs(token, &repo, &pr.head_sha)
                    .await
                    .map_err(tool_error)?;
                let mut content = format!(
                    "{repo}#{number} CI: {}（{} 个 check）",
                    checks.state, checks.total_count
                );
                for check in &checks.checks {
                    write!(
                        content,
                        "\n- {}: {}{}",
                        check.name,
                        check.status,
                        check
                            .conclusion
                            .as_deref()
                            .map(|value| format!(" / {value}"))
                            .unwrap_or_default()
                    )
                    .expect("写入 String 不会失败");
                }
                Ok(ToolOutput::text(content).with_artifact(json!({
                    "kind": "github_pr_checks",
                    "repo": repo.as_string(),
                    "number": number,
                    "checks": checks,
                })))
            }
        }
    }
}

/// `github_pr_comment` 的参数。
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct CommentArgs {
    /// 仓库（owner/repo）。
    pub repo: String,
    /// PR 编号。
    pub number: u64,
    /// 评论正文。
    pub body: String,
    /// 行内评论的文件路径；给 path 时必须同时给 line。
    #[serde(default)]
    pub path: Option<String>,
    /// 行内评论的新文件行号（diff 右侧）。
    #[serde(default)]
    pub line: Option<u32>,
    /// 行内评论的 side：RIGHT（默认）/ LEFT。
    #[serde(default)]
    pub side: Option<String>,
    /// 可选：PR 头提交 sha；不传时由客户端现查。
    #[serde(default)]
    pub commit_id: Option<String>,
}

/// 写回 GitHub 评论的工具。
pub struct GitHubCommentTool {
    api: Arc<dyn GitHubApi>,
    token: String,
    repo_scope: RepoScope,
}

impl GitHubCommentTool {
    #[must_use]
    pub fn new(api: Arc<dyn GitHubApi>, token: impl Into<String>) -> Self {
        Self {
            api,
            token: token.into(),
            repo_scope: RepoScope::default(),
        }
    }

    /// 收窄到工作区连接允许的仓库；不调用 = 不限制（PAT / installation 全仓）。
    #[must_use]
    pub fn with_repo_scope(mut self, scope: RepoScope) -> Self {
        self.repo_scope = scope;
        self
    }
}

impl fmt::Debug for GitHubCommentTool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitHubCommentTool")
            .field("api", &self.api)
            .field("token", &"<redacted>")
            .field("repo_scope", &self.repo_scope)
            .finish()
    }
}

#[async_trait]
impl Tool for GitHubCommentTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<CommentArgs>(GITHUB_COMMENT_TOOL, COMMENT_DESCRIPTION)
    }

    /// 对外发送且不可撤回：审批门会要求人工确认，同回合不能并行。
    fn effects(&self) -> ToolEffects {
        ToolEffects::NETWORK
            .union(ToolEffects::IRREVERSIBLE)
            .union(ToolEffects::SERIAL)
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let args: CommentArgs = serde_json::from_value(args)
            .map_err(|err| ToolError::InvalidArgs(format!("参数不符合 schema: {err}")))?;
        let repo = RepoSlug::parse(&args.repo).map_err(tool_error)?;
        ensure_repo_in_scope(&self.repo_scope, &repo)?;
        let side = match args.side.as_deref() {
            None => None,
            Some("RIGHT" | "LEFT") => args.side.as_deref(),
            Some(other) => {
                return Err(ToolError::InvalidArgs(format!(
                    "side 只能是 LEFT / RIGHT，收到 {other}"
                )));
            }
        };
        let posted = self
            .api
            .create_comment(
                &self.token,
                &repo,
                args.number,
                NewComment {
                    body: &args.body,
                    path: args.path.as_deref(),
                    line: args.line,
                    side,
                    commit_id: args.commit_id.as_deref(),
                },
            )
            .await
            .map_err(tool_error)?;
        let link = posted.html_url.as_deref().unwrap_or("(上游未返回链接)");
        Ok(
            ToolOutput::text(format!("已写回 GitHub：{link}")).with_artifact(json!({
                "kind": "github_pr_comment",
                "repo": repo.as_string(),
                "number": args.number,
                "comment": posted,
            })),
        )
    }
}

fn required_number(number: Option<u64>) -> Result<u64, ToolError> {
    match number {
        Some(number) if number > 0 => Ok(number),
        _ => Err(ToolError::InvalidArgs(
            "get/diff/comments/checks 需要大于 0 的 number".to_owned(),
        )),
    }
}

fn tool_error(err: CodingError) -> ToolError {
    match err {
        CodingError::InvalidRepo(message) | CodingError::InvalidRequest(message) => {
            ToolError::InvalidArgs(message)
        }
        CodingError::NotFound => ToolError::NotFound("GitHub 仓库 / PR 不存在".to_owned()),
        CodingError::Conflict(message) => ToolError::Coded {
            code: "coding_conflict".to_owned(),
            message,
        },
        CodingError::NotConnected => ToolError::Coded {
            code: "github_not_connected".to_owned(),
            message: "这个工作区还没有连接 GitHub".to_owned(),
        },
        CodingError::Unauthorized => ToolError::Coded {
            code: "github_unauthorized".to_owned(),
            message: "GitHub token 无效或已过期".to_owned(),
        },
        CodingError::Forbidden(message) => ToolError::Coded {
            code: "github_forbidden".to_owned(),
            message,
        },
        CodingError::RateLimited { retry_after_secs } => ToolError::Coded {
            code: "github_rate_limited".to_owned(),
            message: format!("GitHub 上游限流，{retry_after_secs} 秒后重试"),
        },
        CodingError::Unavailable(message)
        | CodingError::InvalidResponse(message)
        | CodingError::AppConfig(message) => ToolError::Coded {
            code: "github_unavailable".to_owned(),
            message,
        },
        CodingError::LocalUnavailable(message) | CodingError::LocalInternal(message) => {
            ToolError::Coded {
                code: "coding_local_unavailable".to_owned(),
                message,
            }
        }
    }
}

fn truncate(text: &str, max: usize) -> String {
    let mut out = text.chars().take(max).collect::<String>();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CheckRuns, PostedComment, PullRequest, PullRequestFile, ReviewComment, Viewer};
    use std::sync::Mutex;

    #[derive(Debug, Default)]
    struct FakeApi {
        posted: Mutex<Vec<String>>,
    }

    #[async_trait]
    impl GitHubApi for FakeApi {
        async fn viewer(&self, _token: &str) -> Result<Viewer, CodingError> {
            Ok(Viewer {
                login: "alice".to_owned(),
            })
        }

        async fn list_pull_requests(
            &self,
            _token: &str,
            _repo: &RepoSlug,
            _state: &str,
            _limit: usize,
        ) -> Result<Vec<PullRequest>, CodingError> {
            Ok(vec![PullRequest {
                number: 7,
                title: "Add coding".to_owned(),
                state: "open".to_owned(),
                draft: false,
                author: Some("alice".to_owned()),
                body: None,
                head_ref: "feat".to_owned(),
                head_sha: "abc".to_owned(),
                base_ref: "main".to_owned(),
                html_url: "https://github.com/o/r/pull/7".to_owned(),
                created_at: None,
                updated_at: None,
                merged_at: None,
            }])
        }

        async fn pull_request(
            &self,
            _token: &str,
            _repo: &RepoSlug,
            number: u64,
        ) -> Result<PullRequest, CodingError> {
            self.list_pull_requests("", &RepoSlug::parse("o/r").expect("repo"), "open", 1)
                .await?
                .into_iter()
                .find(|pr| pr.number == number)
                .ok_or(CodingError::NotFound)
        }

        async fn pull_request_files(
            &self,
            _token: &str,
            _repo: &RepoSlug,
            _number: u64,
        ) -> Result<Vec<PullRequestFile>, CodingError> {
            Ok(vec![PullRequestFile {
                path: "src/lib.rs".to_owned(),
                previous_path: None,
                status: "modified".to_owned(),
                additions: 1,
                deletions: 1,
                changes: 2,
                patch: Some("@@ -1 +1 @@".to_owned()),
            }])
        }

        async fn review_comments(
            &self,
            _token: &str,
            _repo: &RepoSlug,
            _number: u64,
        ) -> Result<Vec<ReviewComment>, CodingError> {
            Ok(Vec::new())
        }

        async fn check_runs(
            &self,
            _token: &str,
            _repo: &RepoSlug,
            _sha: &str,
        ) -> Result<CheckRuns, CodingError> {
            Ok(CheckRuns::from_checks(0, Vec::new()))
        }

        async fn create_comment(
            &self,
            _token: &str,
            _repo: &RepoSlug,
            _number: u64,
            input: NewComment<'_>,
        ) -> Result<PostedComment, CodingError> {
            self.posted.lock().expect("锁").push(input.body.to_owned());
            Ok(PostedComment {
                id: Some(1),
                html_url: Some("https://github.com/o/r/pull/7#c1".to_owned()),
                path: input.path.map(str::to_owned),
                line: input.line,
                body: input.body.to_owned(),
            })
        }
    }

    fn ctx() -> ToolCtx {
        ToolCtx {
            thread_id: roostbot_core::ThreadId::now(),
            run_id: roostbot_core::RunId::now(),
            call_id: "call-1".to_owned(),
            turn_id: None,
            preapproved: false,
        }
    }

    #[tokio::test]
    async fn list_returns_artifact_and_readable_text() {
        let tool = GitHubPullRequestTool::new(Arc::new(FakeApi::default()), "token");
        let output = tool
            .call(&ctx(), json!({"action": "list", "repo": "o/r"}))
            .await
            .expect("工具应成功");
        assert!(output.content.contains("#7"));
        assert_eq!(output.artifact.expect("artifact")["kind"], "github_pr_list");
    }

    #[tokio::test]
    async fn comment_requires_approval_by_effects() {
        let tool = GitHubCommentTool::new(Arc::new(FakeApi::default()), "token");
        assert!(tool.effects().requires_approval(), "对外发送要审批");
        assert!(!tool.effects().supports_parallel(), "写评论不能并行");
    }

    #[tokio::test]
    async fn comment_is_forwarded_to_api() {
        let api = Arc::new(FakeApi::default());
        let api_dyn: Arc<dyn GitHubApi> = api.clone();
        let tool = GitHubCommentTool::new(api_dyn, "token");
        let output = tool
            .call(
                &ctx(),
                json!({
                    "repo": "o/r",
                    "number": 7,
                    "body": "请补测试",
                    "path": "src/lib.rs",
                    "line": 3,
                }),
            )
            .await
            .expect("工具应成功");
        assert_eq!(api.posted.lock().expect("锁").as_slice(), ["请补测试"]);
        assert_eq!(
            output.artifact.expect("artifact")["comment"]["path"],
            "src/lib.rs"
        );
    }

    #[test]
    fn repo_scope_is_case_insensitive_and_empty_is_unrestricted() {
        let unrestricted = RepoScope::default();
        assert!(unrestricted.is_unrestricted());
        assert!(unrestricted.allows(&RepoSlug::parse("any/repo").expect("repo")));

        let scope = RepoScope::new([
            " Acme/App ".to_owned(),
            "acme/app".to_owned(),
            String::new(),
        ]);
        assert!(!scope.is_unrestricted());
        assert!(scope.allows(&RepoSlug::parse("acme/app").expect("repo")));
        assert!(scope.allows(&RepoSlug::parse("ACME/APP").expect("repo")));
        assert!(!scope.allows(&RepoSlug::parse("acme/other").expect("repo")));
    }

    #[tokio::test]
    async fn read_tool_rejects_repo_outside_workspace_scope() {
        let tool = GitHubPullRequestTool::new(Arc::new(FakeApi::default()), "token")
            .with_repo_scope(RepoScope::new(["o/r".to_owned()]));

        tool.call(&ctx(), json!({"action": "list", "repo": "O/R"}))
            .await
            .expect("范围内（大小写不敏感）应成功");

        let err = tool
            .call(&ctx(), json!({"action": "list", "repo": "o/other"}))
            .await
            .expect_err("范围外的仓库必须拒绝");
        match err {
            ToolError::Coded { code, .. } => assert_eq!(code, "github_repo_out_of_scope"),
            other => panic!("非预期的错误形状: {other:?}"),
        }
    }

    #[tokio::test]
    async fn comment_tool_rejects_repo_outside_workspace_scope() {
        let api = Arc::new(FakeApi::default());
        let api_dyn: Arc<dyn GitHubApi> = api.clone();
        let tool = GitHubCommentTool::new(api_dyn, "token")
            .with_repo_scope(RepoScope::new(["o/r".to_owned()]));
        let err = tool
            .call(
                &ctx(),
                json!({"repo": "o/other", "number": 7, "body": "不应发出"}),
            )
            .await
            .expect_err("范围外的仓库必须拒绝");
        match err {
            ToolError::Coded { code, .. } => assert_eq!(code, "github_repo_out_of_scope"),
            other => panic!("非预期的错误形状: {other:?}"),
        }
        assert!(
            api.posted.lock().expect("锁").is_empty(),
            "范围外不能把评论发到 GitHub"
        );
    }
}

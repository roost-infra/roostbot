//! Coding / GitHub 连接器的 HTTP 面（issue #181）。
//!
//! 全部挂在 workspace 下：工作区是授权边界，token 也按工作区存。
//! 形状：
//!
//! - `GET|PUT|DELETE /coding/github/connection`：连接状态 / 连接 / 断开；
//!   `PUT` 的 `token` 是 PAT fallback，`mode=app` + `installation_id` / `repo`
//!   走 GitHub App 安装（#340）；
//! - `GET  /coding/github/repos/{owner}/{repo}/pull-requests`：列 PR；
//! - `GET  .../pull-requests/{number}`：PR 详情 + diff 文件 + review 评论 + CI；
//! - `POST .../pull-requests/{number}/comments`：评论写回 GitHub；
//! - `POST .../pull-requests/{number}/task`：把 PR + 评论交给工作区里的 agent。
//!
//! 响应里没有 token，也没有上游的原始错误体（只保留可读 message）。

use std::path::PathBuf;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use roostbot_coding::git::{
    CleanupResult, CloneResult, CommitResult, GitWorkspace, PushResult, RepoStatus, WorktreeResult,
};
use roostbot_coding::{
    CheckRuns, GitHubTokenProvider, NewComment, NewPullRequest, PullRequest, PullRequestFile,
    RepoSlug, ReviewComment, validate_pr_state,
};
use roostbot_core::{ThreadId, WorkspaceId};
use serde::{Deserialize, Serialize};

use crate::auth::Principal;
use crate::coding;
use crate::error::ApiError;
use crate::routes::workspaces::workspace_for;
use crate::routes::{Module, Route, route};
use crate::state::AppState;
use crate::turn::{StartTurn, start_turn};

pub const ROUTES: &[Route] = &[
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/coding/github/connection",
        || get(get_connection),
    ),
    route(
        Method::PUT,
        "/api/v1/workspaces/{workspace_id}/coding/github/connection",
        || put(put_connection),
    ),
    route(
        Method::DELETE,
        "/api/v1/workspaces/{workspace_id}/coding/github/connection",
        || delete(delete_connection),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/coding/github/repos/{owner}/{repo}/pull-requests",
        || get(list_pull_requests),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/coding/github/repos/{owner}/{repo}/pull-requests/{number}",
        || get(get_pull_request),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/coding/github/repos/{owner}/{repo}/pull-requests/{number}/comments",
        || post(create_comment),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/coding/github/repos/{owner}/{repo}/pull-requests/{number}/task",
        || post(start_task),
    ),
    // ---- 写闭环（issue #340）：clone / worktree / commit / push / PR ----
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/coding/repos/{owner}/{repo}/clone",
        || post(clone_repo),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/coding/repos/{owner}/{repo}/worktrees",
        || post(create_worktree),
    ),
    route(
        Method::DELETE,
        "/api/v1/workspaces/{workspace_id}/coding/repos/{owner}/{repo}/worktrees",
        || delete(cleanup_worktree),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/coding/repos/{owner}/{repo}/commit",
        || post(commit),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/coding/repos/{owner}/{repo}/push",
        || post(push),
    ),
    route(
        Method::POST,
        "/api/v1/workspaces/{workspace_id}/coding/repos/{owner}/{repo}/pull-requests",
        || post(open_pull_request),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/coding/repos/{owner}/{repo}/status",
        || get(repo_status),
    ),
];

/// 本模块的路由集合（[`crate::packs::core`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

const DEFAULT_LIMIT: usize = 20;
const MAX_LIMIT: usize = 100;

#[derive(Deserialize)]
pub struct ConnectBody {
    /// GitHub token（fine-grained PAT / OAuth / 安装 token）。
    #[serde(default)]
    pub token: Option<String>,
    /// `pat`（默认，兼容旧请求）或 `app`。
    #[serde(default)]
    pub mode: Option<String>,
    /// App 模式：installation id。与 `repo` 至少给一个。
    #[serde(default)]
    pub installation_id: Option<u64>,
    /// App 模式：`owner/repo`；给了就校验 installation 对该仓库的权限并记范围。
    #[serde(default)]
    pub repo: Option<String>,
}

/// 手写 `Debug`：token 是凭据，不能进日志。
impl std::fmt::Debug for ConnectBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectBody")
            .field("token", &"<redacted>")
            .field("mode", &self.mode)
            .field("installation_id", &self.installation_id)
            .field("repo", &self.repo)
            .finish()
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct ListQuery {
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize)]
pub struct CommentBody {
    pub body: String,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub line: Option<u32>,
    #[serde(default)]
    pub side: Option<String>,
    #[serde(default)]
    pub commit_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct TaskBody {
    pub thread_id: String,
    #[serde(default)]
    pub instructions: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ConnectionView {
    pub connected: bool,
    pub workspace_id: WorkspaceId,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    /// `pat` / `app`；未连接时不返回。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct PullRequestList {
    pub repo: String,
    pub state: String,
    pub pull_requests: Vec<PullRequest>,
}

#[derive(Debug, Serialize)]
pub struct PullRequestDetail {
    pub repo: String,
    pub pull_request: PullRequest,
    pub files: Vec<PullRequestFile>,
    pub comments: Vec<ReviewComment>,
    pub checks: CheckRuns,
}

#[derive(Debug, Serialize)]
pub struct CommentView {
    pub repo: String,
    pub number: u64,
    pub comment: roostbot_coding::PostedComment,
}

#[derive(Debug, Serialize)]
pub struct TaskView {
    pub repo: String,
    pub number: u64,
    pub run_id: String,
    pub turn_id: String,
    pub comments_included: usize,
}

// ---------------------------------------------------------------- 写闭环形状

#[derive(Debug, Deserialize)]
pub struct WorktreeBody {
    pub task_id: String,
    /// 缺省 `HEAD`（clone 后的默认分支）。
    #[serde(default)]
    pub base_ref: Option<String>,
    /// 可配置分支名；必须以 `roostbot/` 开头。
    #[serde(default)]
    pub branch: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CommitBody {
    pub worktree: String,
    pub message: String,
    /// 省略 = 提交全部改动；显式空数组按 400 拒绝。
    #[serde(default)]
    pub paths: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
pub struct PushBody {
    pub worktree: String,
}

#[derive(Debug, Deserialize)]
pub struct CleanupBody {
    pub worktree: String,
}

#[derive(Debug, Deserialize)]
pub struct PullRequestBody {
    pub title: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub head: Option<String>,
    /// 没给 `head` 时从任务 worktree 的当前分支推导。
    #[serde(default)]
    pub worktree: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CloneView {
    pub repo: String,
    #[serde(flatten)]
    pub result: CloneResult,
}

#[derive(Debug, Serialize)]
pub struct WorktreeView {
    pub repo: String,
    #[serde(flatten)]
    pub result: WorktreeResult,
}

#[derive(Debug, Serialize)]
pub struct CommitView {
    pub repo: String,
    pub worktree: String,
    #[serde(flatten)]
    pub result: CommitResult,
}

#[derive(Debug, Serialize)]
pub struct PushView {
    pub repo: String,
    pub worktree: String,
    #[serde(flatten)]
    pub result: PushResult,
}

#[derive(Debug, Serialize)]
pub struct CleanupView {
    pub repo: String,
    pub worktree: String,
    #[serde(flatten)]
    pub result: CleanupResult,
}

#[derive(Debug, Serialize)]
pub struct StatusView {
    pub repo: String,
    #[serde(flatten)]
    pub status: RepoStatus,
}

#[derive(Debug, Serialize)]
pub struct CreatedPullRequest {
    pub repo: String,
    pub number: u64,
    pub url: String,
    pub title: String,
    pub base: String,
    pub head: String,
}

fn repo(owner: &str, name: &str) -> Result<RepoSlug, ApiError> {
    RepoSlug::parse(&format!("{owner}/{name}")).map_err(ApiError::from)
}

fn number(raw: &str) -> Result<u64, ApiError> {
    raw.parse::<u64>()
        .ok()
        .filter(|number| *number > 0)
        .ok_or_else(|| ApiError::BadRequest("PR 编号必须是正整数".to_owned()))
}

fn parse_state(raw: Option<&str>) -> Result<&str, ApiError> {
    let state = raw.unwrap_or("open");
    validate_pr_state(state).map_err(ApiError::from)
}

fn connection_view(
    workspace_id: WorkspaceId,
    connected: bool,
    login: Option<String>,
    mode: Option<&str>,
) -> ConnectionView {
    ConnectionView {
        connected,
        workspace_id,
        login,
        mode: mode.map(str::to_owned),
    }
}

/// `GET /api/v1/workspaces/{workspace_id}/coding/github/connection`
pub async fn get_connection(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw_ws): AxumPath<String>,
) -> Result<Json<ConnectionView>, ApiError> {
    let ws = workspace_for(&state, &principal, &raw_ws).await?;
    let connection = coding::connection(&state, &principal.user_id, ws.id).await?;
    let login = connection
        .as_ref()
        .and_then(|connection| connection.login().map(str::to_owned));
    let mode = connection
        .as_ref()
        .map(|connection| connection.mode().as_str());
    Ok(Json(connection_view(
        ws.id,
        connection.is_some(),
        login,
        mode,
    )))
}

/// `PUT /api/v1/workspaces/{workspace_id}/coding/github/connection`
pub async fn put_connection(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw_ws): AxumPath<String>,
    Json(body): Json<ConnectBody>,
) -> Result<Json<ConnectionView>, ApiError> {
    let ws = workspace_for(&state, &principal, &raw_ws).await?;
    let mode = body.mode.as_deref();
    let app_requested = mode == Some("app")
        || (mode.is_none() && (body.installation_id.is_some() || body.repo.is_some()));
    if app_requested {
        let repo = body
            .repo
            .as_deref()
            .map(RepoSlug::parse)
            .transpose()
            .map_err(ApiError::from)?;
        let viewer = coding::connect_app(
            &state,
            &principal.user_id,
            ws.id,
            body.installation_id,
            repo.as_ref(),
        )
        .await?;
        return Ok(Json(connection_view(
            ws.id,
            true,
            Some(viewer.login),
            Some("app"),
        )));
    }
    if mode.is_some_and(|mode| mode != "pat") {
        return Err(ApiError::BadRequest("mode 只能是 pat 或 app".to_owned()));
    }
    let token = body
        .token
        .as_deref()
        .filter(|token| !token.trim().is_empty())
        .ok_or_else(|| {
            ApiError::BadRequest(
                "pat 模式需要 token（或改用 mode=app + installation_id/repo）".to_owned(),
            )
        })?;
    let viewer = coding::connect(&state, &principal.user_id, ws.id, token).await?;
    Ok(Json(connection_view(
        ws.id,
        true,
        Some(viewer.login),
        Some("pat"),
    )))
}

/// `DELETE /api/v1/workspaces/{workspace_id}/coding/github/connection`
pub async fn delete_connection(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw_ws): AxumPath<String>,
) -> Result<Json<ConnectionView>, ApiError> {
    let ws = workspace_for(&state, &principal, &raw_ws).await?;
    coding::disconnect(&state, &principal.user_id, ws.id).await?;
    Ok(Json(connection_view(ws.id, false, None, None)))
}

/// `GET .../repos/{owner}/{repo}/pull-requests`
pub async fn list_pull_requests(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, owner, name)): AxumPath<(String, String, String)>,
    Query(query): Query<ListQuery>,
) -> Result<Json<PullRequestList>, ApiError> {
    let ws = workspace_for(&state, &principal, &raw_ws).await?;
    let repo = repo(&owner, &name)?;
    let pr_state = parse_state(query.state.as_deref())?;
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let connection =
        coding::require_connection_for_repo(&state, &principal.user_id, ws.id, &repo).await?;
    let pull_requests = state
        .github_api
        .list_pull_requests(connection.token(), &repo, pr_state, limit)
        .await?;
    Ok(Json(PullRequestList {
        repo: repo.as_string(),
        state: pr_state.to_owned(),
        pull_requests,
    }))
}

/// `GET .../repos/{owner}/{repo}/pull-requests/{number}`
pub async fn get_pull_request(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, owner, name, raw_number)): AxumPath<(String, String, String, String)>,
) -> Result<Json<PullRequestDetail>, ApiError> {
    let ws = workspace_for(&state, &principal, &raw_ws).await?;
    let repo = repo(&owner, &name)?;
    let number = number(&raw_number)?;
    let connection =
        coding::require_connection_for_repo(&state, &principal.user_id, ws.id, &repo).await?;
    let token = connection.token();

    let pull_request = state.github_api.pull_request(token, &repo, number).await?;
    // diff / 评论 / CI 互不依赖，一次并发取；任一失败整体 502/4xx。
    let (files, comments, checks) = tokio::try_join!(
        state.github_api.pull_request_files(token, &repo, number),
        state.github_api.review_comments(token, &repo, number),
        state
            .github_api
            .check_runs(token, &repo, &pull_request.head_sha),
    )?;
    Ok(Json(PullRequestDetail {
        repo: repo.as_string(),
        pull_request,
        files,
        comments,
        checks,
    }))
}

/// `POST .../repos/{owner}/{repo}/pull-requests/{number}/comments`
///
/// 评论直接写回 GitHub（source of truth），平台不另存副本。
pub async fn create_comment(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, owner, name, raw_number)): AxumPath<(String, String, String, String)>,
    Json(body): Json<CommentBody>,
) -> Result<Response, ApiError> {
    let ws = workspace_for(&state, &principal, &raw_ws).await?;
    let repo = repo(&owner, &name)?;
    let number = number(&raw_number)?;
    if body.body.trim().is_empty() {
        return Err(ApiError::BadRequest("评论不能为空".to_owned()));
    }
    let connection =
        coding::require_connection_for_repo(&state, &principal.user_id, ws.id, &repo).await?;
    let posted = state
        .github_api
        .create_comment(
            connection.token(),
            &repo,
            number,
            NewComment {
                body: &body.body,
                path: body.path.as_deref(),
                line: body.line,
                side: body.side.as_deref(),
                commit_id: body.commit_id.as_deref(),
            },
        )
        .await?;
    let location = HeaderValue::from_str(&format!(
        "/api/v1/workspaces/{}/coding/github/repos/{}/{}/pull-requests/{number}",
        ws.id,
        repo.owner(),
        repo.name()
    ))
    .map_err(|_| ApiError::Internal("Content-Location 非法".to_owned()))?;
    Ok((
        StatusCode::CREATED,
        [(header::CONTENT_LOCATION, location)],
        Json(CommentView {
            repo: repo.as_string(),
            number,
            comment: posted,
        }),
    )
        .into_response())
}

/// `POST .../repos/{owner}/{repo}/pull-requests/{number}/task`
///
/// 把 PR 上下文 + review 评论拼成一条用户消息，在指定线程里起一回合。
/// agent 在工作区里改代码，评论可用 `github_pr_comment` 写回。
pub async fn start_task(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, owner, name, raw_number)): AxumPath<(String, String, String, String)>,
    Json(body): Json<TaskBody>,
) -> Result<Json<TaskView>, ApiError> {
    let ws = workspace_for(&state, &principal, &raw_ws).await?;
    let repo = repo(&owner, &name)?;
    let number = number(&raw_number)?;
    let thread_id: ThreadId = body
        .thread_id
        .parse()
        .map_err(|_| ApiError::BadRequest("thread_id 不是合法 UUID".to_owned()))?;
    if state.stores.thread.owner(thread_id).await?.as_deref() != Some(principal.user_id.as_str()) {
        return Err(ApiError::NotFound("线程不存在".to_owned()));
    }
    let thread = state
        .stores
        .thread
        .load_thread(thread_id)
        .await?
        .ok_or_else(|| ApiError::NotFound("线程不存在".to_owned()))?;
    if thread.workspace_id != ws.id {
        return Err(ApiError::BadRequest("线程不属于这个工作区".to_owned()));
    }

    let connection =
        coding::require_connection_for_repo(&state, &principal.user_id, ws.id, &repo).await?;
    let token = connection.token();
    let (pull_request, comments) = tokio::try_join!(
        state.github_api.pull_request(token, &repo, number),
        state.github_api.review_comments(token, &repo, number),
    )?;
    let instructions = body
        .instructions
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let prompt = task_prompt(&repo, &pull_request, &comments, instructions);
    let started = start_turn(
        &state,
        StartTurn::user(thread_id, principal.user_id.clone(), prompt),
    )
    .await?;
    Ok(Json(TaskView {
        repo: repo.as_string(),
        number,
        run_id: started.run_id.to_string(),
        turn_id: started.turn_id.to_string(),
        comments_included: comments.len(),
    }))
}

fn task_prompt(
    repo: &RepoSlug,
    pull_request: &PullRequest,
    comments: &[ReviewComment],
    instructions: Option<&str>,
) -> String {
    let mut prompt = format!(
        "请在该工作区里处理 GitHub Pull Request {repo}#{}。\n\
         标题: {}\n分支: {} -> {}（head {})\nURL: {}\n\n\
         以下 review 评论以 GitHub 为准：\n",
        pull_request.number,
        pull_request.title,
        pull_request.head_ref,
        pull_request.base_ref,
        pull_request.head_sha,
        pull_request.html_url,
    );
    if comments.is_empty() {
        prompt.push_str("（当前没有 review 评论，按 PR 标题/正文给出最小改动。）\n");
    } else {
        for comment in comments {
            let location = match (&comment.path, comment.line) {
                (Some(path), Some(line)) => format!("{path}:{line}"),
                (Some(path), None) => path.clone(),
                _ => "(会话评论)".to_owned(),
            };
            prompt.push_str(&format!(
                "- {location} @{}: {}\n",
                comment.author.as_deref().unwrap_or("unknown"),
                truncate(&comment.body, 2_000)
            ));
        }
    }
    if let Some(instructions) = instructions {
        prompt.push_str(&format!("\n额外要求：{}\n", truncate(instructions, 4_000)));
    }
    prompt.push_str(
        "\n约束：改动只留在当前工作区，不要 push main，也不要开新 PR；\
         先用 github_pr_read 读 diff，改完用文件工具自检，必要时用 github_pr_comment 回复评论。\
         最后列出改了哪些文件以及还没解决的问题。\n",
    );
    prompt
}

fn truncate(text: &str, max: usize) -> String {
    let mut out = text.chars().take(max).collect::<String>();
    if text.chars().count() > max {
        out.push('…');
    }
    out
}

// ---------------------------------------------------------------- 写闭环 handlers

/// git 写命令可能跑几十秒（clone / push），一律丢到 blocking 线程池。
async fn run_git_task<T, F>(task: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, roostbot_coding::CodingError> + Send + 'static,
{
    tokio::task::spawn_blocking(task)
        .await
        .map_err(|err| ApiError::Internal(format!("git 任务失败: {err}")))?
        .map_err(ApiError::from)
}

fn content_location(raw: &str) -> Result<HeaderValue, ApiError> {
    HeaderValue::from_str(raw).map_err(|_| ApiError::Internal("Content-Location 非法".to_owned()))
}

/// `POST .../coding/repos/{owner}/{repo}/clone`
pub async fn clone_repo(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, owner, name)): AxumPath<(String, String, String)>,
) -> Result<Response, ApiError> {
    let ws = workspace_for(&state, &principal, &raw_ws).await?;
    let repo = repo(&owner, &name)?;
    let provider = coding::WorkspaceTokenProvider::new(&state, &principal.user_id, ws.id);
    let token = provider.token(&repo).await?;
    let root = PathBuf::from(&ws.root_path);
    let git = GitWorkspace::new(state.github_git_base.clone());
    let task_repo = repo.clone();
    let result = run_git_task(move || git.clone_repo(&root, &task_repo, &token)).await?;
    let location = content_location(&format!(
        "/api/v1/workspaces/{}/coding/repos/{}/{}/status",
        ws.id,
        repo.owner(),
        repo.name()
    ))?;
    Ok((
        StatusCode::CREATED,
        [(header::CONTENT_LOCATION, location)],
        Json(CloneView {
            repo: repo.as_string(),
            result,
        }),
    )
        .into_response())
}

/// `POST .../coding/repos/{owner}/{repo}/worktrees`
pub async fn create_worktree(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, owner, name)): AxumPath<(String, String, String)>,
    Json(body): Json<WorktreeBody>,
) -> Result<Json<WorktreeView>, ApiError> {
    let ws = workspace_for(&state, &principal, &raw_ws).await?;
    let repo = repo(&owner, &name)?;
    let root = PathBuf::from(&ws.root_path);
    let task_repo = repo.clone();
    let result = run_git_task(move || {
        roostbot_coding::git::create_worktree(
            &root,
            &task_repo,
            &body.task_id,
            body.base_ref.as_deref(),
            body.branch.as_deref(),
        )
    })
    .await?;
    Ok(Json(WorktreeView {
        repo: repo.as_string(),
        result,
    }))
}

/// `DELETE .../coding/repos/{owner}/{repo}/worktrees`
pub async fn cleanup_worktree(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, owner, name)): AxumPath<(String, String, String)>,
    Json(body): Json<CleanupBody>,
) -> Result<Json<CleanupView>, ApiError> {
    let ws = workspace_for(&state, &principal, &raw_ws).await?;
    let repo = repo(&owner, &name)?;
    let root = PathBuf::from(&ws.root_path);
    let worktree = body.worktree;
    let task_worktree = worktree.clone();
    let task_repo = repo.clone();
    let result = run_git_task(move || {
        roostbot_coding::git::cleanup_worktree(&root, &task_repo, &task_worktree)
    })
    .await?;
    Ok(Json(CleanupView {
        repo: repo.as_string(),
        worktree,
        result,
    }))
}

/// `POST .../coding/repos/{owner}/{repo}/commit`
pub async fn commit(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, owner, name)): AxumPath<(String, String, String)>,
    Json(body): Json<CommitBody>,
) -> Result<Json<CommitView>, ApiError> {
    let ws = workspace_for(&state, &principal, &raw_ws).await?;
    let repo = repo(&owner, &name)?;
    let root = PathBuf::from(&ws.root_path);
    let worktree = body.worktree;
    let task_worktree = worktree.clone();
    let task_repo = repo.clone();
    let message = body.message;
    let paths = body.paths;
    let result = run_git_task(move || {
        roostbot_coding::git::commit(
            &root,
            &task_repo,
            &task_worktree,
            &message,
            paths.as_deref(),
        )
    })
    .await?;
    Ok(Json(CommitView {
        repo: repo.as_string(),
        worktree,
        result,
    }))
}

/// `POST .../coding/repos/{owner}/{repo}/push`
pub async fn push(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, owner, name)): AxumPath<(String, String, String)>,
    Json(body): Json<PushBody>,
) -> Result<Json<PushView>, ApiError> {
    let ws = workspace_for(&state, &principal, &raw_ws).await?;
    let repo = repo(&owner, &name)?;
    let provider = coding::WorkspaceTokenProvider::new(&state, &principal.user_id, ws.id);
    let token = provider.token(&repo).await?;
    let root = PathBuf::from(&ws.root_path);
    let worktree = body.worktree;
    let task_worktree = worktree.clone();
    let task_repo = repo.clone();
    let git = GitWorkspace::new(state.github_git_base.clone());
    let result = run_git_task(move || git.push(&root, &task_repo, &task_worktree, &token)).await?;
    Ok(Json(PushView {
        repo: repo.as_string(),
        worktree,
        result,
    }))
}

/// `POST .../coding/repos/{owner}/{repo}/pull-requests`
pub async fn open_pull_request(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, owner, name)): AxumPath<(String, String, String)>,
    Json(body): Json<PullRequestBody>,
) -> Result<Response, ApiError> {
    let ws = workspace_for(&state, &principal, &raw_ws).await?;
    let repo = repo(&owner, &name)?;
    let root = PathBuf::from(&ws.root_path);

    let head = match body.head.as_deref().map(str::trim) {
        Some(head) if !head.is_empty() => head.to_owned(),
        _ => {
            let worktree = body.worktree.clone().ok_or_else(|| {
                ApiError::BadRequest("需要 head 或 worktree 来确定 PR 分支".to_owned())
            })?;
            // 只在从本地 worktree 推导 head 时要求它属于 URL 指定的仓库；显式
            // 给了 head 的调用方不需要本地 worktree。
            let task_repo = repo.clone();
            run_git_task(move || {
                roostbot_coding::git::worktree_branch(&root, &task_repo, &worktree)
            })
            .await?
        }
    };
    // main / master 与非 roostbot/ 分支一律拒绝（PR 只能来自任务分支）。
    roostbot_coding::git::ensure_push_branch(&head)?;
    let base = body
        .base
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("main")
        .to_owned();

    let provider = coding::WorkspaceTokenProvider::new(&state, &principal.user_id, ws.id);
    let token = provider.token(&repo).await?;
    let pull = state
        .github_api
        .create_pull_request(
            &token,
            &repo,
            NewPullRequest {
                title: &body.title,
                body: body.body.as_deref(),
                base: &base,
                head: &head,
            },
        )
        .await?;
    let location = content_location(&format!(
        "/api/v1/workspaces/{}/coding/github/repos/{}/{}/pull-requests/{}",
        ws.id,
        repo.owner(),
        repo.name(),
        pull.number
    ))?;
    Ok((
        StatusCode::CREATED,
        [(header::CONTENT_LOCATION, location)],
        Json(CreatedPullRequest {
            repo: repo.as_string(),
            number: pull.number,
            url: pull.html_url,
            title: pull.title,
            base: pull.base_ref,
            head: pull.head_ref,
        }),
    )
        .into_response())
}

/// `GET .../coding/repos/{owner}/{repo}/status`
pub async fn repo_status(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath((raw_ws, owner, name)): AxumPath<(String, String, String)>,
) -> Result<Json<StatusView>, ApiError> {
    let ws = workspace_for(&state, &principal, &raw_ws).await?;
    let repo = repo(&owner, &name)?;
    let root = PathBuf::from(&ws.root_path);
    let task_repo = repo.clone();
    let status = run_git_task(move || roostbot_coding::git::status(&root, &task_repo)).await?;
    Ok(Json(StatusView {
        repo: repo.as_string(),
        status,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pr() -> PullRequest {
        PullRequest {
            number: 7,
            title: "Add coding".to_owned(),
            state: "open".to_owned(),
            draft: false,
            author: Some("alice".to_owned()),
            body: None,
            head_ref: "feat/coding".to_owned(),
            head_sha: "abc123".to_owned(),
            base_ref: "main".to_owned(),
            html_url: "https://github.com/o/r/pull/7".to_owned(),
            created_at: None,
            updated_at: None,
            merged_at: None,
        }
    }

    #[test]
    fn task_prompt_includes_pr_and_comments() {
        let repo = RepoSlug::parse("o/r").expect("repo");
        let comments = vec![ReviewComment {
            id: 1,
            path: Some("src/lib.rs".to_owned()),
            line: Some(3),
            original_line: None,
            side: Some("RIGHT".to_owned()),
            body: "补测试".to_owned(),
            author: Some("bob".to_owned()),
            html_url: None,
            created_at: None,
            in_reply_to_id: None,
        }];
        let prompt = task_prompt(&repo, &pr(), &comments, Some("最小改动"));
        assert!(prompt.contains("o/r#7"));
        assert!(prompt.contains("src/lib.rs:3 @bob: 补测试"));
        assert!(prompt.contains("最小改动"));
        assert!(prompt.contains("不要 push main"));
    }

    #[test]
    fn invalid_pr_numbers_are_400_shaped() {
        assert!(number("0").is_err());
        assert!(number("abc").is_err());
        assert_eq!(number("7").expect("合法编号"), 7);
    }
}

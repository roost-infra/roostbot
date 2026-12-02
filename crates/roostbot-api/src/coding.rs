//! GitHub 连接器的 API 适配层（issue #181）。
//!
//! 职责只有两件：
//!
//! 1. **按工作区存取 token**：复用 `integration_accounts`（provider = `github`，
//!    `account_ref` = `workspace_id`），明文只经 `SecretBox` 封装后入库；响应永远
//!    不回显 token，只回 `login` 与连接状态。
//! 2. **装配 agent 工具**：工作区连了 GitHub 时注册 `github_pr_read` /
//!    `github_pr_comment`；没连就不注册（模型看不到注定失败的工具）。
//!
//! GitHub REST 的解析与错误分类在 `roostbot-coding`；HTTP 形状在
//! `routes/coding.rs`。

use std::fmt;
use std::sync::Arc;

use roostbot_agent::tool::ToolRegistry;
use roostbot_coding::{
    CodingError, GitHubApi, GitHubCommentTool, GitHubPullRequestTool, GitHubTokenProvider,
    RepoSlug, Viewer,
};
use roostbot_core::WorkspaceId;
use roostbot_store::NewIntegrationAccount;
use serde_json::{Value, json};

use crate::error::ApiError;
use crate::state::AppState;

/// `integration_accounts.provider` 的取值。
pub const GITHUB_PROVIDER: &str = "github";

/// token 上限只是防呆：GitHub 的 PAT / 安装 token 都远小于这个数。
const MAX_TOKEN_CHARS: usize = 512;

/// 解封后的连接。`Debug` 不打印 token。
pub struct StoredConnection {
    token: String,
    login: Option<String>,
}

impl StoredConnection {
    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }

    #[must_use]
    pub fn login(&self) -> Option<&str> {
        self.login.as_deref()
    }
}

impl fmt::Debug for StoredConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredConnection")
            .field("token", &"<redacted>")
            .field("login", &self.login)
            .finish()
    }
}

fn account_ref(workspace_id: WorkspaceId) -> String {
    workspace_id.to_string()
}

/// 当前实现：工作区级 PAT（`integration_accounts` 解封）。
///
/// 写闭环只依赖 [`GitHubTokenProvider`]，后续 GitHub App 安装 token 只要替换这个
/// 实现（按 repo 粒度取/刷新安装 token），clone / push 代码不用改。
pub struct WorkspaceTokenProvider {
    state: AppState,
    user_id: String,
    workspace_id: WorkspaceId,
}

impl WorkspaceTokenProvider {
    #[must_use]
    pub fn new(state: &AppState, user_id: &str, workspace_id: WorkspaceId) -> Self {
        Self {
            state: state.clone(),
            user_id: user_id.to_owned(),
            workspace_id,
        }
    }
}

impl fmt::Debug for WorkspaceTokenProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkspaceTokenProvider")
            .field("state", &"<app>")
            .field("user_id", &self.user_id)
            .field("workspace_id", &self.workspace_id)
            .field("token", &"<redacted>")
            .finish()
    }
}

#[async_trait::async_trait]
impl GitHubTokenProvider for WorkspaceTokenProvider {
    async fn token(&self, _repo: &RepoSlug) -> Result<String, CodingError> {
        // 本地存储 / 解封失败保持为 LocalUnavailable / LocalInternal，不能折叠成
        // 上游 502；没有连接才是 409 `github_not_connected`。
        let connection = connection(&self.state, &self.user_id, self.workspace_id).await?;
        connection
            .map(|connection| connection.token().to_owned())
            .ok_or(CodingError::NotConnected)
    }
}

/// 读连接；没有行 / 状态不是 `connected` 时返回 `None`。
///
/// 状态是 `pending` / `expired` 时**当作没连**：不拿可能失效的 token 去打上游，
/// 前端会引导用户重新连接。存储 / 解封失败保留为本地错误（503 / 500），不要
/// 让写闭环把它当成 GitHub 上游故障。
pub async fn connection(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
) -> Result<Option<StoredConnection>, CodingError> {
    let row = state
        .stores
        .integrations
        .get(user_id, GITHUB_PROVIDER, &account_ref(workspace_id))
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "读 GitHub 连接失败");
            CodingError::LocalUnavailable("集成账号存储不可用".to_owned())
        })?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.status != "connected" {
        return Ok(None);
    }
    let token = state.secrets.open(&row.ciphertext).map_err(|err| {
        tracing::error!(error = %err, "GitHub token 解封失败");
        CodingError::LocalInternal("GitHub token 解封失败".to_owned())
    })?;
    let login = row
        .meta
        .get("login")
        .and_then(Value::as_str)
        .map(str::to_owned);
    Ok(Some(StoredConnection { token, login }))
}

/// 同 [`connection`]，但"没连"是 409 `github_not_connected`。
pub async fn require_connection(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
) -> Result<StoredConnection, ApiError> {
    connection(state, user_id, workspace_id)
        .await?
        .ok_or_else(|| {
            ApiError::conflict_with(json!({
                "code": "github_not_connected",
                "message": "这个工作区还没有连接 GitHub",
            }))
        })
}

/// 校验 token 并落库；返回 GitHub 侧的身份。
pub async fn connect(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
    token: &str,
) -> Result<Viewer, ApiError> {
    let token = token.trim();
    if token.is_empty() || token.chars().count() > MAX_TOKEN_CHARS {
        return Err(ApiError::BadRequest(
            "token 不能为空且不能超过 512 字符".to_owned(),
        ));
    }
    if token.chars().any(char::is_whitespace) {
        return Err(ApiError::BadRequest("token 不能包含空白字符".to_owned()));
    }
    // 先验一把：无效 token 不落库；login 用于展示"连的是哪个账号"。
    let viewer = state.github_api.viewer(token).await?;
    let ciphertext = state.secrets.seal(token).map_err(|err| {
        tracing::error!(error = %err, "GitHub token 封装失败");
        ApiError::Internal("GitHub token 存储失败".to_owned())
    })?;
    let fingerprint = state.secrets.fingerprint(token);
    state.stores.user.get_or_create(user_id).await?;
    state
        .stores
        .integrations
        .upsert(NewIntegrationAccount {
            user_id: user_id.to_owned(),
            provider: GITHUB_PROVIDER.to_owned(),
            account_ref: account_ref(workspace_id),
            ciphertext,
            fingerprint,
            status: "connected".to_owned(),
            meta: json!({
                "login": viewer.login.clone(),
                "workspace_id": workspace_id.to_string(),
            }),
            expires_at: None,
        })
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "写 GitHub 连接失败");
            ApiError::ServiceUnavailable("集成账号存储不可用".to_owned())
        })?;
    Ok(viewer)
}

/// 断开连接（幂等）。
pub async fn disconnect(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
) -> Result<(), ApiError> {
    state
        .stores
        .integrations
        .delete(user_id, GITHUB_PROVIDER, &account_ref(workspace_id))
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "删除 GitHub 连接失败");
            ApiError::ServiceUnavailable("集成账号存储不可用".to_owned())
        })?;
    Ok(())
}

/// 工作区连了 GitHub 时把两个 coding 工具注册进本回合。
///
/// 失败只降级为"少两个工具"（读库/解封失败 warn），绝不拦回合——与文件面、
/// 研究工具的装配语义一致。
pub async fn attach(
    registry: ToolRegistry,
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
) -> ToolRegistry {
    let connection = match connection(state, user_id, workspace_id).await {
        Ok(Some(connection)) => connection,
        Ok(None) => return registry,
        Err(err) => {
            tracing::warn!(error = %err, "读 GitHub 连接失败：本回合不注册 coding 工具");
            return registry;
        }
    };
    let api: Arc<dyn GitHubApi> = Arc::clone(&state.github_api);
    registry.register(Arc::new(GitHubPullRequestTool::new(
        Arc::clone(&api),
        connection.token.clone(),
    )));
    registry.register(Arc::new(GitHubCommentTool::new(api, connection.token)));
    registry
}

//! GitHub 连接器的 API 适配层（issue #181）。
//!
//! 职责只有两件：
//!
//! 1. **按工作区存取连接**：复用 `integration_accounts`（provider = `github`，
//!    `account_ref` = `workspace_id`）。PAT 明文只经 `SecretBox` 封装后入库；
//!    GitHub App 安装只存 `installation_id` / 仓库范围，token 每次现换（#340）。
//!    响应永远不回显 token / 私钥，只回 `login`、`mode` 与连接状态。
//! 2. **装配 agent 工具**：工作区连了 GitHub 时注册 `github_pr_read` /
//!    `github_pr_comment`；没连就不注册（模型看不到注定失败的工具）。
//!
//! GitHub REST 的解析与错误分类在 `roostbot-coding`；HTTP 形状在
//! `routes/coding.rs`。

use std::fmt;
use std::sync::Arc;

use roostbot_agent::tool::ToolRegistry;
use roostbot_coding::{GitHubApi, GitHubCommentTool, GitHubPullRequestTool, RepoSlug, Viewer};
use roostbot_core::WorkspaceId;
use roostbot_store::{IntegrationAccount, NewIntegrationAccount};
use serde_json::{Value, json};

use crate::error::ApiError;
use crate::state::AppState;

/// `integration_accounts.provider` 的取值。
pub const GITHUB_PROVIDER: &str = "github";

/// token 上限只是防呆：GitHub 的 PAT / 安装 token 都远小于这个数。
const MAX_TOKEN_CHARS: usize = 512;

/// 连接的授权方式。PAT 是兼容 / fallback；app 是 coding 默认。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionMode {
    Pat,
    App,
}

impl ConnectionMode {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pat => "pat",
            Self::App => "app",
        }
    }
}

/// 解封后的连接。`Debug` 不打印 token。
pub struct StoredConnection {
    token: String,
    login: Option<String>,
    mode: ConnectionMode,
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

    #[must_use]
    pub fn mode(&self) -> ConnectionMode {
        self.mode
    }
}

impl fmt::Debug for StoredConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredConnection")
            .field("token", &"<redacted>")
            .field("login", &self.login)
            .field("mode", &self.mode)
            .finish()
    }
}

fn account_ref(workspace_id: WorkspaceId) -> String {
    workspace_id.to_string()
}

fn app_unconfigured() -> ApiError {
    ApiError::service_unavailable_with(json!({
        "code": "github_app_unconfigured",
        "message": "这个部署没有配置 GitHub App（需要 app id + 私钥）",
    }))
}

/// 行里的授权方式。旧 PAT 行没有 `mode`，按 PAT 处理（向后兼容）。
fn mode_of(row: &IntegrationAccount) -> ConnectionMode {
    match row.meta.get("mode").and_then(Value::as_str) {
        Some("app") => ConnectionMode::App,
        _ => ConnectionMode::Pat,
    }
}

/// `meta.repos` 为空 = 该 installation 下所有仓库；非空时只允许列出的仓库。
fn repo_allowed(row: &IntegrationAccount, repo: &RepoSlug) -> bool {
    match row.meta.get("repos") {
        Some(Value::Array(repos)) if !repos.is_empty() => repos
            .iter()
            .filter_map(Value::as_str)
            .any(|allowed| allowed.eq_ignore_ascii_case(&repo.as_string())),
        _ => true,
    }
}

/// 把一行账号解析成可用的 token。app 行的 ciphertext 故意为空：token 每次
/// 由 installation id 换，短命且可刷新，不落库。
async fn resolve_connection(
    state: &AppState,
    row: &IntegrationAccount,
    repo: Option<&RepoSlug>,
) -> Result<Option<StoredConnection>, ApiError> {
    let login = row
        .meta
        .get("login")
        .and_then(Value::as_str)
        .map(str::to_owned);
    match mode_of(row) {
        ConnectionMode::Pat => {
            let token = state.secrets.open(&row.ciphertext).map_err(|err| {
                tracing::error!(error = %err, "GitHub token 解封失败");
                ApiError::Internal("GitHub token 解封失败".to_owned())
            })?;
            Ok(Some(StoredConnection {
                token,
                login,
                mode: ConnectionMode::Pat,
            }))
        }
        ConnectionMode::App => {
            if let Some(repo) = repo
                && !repo_allowed(row, repo)
            {
                return Ok(None);
            }
            let installation_id = row
                .meta
                .get("installation_id")
                .and_then(Value::as_u64)
                .ok_or_else(|| {
                    ApiError::ServiceUnavailable("GitHub App 连接缺少 installation_id".to_owned())
                })?;
            let app = state.github_app.as_ref().ok_or_else(app_unconfigured)?;
            let token = app
                .installation_token(installation_id)
                .await
                .map_err(ApiError::from)?;
            Ok(Some(StoredConnection {
                token,
                login,
                mode: ConnectionMode::App,
            }))
        }
    }
}

/// 读连接；没有行 / 状态不是 `connected` 时返回 `None`。
///
/// 状态是 `pending` / `expired` 时**当作没连**：不拿可能失效的 token 去打上游，
/// 前端会引导用户重新连接。
pub async fn connection(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
) -> Result<Option<StoredConnection>, ApiError> {
    connection_for_repo(state, user_id, workspace_id, None).await
}

/// 按 `workspace + repo` 查 app installation id。
///
/// 未连接、不是 app 模式、或该仓库不在安装范围（`meta.repos` 非空且不含它）
/// 时返回 `None`。写闭环（clone / worktree）用它决定用哪个 installation 的 token。
pub async fn installation_for_repo(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
    repo: &RepoSlug,
) -> Result<Option<u64>, ApiError> {
    let row = state
        .stores
        .integrations
        .get(user_id, GITHUB_PROVIDER, &account_ref(workspace_id))
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "读 GitHub 连接失败");
            ApiError::ServiceUnavailable("集成账号存储不可用".to_owned())
        })?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.status != "connected"
        || mode_of(&row) != ConnectionMode::App
        || !repo_allowed(&row, repo)
    {
        return Ok(None);
    }
    Ok(row.meta.get("installation_id").and_then(Value::as_u64))
}

/// 同 [`connection`]，但带仓库范围：app 连接会校验仓库是否在安装关系里。
pub async fn connection_for_repo(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
    repo: Option<&RepoSlug>,
) -> Result<Option<StoredConnection>, ApiError> {
    let row = state
        .stores
        .integrations
        .get(user_id, GITHUB_PROVIDER, &account_ref(workspace_id))
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "读 GitHub 连接失败");
            ApiError::ServiceUnavailable("集成账号存储不可用".to_owned())
        })?;
    let Some(row) = row else {
        return Ok(None);
    };
    if row.status != "connected" {
        return Ok(None);
    }
    resolve_connection(state, &row, repo).await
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

/// 同 [`require_connection`]，带仓库范围（app 安装只覆盖选定仓库时用）。
pub async fn require_connection_for_repo(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
    repo: &RepoSlug,
) -> Result<StoredConnection, ApiError> {
    connection_for_repo(state, user_id, workspace_id, Some(repo))
        .await?
        .ok_or_else(|| {
            ApiError::conflict_with(json!({
                "code": "github_not_connected",
                "message": "这个仓库不在工作区的 GitHub 安装范围内",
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
                "mode": "pat",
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

/// 用 GitHub App installation 建立连接。
///
/// - `installation_id` 给出时直接验 installation；否则用 `repo` 反查
///   （`GET /repos/{owner}/{repo}/installation`）。
/// - 给了 `repo` 就用 installation token 校验仓库权限，403 原样上抛。
/// - 不落 token / 私钥：`ciphertext` 留空，`meta` 只记 installation id 与仓库范围。
pub async fn connect_app(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
    installation_id: Option<u64>,
    repo: Option<&RepoSlug>,
) -> Result<Viewer, ApiError> {
    let app = state.github_app.as_ref().ok_or_else(app_unconfigured)?;
    let installation = match (installation_id, repo) {
        (Some(id), _) => app.installation(id).await.map_err(ApiError::from)?,
        (None, Some(repo)) => app
            .installation_for_repo(repo)
            .await
            .map_err(ApiError::from)?,
        (None, None) => {
            return Err(ApiError::BadRequest(
                "GitHub App 连接需要 installation_id 或 repo".to_owned(),
            ));
        }
    };

    if let Some(repo) = repo {
        app.check_repository(installation.id, repo)
            .await
            .map_err(ApiError::from)?;
    } else {
        // 没给 repo 也先换一次 token：确认 installation 真的可用，并预热缓存。
        app.installation_token(installation.id)
            .await
            .map_err(ApiError::from)?;
    }

    // 同一个 installation 再连第二个 repo 时保留已有范围；换 installation 则重置。
    let existing = state
        .stores
        .integrations
        .get(user_id, GITHUB_PROVIDER, &account_ref(workspace_id))
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "读 GitHub 连接失败");
            ApiError::ServiceUnavailable("集成账号存储不可用".to_owned())
        })?;
    let mut repos: Vec<String> = existing
        .as_ref()
        .filter(|row| mode_of(row) == ConnectionMode::App)
        .filter(|row| {
            row.meta.get("installation_id").and_then(Value::as_u64) == Some(installation.id)
        })
        .and_then(|row| row.meta.get("repos").and_then(Value::as_array))
        .map(|repos| {
            repos
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    if let Some(repo) = repo {
        let slug = repo.as_string();
        if !repos.iter().any(|known| known.eq_ignore_ascii_case(&slug)) {
            repos.push(slug);
        }
    } else {
        // 连接整个 installation：清掉之前的仓库限制。
        repos.clear();
    }

    state.stores.user.get_or_create(user_id).await?;
    state
        .stores
        .integrations
        .upsert(NewIntegrationAccount {
            user_id: user_id.to_owned(),
            provider: GITHUB_PROVIDER.to_owned(),
            account_ref: account_ref(workspace_id),
            ciphertext: Vec::new(),
            fingerprint: state
                .secrets
                .fingerprint(&format!("github-app:{}", installation.id)),
            status: "connected".to_owned(),
            meta: json!({
                "mode": "app",
                "installation_id": installation.id,
                "login": installation.login.clone(),
                "workspace_id": workspace_id.to_string(),
                "repos": repos,
            }),
            expires_at: None,
        })
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "写 GitHub App 连接失败");
            ApiError::ServiceUnavailable("集成账号存储不可用".to_owned())
        })?;
    Ok(Viewer {
        login: installation.login,
    })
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

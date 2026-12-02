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
//!    App 连接会把工作区的 `meta.repos` 收窄成 [`RepoScope`]，工具调用与 REST
//!    路径共用同一份范围，避免模型用 `repo` 参数绕出工作区。
//!
//! GitHub REST 的解析与错误分类在 `roostbot-coding`；HTTP 形状在
//! `routes/coding.rs`。

use std::fmt;
use std::sync::Arc;

use roostbot_agent::tool::ToolRegistry;
use roostbot_coding::{
    CodingError, GitHubApi, GitHubCommentTool, GitHubPullRequestTool, GitHubTokenProvider,
    RepoScope, RepoSlug, Viewer,
};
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
    /// app 连接的仓库范围；空 = 不限制（PAT / installation 全仓）。
    repo_scope: RepoScope,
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

    #[must_use]
    pub fn repo_scope(&self) -> &RepoScope {
        &self.repo_scope
    }
}

impl fmt::Debug for StoredConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredConnection")
            .field("token", &"<redacted>")
            .field("login", &self.login)
            .field("mode", &self.mode)
            .field("repo_scope", &self.repo_scope)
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

/// App 凭据配了，但部署没有配置受信 installation：仍然关掉 app 连接入口。
fn app_installations_unconfigured() -> ApiError {
    ApiError::service_unavailable_with(json!({
        "code": "github_app_unconfigured",
        "message": "这个部署没有配置受信 GitHub App installation（需要 ROOSTBOT_GITHUB_APP_INSTALLATION_IDS）",
    }))
}

/// 请求里的 installation 不在部署受信列表：按 403 拒绝，且不写连接。
fn installation_not_trusted(installation_id: u64) -> ApiError {
    ApiError::forbidden_with(json!({
        "code": "github_forbidden",
        "message": format!("GitHub App installation {installation_id} 不在部署的受信范围内"),
    }))
}

/// 仓库不属于该 installation：不能把它记进连接范围。
fn repo_not_in_installation(repo: &RepoSlug) -> ApiError {
    ApiError::forbidden_with(json!({
        "code": "github_forbidden",
        "message": format!("GitHub App 没有安装到 {}，不能把该仓库记入连接范围", repo.as_string()),
    }))
}

/// 仓库 installation 反查失败：GitHub 对"App 没装在该仓库"返回 404，按契约
/// 统一成 403 `github_forbidden`；限流 / 不可用等其它错误照旧上抛。
fn repo_installation_error(repo: &RepoSlug, err: CodingError) -> ApiError {
    match err {
        CodingError::NotFound => repo_not_in_installation(repo),
        other => ApiError::from(other),
    }
}

/// 行里的授权方式。旧 PAT 行没有 `mode`，按 PAT 处理（向后兼容）。
fn mode_of(row: &IntegrationAccount) -> ConnectionMode {
    match row.meta.get("mode").and_then(Value::as_str) {
        Some("app") => ConnectionMode::App,
        _ => ConnectionMode::Pat,
    }
}

/// `meta.repos` 为空 = 该 installation 下所有仓库；非空时只允许列出的仓库。
fn repo_scope_of(row: &IntegrationAccount) -> RepoScope {
    let repos = row.meta.get("repos").and_then(Value::as_array);
    RepoScope::new(
        repos
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned),
    )
}

fn repo_allowed(row: &IntegrationAccount, repo: &RepoSlug) -> bool {
    repo_scope_of(row).allows(repo)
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
                repo_scope: RepoScope::default(),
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
            // 部署撤权：installation 被移出受信列表（或列表整体关闭）后，
            // 已有连接也必须失效；不能因为 GitHub 侧安装仍有权限就继续访问。
            if !app.has_trusted_installations() || !app.is_installation_trusted(installation_id) {
                return Ok(None);
            }
            let token = app
                .installation_token(installation_id)
                .await
                .map_err(ApiError::from)?;
            Ok(Some(StoredConnection {
                token,
                login,
                mode: ConnectionMode::App,
                repo_scope: repo_scope_of(row),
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
    let Some(installation_id) = row.meta.get("installation_id").and_then(Value::as_u64) else {
        return Ok(None);
    };
    // 与读路径同一口径：部署撤权后已有连接也不再解析出 installation。
    let Some(app) = state.github_app.as_ref() else {
        return Ok(None);
    };
    if !app.has_trusted_installations() || !app.is_installation_trusted(installation_id) {
        return Ok(None);
    }
    Ok(Some(installation_id))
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
/// - **部署受信 installation**：只接受 `ROOSTBOT_GITHUB_APP_INSTALLATION_IDS`
///   列出的 installation（默认拒绝）。App 凭据是部署级的，否则任意登录用户
///   都能把别的租户的 installation 绑到自己的工作区（CWE-863）。
/// - `installation_id` 给出时直接验 installation；否则用 `repo` 反查
///   （`GET /repos/{owner}/{repo}/installation`）。
/// - 给了 `repo` 时先证明仓库属于该 installation（反查 installation 并比较
///   id），再校验 token 的仓库权限；公开仓库的 `GET /repos` 200 不能当归属证明。
/// - 不落 token / 私钥：`ciphertext` 留空，`meta` 只记 installation id 与仓库范围。
pub async fn connect_app(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
    installation_id: Option<u64>,
    repo: Option<&RepoSlug>,
) -> Result<Viewer, ApiError> {
    let app = state.github_app.as_ref().ok_or_else(app_unconfigured)?;
    if !app.has_trusted_installations() {
        return Err(app_installations_unconfigured());
    }
    if let Some(id) = installation_id
        && !app.is_installation_trusted(id)
    {
        return Err(installation_not_trusted(id));
    }

    let (installation, membership_proven) = match (installation_id, repo) {
        (Some(id), _) => (app.installation(id).await.map_err(ApiError::from)?, false),
        (None, Some(repo)) => (
            app.installation_for_repo(repo)
                .await
                .map_err(|err| repo_installation_error(repo, err))?,
            true,
        ),
        (None, None) => {
            return Err(ApiError::BadRequest(
                "GitHub App 连接需要 installation_id 或 repo".to_owned(),
            ));
        }
    };
    if !app.is_installation_trusted(installation.id) {
        return Err(installation_not_trusted(installation.id));
    }

    if let Some(repo) = repo {
        if !membership_proven {
            let repo_installation = app
                .installation_for_repo(repo)
                .await
                .map_err(|err| repo_installation_error(repo, err))?;
            if repo_installation.id != installation.id {
                return Err(repo_not_in_installation(repo));
            }
        }
        app.check_repository(installation.id, repo)
            .await
            .map_err(ApiError::from)?;
    } else {
        // 没给 repo 也先换一次 token：确认 installation 真的可用，并预热缓存。
        app.installation_token(installation.id)
            .await
            .map_err(ApiError::from)?;
    }

    // 仓库范围在存储层做原子合并：同一 installation 再加一个仓库时追加，已有
    // 「全仓」范围（`repos = []`）保持全仓，换 installation / 显式全仓则重置。
    // 不能在应用层"读旧范围再整体 upsert"——并发连接会互相覆盖。
    let initial_repos: Vec<String> = repo.map(|repo| vec![repo.as_string()]).unwrap_or_default();
    let add_repo = repo.map(RepoSlug::as_string);

    state.stores.user.get_or_create(user_id).await?;
    state
        .stores
        .integrations
        .upsert_app_connection(
            NewIntegrationAccount {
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
                    "repos": initial_repos,
                }),
                expires_at: None,
            },
            add_repo.as_deref(),
        )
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
/// 研究工具的装配语义一致。工具的 `repo` 参数受连接范围（[`RepoScope`]）约束，
/// 不能借同一 installation token 越出工作区允许的仓库。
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
    let repo_scope = connection.repo_scope().clone();
    let api: Arc<dyn GitHubApi> = Arc::clone(&state.github_api);
    registry.register(Arc::new(
        GitHubPullRequestTool::new(Arc::clone(&api), connection.token.clone())
            .with_repo_scope(repo_scope.clone()),
    ));
    registry.register(Arc::new(
        GitHubCommentTool::new(api, connection.token).with_repo_scope(repo_scope),
    ));
    registry
}

/// 写闭环的 token provider：复用 App/PAT 连接解析，但把 API 错误折叠成
/// `CodingError`，供 `roostbot-coding::git` 使用。
#[derive(Debug)]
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

#[async_trait::async_trait]
impl GitHubTokenProvider for WorkspaceTokenProvider {
    async fn token(&self, repo: &RepoSlug) -> Result<String, CodingError> {
        match connection_for_repo(&self.state, &self.user_id, self.workspace_id, Some(repo)).await {
            Ok(Some(connection)) => Ok(connection.token().to_owned()),
            Ok(None) => Err(CodingError::NotConnected),
            Err(err) => Err(CodingError::LocalUnavailable(format!("{err:?}"))),
        }
    }
}

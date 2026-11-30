//! 用户中心：`/api/v1/users/me/*`。
//!
//! 批次 2 的 9 条 P0 接口（资料、偏好、BYOK key、交易权限）+ 批次 2b 的
//! 2 条**身份自举**接口：
//!
//! - `POST /api/v1/users`：ensure 语义（存在 200 / 新建 201），
//!   请求体只接受 `display_name` / `avatar_url`；**`plan_tier`、`created_at`、`id`
//!   一律不接受**（DTO 里没有这些字段，多余字段被忽略而不是"顺便改掉"）。
//! - `POST /api/v1/auth/sync`：以 auth 的 `sub`（= [`Principal::user_id`]）为准做
//!   幂等 upsert；两次调用只留一行，套餐等级只由内部接口（订阅 webhook）改。
//!
//! 剩下的 15 条（持仓 / 自选股 / 事件流 / 头像 / 偏好重置）在
//! [`crate::routes::user_center`]。
//!
//! **密钥安全底线**（见 [`crate::secrets`]）：
//! - 明文只用于 `fingerprint` + `seal` 各一次，随后丢弃；
//! - 响应只含 `{provider, fingerprint, created_at}`；
//! - 错误信息不拼接请求体，避免把 key 带进日志或响应。
//!
//! 对象形状见 `docs/contracts/api-v1.md` §2.5 / §5.1。

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::state::AppState;
use axum::http::Method;
use axum::routing::{delete, get, post, put};
use roostbot_store::{ApiKeyRecord, TradingLevel, TradingPermissionRecord, UserRecord};

use crate::routes::{Module, Route, route};

pub const ROUTES: &[Route] = &[
    // 批次 2b：身份自举。两条都不允许请求体改 plan_tier / created_at。
    route(Method::POST, "/api/v1/users", || post(ensure_user)),
    route(Method::POST, "/api/v1/auth/sync", || post(auth_sync)),
    route(Method::GET, "/api/v1/users/me", || get(get_me)),
    route(Method::PUT, "/api/v1/users/me", || put(put_me)),
    route(Method::GET, "/api/v1/users/me/preferences", || {
        get(get_preferences)
    }),
    route(Method::PUT, "/api/v1/users/me/preferences", || {
        put(put_preferences)
    }),
    route(Method::GET, "/api/v1/users/me/api-keys", || {
        get(list_api_keys)
    }),
    route(Method::PUT, "/api/v1/users/me/api-keys", || {
        put(put_api_key)
    }),
    route(
        Method::DELETE,
        "/api/v1/users/me/api-keys/{provider}",
        || delete(delete_api_key),
    ),
    route(Method::GET, "/api/v1/users/me/trading-permission", || {
        get(get_trading_permission)
    }),
    route(Method::PUT, "/api/v1/users/me/trading-permission", || {
        put(put_trading_permission)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 资料回显。`plan_tier` 是**其它接口的输入**（模型 locked），一并回显方便前端解释。
///
/// # 对齐 dsalpha 的 `User`（`apps/web/src/types/api.ts`）
///
/// 前端 `User.user_id` / `name` 是必填，后端旧键是 `id` / `display_name`；这里
/// **加别名而不删旧键**（旧客户端仍读 `id`）。其余字段：
///
/// - `email`：v1 没有存过邮箱（认证层不发），诚实 `null`；
/// - `locale`：preferences `other_preference.locale`（兼容顶层同名键），
///   没有就是 `"en"`；
/// - `timezone`：同一来源，没有就是 `null`；
/// - `has_api_key`：`user_api_keys` 非空；
/// - `has_oauth_token`：订阅 OAuth（`oauth:codex|grok|claude` 的 connected /
///   needs_reauth）或 MCP 第三方 OAuth 有 token；
/// - `onboarding_completed`：preferences `other_preference.onboarding` 里的
///   dsalpha 完成标记（v1 没有自己的 onboarding 流程，缺省 false）；
/// - `personalization_completed`：前端定义为"有自己的 key"，即 `has_api_key`。
async fn user_json(state: &AppState, user: &UserRecord) -> Result<Value, ApiError> {
    let preferences = state.stores.user.get_preferences(&user.id).await?;
    let has_api_key = !state.stores.user.list_api_keys(&user.id).await?.is_empty();
    let has_oauth_token = has_oauth_connection(state, &user.id).await?;
    Ok(json!({
        "id": user.id,
        "display_name": user.display_name,
        "avatar_url": user.avatar_url,
        "plan_tier": user.plan_tier,
        // 前端 Setup 门禁读这两个字段：本部署自带密钥 → 不需要用户再配 key；
        // `access_tier` 是我们单一档位（plan_tier）对外的等价表示。
        "deployment_serves": state.catalog.deployment_serves(),
        "access_tier": user.plan_tier,
        "created_at": user.created_at,
        "updated_at": user.updated_at,
        // dsalpha `User` 的必填标识与别名。
        "user_id": user.id,
        "name": user.display_name,
        // 没有数据来源的字段：诚实 null，不是编一个值。
        "email": Value::Null,
        "timezone": preference_text(&preferences, "timezone"),
        "locale": preference_text(&preferences, "locale").unwrap_or("en"),
        "has_api_key": has_api_key,
        "has_oauth_token": has_oauth_token,
        "personalization_completed": has_api_key,
        "onboarding_completed": onboarding_completed(&preferences),
    }))
}

/// preferences 里的一个文本设置：`other_preference.<key>` 优先，顶层同名键兜底
/// （P1 早期的落库形状）。空白串当没有。
///
/// `pub(crate)`：会话 system 的时区段（issue #188）要走**同一份**取值语义，
/// 否则设置页能存、提示词读不到。
pub(crate) fn preference_text<'a>(preferences: &'a Value, key: &str) -> Option<&'a str> {
    let nested = preferences
        .get("other_preference")
        .and_then(|other| other.get(key));
    nested
        .or_else(|| preferences.get(key))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// dsalpha 的 onboarding 完成标记。v1 没有自己的 onboarding 流程，这里只认
/// preferences 里已有的标记：`other_preference.onboarding` 是 `true`，或它的
/// `gettingStartedDoneAt` / `completedAt` 有非空值。**缺省 = false**（没走过就是没走过）。
fn onboarding_completed(preferences: &Value) -> bool {
    let Some(onboarding) = preferences
        .get("other_preference")
        .and_then(|other| other.get("onboarding"))
    else {
        return false;
    };
    if onboarding.as_bool() == Some(true) {
        return true;
    }
    let Some(fields) = onboarding.as_object() else {
        return false;
    };
    ["gettingStartedDoneAt", "completedAt"].iter().any(|key| {
        fields.get(*key).is_some_and(|value| match value {
            Value::Null | Value::Bool(false) => false,
            Value::String(text) => !text.trim().is_empty(),
            _ => true,
        })
    })
}

/// 有没有一条 OAuth 连接：订阅账号（provider oauth）或 MCP 第三方 OAuth。
///
/// 只看"有 token / 已连接"，不解密、不回显任何凭据。
async fn has_oauth_connection(state: &AppState, user_id: &str) -> Result<bool, ApiError> {
    use crate::integrations::oauth::{KEYS, store_provider};

    for key in KEYS {
        let provider = store_provider(key);
        let accounts = state
            .stores
            .integrations
            .list(user_id, &provider)
            .await
            .map_err(|err| {
                tracing::error!(provider = %provider, error = %err, "读取 OAuth 账号失败");
                ApiError::Internal("读取 OAuth 连接失败".to_owned())
            })?;
        if accounts
            .iter()
            .any(|account| matches!(account.status.as_str(), "connected" | "needs_reauth"))
        {
            return Ok(true);
        }
    }

    let servers = state
        .stores
        .mcp_user
        .list_servers(user_id)
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "读取用户 MCP server 失败");
            ApiError::Internal("读取 MCP 连接失败".to_owned())
        })?;
    Ok(servers.iter().any(|server| {
        crate::mcp_oauth::read_oauth(&server.provider_config)
            .is_some_and(|oauth| oauth.access_token.is_some() || oauth.refresh_token.is_some())
    }))
}

/// 公开的 key 元数据：**没有明文，也没有密文**。
fn api_key_json(key: &ApiKeyRecord) -> Value {
    json!({
        "provider": key.provider,
        "fingerprint": key.fingerprint,
        "created_at": key.created_at,
    })
}

fn trading_permission_json(permission: &TradingPermissionRecord) -> Value {
    json!({
        "level": permission.level.as_str(),
        "updated_at": permission.updated_at,
    })
}

// ---------------------------------------------------------------- 资料

/// `GET /api/v1/users/me` —— 首访即建（幂等），返回 tier。
pub async fn get_me(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let user = state.stores.user.get_or_create(&principal.user_id).await?;
    Ok(Json(user_json(&state, &user).await?))
}

#[derive(Debug, Default, Deserialize)]
pub struct UpdateProfileBody {
    /// 省略或 `null` = 不修改。空字符串非法。
    #[serde(default)]
    pub display_name: Option<String>,
    /// 省略或 `null` = 不修改。必须是 http(s) URL。
    #[serde(default)]
    pub avatar_url: Option<String>,
}

/// 资料字段的唯一校验点：`PUT /me`、`POST /users`、`POST /auth/sync` 共用，
/// 避免三条入口各写一份"多长算太长"。
fn normalize_display_name(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::BadRequest("display_name 不能为空".to_owned()));
    }
    if trimmed.chars().count() > 100 {
        return Err(ApiError::BadRequest(
            "display_name 最多 100 个字符".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn normalize_avatar_url(raw: &str) -> Result<String, ApiError> {
    let trimmed = raw.trim();
    if trimmed.len() > 2048 {
        return Err(ApiError::BadRequest("avatar_url 过长".to_owned()));
    }
    if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
        return Err(ApiError::BadRequest(
            "avatar_url 必须是 http(s) URL".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

/// `PUT /api/v1/users/me` —— 部分更新资料；用户不存在时先建。
pub async fn put_me(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<UpdateProfileBody>,
) -> Result<Json<Value>, ApiError> {
    let display_name = body
        .display_name
        .as_deref()
        .map(normalize_display_name)
        .transpose()?;
    let avatar_url = body
        .avatar_url
        .as_deref()
        .map(normalize_avatar_url)
        .transpose()?;

    state.stores.user.get_or_create(&principal.user_id).await?;
    let user = state
        .stores
        .user
        .update_profile(
            &principal.user_id,
            display_name.as_deref(),
            avatar_url.as_deref(),
        )
        .await?;
    Ok(Json(user_json(&state, &user).await?))
}

// ---------------------------------------------------------------- 身份自举

/// `POST /api/v1/users` 与 `POST /api/v1/auth/sync` 的请求体。
///
/// **只有两个允许客户端写的字段。** `plan_tier`（付费等级）、`created_at`、
/// `id` 都不在结构体里：serde 默认忽略未知字段，所以客户端传了也只会被丢弃
/// —— 这是"敏感字段不接受"的实现方式（不是靠 handler 里逐个检查）。
#[derive(Debug, Default, Deserialize)]
pub struct EnsureUserBody {
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

/// 解析请求体里允许的两个字段（其余忽略）。
fn ensure_fields(body: &EnsureUserBody) -> Result<(Option<String>, Option<String>), ApiError> {
    Ok((
        body.display_name
            .as_deref()
            .map(normalize_display_name)
            .transpose()?,
        body.avatar_url
            .as_deref()
            .map(normalize_avatar_url)
            .transpose()?,
    ))
}

/// `POST /api/v1/users` —— **ensure** 语义。
///
/// 已存在 → `200`；不存在 → 建行并返回 `201` + `Content-Location`。
/// 幂等：连续两次调用不会重置 `plan_tier` / `created_at`，也不会产生第二行。
///
/// 为什么不接受 `id`：`users.id` 是 JWT 的 `sub`（见迁移 0005），
/// 让请求体指定 id 等于让客户端冒充别人。
pub async fn ensure_user(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<EnsureUserBody>,
) -> Result<Response, ApiError> {
    let (display_name, avatar_url) = ensure_fields(&body)?;

    if let Some(existing) = state.stores.user.get(&principal.user_id).await? {
        let user = if display_name.is_some() || avatar_url.is_some() {
            state
                .stores
                .user
                .update_profile(
                    &principal.user_id,
                    display_name.as_deref(),
                    avatar_url.as_deref(),
                )
                .await?
        } else {
            existing
        };
        return Ok((StatusCode::OK, Json(user_json(&state, &user).await?)).into_response());
    }

    state.stores.user.get_or_create(&principal.user_id).await?;
    let user = state
        .stores
        .user
        .update_profile(
            &principal.user_id,
            display_name.as_deref(),
            avatar_url.as_deref(),
        )
        .await?;
    // `users/me` 是这条 ensure 之后的稳定读取位置。
    Ok(crate::routes::user_center::created(
        "/api/v1/users/me",
        user_json(&state, &user).await?,
    ))
}

/// `POST /api/v1/auth/sync` —— 登录后把 auth 的档案同步进来。
///
/// **以 auth 的 `sub` 为准**：`user_id` 唯一来源是 [`Principal`]（JWT 的 `sub`），
/// 请求体里的 `sub` / `plan_tier` / `created_at` 一律忽略。两次调用只留一行，
/// 套餐等级只由内部接口（`UserStore::set_plan_tier`，订阅 webhook）改。
pub async fn auth_sync(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<EnsureUserBody>,
) -> Result<Json<Value>, ApiError> {
    let (display_name, avatar_url) = ensure_fields(&body)?;

    let created = state.stores.user.get(&principal.user_id).await?.is_none();
    let user = state.stores.user.get_or_create(&principal.user_id).await?;
    // 幂等：没带字段时就原样返回（不刷新 `updated_at` 以外的任何东西）。
    let user = if display_name.is_some() || avatar_url.is_some() {
        state
            .stores
            .user
            .update_profile(
                &principal.user_id,
                display_name.as_deref(),
                avatar_url.as_deref(),
            )
            .await?
    } else {
        user
    };
    tracing::info!(
        user = %principal.user_id,
        created,
        "auth/sync 完成"
    );
    Ok(Json(user_json(&state, &user).await?))
}

// ---------------------------------------------------------------- 偏好

/// `GET /api/v1/users/me/preferences` —— 新用户返回 `{}`（不是 404）。
///
/// 派生计数（`other_preference.user_data_counts`）是服务端内部状态，由
/// [`crate::investing_profile::refresh_profile`] 维护，不进偏好契约的回显。
pub async fn get_preferences(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let preferences = state
        .stores
        .user
        .get_preferences(&principal.user_id)
        .await?;
    Ok(Json(crate::investing_profile::without_managed_counts(
        preferences,
    )))
}

/// `PUT /api/v1/users/me/preferences` —— **合并写入**，返回落库后的对象。
///
/// 两个**严格布尔**键（P2 用户级永久允许）在这里校验：
/// `auto_approve_delegate` / `auto_approve_workspace_create`。值不是 JSON bool
/// 时回 400，不猜用户意图（字符串 `"yes"`、数字 `1` 都不当 true）。
/// 其它键原样透传（偏好是开放对象，未知键不属于本层）。
///
/// 写完刷新 `.agents/user/profile/*` 与 prompt 计数（issue #236）：失败只
/// `WARN`，不回滚也不拦请求——DB 是真相，文件是派生物。
pub async fn put_preferences(
    State(state): State<AppState>,
    principal: Principal,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    // 派生计数只由服务端写：客户端带了这个键也不认。
    let payload = crate::investing_profile::without_managed_counts(payload);
    if !payload.is_object() {
        return Err(ApiError::BadRequest(
            "preferences 必须是 JSON 对象".to_owned(),
        ));
    }
    // 键在前端的形状是 `other_preference.<key>`（`useAutoApprove`），
    // 顶层同名键是 P1 早期的落库形状，一并校验以兼容存量数据。
    let nested = payload.get("other_preference");
    for key in [
        crate::approval_broker::auto_approve_preference_key(roostbot_core::ActionKind::Delegate)
            .expect("delegate 有偏好键"),
        crate::approval_broker::auto_approve_preference_key(
            roostbot_core::ActionKind::WorkspaceCreate,
        )
        .expect("workspace_create 有偏好键"),
    ] {
        if let Some(value) = nested.and_then(|other| other.get(key))
            && !value.is_boolean()
        {
            return Err(ApiError::bad_request_with(serde_json::json!({
                "code": "invalid_preference",
                "key": format!("other_preference.{key}"),
                "expected": "boolean",
            })));
        }
        if let Some(value) = payload.get(key)
            && !value.is_boolean()
        {
            return Err(ApiError::bad_request_with(serde_json::json!({
                "code": "invalid_preference",
                "key": key,
                "expected": "boolean",
            })));
        }
    }
    state.stores.user.get_or_create(&principal.user_id).await?;
    // **不是整对象替换**：前端每个设置面板只发自己那一列，服务端必须合并
    // （`model_preference` 递归、其余浅合并、null 删键），否则保存一个设置
    // 会把兄弟键全冲掉。语义只有一份，见 store 的 `merge_preference_patch`。
    let merged = state
        .stores
        .user
        .merge_preferences(&principal.user_id, &payload)
        .await?;
    // 文件与计数都是派生物：刷新失败只 WARN，请求照常成功。
    crate::investing_profile::refresh_profile(&state, &principal.user_id).await;
    Ok(Json(crate::investing_profile::without_managed_counts(
        merged,
    )))
}

// ---------------------------------------------------------------- API keys

#[derive(Deserialize)]
pub struct PutApiKeyBody {
    pub provider: String,
    /// 明文 provider key。**只用于封装一次，之后丢弃。**
    #[serde(alias = "api_key")]
    pub key: String,
}

/// 手写 `Debug`：key 绝不能出现在日志 / panic 信息 / 错误链里。
impl std::fmt::Debug for PutApiKeyBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PutApiKeyBody")
            .field("provider", &self.provider)
            .field("key", &"<redacted>")
            .finish()
    }
}

/// provider 只允许稳定标识符：`[A-Za-z0-9_-]{1,64}`。
///
/// 不做白名单（BYOK 的 provider 清单还没落地），但拒绝路径分隔符等
/// 会污染 URL / 日志的字符。
fn normalize_provider(raw: &str) -> Result<String, ApiError> {
    let provider = raw.trim();
    if provider.is_empty()
        || provider.len() > 64
        || !provider
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err(ApiError::BadRequest(
            "provider 必须是 1-64 位 ASCII 字母、数字、- 或 _".to_owned(),
        ));
    }
    Ok(provider.to_owned())
}

/// `GET /api/v1/users/me/api-keys` —— 只列指纹，永不解密、永不回显。
pub async fn list_api_keys(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let keys = state.stores.user.list_api_keys(&principal.user_id).await?;
    let keys: Vec<Value> = keys.iter().map(api_key_json).collect();
    Ok(Json(json!({ "keys": keys })))
}

/// `PUT /api/v1/users/me/api-keys` —— 单条 upsert。
///
/// 请求体：`{"provider": "openai", "key": "sk-..."}`（`api_key` 是别名）。
/// 响应只含指纹；明文在这一帧之后不再被任何结构引用。
pub async fn put_api_key(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<PutApiKeyBody>,
) -> Result<Json<Value>, ApiError> {
    let provider = normalize_provider(&body.provider)?;

    // 只做形状校验，不回显、不记录值。
    if body.key.is_empty() || body.key.len() > 4096 || !body.key.is_ascii() {
        return Err(ApiError::BadRequest(
            "key 必须是 1-4096 字节的 ASCII 字符串".to_owned(),
        ));
    }

    state.stores.user.get_or_create(&principal.user_id).await?;

    // 明文在此只出现两次：算指纹、封装；之后 body 被 drop。
    let fingerprint = state.secrets.fingerprint(&body.key);
    let ciphertext = state.secrets.seal(&body.key).map_err(|err| {
        tracing::error!(provider = %provider, error = %err, "API key 封装失败");
        ApiError::Internal("API key 保存失败".to_owned())
    })?;
    drop(body);

    let record = state
        .stores
        .user
        .put_api_key(&principal.user_id, &provider, &ciphertext, &fingerprint)
        .await?;
    Ok(Json(api_key_json(&record)))
}

/// `DELETE /api/v1/users/me/api-keys/{provider}` —— 204；不存在则 404。
pub async fn delete_api_key(
    State(state): State<AppState>,
    principal: Principal,
    Path(provider): Path<String>,
) -> Result<StatusCode, ApiError> {
    let provider = normalize_provider(&provider)?;
    if state
        .stores
        .user
        .delete_api_key(&principal.user_id, &provider)
        .await?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::NotFound(format!(
            "provider {provider} 没有保存的 key"
        )))
    }
}

// ---------------------------------------------------------------- 交易权限

#[derive(Debug, Deserialize)]
pub struct TradingPermissionBody {
    /// `none | read | trade`。用字符串解析而不是 enum，
    /// 这样非法值走统一的 `{"detail": "..."}` 400，而不是 axum 的 422 文本。
    pub level: String,
}

/// `GET /api/v1/users/me/trading-permission` —— 未设置时为 `none`。
pub async fn get_trading_permission(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let permission = state
        .stores
        .user
        .get_trading_permission(&principal.user_id)
        .await?;
    Ok(Json(trading_permission_json(&permission)))
}

/// `PUT /api/v1/users/me/trading-permission` —— 只接受 `none | read | trade`。
pub async fn put_trading_permission(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<TradingPermissionBody>,
) -> Result<Json<Value>, ApiError> {
    let level = TradingLevel::parse(body.level.trim())
        .ok_or_else(|| ApiError::BadRequest("level 必须是 none、read 或 trade".to_owned()))?;
    state.stores.user.get_or_create(&principal.user_id).await?;
    let permission = state
        .stores
        .user
        .put_trading_permission(&principal.user_id, level)
        .await?;
    Ok(Json(trading_permission_json(&permission)))
}

#[cfg(test)]
mod preference_tests {
    use roostbot_core::{Env, Settings};
    use serde_json::json;
    use uuid::Uuid;

    use super::*;
    use crate::auth::Principal;

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-prefs-{}", Uuid::now_v7())),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    /// PUT 是**部分 patch**：保存一个面板不能冲掉其他面板。
    #[tokio::test]
    async fn preference_patch_merges_instead_of_replacing() {
        let state = AppState::builder(settings(), None).build();
        let principal = Principal {
            user_id: "user-alice".to_owned(),
        };
        let _ = put_preferences(
            State(state.clone()),
            principal.clone(),
            Json(json!({"theme": "dark"})),
        )
        .await
        .expect("首次写");
        let Json(saved) = put_preferences(
            State(state.clone()),
            principal.clone(),
            Json(json!({"other_preference": {"auto_approve_handoffs": true}})),
        )
        .await
        .expect("第二次写");
        assert_eq!(saved["theme"], "dark", "兄弟键必须保留");
        assert_eq!(saved["other_preference"]["auto_approve_handoffs"], true);
        let stored = state
            .stores
            .user
            .get_preferences(&principal.user_id)
            .await
            .expect("读回");
        assert_eq!(stored["theme"], "dark");
    }

    /// issue #236：派生计数落库供会话 system 渲染，但不进 HTTP 偏好契约。
    #[tokio::test]
    async fn managed_user_data_counts_are_stored_but_not_echoed() {
        let state = AppState::builder(settings(), None).build();
        let principal = Principal {
            user_id: "user-alice".to_owned(),
        };

        // 空数据也写一份 0:0 计数（覆盖"以前有、现在删空"的旧值）。
        let Json(saved) = put_preferences(
            State(state.clone()),
            principal.clone(),
            Json(json!({"theme": "dark"})),
        )
        .await
        .expect("写偏好");
        assert_eq!(saved, json!({"theme": "dark"}), "派生计数不回显");

        let stored = state
            .stores
            .user
            .get_preferences(&principal.user_id)
            .await
            .expect("读回");
        assert_eq!(
            stored["other_preference"]["user_data_counts"]["portfolio_count"],
            0
        );
        assert_eq!(
            stored["other_preference"]["user_data_counts"]["watchlist_summary"],
            "0:0"
        );

        // 客户端不能写这个内部键（带了也被服务端覆盖 / 剥掉）。
        let Json(saved) = put_preferences(
            State(state.clone()),
            principal.clone(),
            Json(json!({
                "other_preference": {
                    "user_data_counts": { "portfolio_count": 99 }
                }
            })),
        )
        .await
        .expect("写偏好");
        assert_eq!(saved, json!({"theme": "dark"}), "客户端不能注入内部计数");
        let stored = state
            .stores
            .user
            .get_preferences(&principal.user_id)
            .await
            .expect("读回");
        assert_eq!(
            stored["other_preference"]["user_data_counts"]["portfolio_count"], 0,
            "内部计数以服务端计算值为准"
        );

        let Json(fetched) = get_preferences(State(state), principal)
            .await
            .expect("GET 偏好");
        assert_eq!(fetched, json!({"theme": "dark"}), "GET 同样不暴露内部键");
    }

    /// P2：两个永久允许键必须是**严格布尔**；字符串 "yes" → 400，不猜。
    #[tokio::test]
    async fn preference_values_must_be_booleans() {
        let state = AppState::builder(settings(), None).build();
        let principal = Principal {
            user_id: "user-alice".to_owned(),
        };

        let err = put_preferences(
            State(state.clone()),
            principal.clone(),
            Json(json!({"other_preference": {"auto_approve_handoffs": "yes"}})),
        )
        .await
        .expect_err("非 bool 必须 400");
        assert_eq!(err.status(), axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(err.detail_json()["code"], "invalid_preference");
        assert_eq!(
            err.detail_json()["key"],
            "other_preference.auto_approve_handoffs"
        );

        // 数字 1 也不算 true。
        let err = put_preferences(
            State(state.clone()),
            principal.clone(),
            Json(json!({"other_preference": {"auto_approve_workspace_creation": 1}})),
        )
        .await
        .expect_err("数字不是 bool");
        assert_eq!(err.detail_json()["code"], "invalid_preference");

        // 合法：bool true / false 都接受，落库后原样返回。
        let Json(saved) = put_preferences(
            State(state.clone()),
            principal.clone(),
            Json(json!({
                "other_preference": {
                    "auto_approve_handoffs": true,
                    "auto_approve_workspace_creation": false,
                },
                "theme": "dark",
            })),
        )
        .await
        .expect("bool 合法");
        assert_eq!(saved["other_preference"]["auto_approve_handoffs"], true);
        assert_eq!(saved["theme"], "dark");
        let stored = state
            .stores
            .user
            .get_preferences(&principal.user_id)
            .await
            .expect("读回偏好");
        assert_eq!(stored["other_preference"]["auto_approve_handoffs"], true);
        // 缺省 = 每次问（读取点按严格 true 判定，见 approval_broker 的测试）。
        state
            .stores
            .user
            .put_preferences(&principal.user_id, &json!({}))
            .await
            .expect("清空偏好");
        let empty = state
            .stores
            .user
            .get_preferences(&principal.user_id)
            .await
            .expect("读回空偏好");
        assert!(empty.get("auto_approve_delegate").is_none());
    }
}

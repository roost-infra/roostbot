//! 用户中心：`/api/v1/users/me/*`。
//!
//! 批次 2 的 9 条 P0 接口（资料、偏好、BYOK key、交易权限）+ 批次 2b 的
//! 2 条**身份自举**接口：
//!
//! - `POST /api/v1/users`：ensure 语义（存在 200 / 新建 201），
//!   请求体接受资料字段 `display_name`（`name` 别名）/ `avatar_url` / `email` /
//!   `timezone` / `locale` / `onboarding_completed` / `personalization_completed`；
//!   **`plan_tier`、`created_at`、`id` 一律不接受**（DTO 里没有这些字段，
//!   多余字段被忽略而不是"顺便改掉"）。
//! - `POST /api/v1/auth/sync`：以 auth 的 `sub`（= [`Principal::user_id`]）为准做
//!   幂等 upsert；资料字段**只补缺**，不覆盖用户在 Settings 里的显式选择。
//!   两次调用只留一行，套餐等级只由内部接口（订阅 webhook）改。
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
/// - `email`：`PUT /users/me` / `auth/sync` 写入 `other_preference.email`；
///   认证层没给过就是 `null`（诚实空值，不编造）；
/// - `locale`：preferences `other_preference.locale`（兼容顶层同名键），
///   没有就是 `"en"`；
/// - `timezone`：同一来源，没有就是 `null`；
/// - `has_api_key`：`user_api_keys` 非空；
/// - `has_oauth_token`：订阅 OAuth（`oauth:codex|grok|claude` 的 connected /
///   needs_reauth）或 MCP 第三方 OAuth 有 token；
/// - `onboarding_completed`：显式存储的 `other_preference.onboarding_completed`
///   优先；没有显式值时兼容 dsalpha 的 `other_preference.onboarding` 完成标记；
/// - `personalization_completed`：显式存储的
///   `other_preference.personalization_completed` 优先；没有显式值时兼容旧语义
///   （"有自己的 key" = `has_api_key`），避免存量用户被重置为未完成。
async fn user_json(state: &AppState, user: &UserRecord) -> Result<Value, ApiError> {
    let preferences = state.stores.user.get_preferences(&user.id).await?;
    let has_api_key = !state.stores.user.list_api_keys(&user.id).await?.is_empty();
    let has_oauth_token = has_oauth_connection(state, &user.id).await?;
    // Console `access_tier` 是真相；缓存未命中 / 过期时请求级刷新会先补缓存
    // （见 `crate::tier`），这里只读缓存，刷新失败才回退本地档位（#234）。
    let plan_tier = crate::tier::plan_tier_for_user(state, &user.id).await;
    Ok(json!({
        "id": user.id,
        "display_name": user.display_name,
        "avatar_url": user.avatar_url,
        "plan_tier": plan_tier,
        // 前端 Setup 门禁读这两个字段：本部署自带密钥 → 不需要用户再配 key；
        // `access_tier` 与模型锁定使用同一个档位来源。
        "deployment_serves": state.catalog.deployment_serves(),
        "access_tier": plan_tier,
        "created_at": user.created_at,
        "updated_at": user.updated_at,
        // dsalpha `User` 的必填标识与别名。
        "user_id": user.id,
        "name": user.display_name,
        // 用户与 auth 都没提供过时才是空值：诚实 null，不是编一个值。
        "email": preference_text(&preferences, "email"),
        "timezone": preference_text(&preferences, "timezone"),
        "locale": preference_text(&preferences, "locale").unwrap_or("en"),
        "has_api_key": has_api_key,
        "has_oauth_token": has_oauth_token,
        // 显式值优先；缺省回退旧推导，兼容没有新字段的存量数据。
        "personalization_completed": preference_bool(&preferences, "personalization_completed")
            .unwrap_or(has_api_key),
        "onboarding_completed": preference_bool(&preferences, "onboarding_completed")
            .unwrap_or_else(|| onboarding_completed(&preferences)),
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

/// preferences 里的一个布尔设置：取值语义与 [`preference_text`] 一致
/// （`other_preference.<key>` 优先，顶层同名键兜底）。
fn preference_bool(preferences: &Value, key: &str) -> Option<bool> {
    preferences
        .get("other_preference")
        .and_then(|other| other.get(key))
        .or_else(|| preferences.get(key))
        .and_then(Value::as_bool)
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

/// 资料请求体：`PUT /users/me`、`POST /users`、`POST /auth/sync` 共用。
///
/// **只有资料字段。** `plan_tier`（付费等级）、`created_at`、`id` 都不在结构体里：
/// serde 默认忽略未知字段，所以客户端传了也只会被丢弃 —— 这是"敏感字段不接受"
/// 的实现方式（不是靠 handler 里逐个检查）。
///
/// 省略或 `null` = 不修改。`name` 是前端 AccountPanel 发来的字段名，作为
/// `display_name` 的别名接受（响应里本来就有 `name` 别名）。
#[derive(Debug, Default, Deserialize)]
pub struct ProfileBody {
    #[serde(default, alias = "name")]
    pub display_name: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub email: Option<String>,
    #[serde(default)]
    pub timezone: Option<String>,
    #[serde(default)]
    pub locale: Option<String>,
    #[serde(default)]
    pub onboarding_completed: Option<bool>,
    #[serde(default)]
    pub personalization_completed: Option<bool>,
}

/// 两个身份入口沿用旧名字，避免调用点 / 文档里的 DTO 名忽然消失。
pub type UpdateProfileBody = ProfileBody;
pub type EnsureUserBody = ProfileBody;

/// 通过校验后的资料 patch。所有 `None` 都表示"这个字段不动"。
#[derive(Debug, Default)]
struct ProfilePatch {
    display_name: Option<String>,
    avatar_url: Option<String>,
    email: Option<String>,
    timezone: Option<String>,
    locale: Option<String>,
    onboarding_completed: Option<bool>,
    personalization_completed: Option<bool>,
}

/// 支持的语言列表与前端 `SUPPORTED_LOCALES` 对齐；`en` / `zh` 是
/// `GET /users/me` 的历史默认值与存量数据，一并接受。
const SUPPORTED_LOCALES: &[&str] = &["en", "en-US", "zh", "zh-CN"];

/// 资料字段的唯一校验点：三条入口共用，避免各写一份"多长算太长"。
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

/// 邮箱只做边界校验，不尝试完整 RFC 5322（那需要新依赖，也不会让投递更可靠）。
/// 认证层拿到的邮箱同样过这里，避免把上游的脏值直接回显。
fn normalize_email(raw: &str) -> Result<String, ApiError> {
    let email = raw.trim();
    let invalid = || ApiError::BadRequest("email 格式不合法".to_owned());
    if email.is_empty() || email.len() > 254 {
        return Err(invalid());
    }
    let mut parts = email.split('@');
    let local = parts.next().unwrap_or_default();
    let domain = parts.next().unwrap_or_default();
    if parts.next().is_some()
        || local.is_empty()
        || local.len() > 64
        || local.starts_with('.')
        || local.ends_with('.')
        || local.contains("..")
        || !local
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "!#$%&'*+/=?^_`{|}~.-".contains(ch))
    {
        return Err(invalid());
    }
    if domain.is_empty()
        || !domain.contains('.')
        || domain.starts_with('.')
        || domain.ends_with('.')
        || domain.contains("..")
        || !domain
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '.')
        || domain
            .split('.')
            .any(|label| label.is_empty() || label.starts_with('-') || label.ends_with('-'))
    {
        return Err(invalid());
    }
    Ok(email.to_owned())
}

/// IANA 时区：`chrono-tz` 是现有依赖（会话时区段已经在用），解析成功即可。
fn normalize_timezone(raw: &str) -> Result<String, ApiError> {
    let timezone = raw.trim();
    if timezone.is_empty() || timezone.parse::<chrono_tz::Tz>().is_err() {
        return Err(ApiError::BadRequest(
            "timezone 必须是 IANA 时区（如 Asia/Shanghai）".to_owned(),
        ));
    }
    Ok(timezone.to_owned())
}

fn normalize_locale(raw: &str) -> Result<String, ApiError> {
    let locale = raw.trim();
    if !SUPPORTED_LOCALES.contains(&locale) {
        return Err(ApiError::BadRequest(format!(
            "locale 必须是 {} 之一",
            SUPPORTED_LOCALES.join(" / ")
        )));
    }
    Ok(locale.to_owned())
}

impl ProfileBody {
    fn validate(&self) -> Result<ProfilePatch, ApiError> {
        Ok(ProfilePatch {
            display_name: self
                .display_name
                .as_deref()
                .map(normalize_display_name)
                .transpose()?,
            avatar_url: self
                .avatar_url
                .as_deref()
                .map(normalize_avatar_url)
                .transpose()?,
            email: self.email.as_deref().map(normalize_email).transpose()?,
            timezone: self
                .timezone
                .as_deref()
                .map(normalize_timezone)
                .transpose()?,
            locale: self.locale.as_deref().map(normalize_locale).transpose()?,
            onboarding_completed: self.onboarding_completed,
            personalization_completed: self.personalization_completed,
        })
    }
}

/// 资料里落在 preferences 的部分。沿用既有形状 `other_preference.<key>`：
/// `GET /users/me` 与会话 system 的时区段读的是同一份数据。
///
/// 不列化进 `users` 表：这五个字段没有唯一索引 / 外键需求，JSONB 已经是它们的
/// 既定归宿；新增列只会让三条写入口多一次迁移协调。
fn profile_preference_patch(patch: &ProfilePatch) -> Option<Value> {
    let mut other = serde_json::Map::new();
    let mut put_text = |key: &str, value: &Option<String>| {
        if let Some(value) = value {
            other.insert(key.to_owned(), Value::String(value.clone()));
        }
    };
    put_text("email", &patch.email);
    put_text("timezone", &patch.timezone);
    put_text("locale", &patch.locale);
    if let Some(value) = patch.onboarding_completed {
        other.insert("onboarding_completed".to_owned(), Value::Bool(value));
    }
    if let Some(value) = patch.personalization_completed {
        other.insert("personalization_completed".to_owned(), Value::Bool(value));
    }
    (!other.is_empty()).then(|| json!({ "other_preference": other }))
}

/// 写一个资料 patch：`users` 列与 preferences 各自只写有值的字段。
async fn apply_profile_patch(
    state: &AppState,
    user_id: &str,
    patch: &ProfilePatch,
) -> Result<(), ApiError> {
    if patch.display_name.is_some() || patch.avatar_url.is_some() {
        state
            .stores
            .user
            .update_profile(
                user_id,
                patch.display_name.as_deref(),
                patch.avatar_url.as_deref(),
            )
            .await?;
    }
    if let Some(preferences) = profile_preference_patch(patch) {
        state
            .stores
            .user
            .merge_preferences(user_id, &preferences)
            .await?;
    }
    Ok(())
}

/// auth/sync 用：只填空缺，不覆盖用户已经显式设置的值。
///
/// auth 每次登录都会带 `email` 与浏览器探测出的 `timezone`，直接写会让
/// Settings 里的选择在下次登录时被冲掉。因此逐字段判断"当前是否已有值"：
/// 已有值（包括旧数据里的 dsalpha onboarding 标记）就丢弃本次提供的值。
fn fill_missing_profile(
    provided: ProfilePatch,
    user: &UserRecord,
    preferences: &Value,
) -> ProfilePatch {
    fn keep(provided: Option<String>, present: bool) -> Option<String> {
        if present { None } else { provided }
    }
    ProfilePatch {
        display_name: keep(provided.display_name, user.display_name.is_some()),
        avatar_url: keep(provided.avatar_url, user.avatar_url.is_some()),
        email: keep(
            provided.email,
            preference_text(preferences, "email").is_some(),
        ),
        timezone: keep(
            provided.timezone,
            preference_text(preferences, "timezone").is_some(),
        ),
        locale: keep(
            provided.locale,
            preference_text(preferences, "locale").is_some(),
        ),
        onboarding_completed: if preference_bool(preferences, "onboarding_completed").is_some()
            || onboarding_completed(preferences)
        {
            None
        } else {
            provided.onboarding_completed
        },
        personalization_completed: if preference_bool(preferences, "personalization_completed")
            .is_some()
        {
            None
        } else {
            provided.personalization_completed
        },
    }
}

/// `PUT /api/v1/users/me` —— 部分更新资料；用户不存在时先建。
pub async fn put_me(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<UpdateProfileBody>,
) -> Result<Json<Value>, ApiError> {
    let patch = body.validate()?;
    state.stores.user.get_or_create(&principal.user_id).await?;
    apply_profile_patch(&state, &principal.user_id, &patch).await?;
    let user = state.stores.user.get_or_create(&principal.user_id).await?;
    Ok(Json(user_json(&state, &user).await?))
}

// ---------------------------------------------------------------- 身份自举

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
    let patch = body.validate()?;
    let existed = state.stores.user.get(&principal.user_id).await?.is_some();
    state.stores.user.get_or_create(&principal.user_id).await?;
    apply_profile_patch(&state, &principal.user_id, &patch).await?;
    let user = state.stores.user.get_or_create(&principal.user_id).await?;
    if existed {
        return Ok((StatusCode::OK, Json(user_json(&state, &user).await?)).into_response());
    }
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
///
/// 与 `PUT /me` 的差别：auth/sync 是**补缺**，不是覆盖。登录时浏览器探测的
/// timezone / auth 侧的 email 只在用户还没有值时落库，Settings 的选择优先。
pub async fn auth_sync(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<EnsureUserBody>,
) -> Result<Json<Value>, ApiError> {
    let provided = body.validate()?;

    let created = state.stores.user.get(&principal.user_id).await?.is_none();
    let user = state.stores.user.get_or_create(&principal.user_id).await?;
    let preferences = state
        .stores
        .user
        .get_preferences(&principal.user_id)
        .await?;
    let patch = fill_missing_profile(provided, &user, &preferences);
    apply_profile_patch(&state, &principal.user_id, &patch).await?;
    let user = state.stores.user.get_or_create(&principal.user_id).await?;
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

/// 偏好形状错误：统一的 `invalid_preference` detail（键 + 期望类型）。
fn invalid_preference(key: impl Into<String>, expected: &str) -> ApiError {
    ApiError::bad_request_with(serde_json::json!({
        "code": "invalid_preference",
        "key": key.into(),
        "expected": expected,
    }))
}

/// 已知键的类型校验。`null` 是「删这个键」的 wire 形状，任何类型都接受。
fn check_typed(
    bag: &serde_json::Map<String, Value>,
    keys: &[&str],
    prefix: &str,
    expected: &str,
    ok: impl Fn(&Value) -> bool,
) -> Result<(), ApiError> {
    for key in keys {
        if let Some(value) = bag.get(*key)
            && !value.is_null()
            && !ok(value)
        {
            return Err(invalid_preference(format!("{prefix}{key}"), expected));
        }
    }
    Ok(())
}

fn check_string_list(
    bag: &serde_json::Map<String, Value>,
    key: &str,
    prefix: &str,
) -> Result<(), ApiError> {
    check_typed(bag, &[key], prefix, "array of strings", |value| {
        value
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string))
    })
}

/// `model_preference` 的形状（issue #238）。
///
/// 关键不变量：`profiles` 是 `map<string, object|null>`，一个模型的 profile
/// 永远是一整块对象（`null` 用来删掉这个模型的覆盖）。形状不对时直接 400，
/// 不写库——否则坏 profile 会在读取侧被静默当成「没有覆盖」。
fn validate_model_preference(value: &Value) -> Result<(), ApiError> {
    let bag = value
        .as_object()
        .ok_or_else(|| invalid_preference("model_preference", "object"))?;
    check_typed(
        bag,
        &[
            "preferred_model",
            "preferred_background_model",
            "compaction_model",
            "summarization_model",
            "fetch_model",
            "default_model_scope",
            "background_follows",
            "prompt_guidance",
            "compaction_profile",
            "reasoning_effort",
        ],
        "model_preference.",
        "string",
        Value::is_string,
    )?;
    check_typed(
        bag,
        &["fast_mode", "native_compaction", "cold_compaction"],
        "model_preference.",
        "boolean",
        Value::is_boolean,
    )?;
    check_string_list(bag, "fallback_models", "model_preference.")?;
    // custom_models / custom_providers 是对象数组；这里只保证是数组，
    // 元素形状由模型目录消费方按自己的版本容忍。
    check_typed(
        bag,
        &["custom_models", "custom_providers"],
        "model_preference.",
        "array",
        Value::is_array,
    )?;
    let Some(profiles) = bag.get("profiles") else {
        return Ok(());
    };
    if profiles.is_null() {
        return Ok(());
    }
    let profiles = profiles
        .as_object()
        .ok_or_else(|| invalid_preference("model_preference.profiles", "object"))?;
    for (model, profile) in profiles {
        if !profile.is_null() && !profile.is_object() {
            return Err(invalid_preference(
                format!("model_preference.profiles.{model}"),
                "object|null",
            ));
        }
    }
    Ok(())
}

/// `agent_preference` 的已知键。未知键是用户自由写的指令（AgentPanel 的
/// instructions），按开放对象透传，不做形状约束。
fn validate_agent_preference(value: &Value) -> Result<(), ApiError> {
    let bag = value
        .as_object()
        .ok_or_else(|| invalid_preference("agent_preference", "object"))?;
    check_typed(
        bag,
        &["research_depth", "proactivity", "deliverable"],
        "agent_preference.",
        "string",
        Value::is_string,
    )?;
    check_typed(
        bag,
        &["output_format"],
        "agent_preference.",
        "string or array of strings",
        |value| {
            value.is_string()
                || value
                    .as_array()
                    .is_some_and(|items| items.iter().all(Value::is_string))
        },
    )?;
    Ok(())
}

/// `other_preference` 的已知键。对话/外观设置大多是纯前端消费，但落库前
/// 仍然把类型钉死，避免一个数字/对象让前端读取点静默回退到默认值。
fn validate_other_preference(value: &Value) -> Result<(), ApiError> {
    let bag = value
        .as_object()
        .ok_or_else(|| invalid_preference("other_preference", "object"))?;
    check_typed(
        bag,
        &[
            "auto_approve_handoffs",
            "auto_approve_workspace_creation",
            "voice_input_enabled",
            "subagents_default",
        ],
        "other_preference.",
        "boolean",
        Value::is_boolean,
    )?;
    check_typed(
        bag,
        &[
            "artifact_comment_destination",
            "artifact_comment_enter",
            "artifact_answers",
            "turn_display",
            "response_streaming_mode",
            "tool_call_layout",
            "turn_end_scroll",
            "search_provider",
            "search_depth",
            "locale",
            "timezone",
        ],
        "other_preference.",
        "string",
        Value::is_string,
    )?;
    check_string_list(bag, "starred_models", "other_preference.")?;
    check_typed(
        bag,
        &["dashboard", "feature_overrides"],
        "other_preference.",
        "object",
        Value::is_object,
    )?;
    // `onboarding` 在读取侧（[`onboarding_completed`]）既认 dsalpha 的布尔
    // 完成标记，也认带 `gettingStartedDoneAt` / `completedAt` 的对象。校验
    // 必须与读取侧一致，否则存量的布尔形状在 PUT 时会 400。
    check_typed(
        bag,
        &["onboarding"],
        "other_preference.",
        "boolean or object",
        |value| value.is_boolean() || value.is_object(),
    )?;
    Ok(())
}

/// `PUT /api/v1/users/me/preferences` —— **合并写入**，返回落库后的对象。
///
/// 两个**严格布尔**键（P2 用户级永久允许）在这里校验：
/// `auto_approve_delegate` / `auto_approve_workspace_create`。值不是 JSON bool
/// 时回 400，不猜用户意图（字符串 `"yes"`、数字 `1` 都不当 true）。
/// 其它键原样透传（偏好是开放对象，未知键不属于本层）。
///
/// `model_preference` 的 `profiles` 与 `agent_preference` / `other_preference`
/// 的已知键做形状校验（issue #238）；未知键仍原样透传（偏好是开放对象）。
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
    // issue #238：形状校验发生在 `get_or_create` / 合并之前——非法 patch
    // 不写库，返回的合并结果也不会出现半截状态。
    if let Some(value) = payload.get("model_preference")
        && !value.is_null()
    {
        validate_model_preference(value)?;
    }
    if let Some(value) = payload.get("agent_preference")
        && !value.is_null()
    {
        validate_agent_preference(value)?;
    }
    if let Some(value) = payload.get("other_preference")
        && !value.is_null()
    {
        validate_other_preference(value)?;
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
        let principal = Principal::new("user-alice");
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
        let principal = Principal::new("user-alice");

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
        let principal = Principal::new("user-alice");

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

    fn test_state() -> (AppState, Principal) {
        let state = AppState::builder(settings(), None).build();
        let principal = Principal::new("user-alice");
        (state, principal)
    }

    /// #238：`model_preference` 是消费者按形状读取的，坏形状必须在写库前 400。
    #[tokio::test]
    async fn model_preference_shape_is_validated_before_write() {
        let (state, principal) = test_state();
        for (payload, key, expected) in [
            (
                json!({"model_preference": {"profiles": []}}),
                "model_preference.profiles",
                "object",
            ),
            (
                json!({"model_preference": {"profiles": {"echo": "hot"}}}),
                "model_preference.profiles.echo",
                "object|null",
            ),
            (
                json!({"model_preference": {"fallback_models": "echo"}}),
                "model_preference.fallback_models",
                "array of strings",
            ),
            (
                json!({"model_preference": {"preferred_model": 7}}),
                "model_preference.preferred_model",
                "string",
            ),
            (
                json!({"model_preference": []}),
                "model_preference",
                "object",
            ),
        ] {
            let err = put_preferences(State(state.clone()), principal.clone(), Json(payload))
                .await
                .expect_err("坏形状必须 400");
            assert_eq!(err.status(), axum::http::StatusCode::BAD_REQUEST);
            assert_eq!(err.detail_json()["code"], "invalid_preference");
            assert_eq!(err.detail_json()["key"], key);
            assert_eq!(err.detail_json()["expected"], expected);
        }
        let stored = state
            .stores
            .user
            .get_preferences(&principal.user_id)
            .await
            .expect("读回偏好");
        assert_eq!(stored, json!({}), "被拒的 patch 不能写库");
    }

    /// `other_preference.onboarding` 的布尔形式是读取侧支持的存量形状
    /// （[`onboarding_completed`]），写入校验不能把它挡掉；对象形式同样保留。
    #[tokio::test]
    async fn onboarding_boolean_and_object_forms_round_trip() {
        let (state, principal) = test_state();
        let Json(saved) = put_preferences(
            State(state.clone()),
            principal.clone(),
            Json(json!({"other_preference": {"onboarding": true}})),
        )
        .await
        .expect("布尔 onboarding 是读取侧支持的形状");
        assert_eq!(saved["other_preference"]["onboarding"], true);

        let Json(saved) = put_preferences(
            State(state.clone()),
            principal.clone(),
            Json(json!({
                "other_preference": {
                    "onboarding": {"completedAt": "2026-01-01T00:00:00Z"}
                }
            })),
        )
        .await
        .expect("对象 onboarding 仍然合法");
        assert_eq!(
            saved["other_preference"]["onboarding"]["completedAt"],
            "2026-01-01T00:00:00Z"
        );
    }

    /// #238：`agent_preference` / `other_preference` 的已知键也要有类型。
    #[tokio::test]
    async fn chat_preference_known_keys_are_typed() {
        let (state, principal) = test_state();
        for (payload, key, expected) in [
            (
                json!({"agent_preference": {"research_depth": 1}}),
                "agent_preference.research_depth",
                "string",
            ),
            (
                json!({"agent_preference": {"output_format": 1}}),
                "agent_preference.output_format",
                "string or array of strings",
            ),
            (
                json!({"other_preference": {"voice_input_enabled": "yes"}}),
                "other_preference.voice_input_enabled",
                "boolean",
            ),
            (
                json!({"other_preference": {"starred_models": "echo"}}),
                "other_preference.starred_models",
                "array of strings",
            ),
            (
                json!({"other_preference": {"dashboard": ["x"]}}),
                "other_preference.dashboard",
                "object",
            ),
            (
                json!({"other_preference": {"onboarding": "done"}}),
                "other_preference.onboarding",
                "boolean or object",
            ),
            (
                json!({"other_preference": ["x"]}),
                "other_preference",
                "object",
            ),
        ] {
            let err = put_preferences(State(state.clone()), principal.clone(), Json(payload))
                .await
                .expect_err("已知键类型不对必须 400");
            assert_eq!(err.status(), axum::http::StatusCode::BAD_REQUEST);
            assert_eq!(err.detail_json()["code"], "invalid_preference");
            assert_eq!(err.detail_json()["key"], key);
            assert_eq!(err.detail_json()["expected"], expected);
        }
    }

    /// #238：合法形状（含未知自由键与 `profiles[model] = null`）能 round-trip。
    #[tokio::test]
    async fn valid_chat_and_model_preferences_round_trip() {
        let (state, principal) = test_state();
        let payload = json!({
            "model_preference": {
                "preferred_model": "echo2",
                "fallback_models": ["echo"],
                "profiles": {
                    "echo2": {"reasoning_effort": "high", "fast_mode": true},
                    "echo": null,
                },
                "custom_models": [],
            },
            "agent_preference": {
                "research_depth": "deep",
                "output_format": ["html", "markdown"],
                "my_instruction": "回答短一点",
            },
            "other_preference": {
                "voice_input_enabled": true,
                "turn_display": "verbose",
                "starred_models": ["echo2"],
                "dashboard": {"mode": "custom"},
                "my_unknown_key": {"anything": 1},
            },
        });
        let Json(saved) = put_preferences(
            State(state.clone()),
            principal.clone(),
            Json(payload.clone()),
        )
        .await
        .expect("合法形状");
        assert_eq!(saved["model_preference"]["profiles"]["echo"], Value::Null);
        assert_eq!(
            saved["model_preference"]["profiles"]["echo2"]["reasoning_effort"],
            "high"
        );
        assert_eq!(saved["agent_preference"]["my_instruction"], "回答短一点");
        assert_eq!(saved["other_preference"]["my_unknown_key"]["anything"], 1);

        // 服务端管理的派生计数（`other_preference.user_data_counts`）会落在
        // 存储里，但偏好契约不回显；round-trip 断言只看用户提供的那部分。
        let stored = crate::investing_profile::without_managed_counts(
            state
                .stores
                .user
                .get_preferences(&principal.user_id)
                .await
                .expect("读回偏好"),
        );
        assert_eq!(stored["model_preference"], payload["model_preference"]);
        assert_eq!(stored["agent_preference"], payload["agent_preference"]);
        // issue #236：写偏好会顺手刷新服务端派生计数（`other_preference.user_data_counts`）。
        // 它只进 prompt 与物化文件，**不进**偏好契约回显；这里先确认它确实被带版本
        // 写回，再剥掉这一层比较用户自己写的键——不是放宽 round-trip 断言。
        let mut visible = stored.clone();
        let counts = visible["other_preference"]
            .as_object_mut()
            .expect("other_preference 是对象")
            .remove("user_data_counts")
            .expect("派生计数应已写回");
        assert_eq!(counts["version"], json!(1));
        assert_eq!(counts["portfolio_count"], json!(0));
        assert_eq!(visible["other_preference"], payload["other_preference"]);
    }
}

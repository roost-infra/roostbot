//! 用户中心：`/api/v1/users/me/*`。
//!
//! 9 条 P0 接口（批次 2）：资料、偏好、BYOK key、交易权限。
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
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::state::AppState;
use axum::http::Method;
use axum::routing::{delete, get, put};
use roostbot_store::{ApiKeyRecord, TradingLevel, TradingPermissionRecord, UserRecord};

use crate::routes::{Module, Route, route};

pub const ROUTES: &[Route] = &[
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
fn user_json(user: &UserRecord) -> Value {
    json!({
        "id": user.id,
        "display_name": user.display_name,
        "avatar_url": user.avatar_url,
        "plan_tier": user.plan_tier,
        "created_at": user.created_at,
        "updated_at": user.updated_at,
    })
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
    Ok(Json(user_json(&user)))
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

/// `PUT /api/v1/users/me` —— 部分更新资料；用户不存在时先建。
pub async fn put_me(
    State(state): State<AppState>,
    principal: Principal,
    Json(body): Json<UpdateProfileBody>,
) -> Result<Json<Value>, ApiError> {
    let display_name = match body.display_name.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Err(ApiError::BadRequest("display_name 不能为空".to_owned()));
            }
            if trimmed.chars().count() > 100 {
                return Err(ApiError::BadRequest(
                    "display_name 最多 100 个字符".to_owned(),
                ));
            }
            Some(trimmed)
        }
        None => None,
    };

    let avatar_url = match body.avatar_url.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.len() > 2048 {
                return Err(ApiError::BadRequest("avatar_url 过长".to_owned()));
            }
            if !(trimmed.starts_with("https://") || trimmed.starts_with("http://")) {
                return Err(ApiError::BadRequest(
                    "avatar_url 必须是 http(s) URL".to_owned(),
                ));
            }
            Some(trimmed)
        }
        None => None,
    };

    state.stores.user.get_or_create(&principal.user_id).await?;
    let user = state
        .stores
        .user
        .update_profile(&principal.user_id, display_name, avatar_url)
        .await?;
    Ok(Json(user_json(&user)))
}

// ---------------------------------------------------------------- 偏好

/// `GET /api/v1/users/me/preferences` —— 新用户返回 `{}`（不是 404）。
pub async fn get_preferences(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    Ok(Json(
        state
            .stores
            .user
            .get_preferences(&principal.user_id)
            .await?,
    ))
}

/// `PUT /api/v1/users/me/preferences` —— **整对象替换**，返回落库后的对象。
pub async fn put_preferences(
    State(state): State<AppState>,
    principal: Principal,
    Json(payload): Json<Value>,
) -> Result<Json<Value>, ApiError> {
    if !payload.is_object() {
        return Err(ApiError::BadRequest(
            "preferences 必须是 JSON 对象".to_owned(),
        ));
    }
    state.stores.user.get_or_create(&principal.user_id).await?;
    state
        .stores
        .user
        .put_preferences(&principal.user_id, &payload)
        .await?;
    Ok(Json(payload))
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

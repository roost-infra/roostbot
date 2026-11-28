//! 订阅账号登录：`/api/v1/oauth/{key}/*`。
//!
//! 两条路径的状态机**不同**，不能混用（规格 §6）：
//! - device flow（`codex` / `grok`）：`initiate` 把上游的 `device_code` 封装进
//!   `integration_accounts`（`status = pending`），`poll` 按上游给的 `interval`
//!   节流后代理一次；`authorization_pending` **原样透出**，`success` 那一帧才
//!   把 token 落成 `connected` 行。
//! - Claude（PKCE）：`initiate` 生成带 HMAC 的 `state`（`v1.<nonce>.<exp>.<mac>`），
//!   `callback` 先验签（401 `invalid_signature`），再与 pending 行里的 state
//!   比对（400 `invalid_state`），最后才把 `code` 交给上游换 token。
//!
//! 未配置 `ROOSTBOT_OAUTH_BASE_URL` → 503 `integration_unconfigured`；
//! 没配 `ROOSTBOT_OAUTH_SECRET` 时 Claude 回调**一律拒绝**，不接受明文 state
//! 自证（规格 §4）。
//!
//! 响应只回 `account_ref` 与状态；`fingerprint` / `ciphertext` / token 都不出网。

use axum::http::Method;
use chrono::{DateTime, Duration, Utc};
use hmac::{Hmac, KeyInit, Mac};
use roostbot_store::{IntegrationAccount, NewIntegrationAccount};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::Sha256;
use uuid::Uuid;

use crate::error::integration::IntegrationError;
use crate::integrations::{UpstreamRequest, call, format_time, require_configured, upstream_url};
use crate::market::encode_segment;
use crate::state::AppState;

/// 允许的 OAuth 短名（与前端 `SUBSCRIPTIONS` 对齐）。
pub const KEYS: &[&str] = &["codex", "grok", "claude"];

/// 走 device flow 的短名。
const DEVICE_KEYS: &[&str] = &["codex", "grok"];

/// Claude 的 PKCE state 有效期。
const CLAUDE_STATE_TTL_SECS: i64 = 600;

/// 上游没给 `expires_in` 时的 device code 有效期。
const DEFAULT_DEVICE_TTL_SECS: i64 = 900;

/// 上游没给 `interval` 时的轮询间隔。
const DEFAULT_POLL_INTERVAL_SECS: i64 = 5;

/// `slow_down` 时增加的间隔（RFC 8628 §3.5）。
const SLOW_DOWN_STEP_SECS: i64 = 5;

type HmacSha256 = Hmac<Sha256>;

/// 校验 provider 短名；未知短名 404（不创建任何记录）。
pub fn validate_key(key: &str) -> Result<(), IntegrationError> {
    if KEYS.contains(&key) {
        Ok(())
    } else {
        Err(IntegrationError::NotFound {
            code: "unknown_oauth_provider",
            message: format!("未知的 OAuth provider: {key}"),
        })
    }
}

/// 存储层用的 provider 名：`oauth:codex` 这种形式。
#[must_use]
pub fn store_provider(key: &str) -> String {
    format!("oauth:{key}")
}

fn pending_ref() -> &'static str {
    "pending"
}

/// `GET /api/v1/oauth/{key}/status`。
pub async fn status(state: &AppState, user_id: &str, key: &str) -> Result<Value, IntegrationError> {
    validate_key(key)?;
    require_configured(&state.settings.integrations.oauth, "oauth")?;
    let provider = store_provider(key);
    let accounts = state.stores.integrations.list(user_id, &provider).await?;
    let account = accounts
        .into_iter()
        .find(|account| account.status != "pending");
    let (connected, connection_state) = match account.as_ref().map(|row| row.status.as_str()) {
        Some("connected") => (true, "connected"),
        Some("needs_reauth") => (true, "needs_reauth"),
        _ => (false, "disconnected"),
    };
    Ok(json!({
        "configured": true,
        "connected": connected,
        "state": connection_state,
        "account_ref": account.as_ref().map(|row| row.account_ref.clone()),
        "expires_at": account.as_ref().and_then(|row| row.expires_at).map(format_time),
        "needs_reauth_at": Value::Null,
        "last_error_code": Value::Null,
    }))
}

/// `POST /api/v1/oauth/{key}/device/initiate`。
pub async fn device_initiate(
    state: &AppState,
    user_id: &str,
    key: &str,
) -> Result<Value, IntegrationError> {
    validate_key(key)?;
    if !DEVICE_KEYS.contains(&key) {
        return Err(IntegrationError::BadRequest {
            code: "device_flow_unsupported",
            message: "该 provider 不使用 device flow".to_owned(),
        });
    }
    let settings = require_configured(&state.settings.integrations.oauth, "oauth")?;
    let base = settings.base_url.as_deref().expect("已校验有 base URL");
    let response = call(
        state,
        UpstreamRequest {
            provider: "oauth",
            method: Method::POST,
            url: upstream_url(base, &format!("/oauth/{key}/device/initiate")),
            body: Some(json!({ "client_id": settings.client_id })),
            secret: settings.secret.as_deref(),
            client_id: settings.client_id.as_deref(),
            idempotent: false,
        },
    )
    .await?;
    if !response.status.is_success() {
        return Err(upstream_rejected("上游拒绝签发 device code", &response));
    }

    let device_code = required_str(&response.body, &["device_code"], "device_code")?;
    let user_code = required_str(&response.body, &["user_code"], "user_code")?;
    let verification_uri = required_str(
        &response.body,
        &["verification_uri", "verification_url"],
        "verification_uri",
    )?;
    let interval = response
        .body
        .get("interval")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_POLL_INTERVAL_SECS);
    let expires_in = response
        .body
        .get("expires_in")
        .and_then(Value::as_i64)
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_DEVICE_TTL_SECS);
    let expires_at = Utc::now() + Duration::seconds(expires_in);

    state.stores.user.get_or_create(user_id).await?;
    let provider = store_provider(key);
    let ciphertext = state.secrets.seal(&device_code)?;
    let fingerprint = state.secrets.fingerprint(&device_code);
    state
        .stores
        .integrations
        .upsert(NewIntegrationAccount {
            user_id: user_id.to_owned(),
            provider,
            account_ref: pending_ref().to_owned(),
            ciphertext,
            fingerprint,
            status: "pending".to_owned(),
            meta: json!({
                "interval": interval,
                "next_poll_at": 0,
                "expires_at": format_time(expires_at),
            }),
            expires_at: Some(expires_at),
        })
        .await?;

    Ok(json!({
        "device_code": device_code,
        "user_code": user_code,
        "verification_uri": verification_uri,
        "interval": interval,
        "expires_in": expires_in,
    }))
}

/// `POST /api/v1/oauth/{key}/device/poll`。
pub async fn device_poll(
    state: &AppState,
    user_id: &str,
    key: &str,
) -> Result<Value, IntegrationError> {
    validate_key(key)?;
    if !DEVICE_KEYS.contains(&key) {
        return Err(IntegrationError::BadRequest {
            code: "device_flow_unsupported",
            message: "该 provider 不使用 device flow".to_owned(),
        });
    }
    let settings = require_configured(&state.settings.integrations.oauth, "oauth")?;
    let provider = store_provider(key);
    let Some(pending) = state
        .stores
        .integrations
        .get(user_id, &provider, pending_ref())
        .await?
    else {
        return Ok(json!({
            "status": "expired",
            "pending": false,
            "code": "no_pending_flow",
        }));
    };

    let now = Utc::now();
    let interval = pending
        .meta
        .get("interval")
        .and_then(Value::as_i64)
        .unwrap_or(DEFAULT_POLL_INTERVAL_SECS);
    let next_poll_at = pending
        .meta
        .get("next_poll_at")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if now.timestamp() < next_poll_at {
        // 间隔内不打扰上游：状态机在本地推进，前端按 interval 继续轮询。
        return Ok(json!({ "status": "authorization_pending", "pending": true }));
    }

    let base = settings.base_url.as_deref().expect("已校验有 base URL");
    let device_code = state.secrets.open(&pending.ciphertext)?;
    let response = call(
        state,
        UpstreamRequest {
            provider: "oauth",
            method: Method::POST,
            url: upstream_url(base, &format!("/oauth/{key}/device/poll")),
            body: Some(json!({ "device_code": device_code })),
            secret: settings.secret.as_deref(),
            client_id: settings.client_id.as_deref(),
            idempotent: false,
        },
    )
    .await?;

    let raw_status = response
        .body
        .get("status")
        .or_else(|| response.body.get("error"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_ascii_lowercase();

    match raw_status.as_str() {
        // `authorization_pending` 原样透出：前端按字符串分支，不翻译。
        "authorization_pending" | "pending" => {
            update_pending(state, &pending, interval, now + Duration::seconds(interval)).await?;
            Ok(json!({
                "status": raw_status,
                "pending": true,
                "interval": interval,
            }))
        }
        "slow_down" => {
            let interval = interval + SLOW_DOWN_STEP_SECS;
            update_pending(state, &pending, interval, now + Duration::seconds(interval)).await?;
            Ok(json!({
                "status": "slow_down",
                "pending": true,
                "interval": interval,
            }))
        }
        "success" | "authorized" | "confirmed" => {
            let token = response
                .body
                .get("access_token")
                .or_else(|| response.body.get("token"))
                .and_then(Value::as_str)
                .filter(|token| !token.is_empty())
                .ok_or_else(|| IntegrationError::UpstreamInvalid {
                    provider: "oauth",
                    message: "上游授权成功但没有返回 access_token".to_owned(),
                })?;
            let account_ref = response
                .body
                .get("account_id")
                .or_else(|| response.body.get("email"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or(key)
                .to_owned();
            save_account(state, user_id, key, &account_ref, token, &response.body).await?;
            state
                .stores
                .integrations
                .delete(user_id, &provider, pending_ref())
                .await?;
            Ok(json!({
                "status": "success",
                "pending": false,
                "account_ref": account_ref,
            }))
        }
        "denied" | "access_denied" => {
            state
                .stores
                .integrations
                .delete(user_id, &provider, pending_ref())
                .await?;
            Ok(json!({ "status": "denied", "pending": false, "code": "access_denied" }))
        }
        "expired" | "expired_token" => {
            state
                .stores
                .integrations
                .delete(user_id, &provider, pending_ref())
                .await?;
            Ok(json!({
                "status": "expired",
                "pending": false,
                "code": "device_code_expired",
            }))
        }
        _ => Err(IntegrationError::UpstreamInvalid {
            provider: "oauth",
            message: "上游返回了未知的 device flow 状态".to_owned(),
        }),
    }
}

async fn update_pending(
    state: &AppState,
    pending: &IntegrationAccount,
    interval: i64,
    next_poll_at: DateTime<Utc>,
) -> Result<(), IntegrationError> {
    state
        .stores
        .integrations
        .upsert(NewIntegrationAccount {
            user_id: pending.user_id.clone(),
            provider: pending.provider.clone(),
            account_ref: pending.account_ref.clone(),
            ciphertext: pending.ciphertext.clone(),
            fingerprint: pending.fingerprint.clone(),
            status: "pending".to_owned(),
            meta: json!({
                "interval": interval,
                "next_poll_at": next_poll_at.timestamp(),
                "expires_at": pending.meta.get("expires_at").cloned().unwrap_or(Value::Null),
            }),
            expires_at: pending.expires_at,
        })
        .await?;
    Ok(())
}

async fn save_account(
    state: &AppState,
    user_id: &str,
    key: &str,
    account_ref: &str,
    token: &str,
    body: &Value,
) -> Result<(), IntegrationError> {
    state.stores.user.get_or_create(user_id).await?;
    // 只把真正需要重放的凭据封装起来；上游的其他字段不进库。
    let mut secret = json!({ "access_token": token });
    if let Some(refresh) = body.get("refresh_token").and_then(Value::as_str) {
        secret["refresh_token"] = Value::String(refresh.to_owned());
    }
    let plaintext =
        serde_json::to_string(&secret).map_err(|_| IntegrationError::UpstreamInvalid {
            provider: "oauth",
            message: "无法序列化上游凭据".to_owned(),
        })?;
    let ciphertext = state.secrets.seal(&plaintext)?;
    let fingerprint = state.secrets.fingerprint(token);
    let expires_at = body
        .get("expires_in")
        .and_then(Value::as_i64)
        .filter(|seconds| *seconds > 0)
        .map(|seconds| Utc::now() + Duration::seconds(seconds));
    state
        .stores
        .integrations
        .upsert(NewIntegrationAccount {
            user_id: user_id.to_owned(),
            provider: store_provider(key),
            account_ref: account_ref.to_owned(),
            ciphertext,
            fingerprint,
            status: "connected".to_owned(),
            meta: json!({ "plan_type": body.get("plan_type").cloned().unwrap_or(Value::Null) }),
            expires_at,
        })
        .await?;
    Ok(())
}

// ---------------------------------------------------------------- Claude PKCE

/// Claude 回调请求。`callback_input` 可以是整条回调 URL、`code#state` 或
/// `code=X&state=Y`；也接受显式的 `code` / `state`。
#[derive(Deserialize, Default)]
pub struct CallbackBody {
    #[serde(default)]
    pub callback_input: Option<String>,
    #[serde(default)]
    pub code: Option<String>,
    #[serde(default)]
    pub state: Option<String>,
}

/// 手写 `Debug`：code / state 都是凭据，不能进日志。
impl std::fmt::Debug for CallbackBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CallbackBody")
            .field("callback_input", &"<redacted>")
            .field("code", &"<redacted>")
            .field("state", &"<redacted>")
            .finish()
    }
}

/// `POST /api/v1/oauth/claude/initiate`。
pub async fn claude_initiate(state: &AppState, user_id: &str) -> Result<Value, IntegrationError> {
    let settings = require_configured(&state.settings.integrations.oauth, "oauth")?;
    let secret = settings
        .secret
        .as_deref()
        .ok_or_else(|| IntegrationError::InvalidSignature {
            message: "未配置 ROOSTBOT_OAUTH_SECRET，无法签发可验证的 state".to_owned(),
        })?;
    let (state_value, expires_at) = sign_state(secret, user_id);
    let verifier = random_token();
    let base = settings.base_url.as_deref().expect("已校验有 base URL");
    let authorize_url = format!(
        "{base}/oauth/claude/authorize?response_type=code&client_id={}&state={}",
        encode_segment(settings.client_id.as_deref().unwrap_or_default()),
        encode_segment(&state_value),
    );

    state.stores.user.get_or_create(user_id).await?;
    let ciphertext = state.secrets.seal(&verifier)?;
    let fingerprint = state.secrets.fingerprint(&verifier);
    state
        .stores
        .integrations
        .upsert(NewIntegrationAccount {
            user_id: user_id.to_owned(),
            provider: store_provider("claude"),
            account_ref: pending_ref().to_owned(),
            ciphertext,
            fingerprint,
            status: "pending".to_owned(),
            meta: json!({ "state": state_value }),
            expires_at: Some(expires_at),
        })
        .await?;

    Ok(json!({
        "authorize_url": authorize_url,
        "expires_at": format_time(expires_at),
    }))
}

/// `POST /api/v1/oauth/claude/callback`：验签 → 比对 state → 换 token。
pub async fn claude_callback(
    state: &AppState,
    user_id: &str,
    body: &CallbackBody,
) -> Result<Value, IntegrationError> {
    let settings = require_configured(&state.settings.integrations.oauth, "oauth")?;
    let secret = settings.secret.as_deref().ok_or_else(|| {
        // 没配签名密钥时**不接受明文 state 自证**：一律 401。
        IntegrationError::InvalidSignature {
            message: "未配置 ROOSTBOT_OAUTH_SECRET，拒绝任何回调".to_owned(),
        }
    })?;

    let (code, submitted_state) =
        parse_callback(body).ok_or_else(|| IntegrationError::InvalidSignature {
            message: "回调缺少 code / state 或 state 没有签名".to_owned(),
        })?;
    verify_state(secret, user_id, &submitted_state)?;

    let provider = store_provider("claude");
    let pending = state
        .stores
        .integrations
        .get(user_id, &provider, pending_ref())
        .await?
        .ok_or_else(|| IntegrationError::InvalidState {
            message: "没有待处理的 Claude 登录流程".to_owned(),
        })?;
    if pending.meta.get("state").and_then(Value::as_str) != Some(submitted_state.as_str()) {
        return Err(IntegrationError::InvalidState {
            message: "state 不属于本次待处理的登录流程".to_owned(),
        });
    }
    if pending
        .expires_at
        .is_some_and(|expires| expires < Utc::now())
    {
        return Err(IntegrationError::InvalidState {
            message: "state 已过期".to_owned(),
        });
    }

    let verifier = state.secrets.open(&pending.ciphertext)?;
    let base = settings.base_url.as_deref().expect("已校验有 base URL");
    let response = call(
        state,
        UpstreamRequest {
            provider: "oauth",
            method: Method::POST,
            url: upstream_url(base, "/oauth/claude/token"),
            body: Some(json!({
                "code": code,
                "state": submitted_state,
                "verifier": verifier,
                "client_id": settings.client_id,
                "client_secret": settings.secret,
            })),
            secret: settings.secret.as_deref(),
            client_id: settings.client_id.as_deref(),
            idempotent: false,
        },
    )
    .await?;
    if !response.status.is_success() {
        return Err(upstream_rejected("上游拒绝交换 Claude token", &response));
    }
    let token = response
        .body
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|token| !token.is_empty())
        .ok_or_else(|| IntegrationError::UpstreamInvalid {
            provider: "oauth",
            message: "上游没有返回 access_token".to_owned(),
        })?;
    let account_ref = response
        .body
        .get("account_id")
        .or_else(|| response.body.get("email"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("claude")
        .to_owned();
    save_account(
        state,
        user_id,
        "claude",
        &account_ref,
        token,
        &response.body,
    )
    .await?;
    state
        .stores
        .integrations
        .delete(user_id, &provider, pending_ref())
        .await?;
    Ok(json!({ "success": true, "account_ref": account_ref }))
}

/// `DELETE /api/v1/oauth/{key}`：删本地凭据（下次状态回到 disconnected）。
pub async fn disconnect(
    state: &AppState,
    user_id: &str,
    key: &str,
) -> Result<Value, IntegrationError> {
    validate_key(key)?;
    require_configured(&state.settings.integrations.oauth, "oauth")?;
    state
        .stores
        .integrations
        .delete_provider(user_id, &store_provider(key))
        .await?;
    Ok(json!({ "success": true }))
}

/// 生成 `v1.<nonce>.<expires>.<hmac>`；HMAC 绑定 user_id，换用户无法复用。
fn sign_state(secret: &str, user_id: &str) -> (String, DateTime<Utc>) {
    let nonce = random_token();
    let expires = Utc::now() + Duration::seconds(CLAUDE_STATE_TTL_SECS);
    let mac = state_mac(secret, user_id, &nonce, expires.timestamp());
    (format!("v1.{nonce}.{}.{mac}", expires.timestamp()), expires)
}

fn state_mac(secret: &str, user_id: &str, nonce: &str, expires: i64) -> String {
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC 接受任意长度密钥");
    mac.update(format!("{user_id}|{nonce}|{expires}").as_bytes());
    hex(mac.finalize().into_bytes())
}

/// 验签：格式 / 过期 / HMAC 任一不通过都不放行。
///
/// 签名失败 → 401 `invalid_signature`；签名有效但过期 → 400 `invalid_state`
/// （"签名对但流程没了"，与规格的两类失败对应）。
fn verify_state(secret: &str, user_id: &str, state: &str) -> Result<(), IntegrationError> {
    let mut parts = state.split('.');
    if parts.next() != Some("v1") {
        return Err(IntegrationError::InvalidSignature {
            message: "state 缺少版本前缀".to_owned(),
        });
    }
    let (Some(nonce), Some(expires_raw), Some(mac_raw)) =
        (parts.next(), parts.next(), parts.next())
    else {
        return Err(IntegrationError::InvalidSignature {
            message: "state 结构不完整".to_owned(),
        });
    };
    if parts.next().is_some() {
        return Err(IntegrationError::InvalidSignature {
            message: "state 结构非法".to_owned(),
        });
    }
    let expires = expires_raw
        .parse::<i64>()
        .map_err(|_| IntegrationError::InvalidSignature {
            message: "state 过期时间不是数字".to_owned(),
        })?;
    let mut verifier =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC 接受任意长度密钥");
    verifier.update(format!("{user_id}|{nonce}|{expires}").as_bytes());
    let submitted = hex_decode(mac_raw).ok_or_else(|| IntegrationError::InvalidSignature {
        message: "state 签名不是合法 hex".to_owned(),
    })?;
    // 常量时间比较（`verify_slice` 不提前返回）。
    verifier
        .verify_slice(&submitted)
        .map_err(|_| IntegrationError::InvalidSignature {
            message: "state 签名不正确".to_owned(),
        })?;
    if expires < Utc::now().timestamp() {
        return Err(IntegrationError::InvalidState {
            message: "state 已过期".to_owned(),
        });
    }
    Ok(())
}

/// 从请求体里取 `(code, state)`。state 缺失或没有签名结构 → `None`（401）。
fn parse_callback(body: &CallbackBody) -> Option<(String, String)> {
    if let (Some(code), Some(state)) = (body.code.as_deref(), body.state.as_deref())
        && !code.trim().is_empty()
        && !state.trim().is_empty()
    {
        return Some((code.trim().to_owned(), state.trim().to_owned()));
    }
    let raw = body.callback_input.as_deref()?.trim();
    if raw.is_empty() {
        return None;
    }
    if let Some((code, state)) = raw.split_once('#') {
        let code = code.trim();
        let state = state.trim();
        if code.is_empty() || state.is_empty() {
            return None;
        }
        return Some((code.to_owned(), state.to_owned()));
    }
    // 整条 URL 或 `code=X&state=Y`：都按 query 解析。
    let query = raw.split_once('?').map_or(raw, |(_, query)| query);
    if !query.contains('=') {
        return None;
    }
    let mut code = None;
    let mut state = None;
    for pair in query.split('&') {
        let (name, value) = pair.split_once('=')?;
        match name {
            "code" => code = Some(percent_decode(value)),
            "state" => state = Some(percent_decode(value)),
            _ => {}
        }
    }
    let code = code.filter(|value| !value.is_empty())?;
    let state = state.filter(|value| !value.is_empty())?;
    Some((code, state))
}

fn percent_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = &raw[index + 1..index + 3];
                if let Ok(byte) = u8::from_str_radix(hex, 16) {
                    out.push(byte);
                    index += 3;
                } else {
                    out.push(bytes[index]);
                    index += 1;
                }
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn required_str(body: &Value, names: &[&str], field: &str) -> Result<String, IntegrationError> {
    names
        .iter()
        .find_map(|name| body.get(*name).and_then(Value::as_str))
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| IntegrationError::UpstreamInvalid {
            provider: "oauth",
            message: format!("上游没有返回 {field}"),
        })
}

fn upstream_rejected(
    message: &str,
    response: &crate::integrations::UpstreamResponse,
) -> IntegrationError {
    IntegrationError::UpstreamUnavailable {
        provider: "oauth",
        message: format!("{message}（上游 {}）", response.status.as_u16()),
    }
}

fn random_token() -> String {
    // v7 UUID 带 74 bit 随机源；拼两段够 state / verifier 用，且不引新依赖。
    format!("{}{}", Uuid::now_v7().simple(), Uuid::now_v7().simple())
}

fn hex(bytes: impl AsRef<[u8]>) -> String {
    use std::fmt::Write as _;
    let bytes = bytes.as_ref();
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn hex_decode(raw: &str) -> Option<Vec<u8>> {
    if !raw.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(raw.len() / 2);
    for index in (0..raw.len()).step_by(2) {
        out.push(u8::from_str_radix(&raw[index..index + 2], 16).ok()?);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "oauth-state-secret";

    #[test]
    fn signed_state_verifies_and_binds_the_user() {
        let (state, _) = sign_state(SECRET, "user-a");
        verify_state(SECRET, "user-a", &state).expect("同用户验签通过");
        let err = verify_state(SECRET, "user-b", &state).expect_err("换用户必须失败");
        assert_eq!(err.status(), axum::http::StatusCode::UNAUTHORIZED);
        assert_eq!(err.detail_json()["code"], "invalid_signature");
    }

    #[test]
    fn tampered_or_plain_state_is_rejected() {
        let (state, _) = sign_state(SECRET, "user-a");
        let tampered = state.replace("v1.", "v1.x");
        assert!(verify_state(SECRET, "user-a", &tampered).is_err());
        assert!(verify_state(SECRET, "user-a", "plain-state").is_err());
        assert!(verify_state(SECRET, "user-a", "v1.abc").is_err());
    }

    #[test]
    fn callback_input_parses_the_three_shapes() {
        let url = parse_callback(&CallbackBody {
            callback_input: Some(
                "https://claude.test/callback?code=abc%2Fdef&state=v1.n.1.mac".to_owned(),
            ),
            ..CallbackBody::default()
        })
        .expect("URL");
        assert_eq!(url, ("abc/def".to_owned(), "v1.n.1.mac".to_owned()));

        let pair = parse_callback(&CallbackBody {
            callback_input: Some("code#v1.n.1.mac".to_owned()),
            ..CallbackBody::default()
        })
        .expect("code#state");
        assert_eq!(pair, ("code".to_owned(), "v1.n.1.mac".to_owned()));

        assert!(
            parse_callback(&CallbackBody {
                callback_input: Some("just-a-code".to_owned()),
                ..CallbackBody::default()
            })
            .is_none()
        );
    }
}

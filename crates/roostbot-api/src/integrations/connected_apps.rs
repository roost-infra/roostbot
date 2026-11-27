//! 连接应用：`/api/v1/connected-apps/*`（Composio 风格的上游）。
//!
//! - 部署配置 `ROOSTBOT_CONNECTED_APPS_BASE_URL` / `_SECRET`；用户也可以
//!   `PUT /key` 存自己的 project key（密文 + 指纹，永不回显）；
//! - 未配置 base URL → 所有路由 503 `integration_unconfigured`；
//!   base URL 在但一把 key 都没有 → `GET` 回 `configured: false`（诚实空目录，
//!   不是假成功），连接操作仍 503；
//! - 上游的 app 目录是权威；账号列表**以本地 `integration_accounts` 为准**
//!   （删除一条后列表立刻少一条，不依赖上游缓存刷新），但连接动作必须上游
//!   成功才落本地行。
//!
//! 凭据只以 `ciphertext` 存在；响应里的 account 只有 `{id, alias, status}`。

use axum::http::Method;
use roostbot_store::NewIntegrationAccount;
use serde_json::{Value, json};

use crate::error::integration::IntegrationError;
use crate::integrations::{UpstreamRequest, call, require_configured, upstream_url};
use crate::market::encode_segment;
use crate::state::AppState;

/// 连接账号行（一个上游 account 一行）。
pub const PROVIDER: &str = "connected-apps";

/// 用户自己保存的 project key（每个用户一行）。
pub const KEY_PROVIDER: &str = "connected-apps-key";

/// 用户 key 在 `account_ref` 上的固定取值。
const KEY_REF: &str = "user";

#[derive(serde::Deserialize)]
pub struct PutKeyBody {
    #[serde(alias = "key")]
    pub api_key: String,
}

/// 手写 `Debug`：project key 是凭据，不能进日志。
impl std::fmt::Debug for PutKeyBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PutKeyBody")
            .field("api_key", &"<redacted>")
            .finish()
    }
}

fn deployment_key(state: &AppState) -> Option<&str> {
    state.settings.integrations.connected_apps.secret.as_deref()
}

async fn user_key(state: &AppState, user_id: &str) -> Result<Option<String>, IntegrationError> {
    let row = state
        .stores
        .integrations
        .get(user_id, KEY_PROVIDER, KEY_REF)
        .await?;
    row.map(|row| state.secrets.open(&row.ciphertext))
        .transpose()
        .map_err(IntegrationError::from)
}

async fn active_key(state: &AppState, user_id: &str) -> Result<Option<String>, IntegrationError> {
    if let Some(key) = user_key(state, user_id).await? {
        return Ok(Some(key));
    }
    Ok(deployment_key(state).map(str::to_owned))
}

/// `GET /api/v1/connected-apps`（也是 PUT/DELETE key 的响应形状）。
pub async fn list(state: &AppState, user_id: &str) -> Result<Value, IntegrationError> {
    let settings = require_configured(&state.settings.integrations.connected_apps, PROVIDER)?;
    let using_deployment_key = deployment_key(state).is_some();
    let Some(key) = active_key(state, user_id).await? else {
        // base URL 有、key 没有：如实回 configured=false，让面板去引导填 key。
        return Ok(json!({
            "configured": false,
            "using_deployment_key": using_deployment_key,
            "apps": [],
            "error": Value::Null,
        }));
    };

    let base = settings.base_url.as_deref().expect("已校验有 base URL");
    let response = call(
        state,
        UpstreamRequest {
            provider: PROVIDER,
            method: Method::GET,
            url: upstream_url(base, "/connected-apps"),
            body: None,
            secret: Some(&key),
            client_id: settings.client_id.as_deref(),
            idempotent: true,
        },
    )
    .await?;
    if !response.status.is_success() {
        return Err(upstream_rejected("上游拒绝读取应用目录", &response));
    }

    let apps = response
        .body
        .get("apps")
        .cloned()
        .or_else(|| response.body.as_array().cloned().map(Value::Array))
        .and_then(|value| value.as_array().cloned())
        .unwrap_or_default();
    let accounts = state.stores.integrations.list(user_id, PROVIDER).await?;

    let apps: Vec<Value> = apps
        .iter()
        .filter_map(|app| {
            let slug = app.get("slug").and_then(Value::as_str)?;
            let mut accounts: Vec<Value> = accounts
                .iter()
                .filter(|account| account.meta.get("slug").and_then(Value::as_str) == Some(slug))
                .map(|account| {
                    json!({
                        "id": account.account_ref,
                        "alias": account.meta.get("alias").cloned().unwrap_or(Value::Null),
                        "status": account.status,
                    })
                })
                .collect();
            // 账号多时稳定排序：上游顺序不可控，按 id 排便于前端 diff。
            accounts.sort_by(|left, right| {
                left["id"]
                    .as_str()
                    .unwrap_or_default()
                    .cmp(right["id"].as_str().unwrap_or_default())
            });
            Some(json!({
                "slug": slug,
                "name": app.get("name").cloned().unwrap_or(Value::Null),
                "description": app.get("description").cloned().unwrap_or(Value::Null),
                "logo": app.get("logo").cloned().unwrap_or(Value::Null),
                "categories": app.get("categories").cloned().unwrap_or_else(|| json!([])),
                "connected": !accounts.is_empty(),
                "accounts": accounts,
            }))
        })
        .collect();

    Ok(json!({
        "configured": true,
        "using_deployment_key": using_deployment_key,
        "apps": apps,
        "error": Value::Null,
    }))
}

/// `POST /api/v1/connected-apps/{slug}/connect` → `{url}`。
pub async fn connect(
    state: &AppState,
    user_id: &str,
    slug: &str,
    alias: Option<&str>,
) -> Result<Value, IntegrationError> {
    let settings = require_configured(&state.settings.integrations.connected_apps, PROVIDER)?;
    let key = active_key(state, user_id)
        .await?
        .ok_or(IntegrationError::Unconfigured { provider: PROVIDER })?;
    let base = settings.base_url.as_deref().expect("已校验有 base URL");
    let response = call(
        state,
        UpstreamRequest {
            provider: PROVIDER,
            method: Method::POST,
            url: upstream_url(
                base,
                &format!("/connected-apps/{}/connect", encode_segment(slug)),
            ),
            body: Some(json!({ "alias": alias })),
            secret: Some(&key),
            client_id: settings.client_id.as_deref(),
            idempotent: false,
        },
    )
    .await?;
    if !response.status.is_success() {
        return Err(upstream_rejected("上游拒绝创建连接", &response));
    }
    let url = response
        .body
        .get("url")
        .and_then(Value::as_str)
        .filter(|url| !url.is_empty())
        .ok_or_else(|| IntegrationError::UpstreamInvalid {
            provider: PROVIDER,
            message: "上游没有返回授权链接".to_owned(),
        })?;

    // 上游先给了 account id 时落一行 pending：GET 立刻能看到"已发起"，
    // 真正的 connected 状态由上游后续事件/查询推进（本批没有回调路由）。
    if let Some(account_id) = response
        .body
        .get("account_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    {
        state.stores.user.get_or_create(user_id).await?;
        let ciphertext = state.secrets.seal(account_id)?;
        let fingerprint = state.secrets.fingerprint(account_id);
        state
            .stores
            .integrations
            .upsert(NewIntegrationAccount {
                user_id: user_id.to_owned(),
                provider: PROVIDER.to_owned(),
                account_ref: account_id.to_owned(),
                ciphertext,
                fingerprint,
                status: "pending".to_owned(),
                meta: json!({ "slug": slug, "alias": alias }),
                expires_at: None,
            })
            .await?;
    }
    Ok(json!({ "url": url }))
}

/// `DELETE /api/v1/connected-apps/accounts/{account_id}`。
pub async fn disconnect(
    state: &AppState,
    user_id: &str,
    account_id: &str,
) -> Result<Value, IntegrationError> {
    let settings = require_configured(&state.settings.integrations.connected_apps, PROVIDER)?;
    let Some(account) = state
        .stores
        .integrations
        .get(user_id, PROVIDER, account_id)
        .await?
    else {
        return Err(IntegrationError::NotFound {
            code: "account_not_found",
            message: "连接账号不存在".to_owned(),
        });
    };
    let key = active_key(state, user_id)
        .await?
        .ok_or(IntegrationError::Unconfigured { provider: PROVIDER })?;
    let base = settings.base_url.as_deref().expect("已校验有 base URL");
    let response = call(
        state,
        UpstreamRequest {
            provider: PROVIDER,
            method: Method::DELETE,
            url: upstream_url(
                base,
                &format!("/connected-apps/accounts/{}", encode_segment(account_id)),
            ),
            body: None,
            secret: Some(&key),
            client_id: settings.client_id.as_deref(),
            idempotent: false,
        },
    )
    .await?;
    // 上游已经没了（404）等于目标达成；其他失败保留本地行（不假装断开）。
    if !response.status.is_success() && response.status != axum::http::StatusCode::NOT_FOUND {
        return Err(upstream_rejected("上游拒绝断开连接", &response));
    }
    state
        .stores
        .integrations
        .delete(user_id, PROVIDER, &account.account_ref)
        .await?;
    Ok(json!({ "ok": true }))
}

/// 断开该用户的**所有**连接账号（`POST …/connected-apps/revoke-all`）。
///
/// 逐条走同一个 [`disconnect`]：上游 404 也算达成、别的失败保留本地行。
/// 一条都没有时是幂等成功（`revoked: 0`），不打上游、也不需要配置。
pub async fn revoke_all(state: &AppState, user_id: &str) -> Result<Value, IntegrationError> {
    let accounts = state.stores.integrations.list(user_id, PROVIDER).await?;
    let mut revoked = 0_u64;
    for account in &accounts {
        disconnect(state, user_id, &account.account_ref).await?;
        revoked += 1;
    }
    Ok(json!({ "ok": true, "revoked": revoked }))
}

/// `PUT /api/v1/connected-apps/key`。
pub async fn save_key(
    state: &AppState,
    user_id: &str,
    body: &PutKeyBody,
) -> Result<Value, IntegrationError> {
    require_configured(&state.settings.integrations.connected_apps, PROVIDER)?;
    let api_key = body.api_key.trim();
    if api_key.is_empty() || api_key.len() > 4096 || !api_key.is_ascii() {
        return Err(IntegrationError::BadRequest {
            code: "invalid_api_key",
            message: "api_key 必须是 1-4096 字节的 ASCII 字符串".to_owned(),
        });
    }
    state.stores.user.get_or_create(user_id).await?;
    let ciphertext = state.secrets.seal(api_key)?;
    let fingerprint = state.secrets.fingerprint(api_key);
    state
        .stores
        .integrations
        .upsert(NewIntegrationAccount {
            user_id: user_id.to_owned(),
            provider: KEY_PROVIDER.to_owned(),
            account_ref: KEY_REF.to_owned(),
            ciphertext,
            fingerprint,
            status: "connected".to_owned(),
            meta: json!({}),
            expires_at: None,
        })
        .await?;
    list(state, user_id).await
}

/// `DELETE /api/v1/connected-apps/key`。
pub async fn clear_key(state: &AppState, user_id: &str) -> Result<Value, IntegrationError> {
    require_configured(&state.settings.integrations.connected_apps, PROVIDER)?;
    state
        .stores
        .integrations
        .delete(user_id, KEY_PROVIDER, KEY_REF)
        .await?;
    list(state, user_id).await
}

fn upstream_rejected(
    message: &str,
    response: &crate::integrations::UpstreamResponse,
) -> IntegrationError {
    IntegrationError::UpstreamUnavailable {
        provider: PROVIDER,
        message: format!("{message}（上游 {}）", response.status.as_u16()),
    }
}

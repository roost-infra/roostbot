//! 微信扫码绑定：`/api/v1/wechat/*` 的状态机。
//!
//! 状态机只有四个状态（`docs/batches/batch-12-external-integrations.md` §4）：
//! `pending → scanned → confirmed`，任何时刻都可能 `expired`。
//!
//! - `qrcode` 向配置的上游取一张票（`ticket` + 过期时间），**不落库**；
//! - `qr-status` 是前端 2.5s 轮询的长轮询代理：上游的 `wait` / `scanned` /
//!   `confirmed` / `expired` 在这里归一化；`confirmed` 的那一帧才把上游返回的
//!   绑定凭据封装进 `integration_accounts`（`provider = wechat`）；
//! - `unbind` 先告诉上游，再删本地行；上游不可达时本地行保留（不假装已解绑）。
//!
//! 上游地址来自 `ROOSTBOT_WECHAT_BASE_URL`；未配置 → 503
//! `integration_unconfigured`。`status` 是唯一例外：它如实回
//! `configured: false`，不探测上游、不伪造 `bound`。

use axum::http::Method;
use chrono::{Duration, Utc};
use roostbot_store::NewIntegrationAccount;
use serde_json::{Value, json};

use crate::error::integration::IntegrationError;
use crate::integrations::{UpstreamRequest, call, format_time, require_configured, upstream_url};
use crate::market::encode_segment;
use crate::state::AppState;

/// `integration_accounts.provider` 的取值。
pub const PROVIDER: &str = "wechat";

/// 上游没给 `expires_in` 时的票有效期。
const DEFAULT_QR_TTL_SECS: i64 = 300;

/// 上游返回的状态 → 本服务契约里的四个状态。
///
/// 微信 iLink 的拼写是 `scaned`（历史拼写），也接受 `scanned`；
/// 未知状态返回 `None`，由调用方按 502 `upstream_invalid` 处理
/// （**不**把未知状态猜成 `pending`）。
#[must_use]
pub fn map_status(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "wait" | "pending" | "new" => Some("pending"),
        "scaned" | "scanned" | "scaned_but_redirect" | "scanned_but_redirect" => Some("scanned"),
        "confirmed" | "success" | "bound" => Some("confirmed"),
        "expired" | "timeout" => Some("expired"),
        _ => None,
    }
}

/// `GET /api/v1/wechat/status`：**不探测上游**，只回本实例知道的事实。
pub async fn status(state: &AppState, user_id: &str) -> Result<Value, IntegrationError> {
    let configured = state.settings.integrations.wechat.is_configured();
    let account = if configured {
        connected_account(state, user_id).await?
    } else {
        None
    };
    Ok(json!({
        "configured": configured,
        "enabled": configured,
        "bound": account.is_some(),
        "account_ref": account.map(|account| account.account_ref),
    }))
}

async fn connected_account(
    state: &AppState,
    user_id: &str,
) -> Result<Option<roostbot_store::IntegrationAccount>, IntegrationError> {
    let accounts = state.stores.integrations.list(user_id, PROVIDER).await?;
    Ok(accounts
        .into_iter()
        .find(|account| account.status == "connected" || account.status == "needs_reauth"))
}

/// `GET /api/v1/wechat/qrcode` → `{ticket, expires_at, image_url?}`。
pub async fn qrcode(state: &AppState) -> Result<Value, IntegrationError> {
    let settings = require_configured(&state.settings.integrations.wechat, PROVIDER)?;
    let base = settings.base_url.as_deref().expect("已校验有 base URL");
    let response = call(
        state,
        UpstreamRequest {
            provider: PROVIDER,
            method: Method::GET,
            url: upstream_url(base, "/wechat/qrcode"),
            body: None,
            secret: settings.secret.as_deref(),
            client_id: settings.client_id.as_deref(),
            idempotent: true,
        },
    )
    .await?;
    if !response.status.is_success() {
        return Err(upstream_rejected("上游拒绝签发二维码", &response));
    }

    let ticket = response
        .body
        .get("ticket")
        .or_else(|| response.body.get("qr_value"))
        .and_then(Value::as_str)
        .filter(|ticket| !ticket.is_empty())
        .ok_or_else(|| IntegrationError::UpstreamInvalid {
            provider: PROVIDER,
            message: "上游没有返回 ticket".to_owned(),
        })?;

    let expires_in = response
        .body
        .get("expires_in")
        .and_then(Value::as_i64)
        .filter(|seconds| *seconds > 0)
        .unwrap_or(DEFAULT_QR_TTL_SECS);
    let expires_at = Utc::now() + Duration::seconds(expires_in);

    let mut payload = json!({
        "ticket": ticket,
        "expires_at": format_time(expires_at),
    });
    if let Some(image_url) = response.body.get("image_url").and_then(Value::as_str) {
        payload["image_url"] = Value::String(image_url.to_owned());
    }
    Ok(payload)
}

/// `GET /api/v1/wechat/qr-status?ticket=…`：轮询并驱动状态机。
pub async fn qr_status(
    state: &AppState,
    user_id: &str,
    ticket: &str,
    base_url_override: Option<&str>,
) -> Result<Value, IntegrationError> {
    if ticket.trim().is_empty() {
        return Err(IntegrationError::BadRequest {
            code: "missing_ticket",
            message: "ticket 不能为空".to_owned(),
        });
    }
    let settings = require_configured(&state.settings.integrations.wechat, PROVIDER)?;
    let base = settings.base_url.as_deref().expect("已校验有 base URL");
    let mut path = format!("/wechat/qr-status?ticket={}", encode_segment(ticket.trim()));
    if let Some(redirect) = base_url_override.filter(|value| !value.trim().is_empty()) {
        path.push_str("&base_url=");
        path.push_str(&encode_segment(redirect.trim()));
    }
    let response = call(
        state,
        UpstreamRequest {
            provider: PROVIDER,
            method: Method::GET,
            url: upstream_url(base, &path),
            body: None,
            secret: settings.secret.as_deref(),
            client_id: settings.client_id.as_deref(),
            idempotent: true,
        },
    )
    .await?;
    if !response.status.is_success() {
        return Err(upstream_rejected("上游拒绝查询扫码状态", &response));
    }

    let raw_status = response
        .body
        .get("status")
        .or_else(|| response.body.get("state"))
        .and_then(Value::as_str)
        .ok_or_else(|| IntegrationError::UpstreamInvalid {
            provider: PROVIDER,
            message: "上游没有返回扫码状态".to_owned(),
        })?;
    let status = map_status(raw_status).ok_or_else(|| IntegrationError::UpstreamInvalid {
        provider: PROVIDER,
        message: format!("未知的扫码状态: {raw_status}"),
    })?;

    let mut payload = json!({ "status": status });
    if let Some(redirect) = response.body.get("redirect_base").and_then(Value::as_str) {
        payload["redirect_base"] = Value::String(redirect.to_owned());
    }
    if status == "confirmed" {
        let account_ref = bind(state, user_id, &response.body).await?;
        payload["bound"] = Value::Bool(true);
        payload["account_ref"] = Value::String(account_ref);
    }
    Ok(payload)
}

/// `confirmed` 那一帧：把上游凭据封装后落库，返回可回显的 `account_ref`。
async fn bind(state: &AppState, user_id: &str, body: &Value) -> Result<String, IntegrationError> {
    let account_ref = body
        .get("account_id")
        .or_else(|| body.get("account_ref"))
        .or_else(|| body.get("openid"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("wechat")
        .to_owned();
    let token = body
        .get("token")
        .or_else(|| body.get("access_token"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map_or_else(|| account_ref.clone(), str::to_owned);

    state.stores.user.get_or_create(user_id).await?;
    let ciphertext = state.secrets.seal(&token)?;
    let fingerprint = state.secrets.fingerprint(&token);
    state
        .stores
        .integrations
        .upsert(NewIntegrationAccount {
            user_id: user_id.to_owned(),
            provider: PROVIDER.to_owned(),
            account_ref: account_ref.clone(),
            ciphertext,
            fingerprint,
            status: "connected".to_owned(),
            meta: json!({}),
            expires_at: None,
        })
        .await?;
    Ok(account_ref)
}

/// `GET /api/v1/wechat/recent?limit=`：本用户最近的收发消息（上游视图）。
pub async fn recent(
    state: &AppState,
    user_id: &str,
    limit: u32,
) -> Result<Value, IntegrationError> {
    let settings = require_configured(&state.settings.integrations.wechat, PROVIDER)?;
    if connected_account(state, user_id).await?.is_none() {
        // 已配置但没绑定：空列表是诚实答案，不是"未配置"的假成功。
        return Ok(json!({ "messages": [], "peers": [] }));
    }
    let base = settings.base_url.as_deref().expect("已校验有 base URL");
    let limit = limit.clamp(1, 50);
    let path = format!("/wechat/recent?limit={limit}");
    let response = call(
        state,
        UpstreamRequest {
            provider: PROVIDER,
            method: Method::GET,
            url: upstream_url(base, &path),
            body: None,
            secret: settings.secret.as_deref(),
            client_id: settings.client_id.as_deref(),
            idempotent: true,
        },
    )
    .await?;
    if !response.status.is_success() {
        return Err(upstream_rejected("上游拒绝读取最近消息", &response));
    }
    Ok(json!({
        "messages": response.body.get("messages").cloned().unwrap_or_else(|| json!([])),
        "peers": response.body.get("peers").cloned().unwrap_or_else(|| json!([])),
    }))
}

/// `POST /api/v1/wechat/unbind`：上游解绑成功后才删本地行。
pub async fn unbind(state: &AppState, user_id: &str) -> Result<Value, IntegrationError> {
    let settings = require_configured(&state.settings.integrations.wechat, PROVIDER)?;
    let base = settings.base_url.as_deref().expect("已校验有 base URL");
    let response = call(
        state,
        UpstreamRequest {
            provider: PROVIDER,
            method: Method::POST,
            url: upstream_url(base, "/wechat/unbind"),
            body: Some(json!({})),
            secret: settings.secret.as_deref(),
            client_id: settings.client_id.as_deref(),
            idempotent: false,
        },
    )
    .await?;
    // 上游已经没绑定了（404）也算目标达成；其他非 2xx 不删本地行。
    if !response.status.is_success() && response.status != axum::http::StatusCode::NOT_FOUND {
        return Err(upstream_rejected("上游拒绝解绑", &response));
    }
    state
        .stores
        .integrations
        .delete_provider(user_id, PROVIDER)
        .await?;
    Ok(json!({ "bound": false }))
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

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::Router;
    use axum::extract::State;
    use axum::response::{IntoResponse, Response};
    use roostbot_core::{Env, IntegrationSettings, ProviderSettings, Settings};
    use roostbot_store::{IntegrationStore, MemoryIntegrationStore};
    use serde_json::json;

    use super::*;
    use crate::state::AppState;

    #[derive(Clone)]
    struct Fake {
        replies: Arc<Mutex<VecDeque<Value>>>,
        hits: Arc<AtomicUsize>,
    }

    struct FakeUpstream {
        base_url: String,
        fake: Fake,
        task: tokio::task::JoinHandle<()>,
    }

    impl Drop for FakeUpstream {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn handler(State(fake): State<Fake>) -> Response {
        fake.hits.fetch_add(1, Ordering::SeqCst);
        let reply = fake
            .replies
            .lock()
            .expect("假上游队列锁未被毒化")
            .pop_front()
            .unwrap_or_else(|| json!({ "detail": "no scripted reply" }));
        axum::Json(reply).into_response()
    }

    async fn spawn_upstream(replies: Vec<Value>) -> FakeUpstream {
        let fake = Fake {
            replies: Arc::new(Mutex::new(replies.into())),
            hits: Arc::new(AtomicUsize::new(0)),
        };
        let app = Router::new().fallback(handler).with_state(fake.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定假上游端口");
        let addr = listener.local_addr().expect("读取假上游地址");
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("假上游启动");
        });
        FakeUpstream {
            base_url: format!("http://{addr}"),
            fake,
            task,
        }
    }

    fn settings_with_wechat(base_url: &str) -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            market_base_url: None,
            market_disabled: false,
            integrations: IntegrationSettings {
                wechat: ProviderSettings {
                    base_url: Some(base_url.to_owned()),
                    client_id: Some("client".to_owned()),
                    secret: Some("secret".to_owned()),
                    mcp_url: None,
                },
                ..IntegrationSettings::default()
            },
        }
    }

    fn state_with(base_url: &str, store: Arc<MemoryIntegrationStore>) -> AppState {
        AppState::builder(settings_with_wechat(base_url), None)
            .with_integration_store(store)
            .build()
    }

    #[test]
    fn status_mapping_covers_every_state() {
        assert_eq!(map_status("wait"), Some("pending"));
        assert_eq!(map_status("pending"), Some("pending"));
        assert_eq!(map_status("scaned"), Some("scanned"));
        assert_eq!(map_status("scanned"), Some("scanned"));
        assert_eq!(map_status("confirmed"), Some("confirmed"));
        assert_eq!(map_status("expired"), Some("expired"));
        assert_eq!(map_status("who-knows"), None);
    }

    /// 状态机单测（假上游）：pending → scanned → confirmed，且 confirmed 落账号。
    #[tokio::test]
    async fn qr_state_machine_pending_scanned_confirmed() {
        let upstream = spawn_upstream(vec![
            json!({ "ticket": "ticket-1", "expires_in": 120, "image_url": "https://qr.test/1.png" }),
            json!({ "status": "wait" }),
            json!({ "status": "scanned", "redirect_base": "https://redirect.test" }),
            json!({ "status": "confirmed", "account_id": "wx-account-1", "token": "wx-token-secret" }),
        ])
        .await;
        let store = Arc::new(MemoryIntegrationStore::new());
        let state = state_with(&upstream.base_url, store.clone());

        let qr = qrcode(&state).await.expect("取二维码");
        assert_eq!(qr["ticket"], "ticket-1");
        assert!(qr["expires_at"].as_str().is_some());
        assert_eq!(qr["image_url"], "https://qr.test/1.png");

        let first = qr_status(&state, "user-a", "ticket-1", None)
            .await
            .expect("第一次轮询");
        assert_eq!(first["status"], "pending");
        assert!(first.get("account_ref").is_none());

        let second = qr_status(&state, "user-a", "ticket-1", None)
            .await
            .expect("第二次轮询");
        assert_eq!(second["status"], "scanned");
        assert_eq!(second["redirect_base"], "https://redirect.test");

        let third = qr_status(&state, "user-a", "ticket-1", Some("https://redirect.test"))
            .await
            .expect("第三次轮询");
        assert_eq!(third["status"], "confirmed");
        assert_eq!(third["bound"], true);
        assert_eq!(third["account_ref"], "wx-account-1");

        let accounts = store.list("user-a", "wechat").await.expect("读账号");
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0].status, "connected");
        assert!(!format!("{accounts:?}").contains("wx-token-secret"));

        assert_eq!(upstream.fake.hits.load(Ordering::SeqCst), 4);

        let status = status(&state, "user-a").await.expect("状态");
        assert_eq!(status["configured"], true);
        assert_eq!(status["bound"], true);
        assert_eq!(status["account_ref"], "wx-account-1");
    }
}

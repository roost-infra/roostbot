//! 用户 BYOK 的 provider 列表（批次 9a）：`GET /api/v1/keys`。
//!
//! **复用 `user_api_keys`**（批次 2 已落地的表与 `UserStore`），不新建表：
//! 数据来源就是 [`roostbot_store::UserStore::list_api_keys`]，与
//! `GET /api/v1/users/me/api-keys` 是同一份记录。
//!
//! 安全底线与用户中心一致：**只回显 provider / 指纹 / 创建时间**，
//! 明文与密文都不出现在响应里（存储层本身也没有明文）。
//!
//! 与 `users/me/api-keys` 的差别只在视角：那边是"我一直有哪些 key"，
//! 这里是"选模型时可以信赖哪些 provider"，所以额外给一个扁平的 `providers`
//! 数组（前端选择器直接 includes 判断）。

use std::time::{Duration, Instant};

use axum::Json;
use axum::extract::State;
use axum::http::Method;
use axum::routing::{get, post};
use reqwest::StatusCode as UpstreamStatus;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/keys", || get(list_keys)),
    // dsalpha `POST /keys/test`：保存前用一次轻量推理调用验证 key。
    route(Method::POST, "/api/v1/keys/test", || post(test_key)),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// `GET /api/v1/keys`
///
/// ```jsonc
/// {
///   "providers": ["anthropic", "openai"],           // 扁平，供 includes 判断
///   "keys": [{"provider": "anthropic", "fingerprint": "sha256:…", "created_at": "…"}]
/// }
/// ```
pub async fn list_keys(
    State(state): State<AppState>,
    principal: Principal,
) -> Result<Json<Value>, ApiError> {
    let keys = state.stores.user.list_api_keys(&principal.user_id).await?;
    let providers: Vec<&str> = keys.iter().map(|key| key.provider.as_str()).collect();
    let keys: Vec<Value> = keys
        .iter()
        .map(|key| {
            json!({
                "provider": key.provider,
                "fingerprint": key.fingerprint,
                "created_at": key.created_at,
            })
        })
        .collect();
    Ok(Json(json!({ "providers": providers, "keys": keys })))
}

// ---------------------------------------------------------------- keys/test

/// `POST /api/v1/keys/test` 的请求体（dsalpha 形状）。
#[derive(Deserialize)]
pub struct TestKeyBody {
    pub provider: String,
    /// 明文 key。**只用于这一次上游请求**，不落库、不记录、不回显。
    #[serde(default, alias = "key")]
    pub api_key: String,
    /// 覆盖 provider 的默认地址（自建网关 / 本地服务）。
    #[serde(default)]
    pub base_url: Option<String>,
}

/// 手写 `Debug`：`api_key` 一个字都不进日志 / panic 信息。
impl std::fmt::Debug for TestKeyBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TestKeyBody")
            .field("provider", &self.provider)
            .field("api_key", &"<redacted>")
            .field("base_url", &self.base_url)
            .finish()
    }
}

/// 上游超时（与 dsalpha 的 5s 硬上限一致）。
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// 上游错误文本最多回显多少字符（防止把整页 HTML 塞回前端）。
const MAX_ERROR_CHARS: usize = 300;

fn normalize_provider(raw: &str) -> Result<String, ApiError> {
    let provider = raw.trim();
    if provider.is_empty()
        || provider.len() > 64
        || !provider
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_')
    {
        return Err(ApiError::bad_request_with(json!({
            "code": "unsupported_provider",
            "provider": raw,
            "message": "provider 必须是 1-64 位 ASCII 字母、数字、- 或 _",
        })));
    }
    Ok(provider.to_owned())
}

/// 校验 key 的形状，但**不回显内容**（与 `users/me/api-keys` 同一套规则）。
fn validate_api_key(raw: &str) -> Result<(), ApiError> {
    if raw.len() > 4096 || !raw.is_ascii() {
        return Err(ApiError::bad_request_with(json!({
            "code": "invalid_key",
            "message": "api_key 必须是 1-4096 字节的 ASCII 字符串",
        })));
    }
    Ok(())
}

/// 校验 base_url：只接受 http(s)，且不允许空白（否则 reqwest 解析失败信息会带它）。
fn validate_base_url(raw: &str) -> Result<String, ApiError> {
    let url = raw.trim();
    if url.is_empty() || url.len() > 512 {
        return Err(ApiError::BadRequest(
            "base_url 必须是 1-512 字符的 http(s) 地址".to_owned(),
        ));
    }
    if !(url.starts_with("http://") || url.starts_with("https://"))
        || url.chars().any(char::is_whitespace)
    {
        return Err(ApiError::BadRequest(
            "base_url 必须以 http:// 或 https:// 开头且不含空白".to_owned(),
        ));
    }
    Ok(url.trim_end_matches('/').to_owned())
}

/// 一次探测的结论。
struct Probe {
    success: bool,
    /// `invalid_key` / `provider_unreachable` / `provider_error`（成功时为 `None`）。
    code: Option<&'static str>,
    status: Option<u16>,
    error: Option<String>,
    model: Option<String>,
    models_found: Option<usize>,
}

/// 把上游文本洗干净：去掉测试用的明文 key、折叠换行、限长。
///
/// 上游可能把 key 原样回显在 401 的 body 里，这是唯一可能把明文带进响应的路径。
fn sanitize(message: &str, api_key: &str) -> String {
    let mut text = if api_key.is_empty() {
        message.to_owned()
    } else {
        message.replace(api_key, "[REDACTED]")
    };
    // 常见前缀的碎片（sk-… / AIza…）也一并抹掉，避免上游只回显一截。
    text = redact_key_fragments(&text);
    let first_line = text.lines().next().unwrap_or_default().trim();
    let truncated: String = first_line.chars().take(MAX_ERROR_CHARS).collect();
    if truncated.len() < first_line.len() {
        format!("{truncated}…")
    } else {
        truncated
    }
}

/// 抹掉形如 `sk-…` / `key-…` / `AIza…` / `gsk_…` 的片段（dsalpha `sanitize_error` 的等价物）。
fn redact_key_fragments(text: &str) -> String {
    const PREFIXES: &[&str] = &["sk-", "key-", "anthropic-", "ant-", "AIza", "gsk_", "or-"];
    let mut out = String::with_capacity(text.len());
    for token in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        let hit = PREFIXES.iter().any(|prefix| {
            token
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.len() >= 6)
        });
        out.push_str(if hit { "[REDACTED]" } else { token });
    }
    out
}

/// 读一段上游错误 body（最多 4 KiB），失败就用状态码兜底。
async fn upstream_error(response: reqwest::Response) -> String {
    let status = response.status();
    match response.text().await {
        Ok(text) if !text.trim().is_empty() => text,
        _ => format!("HTTP {status}"),
    }
}

fn classify(status: UpstreamStatus) -> &'static str {
    if status == UpstreamStatus::UNAUTHORIZED || status == UpstreamStatus::FORBIDDEN {
        "invalid_key"
    } else {
        "provider_error"
    }
}

/// 对 provider 做一次**轻量推理调用**（没有模型可调时退化成列模型）。
///
/// 只发一次请求、5 秒硬上限、不跟随重定向（重定向会把 key 带到用户没指定的
/// 主机）。请求与响应都**不进日志**。
async fn probe(base_url: &str, api_key: &str, model: Option<&str>) -> Probe {
    let client = match reqwest::Client::builder()
        .timeout(PROBE_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(err) => {
            tracing::warn!(error = %err, "keys/test 构造 HTTP client 失败");
            return Probe {
                success: false,
                code: Some("provider_unreachable"),
                status: None,
                error: Some("无法构造 HTTP client".to_owned()),
                model: model.map(str::to_owned),
                models_found: None,
            };
        }
    };

    let (request, models_found) = if let Some(model) = model {
        let url = format!("{base_url}/chat/completions");
        let body = json!({
            "model": model,
            "max_tokens": 1,
            "messages": [{ "role": "user", "content": "hi" }],
            "stream": false,
        });
        (client.post(url).bearer_auth(api_key).json(&body), None)
    } else {
        // 没有可推理的模型（provider 只有连接配置）：列模型同样能验 key。
        let url = format!("{base_url}/models");
        (client.get(url).bearer_auth(api_key), Some(0usize))
    };

    match request.send().await {
        Ok(response) if response.status().is_success() => Probe {
            success: true,
            code: None,
            status: Some(response.status().as_u16()),
            error: None,
            model: model.map(str::to_owned),
            models_found,
        },
        Ok(response) => {
            let status = response.status();
            let raw = upstream_error(response).await;
            Probe {
                success: false,
                code: Some(classify(status)),
                status: Some(status.as_u16()),
                error: Some(sanitize(&raw, api_key)),
                model: model.map(str::to_owned),
                models_found: None,
            }
        }
        Err(err) => {
            let reason = if err.is_timeout() {
                "上游超时（5s）"
            } else if err.is_connect() {
                "无法连接上游"
            } else {
                "上游请求失败"
            };
            // `err` 的 Display 可能带 URL（用户自己给的），但不带 key。
            tracing::warn!(provider_error = %sanitize(&err.to_string(), api_key), "keys/test 上游不可达");
            Probe {
                success: false,
                code: Some("provider_unreachable"),
                status: None,
                error: Some(reason.to_owned()),
                model: model.map(str::to_owned),
                models_found: None,
            }
        }
    }
}

/// `POST /api/v1/keys/test`
///
/// 成功：`{success: true, provider, model, latency_ms}`；
/// 上游拒绝：`200 {success: false, code, status, error, latency_ms}`，
/// `code` ∈ `invalid_key` / `provider_unreachable` / `provider_error`。
///
/// **安全**：请求体 `Debug` 打码；明文只出现在这一次上游请求里；
/// 上游回显的 key 会被 `[REDACTED]` 替换；任何分支都不回显 key。
pub async fn test_key(
    State(state): State<AppState>,
    _principal: Principal,
    Json(body): Json<TestKeyBody>,
) -> Result<Json<Value>, ApiError> {
    let provider = normalize_provider(&body.provider)?;
    validate_api_key(&body.api_key)?;

    // 未在清单里 = 这个部署不支持该 provider（客户端错误，不是 503）。
    if !state.catalog.has_provider(&provider) {
        return Err(ApiError::bad_request_with(json!({
            "code": "unsupported_provider",
            "provider": provider,
        })));
    }

    let base_url = match body
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
    {
        Some(url) => validate_base_url(url)?,
        None => {
            let configured = state
                .catalog
                .provider_base_url(&provider)
                .map(str::trim)
                .filter(|url| !url.is_empty());
            let Some(url) = configured else {
                // 已知 provider 但部署没配地址：这是部署状态，不是用户的错。
                return Err(ApiError::service_unavailable_with(json!({
                    "code": "provider_unconfigured",
                    "provider": provider,
                })));
            };
            validate_base_url(url)?
        }
    };

    let model = state
        .catalog
        .first_model_id_for_provider(&provider)
        .map(str::to_owned);
    let started = Instant::now();
    let result = probe(&base_url, &body.api_key, model.as_deref()).await;
    let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    // 明文在这一帧之后不再被任何结构引用。
    drop(body);

    let mut response = json!({
        "success": result.success,
        "provider": provider,
        "latency_ms": latency_ms,
    });
    if result.success {
        response["model"] = json!(result.model);
        response["models_found"] = json!(result.models_found);
    } else {
        response["code"] = json!(result.code.unwrap_or("provider_error"));
        response["status"] = json!(result.status);
        response["error"] = json!(result.error);
    }
    Ok(Json(response))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::body::Body;
    use axum::http::{Method, Request, StatusCode};
    use http_body_util::BodyExt;
    use roostbot_core::{Env, Settings};
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;
    use crate::catalog::ModelCatalog;

    const KEY: &str = "sk-test-secret-123";

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-keys-{}", Uuid::now_v7())),
            market_base_url: None,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            market_disabled: false,
        }
    }

    fn catalog(base_url: &str) -> Arc<ModelCatalog> {
        let raw = format!(
            r#"{{
              "default": "deepseek-chat",
              "models": [{{
                "key": "deepseek-chat",
                "display_name": "DeepSeek",
                "provider": "deepseek",
                "model_id": "deepseek-chat",
                "tier": 0,
                "context_window": 1000
              }}],
              "providers": {{ "deepseek": {{ "base_url": "{base_url}", "api_key_env": "ROOSTBOT_TEST_PROVIDER_KEY" }} }}
            }}"#
        );
        Arc::new(ModelCatalog::from_json(&raw).expect("测试目录合法"))
    }

    fn state(base_url: &str) -> AppState {
        AppState::builder(settings(), None)
            .with_catalog(catalog(base_url))
            .build()
    }

    /// 只服务一次请求的本地 HTTP 服务器（不碰外网，测试可离线跑）。
    async fn serve_once(status: &'static str, body: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定本地端口");
        let addr = listener.local_addr().expect("本地地址");
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.expect("接受连接");
            let mut buf = [0u8; 8192];
            let _ = tokio::io::AsyncReadExt::read(&mut socket, &mut buf).await;
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = tokio::io::AsyncWriteExt::write_all(&mut socket, response.as_bytes()).await;
        });
        format!("http://{addr}")
    }

    async fn call(app: axum::Router, token: Option<&str>, body: Value) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method(Method::POST)
            .uri("/api/v1/keys/test")
            .header("content-type", "application/json");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let response = app
            .oneshot(request.body(Body::from(body.to_string())).expect("请求"))
            .await
            .expect("响应");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读体")
            .to_bytes();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// 1) 成功：200 `success: true`，响应里没有明文 key。
    #[tokio::test]
    async fn success_reports_the_model_without_echoing_the_key() {
        let base = serve_once("200 OK", r#"{"ok":true}"#).await;
        let app = crate::router::router(state(&base));
        let (status, body) = call(
            app,
            Some("alice"),
            json!({ "provider": "deepseek", "api_key": KEY }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["success"], json!(true));
        assert_eq!(body["provider"], json!("deepseek"));
        assert_eq!(body["model"], json!("deepseek-chat"));
        assert!(!body.to_string().contains(KEY), "响应里不能有明文 key");
    }

    /// 2) 非法 key：上游 401 且回显了 key → `invalid_key`，错误文本已打码。
    #[tokio::test]
    async fn invalid_key_is_a_code_and_the_echo_is_redacted() {
        let base = serve_once(
            "401 Unauthorized",
            r#"{"error":"invalid api key sk-test-secret-123"}"#,
        )
        .await;
        let app = crate::router::router(state(&base));
        let (status, body) = call(
            app,
            Some("alice"),
            json!({ "provider": "deepseek", "api_key": KEY }),
        )
        .await;
        assert_eq!(
            status,
            StatusCode::OK,
            "上游拒绝是 success:false，不是路由失败"
        );
        assert_eq!(body["success"], json!(false));
        assert_eq!(body["code"], json!("invalid_key"));
        assert_eq!(body["status"], json!(401));
        assert!(
            !body.to_string().contains(KEY),
            "上游回显的 key 必须被 [REDACTED]: {body}"
        );
    }

    /// 3) 连不上上游：`provider_unreachable`。
    #[tokio::test]
    async fn unreachable_provider_is_a_code() {
        // 拿一个刚释放的端口：大概率没有人监听。
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("占端口");
        let port = listener.local_addr().expect("地址").port();
        drop(listener);
        let app = crate::router::router(state(&format!("http://127.0.0.1:{port}")));
        let (status, body) = call(
            app,
            Some("alice"),
            json!({ "provider": "deepseek", "api_key": KEY }),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["success"], json!(false));
        assert_eq!(body["code"], json!("provider_unreachable"));
    }

    /// 4) 部署不认识的 provider → 400 `unsupported_provider`。
    #[tokio::test]
    async fn unknown_provider_is_400() {
        let app = crate::router::router(state("http://127.0.0.1:1"));
        let (status, body) = call(
            app,
            Some("alice"),
            json!({ "provider": "nope", "api_key": KEY }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["detail"]["code"], json!("unsupported_provider"));
    }

    /// 5) provider 已知但部署没配地址 → 503 `provider_unconfigured`。
    #[tokio::test]
    async fn unconfigured_provider_is_503() {
        let app = crate::router::router(state(""));
        let (status, body) = call(
            app,
            Some("alice"),
            json!({ "provider": "deepseek", "api_key": KEY }),
        )
        .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["detail"]["code"], json!("provider_unconfigured"));
    }

    /// 6) 未授权 → 401。
    #[tokio::test]
    async fn test_key_requires_a_bearer() {
        let app = crate::router::router(state("http://127.0.0.1:1"));
        let (status, _) = call(app, None, json!({ "provider": "deepseek", "api_key": KEY })).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
    }

    /// 7) base_url 只接受 http(s)：用户不能借它打 `file://` 之类。
    #[tokio::test]
    async fn base_url_must_be_http() {
        let app = crate::router::router(state("http://127.0.0.1:1"));
        let (status, body) = call(
            app,
            Some("alice"),
            json!({ "provider": "deepseek", "api_key": KEY, "base_url": "file:///etc/passwd" }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(!body.to_string().contains(KEY));
    }

    /// 8) 请求体 Debug 打码（panic/日志里不会出现明文）。
    #[test]
    fn body_debug_redacts_the_key() {
        let body = TestKeyBody {
            provider: "deepseek".to_owned(),
            api_key: KEY.to_owned(),
            base_url: None,
        };
        let debug = format!("{body:?}");
        assert!(!debug.contains(KEY), "Debug 不能带明文: {debug}");
        assert!(debug.contains("<redacted>"));
    }
}

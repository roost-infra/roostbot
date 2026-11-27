//! 财报研究（`GET /api/v1/research/quarter/{symbol}`）——**转发**，不是本层的数据。
//!
//! 走与 `/market-data/*` 同一条代理链路（`crate::market::proxy::forward`）：
//! 缓存 → 上游 → 429 退避 → stale 降级。未配置 `ROOSTBOT_MARKET_BASE_URL` 时
//! 与行情接口同一口径：**503 `market_unconfigured`**；上游 4xx（例如没有这家
//! 公司的 404）原状态码透传，页面据此显示"没有这家公司"。
//!
//! ## 为什么不包行情信封
//!
//! 前端 `/research/:symbol`（`QuarterResearch.tsx` + `quarterData.ts`）**直接**
//! 读 `quarter.metrics` / `quarter.selected` / `quarter.fetched_at`，它不认
//! `{data, as_of, stale, source}`。所以这里用 [`Shape::Raw`]：上游返回什么形状
//! 就透传什么形状。降级信息（`stale`）只体现在 `Warning` 响应头上——不往上游
//! 对象里塞额外字段（那会改形状，等于替上游撒谎）。
//!
//! ## 缓存
//!
//! [`ttl::FUNDAMENTAL`]（5 分钟）：财报一个季度才变一次，5 分钟足够压住页面
//! 的重复读取；再短只会白白打上游，再长会让"刚出的财报"多等一会儿。
//!
//! 符号按前端习惯大写（`symbol.toUpperCase()`）后转发；`period` 等 query 原样
//! 透传。上游需要提供同名路径（与 `market-data` 的约定一致）。

use axum::extract::{Path as AxumPath, RawQuery, State};
use axum::http::Method;
use axum::response::Response;
use axum::routing::get;
use serde_json::json;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::error::market::MarketError;
use crate::market::{Forward, Shape, encode_segment, proxy, ttl};
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[route(
    Method::GET,
    "/api/v1/research/quarter/{symbol}",
    || get(quarter),
)];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

/// 符号的展示形态：与前端 `symbol.toUpperCase()` 一致；空符号在路径里不合法。
fn normalize_symbol(raw: &str) -> Result<String, ApiError> {
    let symbol = raw.trim().to_uppercase();
    if symbol.is_empty() {
        return Err(ApiError::bad_request_with(json!({
            "code": "invalid_symbol",
            "message": "symbol 不能为空",
        })));
    }
    Ok(symbol)
}

/// `GET /api/v1/research/quarter/{symbol}` —— 转发到行情上游的同名路径。
///
/// 上游返回什么就回什么（原样 JSON、原状态码）；未配置上游是 503，上游 404
/// 就是 404。本层**不**补字段、不伪造财报数字。
pub async fn quarter(
    State(state): State<AppState>,
    _principal: Principal,
    AxumPath(raw_symbol): AxumPath<String>,
    RawQuery(query): RawQuery,
) -> Result<Response, MarketError> {
    let symbol = normalize_symbol(&raw_symbol)?;
    let path = format!("/api/v1/research/quarter/{}", encode_segment(&symbol));
    proxy::forward(
        &state,
        Forward {
            method: Method::GET,
            path: &path,
            query: query.as_deref(),
            body: None,
            ttl: Some(ttl::FUNDAMENTAL),
            authorization: None,
            shape: Shape::Raw,
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use axum::body::Body;
    use axum::extract::OriginalUri;
    use axum::http::{Request, StatusCode};
    use axum::response::{IntoResponse, Response};
    use axum::{Json, Router};
    use http_body_util::BodyExt;
    use roostbot_core::{Env, Settings};
    use serde_json::{Value, json};
    use tower::ServiceExt;
    use uuid::Uuid;

    use super::*;
    use crate::state::AppState;

    fn test_settings(market_base_url: Option<&str>) -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: std::env::temp_dir().join(format!("roostbot-research-{}", Uuid::now_v7())),
            market_base_url: market_base_url.map(str::to_owned),
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    fn test_state(market_base_url: Option<&str>) -> AppState {
        AppState::builder(test_settings(market_base_url), None).build()
    }

    fn principal() -> Principal {
        Principal {
            user_id: "alice".to_owned(),
        }
    }

    /// 假上游：固定状态码 + JSON，记录命中次数与最后一次请求的 path?query。
    #[derive(Clone)]
    struct Fake {
        status: StatusCode,
        body: Value,
        hits: Arc<AtomicUsize>,
        last_target: Arc<Mutex<Option<String>>>,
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

    async fn fake_handler(State(fake): State<Fake>, OriginalUri(uri): OriginalUri) -> Response {
        fake.hits.fetch_add(1, Ordering::SeqCst);
        let target = uri
            .path_and_query()
            .map_or_else(String::new, |target| target.as_str().to_owned());
        *fake.last_target.lock().expect("假上游锁未被毒化") = Some(target);
        (fake.status, Json(fake.body.clone())).into_response()
    }

    async fn spawn_upstream(status: StatusCode, body: Value) -> FakeUpstream {
        let fake = Fake {
            status,
            body,
            hits: Arc::new(AtomicUsize::new(0)),
            last_target: Arc::new(Mutex::new(None)),
        };
        // 所有路径都交给同一个 handler：研究接口的转发路径由被测代码决定。
        let app = Router::new()
            .fallback(fake_handler)
            .with_state(fake.clone());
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

    async fn read_json(response: Response) -> Value {
        let body = response
            .into_body()
            .collect()
            .await
            .expect("读体")
            .to_bytes();
        serde_json::from_slice(&body).expect("JSON")
    }

    async fn call(
        state: &AppState,
        symbol: &str,
        query: Option<&str>,
    ) -> Result<Response, MarketError> {
        quarter(
            State(state.clone()),
            principal(),
            AxumPath(symbol.to_owned()),
            RawQuery(query.map(str::to_owned)),
        )
        .await
    }

    fn sample_quarter() -> Value {
        json!({
            "symbol": "NVDA",
            "company": "NVIDIA Corporation",
            "currency": "USD",
            "fetched_at": "2026-11-27T00:00:00.000Z",
            "selected": { "end": "2026-09-30", "filed": "2026-11-01", "accession": "0001", "form": "10-Q", "url": "https://sec.example/0001" },
            "periods": [],
            "metrics": [{ "key": "revenue", "current": { "value": 1, "method": "reported", "evidence": [] } }]
        })
    }

    /// 未配置上游 → 503 `market_unconfigured`（与 `/market-data/*` 同一口径）。
    #[tokio::test]
    async fn quarter_is_503_without_an_upstream() {
        let error = call(&test_state(None), "NVDA", None)
            .await
            .expect_err("没有上游只能报错");
        assert_eq!(error.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(error.detail_json()["code"], "market_unconfigured");
    }

    /// 配置了上游 → 原样透传 200，**没有** `{data, …}` 信封（页面读 `quarter.metrics`）。
    #[tokio::test]
    async fn quarter_forwards_the_upstream_payload_without_an_envelope() {
        let upstream = spawn_upstream(StatusCode::OK, sample_quarter()).await;
        let state = test_state(Some(&upstream.base_url));

        let response = call(&state, "nvda", None).await.expect("转发成功");
        assert_eq!(response.status(), StatusCode::OK);
        let body = read_json(response).await;
        assert_eq!(body, sample_quarter(), "上游返回什么就透传什么");
        assert!(body.get("data").is_none(), "研究页不认行情信封");
        assert_eq!(upstream.fake.hits.load(Ordering::SeqCst), 1);
        assert_eq!(
            upstream.fake.last_target.lock().expect("锁").as_deref(),
            Some("/api/v1/research/quarter/NVDA"),
            "符号大写后转发到上游的同名路径"
        );
    }

    /// `period` 等 query 原样透传给上游。
    #[tokio::test]
    async fn quarter_passes_the_period_query_through() {
        let upstream = spawn_upstream(StatusCode::OK, sample_quarter()).await;
        let state = test_state(Some(&upstream.base_url));
        call(&state, "NVDA", Some("period=2026Q3"))
            .await
            .expect("转发");
        assert_eq!(
            upstream.fake.last_target.lock().expect("锁").as_deref(),
            Some("/api/v1/research/quarter/NVDA?period=2026Q3")
        );
    }

    /// 上游 404 → 我们也是 404（不把"没有这家公司"改写成 501/200）。
    #[tokio::test]
    async fn quarter_lets_an_upstream_404_through() {
        let upstream =
            spawn_upstream(StatusCode::NOT_FOUND, json!({ "detail": "unknown symbol" })).await;
        let state = test_state(Some(&upstream.base_url));
        let error = call(&state, "NOPE", None).await.expect_err("上游 404");
        assert_eq!(error.status(), StatusCode::NOT_FOUND);
        assert_eq!(error.detail_json()["upstream_status"], 404);
    }

    /// 成功响应进缓存：同一符号第二次读不再打上游（TTL 内）。
    #[tokio::test]
    async fn quarter_caches_a_successful_response() {
        let upstream = spawn_upstream(StatusCode::OK, sample_quarter()).await;
        let state = test_state(Some(&upstream.base_url));

        let first = call(&state, "NVDA", None).await.expect("第一次转发");
        assert_eq!(read_json(first).await, sample_quarter());
        let second = call(&state, "NVDA", None).await.expect("第二次读缓存");
        assert_eq!(read_json(second).await, sample_quarter());
        assert_eq!(
            upstream.fake.hits.load(Ordering::SeqCst),
            1,
            "TTL 内只打一次上游"
        );
    }

    /// 空符号是参数错误（400），不是上游 404。
    #[tokio::test]
    async fn empty_symbol_is_a_bad_request() {
        let error = call(&test_state(None), "   ", None)
            .await
            .expect_err("空符号");
        assert_eq!(error.status(), StatusCode::BAD_REQUEST);
        assert_eq!(error.detail_json()["code"], "invalid_symbol");
    }

    /// 未授权 → 401（先鉴权，再谈上游有没有配置）。
    #[tokio::test]
    async fn quarter_over_http_requires_a_bearer() {
        let app = crate::router::router(test_state(None));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/research/quarter/NVDA")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    }

    /// 完整路由：未配置上游 → 503 + `detail.code`（页面走失败态而不是白屏）。
    #[tokio::test]
    async fn quarter_over_http_is_503_without_an_upstream() {
        let app = crate::router::router(test_state(None));
        let response = app
            .oneshot(
                Request::builder()
                    .uri("/api/v1/research/quarter/NVDA")
                    .header("authorization", "Bearer alice")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .expect("请求");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = read_json(response).await;
        assert_eq!(body["detail"]["code"], "market_unconfigured");
    }
}

//! 批次 8a 的 HTTP 契约测试：行情 / 新闻 / bot 市场代理层（不需要数据库）。
//!
//! 覆盖验收点：
//! - 上游未配置 → 503 `market_unconfigured`（**不是**空数组）；
//! - 缓存命中 → 不再访问上游（本地假上游计数断言）；
//! - 上游 429 → 429 + `Retry-After`，`/market-data/status` 变 `degraded`，退避窗口内不打上游；
//! - 过期数据 → 200 + `stale: true` + 原始 `as_of`；
//! - 连续 5xx → `down`，恢复后回到 `ok`；
//! - 19 条范围路由 + `/market-data/status` 都在契约表里。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use http_body_util::BodyExt;
use roostbot_api::AppState;
use roostbot_core::{Env, Settings};
use roostbot_store::{MarketCacheEntry, MarketStore, MemoryMarketStore};
use serde_json::{Value, json};
use tower::ServiceExt;

// ------------------------------------------------------------ 假上游

#[derive(Clone)]
enum Behavior {
    Json(Value),
    RateLimited { retry_after: u64 },
    ServerError,
    NotFound,
}

#[derive(Clone)]
struct FakeState {
    behavior: Arc<Mutex<Behavior>>,
    hits: Arc<AtomicUsize>,
    requests: Arc<Mutex<Vec<String>>>,
}

struct FakeUpstream {
    base_url: String,
    state: FakeState,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for FakeUpstream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn spawn_upstream(behavior: Behavior) -> FakeUpstream {
    let state = FakeState {
        behavior: Arc::new(Mutex::new(behavior)),
        hits: Arc::new(AtomicUsize::new(0)),
        requests: Arc::new(Mutex::new(Vec::new())),
    };
    let app = Router::new()
        .fallback(upstream_handler)
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定假上游端口");
    let addr = listener.local_addr().expect("读取假上游地址");
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.expect("假上游启动");
    });
    FakeUpstream {
        base_url: format!("http://{addr}"),
        state,
        task,
    }
}

async fn upstream_handler(State(state): State<FakeState>, uri: Uri) -> Response {
    state.hits.fetch_add(1, Ordering::SeqCst);
    state
        .requests
        .lock()
        .expect("请求记录锁未被毒化")
        .push(uri.to_string());
    let behavior = state.behavior.lock().expect("上游行为锁未被毒化").clone();
    match behavior {
        Behavior::Json(payload) => (StatusCode::OK, Json(payload)).into_response(),
        Behavior::RateLimited { retry_after } => {
            let mut response = (
                StatusCode::TOO_MANY_REQUESTS,
                Json(json!({ "detail": "rate limited" })),
            )
                .into_response();
            response.headers_mut().insert(
                header::RETRY_AFTER,
                HeaderValue::from_str(&retry_after.to_string()).expect("合法 Retry-After"),
            );
            response
        }
        Behavior::ServerError => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({ "detail": "boom" })),
        )
            .into_response(),
        Behavior::NotFound => (
            StatusCode::NOT_FOUND,
            Json(json!({ "detail": "article not found" })),
        )
            .into_response(),
    }
}

// ------------------------------------------------------------ 夹具

const SNAPSHOTS: &str = "/api/v1/market-data/snapshots/stocks";

fn test_settings(base_url: Option<&str>) -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        data_dir: std::path::PathBuf::from("./data"),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        market_base_url: base_url.map(str::to_owned),
        // 本文件验证"代理层没配上游"的老语义：显式关掉原生数据源，否则
        // /market-data/* 会走东方财富（真实网络），离线契约测试不该依赖它。
        market_disabled: true,
        integrations: roostbot_core::IntegrationSettings::default(),
    }
}

fn app_with(base_url: Option<&str>) -> Router {
    roostbot_api::router(AppState::new(test_settings(base_url), None))
}

fn app_with_store(base_url: Option<&str>, store: Arc<MemoryMarketStore>) -> Router {
    let state = AppState::builder(test_settings(base_url), None)
        .with_market_store(store)
        .build();
    roostbot_api::router(state)
}

async fn call(app: &Router, method: Method, uri: &str, body: Option<Value>) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, "Bearer test-token");
    let body = match body {
        Some(body) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&body).expect("序列化请求体"))
        }
        None => Body::empty(),
    };
    app.clone()
        .oneshot(builder.body(body).expect("构造请求"))
        .await
        .expect("路由不应失败")
}

async fn json_body(response: Response) -> (StatusCode, HeaderMap, Value) {
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("读取响应体")
        .to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

fn rfc3339(time: DateTime<Utc>) -> String {
    time.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn is_rfc3339(value: &Value) -> bool {
    value
        .as_str()
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .is_some()
}

// ------------------------------------------------------------ 1. 未配置

#[tokio::test]
async fn unconfigured_upstream_is_503_not_empty_data() {
    let app = app_with(None);

    for (method, uri, body) in [
        (Method::GET, SNAPSHOTS, None),
        (
            Method::GET,
            "/api/v1/market-data/stocks/600519.SH/overview",
            None,
        ),
        (Method::GET, "/api/v1/market-data/market-status", None),
        (Method::GET, "/api/v1/news", None),
        (
            Method::POST,
            "/api/v1/market-data/stocks/names",
            Some(json!({ "symbols": ["600519.SH"] })),
        ),
    ] {
        let (status, _, body) = json_body(call(&app, method.clone(), uri, body).await).await;
        assert_eq!(
            status,
            StatusCode::SERVICE_UNAVAILABLE,
            "{method} {uri} 未配置上游必须 503"
        );
        assert_eq!(
            body["detail"]["code"], "market_unconfigured",
            "{method} {uri}"
        );
        assert!(body.get("data").is_none(), "不能返回伪造数据: {uri}");
    }

    // Bot 市场是**内置目录**，不依赖行情上游：同样没有上游时必须是 200。
    for uri in ["/api/v1/market/bots", "/api/v1/market/me/installs"] {
        let (status, _, body) = json_body(call(&app, Method::GET, uri, None).await).await;
        assert_eq!(status, StatusCode::OK, "{uri} 内置目录不应依赖上游");
        assert!(body.get("detail").is_none(), "{uri}: {body}");
    }

    let (status, _, body) =
        json_body(call(&app, Method::GET, "/api/v1/market-data/status", None).await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["configured"], false);
    assert_eq!(body["upstream"], "down");
    assert!(is_rfc3339(&body["as_of"]), "status 也要带 as_of");
}

// ------------------------------------------------------------ 2. 缓存命中

#[tokio::test]
async fn cache_hit_does_not_touch_upstream() {
    let upstream = spawn_upstream(Behavior::Json(json!({
        "as_of": "2026-11-26T01:02:03Z",
        "stocks": [{ "symbol": "600519.SH", "price": 1500.0 }],
    })))
    .await;
    let app = app_with(Some(&upstream.base_url));

    let (status, _, first) = json_body(call(&app, Method::GET, SNAPSHOTS, None).await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["source"], "upstream");
    assert_eq!(first["stale"], false);
    assert_eq!(first["as_of"], "2026-11-26T01:02:03.000Z");
    assert_eq!(first["stocks"][0]["symbol"], "600519.SH");

    let (status, _, second) = json_body(call(&app, Method::GET, SNAPSHOTS, None).await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["source"], "cache", "第二次必须命中缓存");
    assert_eq!(second["as_of"], first["as_of"]);
    assert_eq!(second["stocks"], first["stocks"]);
    assert_eq!(
        upstream.state.hits.load(Ordering::SeqCst),
        1,
        "缓存命中时不得访问上游"
    );
}

#[tokio::test]
async fn missing_upstream_as_of_is_stamped_when_received() {
    let upstream = spawn_upstream(Behavior::Json(json!({ "stocks": [] }))).await;
    let app = app_with(Some(&upstream.base_url));

    let before = Utc::now() - TimeDelta::seconds(1);
    let (status, _, body) = json_body(call(&app, Method::GET, SNAPSHOTS, None).await).await;
    assert_eq!(status, StatusCode::OK);
    let as_of = body["as_of"].as_str().expect("as_of 必须是字符串");
    let parsed: DateTime<Utc> = DateTime::parse_from_rfc3339(as_of)
        .expect("as_of 必须是 RFC 3339")
        .with_timezone(&Utc);
    assert!(parsed >= before, "上游没给 as_of 时用收到响应的时间");
    assert!(parsed <= Utc::now() + TimeDelta::seconds(1));
}

// ------------------------------------------------------------ 3. stale

#[tokio::test]
async fn expired_cache_is_returned_with_stale_flag_and_original_as_of() {
    let upstream = spawn_upstream(Behavior::ServerError).await;
    let store = Arc::new(MemoryMarketStore::new());
    let app = app_with_store(Some(&upstream.base_url), store.clone());

    let as_of = DateTime::parse_from_rfc3339("2026-11-20T08:00:00Z")
        .expect("固定时间")
        .with_timezone(&Utc);
    let key = roostbot_api::market::proxy::cache_key(&Method::GET, SNAPSHOTS, None, None);
    store
        .put(MarketCacheEntry {
            key,
            payload: json!({ "stocks": [{ "symbol": "000001.SZ" }] }),
            as_of,
            expires_at: Utc::now() - TimeDelta::minutes(10),
        })
        .await
        .expect("预置过期缓存");

    let (status, headers, body) = json_body(call(&app, Method::GET, SNAPSHOTS, None).await).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "上游挂掉时用 stale 降级，而不是 502"
    );
    assert_eq!(body["stale"], true);
    assert_eq!(body["source"], "stale_cache");
    assert_eq!(body["as_of"], rfc3339(as_of), "必须保留原始数据时间");
    assert_eq!(body["stocks"][0]["symbol"], "000001.SZ");
    assert!(
        headers.contains_key(header::WARNING),
        "stale 响应要带 Warning 头"
    );
    assert_eq!(upstream.state.hits.load(Ordering::SeqCst), 1);
}

// ------------------------------------------------------------ 4. 429 退避

#[tokio::test]
async fn upstream_429_degrades_status_and_respects_retry_after() {
    let upstream = spawn_upstream(Behavior::RateLimited { retry_after: 7 }).await;
    let app = app_with(Some(&upstream.base_url));

    let (status, headers, body) = json_body(call(&app, Method::GET, SNAPSHOTS, None).await).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(headers[header::RETRY_AFTER], "7");
    assert_eq!(body["detail"]["code"], "upstream_rate_limited");
    assert_eq!(body["detail"]["retry_after_secs"], 7);

    let (status, _, body) =
        json_body(call(&app, Method::GET, "/api/v1/market-data/status", None).await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["configured"], true);
    assert_eq!(body["upstream"], "degraded", "429 后状态必须降级");
    assert_eq!(body["consecutive_failures"], 1);
    assert_eq!(body["last_status"], 429);
    assert_eq!(body["retry_after_secs"], 7);
    assert!(is_rfc3339(&body["last_failure_at"]));

    // 退避窗口内再请求：直接 429，不再打上游。
    let (status, _, _) = json_body(call(&app, Method::GET, SNAPSHOTS, None).await).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        upstream.state.hits.load(Ordering::SeqCst),
        1,
        "Retry-After 窗口内不得重试上游"
    );
}

// ------------------------------------------------------------ 5. 连续失败

#[tokio::test]
async fn consecutive_failures_become_down_and_success_recovers() {
    let upstream = spawn_upstream(Behavior::ServerError).await;
    let app = app_with(Some(&upstream.base_url));

    for _ in 0..3 {
        let (status, _, body) = json_body(call(&app, Method::GET, SNAPSHOTS, None).await).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body["detail"]["code"], "upstream_unavailable");
    }
    assert_eq!(upstream.state.hits.load(Ordering::SeqCst), 3);

    let (_, _, body) =
        json_body(call(&app, Method::GET, "/api/v1/market-data/status", None).await).await;
    assert_eq!(body["upstream"], "down");
    assert_eq!(body["consecutive_failures"], 3);
    assert_eq!(body["last_status"], 500);

    // 上游恢复：下一次成功把状态拉回 ok。
    *upstream.state.behavior.lock().expect("上游行为锁") = Behavior::Json(json!({ "stocks": [] }));
    let (status, _, _) = json_body(call(&app, Method::GET, SNAPSHOTS, None).await).await;
    assert_eq!(status, StatusCode::OK);

    let (_, _, body) =
        json_body(call(&app, Method::GET, "/api/v1/market-data/status", None).await).await;
    assert_eq!(body["upstream"], "ok");
    assert_eq!(body["consecutive_failures"], 0);
    assert!(body["last_success_at"].as_str().is_some());
}

#[tokio::test]
async fn upstream_404_is_passed_through_without_poisoning_health() {
    let upstream = spawn_upstream(Behavior::NotFound).await;
    let app = app_with(Some(&upstream.base_url));

    let (status, _, body) =
        json_body(call(&app, Method::GET, "/api/v1/news/missing", None).await).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"]["code"], "upstream_rejected");
    assert_eq!(body["detail"]["upstream_status"], 404);

    let (_, _, body) =
        json_body(call(&app, Method::GET, "/api/v1/market-data/status", None).await).await;
    assert_eq!(
        body["consecutive_failures"], 0,
        "客户端请求错误不算上游故障"
    );
}

// ------------------------------------------------------------ 6. query / body 缓存键

#[tokio::test]
async fn query_is_forwarded_and_part_of_the_cache_key() {
    let upstream = spawn_upstream(Behavior::Json(json!({ "as_of": "2026-11-26T00:00:00Z" }))).await;
    let app = app_with(Some(&upstream.base_url));
    let uri = "/api/v1/market-data/search/stocks";

    let (status, _, _) =
        json_body(call(&app, Method::GET, &format!("{uri}?q=600519"), None).await).await;
    assert_eq!(status, StatusCode::OK);
    let (status, _, _) =
        json_body(call(&app, Method::GET, &format!("{uri}?q=000001"), None).await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        upstream.state.hits.load(Ordering::SeqCst),
        2,
        "不同 query 各缓存一份"
    );

    let requests = upstream.state.requests.lock().expect("请求记录锁").clone();
    assert!(
        requests.iter().any(|request| request.contains("q=600519")),
        "query 必须透传给上游: {requests:?}"
    );

    let (_, _, body) =
        json_body(call(&app, Method::GET, &format!("{uri}?q=600519"), None).await).await;
    assert_eq!(body["source"], "cache");
    assert_eq!(upstream.state.hits.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn post_body_is_part_of_the_cache_key() {
    let upstream = spawn_upstream(Behavior::Json(
        json!({ "names": { "600519.SH": "贵州茅台" } }),
    ))
    .await;
    let app = app_with(Some(&upstream.base_url));
    let uri = "/api/v1/market-data/stocks/names";

    let body_a = json!({ "symbols": ["600519.SH"] });
    let body_b = json!({ "symbols": ["000001.SZ"] });

    for _ in 0..2 {
        let (status, _, _) =
            json_body(call(&app, Method::POST, uri, Some(body_a.clone())).await).await;
        assert_eq!(status, StatusCode::OK);
    }
    assert_eq!(
        upstream.state.hits.load(Ordering::SeqCst),
        1,
        "同一 body 只打一次上游"
    );

    let (status, _, _) = json_body(call(&app, Method::POST, uri, Some(body_b)).await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        upstream.state.hits.load(Ordering::SeqCst),
        2,
        "不同 body 是新缓存键"
    );
}

// ------------------------------------------------------------ 7. 路由清单

#[tokio::test]
async fn scope_routes_are_declared() {
    let declared: Vec<(&str, &str)> = roostbot_api::contract::declared();
    let expected = [
        // market-data 13
        ("GET", "/api/v1/market-data/bars/{instrument}"),
        ("GET", "/api/v1/market-data/daily/indexes/{symbol}"),
        ("GET", "/api/v1/market-data/daily/stocks/{symbol}"),
        ("GET", "/api/v1/market-data/intraday/indexes/{symbol}"),
        ("GET", "/api/v1/market-data/intraday/stocks/{symbol}"),
        ("GET", "/api/v1/market-data/market-status"),
        ("GET", "/api/v1/market-data/search/stocks"),
        ("GET", "/api/v1/market-data/snapshots/indexes"),
        ("GET", "/api/v1/market-data/snapshots/stocks"),
        ("GET", "/api/v1/market-data/snapshots/stocks/{symbol}"),
        ("GET", "/api/v1/market-data/stocks/{symbol}/analyst-data"),
        ("GET", "/api/v1/market-data/stocks/{symbol}/overview"),
        ("POST", "/api/v1/market-data/stocks/names"),
        // market 4
        ("GET", "/api/v1/market/bots"),
        ("GET", "/api/v1/market/bots/{slug}"),
        ("POST", "/api/v1/market/bots/{slug}/install"),
        ("GET", "/api/v1/market/me/installs"),
        // news 2
        ("GET", "/api/v1/news"),
        ("GET", "/api/v1/news/{article_id}"),
        // 本层状态（契约表外，验收要求）
        ("GET", "/api/v1/market-data/status"),
    ];
    for (method, path) in expected {
        assert!(
            declared.contains(&(method, path)),
            "缺少路由: {method} {path}"
        );
    }
    assert_eq!(expected.len(), 20);
}

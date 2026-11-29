//! issue #201 的 HTTP 契约：订单只读账本、券商目录 / 开关 / 图标、SEC 代理。
//!
//! 全部离网：订单与券商落内存存储；SEC 抓取注入假实现（真实 HTTP 的域名 /
//! 重定向规则在 `roostbot-api::sec_fetch` 的单测里）。

use std::sync::Arc;

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::{AppState, FetchedDocument, SecFetchError, SecFetcher};
use roostbot_core::{Env, Settings};
use roostbot_store::OrderAttempt;
use serde_json::{Value, json};
use tower::ServiceExt;

const ALICE: &str = "alice-token";
const BOB: &str = "bob-token";

const A_1: &str = "018f0000-0000-7000-8000-000000000001";
const A_2: &str = "018f0000-0000-7000-8000-000000000002";
const A_3: &str = "018f0000-0000-7000-8000-000000000003";
const B_1: &str = "018f0000-0000-7000-8000-000000000004";
const MISSING: &str = "018f0000-0000-7000-8000-0000000000ff";

fn test_settings() -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        data_dir: std::env::temp_dir().join("roostbot-test-data-201"),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
    }
}

fn user_id(token: &str) -> String {
    format!("user-{}", &token[..token.len().min(12)])
}

fn state() -> AppState {
    AppState::builder(test_settings(), None)
        .without_mcp_oauth()
        .build()
}

fn state_with_sec_fetcher(fetcher: FakeSecFetcher) -> AppState {
    AppState::builder(test_settings(), None)
        .without_mcp_oauth()
        .with_sec_fetcher(Arc::new(fetcher))
        .build()
}

fn app(state: AppState) -> Router {
    roostbot_api::router(state)
}

async fn call(
    app: &Router,
    token: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::AUTHORIZATION, format!("Bearer {token}"));
    let body = match body {
        Some(body) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&body).unwrap())
        }
        None => Body::empty(),
    };
    app.clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap()
}

async fn get_anonymous(app: &Router, uri: &str) -> Response {
    app.clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn json_body(response: Response) -> (StatusCode, HeaderMap, Value) {
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, value)
}

async fn seed(
    state: &AppState,
    user: &str,
    attempt_id: &str,
    vendor: &str,
    status: &str,
    asset_class: Option<&str>,
    created_at: &str,
) {
    let mut attempt = OrderAttempt::new(
        attempt_id.parse().expect("测试 attempt_id 合法"),
        user_id(user),
        vendor,
        status,
    );
    attempt.asset_class = asset_class.map(str::to_owned);
    created_at.clone_into(&mut attempt.created_at);
    created_at.clone_into(&mut attempt.updated_at);
    state
        .stores
        .order
        .insert(attempt)
        .await
        .expect("写入测试订单");
}

async fn seed_orders(state: &AppState) {
    seed(
        state,
        ALICE,
        A_1,
        "moomoo",
        "filled",
        Some("equity"),
        "2026-01-01T00:00:00.000Z",
    )
    .await;
    seed(
        state,
        ALICE,
        A_2,
        "moomoo",
        "working",
        None,
        "2026-01-02T00:00:00.000Z",
    )
    .await;
    seed(
        state,
        ALICE,
        A_3,
        "robinhood",
        "cancelled",
        None,
        "2026-01-03T00:00:00.000Z",
    )
    .await;
    seed(
        state,
        BOB,
        B_1,
        "moomoo",
        "filled",
        None,
        "2026-01-04T00:00:00.000Z",
    )
    .await;
}

// ---------------------------------------------------------------- 订单

#[tokio::test]
async fn empty_orders_is_a_null_cursor_and_an_empty_list() {
    let (status, _headers, body) =
        json_body(call(&app(state()), ALICE, Method::GET, "/api/v1/orders", None).await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"items": [], "next_cursor": null}));
}

#[tokio::test]
async fn orders_are_keyset_paged_and_never_include_another_user() {
    let state = state();
    seed_orders(&state).await;
    let app = app(state);

    let (status, _headers, first) =
        json_body(call(&app, ALICE, Method::GET, "/api/v1/orders?limit=2", None).await).await;
    assert_eq!(status, StatusCode::OK);
    let items = first["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["attempt_id"], A_3);
    assert_eq!(items[1]["attempt_id"], A_2);
    assert_eq!(first["next_cursor"], A_2);

    let (status, _headers, second) = json_body(
        call(
            &app,
            ALICE,
            Method::GET,
            &format!("/api/v1/orders?limit=2&cursor={A_2}"),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = second["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["attempt_id"], A_1);
    assert!(second["next_cursor"].is_null());

    // bob 只看得到自己的那一行；alice 的三行不在里面。
    let (status, _headers, bob) =
        json_body(call(&app, BOB, Method::GET, "/api/v1/orders", None).await).await;
    assert_eq!(status, StatusCode::OK);
    let items = bob["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["attempt_id"], B_1);
}

#[tokio::test]
async fn orders_filter_by_status_vendor_and_asset_class() {
    let state = state();
    seed_orders(&state).await;
    let app = app(state);

    let (status, _headers, filled) = json_body(
        call(
            &app,
            ALICE,
            Method::GET,
            "/api/v1/orders?status=filled",
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<&str> = filled["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["attempt_id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![A_1]);

    let (status, _headers, robinhood) = json_body(
        call(
            &app,
            ALICE,
            Method::GET,
            "/api/v1/orders?vendor=robinhood",
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(robinhood["items"][0]["attempt_id"], A_3);

    let (status, _headers, equities) = json_body(
        call(
            &app,
            ALICE,
            Method::GET,
            "/api/v1/orders?asset_class=equity",
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(equities["items"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn order_detail_is_owner_only() {
    let state = state();
    seed_orders(&state).await;
    let app = app(state);

    let (status, _headers, own) = json_body(
        call(
            &app,
            ALICE,
            Method::GET,
            &format!("/api/v1/orders/{A_1}"),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(own["attempt_id"], A_1);
    assert_eq!(own["status"], "filled");
    assert_eq!(own["vendor"], "moomoo");
    assert!(own.get("user_id").is_none(), "归属不出网");

    let (status, _headers, _) = json_body(
        call(
            &app,
            ALICE,
            Method::GET,
            &format!("/api/v1/orders/{B_1}"),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _headers, body) = json_body(
        call(
            &app,
            ALICE,
            Method::GET,
            &format!("/api/v1/orders/{MISSING}"),
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"]["code"], "order_not_found");

    let (status, _headers, _) =
        json_body(call(&app, ALICE, Method::GET, "/api/v1/orders/not-a-uuid", None).await).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn an_invalid_cursor_is_a_400() {
    let (status, _headers, body) = json_body(
        call(
            &app(state()),
            ALICE,
            Method::GET,
            "/api/v1/orders?cursor=not-a-uuid",
            None,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "invalid_cursor");
}

// ---------------------------------------------------------------- 券商

#[tokio::test]
async fn brokerages_list_toggle_persist_and_stay_per_user() {
    let state = state();
    let app = app(state);

    let (status, _headers, listed) =
        json_body(call(&app, ALICE, Method::GET, "/api/v1/mcp/brokerages", None).await).await;
    assert_eq!(status, StatusCode::OK);
    let rows = listed["brokerages"].as_array().unwrap();
    assert!(rows.iter().any(|row| row["name"] == "moomoo"));
    assert!(rows.iter().all(|row| row["enabled"] == false));

    for _ in 0..2 {
        let (status, _headers, toggled) = json_body(
            call(
                &app,
                ALICE,
                Method::PATCH,
                "/api/v1/mcp/brokerages/moomoo/enabled",
                Some(json!({"enabled": true})),
            )
            .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(toggled["name"], "moomoo");
        assert_eq!(toggled["enabled"], true);
        assert_eq!(toggled["transport"], "http");
    }

    let (status, _headers, alice) =
        json_body(call(&app, ALICE, Method::GET, "/api/v1/mcp/brokerages", None).await).await;
    assert_eq!(status, StatusCode::OK);
    let row = alice["brokerages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "moomoo")
        .unwrap();
    assert_eq!(row["enabled"], true);

    // 开关是每用户的：bob 的目录里它仍然是关的。
    let (status, _headers, bob) =
        json_body(call(&app, BOB, Method::GET, "/api/v1/mcp/brokerages", None).await).await;
    assert_eq!(status, StatusCode::OK);
    let row = bob["brokerages"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "moomoo")
        .unwrap();
    assert_eq!(row["enabled"], false);
}

#[tokio::test]
async fn brokerage_toggle_rejects_unknown_names_and_bad_bodies() {
    let app = app(state());
    let (status, _headers, body) = json_body(
        call(
            &app,
            ALICE,
            Method::PATCH,
            "/api/v1/mcp/brokerages/not-a-broker/enabled",
            Some(json!({"enabled": true})),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["detail"]["code"], "brokerage_not_found");

    let (status, _headers, body) = json_body(
        call(
            &app,
            ALICE,
            Method::PATCH,
            "/api/v1/mcp/brokerages/moomoo/enabled",
            Some(json!({})),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "invalid_enabled");
}

#[tokio::test]
async fn brokerage_icon_is_public_and_cacheable() {
    let app = app(state());

    let response = get_anonymous(&app, "/api/v1/mcp/brokerages/moomoo/icon").await;
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers[header::CONTENT_TYPE],
        "image/svg+xml",
        "图标必须是 SVG"
    );
    let cache = headers[header::CACHE_CONTROL].to_str().unwrap();
    assert!(cache.contains("max-age="), "图标要可缓存: {cache}");
    assert!(headers.contains_key(header::ETAG), "可缓存响应应带 ETag");
    assert!(String::from_utf8_lossy(&body).contains("<svg"));

    let (status, _headers, _) =
        json_body(get_anonymous(&app, "/api/v1/mcp/brokerages/not-a-broker/icon").await).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------- SEC 代理

#[derive(Debug)]
struct FakeSecFetcher {
    content_type: Option<&'static str>,
    body: &'static [u8],
}

impl FakeSecFetcher {
    fn html() -> Self {
        Self {
            content_type: Some("text/html; charset=UTF-8"),
            body: b"<html><body>10-K</body></html>",
        }
    }

    fn pdf() -> Self {
        Self {
            content_type: Some("application/pdf"),
            body: b"%PDF-1.7\nfiling",
        }
    }

    fn binary() -> Self {
        Self {
            content_type: Some("application/octet-stream"),
            body: b"\x00\x01",
        }
    }
}

#[async_trait]
impl SecFetcher for FakeSecFetcher {
    async fn fetch(&self, _url: &str) -> Result<FetchedDocument, SecFetchError> {
        Ok(FetchedDocument {
            content_type: self.content_type.map(str::to_owned),
            body: self.body.to_vec(),
        })
    }
}

fn sec_uri(url: &str) -> String {
    format!("/api/v1/sec-proxy/document?url={}", urlencode(url))
}

fn urlencode(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                char::from(byte).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

#[tokio::test]
async fn sec_proxy_only_proxies_the_whitelisted_domain() {
    let app = app(state_with_sec_fetcher(FakeSecFetcher::html()));

    let (status, _headers, body) = json_body(
        get_anonymous(
            &app,
            &sec_uri("https://www.sec.gov.evil.example/Archives/x.htm"),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["detail"]["code"], "host_not_allowed");

    let (status, _headers, body) =
        json_body(get_anonymous(&app, &sec_uri("http://www.sec.gov/Archives/x.htm")).await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "invalid_url");

    let (status, _headers, body) =
        json_body(get_anonymous(&app, "/api/v1/sec-proxy/document").await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["detail"]["code"], "invalid_url");
}

#[tokio::test]
async fn sec_proxy_serves_html_with_lockdown_headers() {
    let app = app(state_with_sec_fetcher(FakeSecFetcher::html()));
    let response = get_anonymous(
        &app,
        &sec_uri("https://www.sec.gov/Archives/edgar/data/1/a.htm"),
    )
    .await;
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(headers[header::REFERRER_POLICY], "no-referrer");
    assert_eq!(headers["x-frame-options"], "SAMEORIGIN");
    let csp = headers["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("script-src 'none'"), "CSP 必须禁脚本: {csp}");
    assert!(
        csp.contains("default-src 'none'"),
        "CSP 必须默认拒绝: {csp}"
    );
    assert!(
        headers[header::CACHE_CONTROL]
            .to_str()
            .unwrap()
            .contains("max-age=")
    );
    assert!(String::from_utf8_lossy(&body).contains("10-K"));
}

#[tokio::test]
async fn sec_proxy_serves_pdf_inline_and_rejects_other_types() {
    let pdf_app = app(state_with_sec_fetcher(FakeSecFetcher::pdf()));
    let response = get_anonymous(
        &pdf_app,
        &sec_uri("https://data.sec.gov/Archives/edgar/data/1/a.pdf"),
    )
    .await;
    let status = response.status();
    let headers = response.headers().clone();
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "application/pdf");
    assert!(
        headers[header::CONTENT_DISPOSITION]
            .to_str()
            .unwrap()
            .contains("inline"),
        "PDF 应内联预览"
    );
    assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");

    let app = app(state_with_sec_fetcher(FakeSecFetcher::binary()));
    let (status, _headers, body) = json_body(
        get_anonymous(
            &app,
            &sec_uri("https://www.sec.gov/Archives/edgar/data/1/a.bin"),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert_eq!(body["detail"]["code"], "unsupported_content_type");
}

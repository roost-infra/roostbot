//! 用户中心契约测试：9 条 P0 接口 + 密钥不回显 / 不回 Debug 的安全底线。
//!
//! 全部离网：`AppState::new(..., None)` 落到 `MemoryThreadStore` /
//! `MemoryUserStore`，不需要 `DATABASE_URL`。

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_agent::model::{Model, ModelError};
use roostbot_api::routes::users::PutApiKeyBody;
use roostbot_api::{Admission, AppState, EchoModel, ModelCatalog, ModelFactory, ResolvedModel};
use roostbot_core::{Env, Settings};
use roostbot_store::MemoryThreadStore;
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "test-token";
const ALICE: &str = "alice-token";
const BOB: &str = "bob-token";

fn test_settings() -> Settings {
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
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
    }
}

/// 与 `auth::Principal` 的派生规则一致：`user-<token 前 12 字节>`。
fn user_id(token: &str) -> String {
    format!("user-{}", &token[..token.len().min(12)])
}

/// 假工厂：不碰 provider，直接回声。
#[derive(Debug)]
struct EchoFactory;

impl ModelFactory for EchoFactory {
    fn build(&self, _resolved: &ResolvedModel) -> Result<Arc<dyn Model>, ModelError> {
        Ok(Arc::new(EchoModel))
    }
}

fn state_with_catalog(json: &str) -> AppState {
    let catalog = ModelCatalog::from_json(json).expect("测试清单是合法 JSON");
    AppState::with_model_factory(
        test_settings(),
        None,
        Admission::with_limit(4),
        Arc::new(MemoryThreadStore::new()),
        Arc::new(catalog),
        Arc::new(EchoFactory),
    )
}

fn app() -> axum::Router {
    roostbot_api::router(AppState::new(test_settings(), None))
}

async fn get(app: &axum::Router, path: &str, token: &str) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn put(app: &axum::Router, path: &str, token: &str, payload: &Value) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("PUT")
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn post(app: &axum::Router, path: &str, token: &str, payload: &Value) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn delete(app: &axum::Router, path: &str, token: &str) -> Response {
    app.clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(path)
                .header(header::AUTHORIZATION, format!("Bearer {token}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn body_bytes(response: Response) -> Vec<u8> {
    response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec()
}

async fn body_json(response: Response) -> Value {
    serde_json::from_slice(&body_bytes(response).await).expect("响应体是 JSON")
}

// ---------------------------------------------------------------- 资料

#[tokio::test]
async fn get_me_creates_user_on_first_call() {
    let state = AppState::new(test_settings(), None);
    let users = state.stores.user.clone();
    let app = roostbot_api::router(state);

    let first = get(&app, "/api/v1/users/me", TOKEN).await;
    assert_eq!(first.status(), StatusCode::OK);
    let first = body_json(first).await;
    assert_eq!(first["id"], user_id(TOKEN));
    assert_eq!(first["display_name"], Value::Null);
    assert_eq!(first["plan_tier"], 0);
    assert!(first["created_at"].as_str().is_some());

    assert!(
        users.get(&user_id(TOKEN)).await.expect("读用户").is_some(),
        "首次 GET /me 应落库"
    );

    // 第二次调用幂等：同一 id、不重置 tier。
    let second = get(&app, "/api/v1/users/me", TOKEN).await;
    let second = body_json(second).await;
    assert_eq!(second["id"], first["id"]);
    assert_eq!(second["created_at"], first["created_at"]);
}

#[tokio::test]
async fn put_me_updates_display_name() {
    let app = app();
    let response = put(
        &app,
        "/api/v1/users/me",
        TOKEN,
        &json!({"display_name": "Ada Lovelace"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let updated = body_json(response).await;
    assert_eq!(updated["display_name"], "Ada Lovelace");

    let fetched = body_json(get(&app, "/api/v1/users/me", TOKEN).await).await;
    assert_eq!(fetched["display_name"], "Ada Lovelace");

    // 不存在的用户也能直接 PUT：先建后改，幂等。
    let created = put(
        &app,
        "/api/v1/users/me",
        "brand-new-token",
        &json!({"display_name": "New"}),
    )
    .await;
    assert_eq!(created.status(), StatusCode::OK);
    assert_eq!(body_json(created).await["display_name"], "New");
}

/// #237：Settings 的 GeneralPanel 只发 `{locale}` / `{timezone}`；部分更新
/// 不能把兄弟字段（含 display_name）冲掉，刷新后 GET 必须还是新值。
#[tokio::test]
async fn put_me_updates_locale_and_timezone_independently() {
    let app = app();
    let first = put(
        &app,
        "/api/v1/users/me",
        TOKEN,
        &json!({
            "display_name": "Ada Lovelace",
            "locale": "en-US",
            "timezone": "Asia/Shanghai",
        }),
    )
    .await;
    assert_eq!(first.status(), StatusCode::OK);
    let first = body_json(first).await;
    assert_eq!(first["locale"], "en-US");
    assert_eq!(first["timezone"], "Asia/Shanghai");

    // 只改语言：时区与 display_name 必须保持。
    let second = put(
        &app,
        "/api/v1/users/me",
        TOKEN,
        &json!({ "locale": "zh-CN" }),
    )
    .await;
    assert_eq!(second.status(), StatusCode::OK);
    let second = body_json(second).await;
    assert_eq!(second["locale"], "zh-CN");
    assert_eq!(second["timezone"], "Asia/Shanghai");
    assert_eq!(second["display_name"], "Ada Lovelace");

    // 刷新后仍是落库的值，而不是回到默认。
    let fetched = body_json(get(&app, "/api/v1/users/me", TOKEN).await).await;
    assert_eq!(fetched["locale"], "zh-CN");
    assert_eq!(fetched["timezone"], "Asia/Shanghai");
}

/// #237：非法 email / timezone / locale 都是 400，并且不改动已有资料。
#[tokio::test]
async fn put_me_rejects_invalid_profile_fields_without_writing() {
    let app = app();
    let seeded = put(
        &app,
        "/api/v1/users/me",
        TOKEN,
        &json!({"email": "ada@example.com", "timezone": "UTC", "locale": "en-US"}),
    )
    .await;
    assert_eq!(seeded.status(), StatusCode::OK);

    for payload in [
        json!({"email": "not-an-email"}),
        json!({"timezone": "Mars/Olympus"}),
        json!({"locale": "fr-FR"}),
    ] {
        let response = put(&app, "/api/v1/users/me", TOKEN, &payload).await;
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "payload {payload} 应被拒绝"
        );
        let detail = body_json(response).await;
        assert!(
            detail["detail"]["message"].as_str().is_some(),
            "错误体必须是 {{detail: {{message}}}} 形状: {detail}"
        );
    }

    let fetched = body_json(get(&app, "/api/v1/users/me", TOKEN).await).await;
    assert_eq!(fetched["email"], "ada@example.com");
    assert_eq!(fetched["timezone"], "UTC");
    assert_eq!(fetched["locale"], "en-US");
}

/// #237：onboarding / personalization 是显式存储的布尔值，不再只由
/// `has_api_key` 推导；显式 false 必须能压过旧推导。
#[tokio::test]
async fn onboarding_and_personalization_round_trip() {
    let app = app();
    let response = put(
        &app,
        "/api/v1/users/me",
        TOKEN,
        &json!({
            "onboarding_completed": true,
            "personalization_completed": true,
        }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let updated = body_json(response).await;
    assert_eq!(updated["onboarding_completed"], true);
    assert_eq!(updated["personalization_completed"], true);

    // 显式 false 覆盖旧的 "有 key 就算完成" 推导。
    put(
        &app,
        "/api/v1/users/me/api-keys",
        TOKEN,
        &json!({"provider": "openai", "key": "sk-test-personalization"}),
    )
    .await;
    let response = put(
        &app,
        "/api/v1/users/me",
        TOKEN,
        &json!({"personalization_completed": false}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let updated = body_json(response).await;
    assert_eq!(updated["has_api_key"], true);
    assert_eq!(updated["personalization_completed"], false, "显式值优先");

    let fetched = body_json(get(&app, "/api/v1/users/me", TOKEN).await).await;
    assert_eq!(fetched["onboarding_completed"], true);
    assert_eq!(fetched["personalization_completed"], false);
}

/// #237：auth/sync 是登录时的**补缺**，不能覆盖用户在 Settings 里显式保存的
/// email / timezone / display_name（auth 每次都会带浏览器探测的 timezone）。
#[tokio::test]
async fn auth_sync_fills_missing_but_never_overwrites_explicit_profile() {
    let app = app();
    let explicit = put(
        &app,
        "/api/v1/users/me",
        TOKEN,
        &json!({
            "display_name": "User Chosen",
            "email": "user@example.com",
            "timezone": "America/New_York",
        }),
    )
    .await;
    assert_eq!(explicit.status(), StatusCode::OK);

    let sync = post(
        &app,
        "/api/v1/auth/sync",
        TOKEN,
        &json!({
            "name": "Auth Name",
            "email": "auth@example.com",
            "timezone": "Asia/Tokyo",
            "avatar_url": "https://example.com/auth.png",
        }),
    )
    .await;
    assert_eq!(sync.status(), StatusCode::OK);

    let fetched = body_json(get(&app, "/api/v1/users/me", TOKEN).await).await;
    assert_eq!(fetched["display_name"], "User Chosen", "显式姓名优先");
    assert_eq!(fetched["email"], "user@example.com", "显式邮箱优先");
    assert_eq!(
        fetched["timezone"], "America/New_York",
        "显式时区优先于登录探测值"
    );
    // 没有显式值的字段仍然补上。
    assert_eq!(fetched["avatar_url"], "https://example.com/auth.png");

    // 新用户第一次 sync：auth 的字段落库（email 不再是诚实 null）。
    let fresh = post(
        &app,
        "/api/v1/auth/sync",
        "fresh-auth-token",
        &json!({
            "name": "Fresh",
            "email": "fresh@example.com",
            "timezone": "Europe/Berlin",
        }),
    )
    .await;
    assert_eq!(fresh.status(), StatusCode::OK);
    let fresh = body_json(fresh).await;
    assert_eq!(fresh["display_name"], "Fresh");
    assert_eq!(fresh["email"], "fresh@example.com");
    assert_eq!(fresh["timezone"], "Europe/Berlin");
}

// ---------------------------------------------------------------- 偏好

#[tokio::test]
async fn preferences_roundtrip() {
    let app = app();
    let payload = json!({
        "theme": "dark",
        "model_preference": {"default_model": "echo"},
        "nested": {"n": 1, "ok": true},
    });

    let response = put(&app, "/api/v1/users/me/preferences", ALICE, &payload).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await, payload);

    let fetched = body_json(get(&app, "/api/v1/users/me/preferences", ALICE).await).await;
    assert_eq!(fetched, payload, "PUT 后 GET 必须一致");

    // 另一个用户互不影响；新用户读到空对象而不是 404。
    let bob = get(&app, "/api/v1/users/me/preferences", BOB).await;
    assert_eq!(bob.status(), StatusCode::OK);
    assert_eq!(body_json(bob).await, json!({}));
}

// ---------------------------------------------------------------- API keys

#[tokio::test]
async fn api_keys_list_never_returns_plaintext() {
    let app = app();
    let secret = "sk-live-super-secret-value-123";

    let put_response = put(
        &app,
        "/api/v1/users/me/api-keys",
        TOKEN,
        &json!({"provider": "openai", "key": secret}),
    )
    .await;
    assert_eq!(put_response.status(), StatusCode::OK);
    let put_raw = String::from_utf8(body_bytes(put_response).await).expect("UTF-8");
    assert!(!put_raw.contains(secret), "PUT 响应不得回显明文: {put_raw}");

    let response = get(&app, "/api/v1/users/me/api-keys", TOKEN).await;
    assert_eq!(response.status(), StatusCode::OK);
    let raw = String::from_utf8(body_bytes(response).await).expect("UTF-8");
    assert!(!raw.contains(secret), "GET 响应不得回显明文: {raw}");
    assert!(!raw.contains("sk-live"), "连前缀也不该出现: {raw}");

    let json: Value = serde_json::from_str(&raw).expect("JSON");
    let key = &json["keys"][0];
    assert_eq!(key["provider"], "openai");
    let fingerprint = key["fingerprint"].as_str().expect("指纹");
    assert!(
        fingerprint.starts_with("sha256:") && fingerprint.len() == "sha256:".len() + 16,
        "指纹是 sha256: + SHA-256 前 8 字节 hex（算法前缀便于将来换 KMS）: {fingerprint}"
    );
    assert!(key["created_at"].as_str().is_some());
    assert!(key.get("ciphertext").is_none());
    assert!(key.get("key").is_none());
}

#[tokio::test]
async fn api_key_debug_never_contains_plaintext() {
    let secret = "sk-debug-must-not-leak-987";

    // 请求 DTO：手写 Debug 必须打码。
    let body = PutApiKeyBody {
        provider: "openai".to_owned(),
        key: secret.to_owned(),
    };
    let debug = format!("{body:?}");
    assert!(!debug.contains(secret), "请求体 Debug 泄露明文: {debug}");
    assert!(debug.contains("<redacted>"), "Debug 应显式标注打码");

    // 存储返回的元数据：结构上就不含明文 / 密文。
    let state = AppState::new(test_settings(), None);
    state
        .stores
        .user
        .get_or_create(&user_id(TOKEN))
        .await
        .unwrap();
    let record = state
        .stores
        .user
        .put_api_key(
            &user_id(TOKEN),
            "openai",
            b"v0:c2VhbGVk",
            "0123456789abcdef",
        )
        .await
        .unwrap();
    let debug = format!("{record:?}");
    assert!(!debug.contains(secret), "记录 Debug 泄露明文: {debug}");
}

#[tokio::test]
async fn delete_api_key_removes_it() {
    let app = app();
    let put_response = put(
        &app,
        "/api/v1/users/me/api-keys",
        TOKEN,
        &json!({"provider": "anthropic", "api_key": "sk-ant-secret"}),
    )
    .await;
    assert_eq!(put_response.status(), StatusCode::OK);

    let response = delete(&app, "/api/v1/users/me/api-keys/anthropic", TOKEN).await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let keys = body_json(get(&app, "/api/v1/users/me/api-keys", TOKEN).await).await;
    assert_eq!(keys["keys"], json!([]), "删除后列表为空");

    // 再删一次是 404（资源不存在），而不是静默 204。
    let again = delete(&app, "/api/v1/users/me/api-keys/anthropic", TOKEN).await;
    assert_eq!(again.status(), StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------- 交易权限

#[tokio::test]
async fn trading_permission_defaults_to_none() {
    let app = app();
    let response = get(&app, "/api/v1/users/me/trading-permission", TOKEN).await;
    assert_eq!(response.status(), StatusCode::OK);
    let default = body_json(response).await;
    assert_eq!(default["level"], "none");
    assert_eq!(default["updated_at"], Value::Null);

    let response = put(
        &app,
        "/api/v1/users/me/trading-permission",
        TOKEN,
        &json!({"level": "trade"}),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let written = body_json(response).await;
    assert_eq!(written["level"], "trade");
    assert!(written["updated_at"].as_str().is_some());

    let fetched = body_json(get(&app, "/api/v1/users/me/trading-permission", TOKEN).await).await;
    assert_eq!(fetched["level"], "trade");

    let invalid = put(
        &app,
        "/api/v1/users/me/trading-permission",
        TOKEN,
        &json!({"level": "yolo"}),
    )
    .await;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
    let detail = body_json(invalid).await;
    assert!(
        detail["detail"]["message"].as_str().is_some(),
        "错误体必须是 {{detail: {{message}}}} 形状: {detail}"
    );
}

// ---------------------------------------------------------------- 套餐接线

fn catalog_json() -> &'static str {
    r#"
    {
      "default": "echo",
      "models": [
        {"key":"echo","display_name":"Echo","provider":"local",
         "model_id":"echo","tier":0,"visible":true,
         "context_window":128000,"reasoning_efforts":[]},
        {"key":"premium","display_name":"Premium","provider":"local",
         "model_id":"premium","tier":3,"visible":true,
         "context_window":200000,"reasoning_efforts":["high"]}
      ],
      "providers": {
        "local": {"base_url":"http://localhost:0","api_key_env":"ROOSTBOT_LOCAL_API_KEY"}
      }
    }
    "#
}

#[tokio::test]
async fn plan_tier_defaults_to_zero_and_gates_models() {
    let state = state_with_catalog(catalog_json());
    let users = state.stores.user.clone();
    let app = roostbot_api::router(state);
    let id = user_id(TOKEN);

    // 没有用户行时也按免费套餐算（读接口不该因为缺行把模型全锁上）。
    let response = get(&app, "/api/v1/models", TOKEN).await;
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["plan_tier"], 0, "没有用户行时按免费套餐");
    let premium = json["catalog"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["key"] == "premium")
        .expect("premium 返回但 locked");
    assert_eq!(premium["locked"], true, "tier 3 模型对 tier 0 用户必须锁");

    // 显式注入一个 tier 0 用户：默认值就是 0，仍然锁。
    let created = users.get_or_create(&id).await.unwrap();
    assert_eq!(created.plan_tier, 0);
    let json = body_json(get(&app, "/api/v1/models", TOKEN).await).await;
    assert_eq!(json["plan_tier"], 0);
    let premium = json["catalog"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["key"] == "premium")
        .expect("premium");
    assert_eq!(premium["locked"], true);

    // 把用户 tier 改成 3：同一条 GET 立刻解锁，证明 plan_tier 真的查库。
    users.set_plan_tier(&id, 3).await.unwrap();

    let json = body_json(get(&app, "/api/v1/models", TOKEN).await).await;
    assert_eq!(json["plan_tier"], 3);
    let premium = json["catalog"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["key"] == "premium")
        .expect("premium");
    assert_eq!(premium["locked"], false, "tier 3 用户应解锁 tier 3 模型");
}

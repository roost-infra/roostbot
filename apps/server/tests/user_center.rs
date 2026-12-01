//! 批次 2b「用户中心（进阶）」契约测试：17 条接口 + 头像读取路径。
//!
//! 全部离网：`AppState::builder` 注入 `MemoryUserCenterStore` 与临时 `data_dir`，
//! 头像真的落盘（要断言"响应里不含宿主路径"就必须有真路径），其余走内存。
//!
//! 断言的是**前端依赖的形状**：状态码 + 响应体 + 关键响应头。改坏了必须显式改测试。

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::Response;
use base64::Engine as _;
use http_body_util::BodyExt;
use roostbot_agent::model::{Model, ModelError};
use roostbot_api::{AppState, EchoModel, ModelCatalog, ModelFactory, ResolvedModel};
use roostbot_core::{Env, Settings};
use roostbot_store::{MemoryUserCenterStore, NewThreadEvent, ThreadEventKind, UserCenterStore};
use serde_json::{Value, json};
use tower::ServiceExt;

const ALICE: &str = "alice-token";
const BOB: &str = "bob-token";

/// 与 `auth::Principal` 的派生规则一致：`user-<token 前 12 字节>`。
fn user_id(token: &str) -> String {
    format!("user-{}", &token[..token.len().min(12)])
}

/// 两个固定的线程 id（记忆存储不校验 UUID，但真库会；用合法值保持一致）。
const THREAD_A: &str = "018f0000-0000-7000-8000-0000000000aa";
const THREAD_B: &str = "018f0000-0000-7000-8000-0000000000bb";

/// 假工厂：不碰 provider，直接回声。
#[derive(Debug)]
struct EchoFactory;

impl ModelFactory for EchoFactory {
    fn build(&self, _resolved: &ResolvedModel) -> Result<Arc<dyn Model>, ModelError> {
        Ok(Arc::new(EchoModel))
    }
}

struct Harness {
    app: axum::Router,
    data_dir: tempfile::TempDir,
    /// 直接写事件 / 读头像路径的句柄：变更流的分页与隔离要在可控数据上断言。
    center: Arc<MemoryUserCenterStore>,
}

impl Harness {
    fn new() -> Self {
        let data_dir = tempfile::tempdir().expect("建临时 data_dir");
        let settings = Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: data_dir.path().to_path_buf(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
        };
        let center = Arc::new(MemoryUserCenterStore::new());
        let state = AppState::builder(settings, None)
            .with_catalog(Arc::new(ModelCatalog::dev_echo()))
            .with_model_factory(Arc::new(EchoFactory))
            .with_user_center_store(center.clone())
            .build();
        Self {
            app: roostbot_api::router(state),
            data_dir,
            center,
        }
    }

    fn path(&self, relative: &str) -> PathBuf {
        self.data_dir.path().join(relative)
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        token: Option<&str>,
        payload: Option<&Value>,
    ) -> Response {
        let mut builder = Request::builder().method(method).uri(uri);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = match payload {
            Some(payload) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(payload.to_string())
            }
            None => Body::empty(),
        };
        self.app
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap()
    }

    async fn get(&self, uri: &str, token: &str) -> Response {
        self.send("GET", uri, Some(token), None).await
    }

    async fn get_anon(&self, uri: &str) -> Response {
        self.send("GET", uri, None, None).await
    }

    async fn post(&self, uri: &str, token: &str, payload: &Value) -> Response {
        self.send("POST", uri, Some(token), Some(payload)).await
    }

    async fn put(&self, uri: &str, token: &str, payload: &Value) -> Response {
        self.send("PUT", uri, Some(token), Some(payload)).await
    }

    async fn delete(&self, uri: &str, token: &str) -> Response {
        self.send("DELETE", uri, Some(token), None).await
    }

    async fn get_json(&self, uri: &str, token: &str) -> Value {
        body_json(self.get(uri, token).await).await
    }

    /// 轮询变更流直到至少 `min` 条事件（回合在后台 task 里跑，不能假定瞬时完成）。
    async fn wait_events(&self, token: &str, min: usize) -> Value {
        for _ in 0..300 {
            let json = self.get_json("/api/v1/users/me/thread-events", token).await;
            let count = json["events"].as_array().map_or(0, Vec::len);
            if count >= min {
                return json;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("等变更流超时（期望至少 {min} 条）");
    }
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

fn location(headers: &HeaderMap) -> &str {
    headers
        .get(header::CONTENT_LOCATION)
        .expect("新建类接口必须回 Content-Location")
        .to_str()
        .unwrap()
}

// ---------------------------------------------------------------- 头像

/// 造一张"看起来像 png"的图：合法文件头 + 填充到指定字节数。
fn png_bytes(size: usize) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
    bytes.resize(size.max(bytes.len()), 0);
    bytes
}

fn jpeg_bytes(size: usize) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xD8, 0xFF, 0xE0];
    bytes.resize(size.max(bytes.len()), 0);
    bytes
}

fn avatar_body(bytes: &[u8], content_type: &str) -> Value {
    json!({
        "content_base64": base64::engine::general_purpose::STANDARD.encode(bytes),
        "content_type": content_type,
    })
}

#[tokio::test]
async fn avatar_png_upload_returns_url_without_host_path() {
    let harness = Harness::new();
    let id = user_id(ALICE);
    let response = harness
        .post(
            "/api/v1/users/me/avatar",
            ALICE,
            &avatar_body(&png_bytes(1024), "image/png"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let raw = body_bytes(response).await;
    let host_path = harness.data_dir.path().to_string_lossy().into_owned();
    assert!(
        !String::from_utf8_lossy(&raw).contains(&host_path),
        "响应体不得包含宿主目录: {}",
        String::from_utf8_lossy(&raw)
    );
    let json: Value = serde_json::from_slice(&raw).expect("JSON");
    let expected = format!("/api/v1/users/{id}/avatar");
    assert_eq!(json["avatar_url"], expected);
    assert_eq!(json["content_type"], "image/png");
    assert_eq!(json["size_bytes"], 1024);

    // 字节真的落在 `<data_dir>/avatars/<user_id>.png`。
    let stored = harness.path(&format!("avatars/{id}.png"));
    assert!(stored.is_file(), "头像没有落盘: {}", stored.display());
    assert_eq!(std::fs::read(&stored).expect("读头像"), png_bytes(1024));

    // 资料里的 avatar_url 指向同一条稳定路径。
    let me = harness.get_json("/api/v1/users/me", ALICE).await;
    assert_eq!(me["avatar_url"], expected);

    // 浏览器 `<img>` 不带 Authorization：这条读取路径必须匿名可用。
    let image = harness.get_anon(&expected).await;
    assert_eq!(image.status(), StatusCode::OK);
    assert_eq!(image.headers()[header::CONTENT_TYPE], "image/png");
    assert_eq!(body_bytes(image).await, png_bytes(1024));
}

#[tokio::test]
async fn avatar_jpeg_is_accepted() {
    let harness = Harness::new();
    let id = user_id(ALICE);
    let response = harness
        .post(
            "/api/v1/users/me/avatar",
            ALICE,
            &avatar_body(&jpeg_bytes(2048), "image/jpeg"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["avatar_url"], format!("/api/v1/users/{id}/avatar"));
    assert!(harness.path(&format!("avatars/{id}.jpg")).is_file());
    let image = harness
        .get_anon(&format!("/api/v1/users/{id}/avatar"))
        .await;
    assert_eq!(image.headers()[header::CONTENT_TYPE], "image/jpeg");
}

#[tokio::test]
async fn avatar_larger_than_256_kib_is_413() {
    let harness = Harness::new();
    // 257 KiB > 256 KiB。
    let too_big = png_bytes(257 * 1024);
    let response = harness
        .post(
            "/api/v1/users/me/avatar",
            ALICE,
            &avatar_body(&too_big, "image/png"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let json = body_json(response).await;
    assert_eq!(json["detail"]["code"], "avatar_too_large");
    assert_eq!(json["detail"]["max_bytes"], 256 * 1024);
    assert!(
        !harness
            .path(&format!("avatars/{}.png", user_id(ALICE)))
            .exists(),
        "超限的请求不能留下文件"
    );
}

#[tokio::test]
async fn avatar_with_unsupported_content_type_is_415() {
    let harness = Harness::new();
    let response = harness
        .post(
            "/api/v1/users/me/avatar",
            ALICE,
            &avatar_body(b"just text, not an image", "text/plain"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let json = body_json(response).await;
    assert_eq!(json["detail"]["code"], "unsupported_media_type");
}

#[tokio::test]
async fn avatar_whose_bytes_are_not_png_is_415() {
    let harness = Harness::new();
    // 声明 png，内容却是文本：只信 content_type 会把垃圾当图片存下来。
    let response = harness
        .post(
            "/api/v1/users/me/avatar",
            ALICE,
            &avatar_body(b"definitely not a png", "image/png"),
        )
        .await;
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
}

// ---------------------------------------------------------------- 用户自举

#[tokio::test]
async fn post_users_is_ensure_and_ignores_sensitive_fields() {
    let harness = Harness::new();
    let first = harness
        .post(
            "/api/v1/users",
            ALICE,
            &json!({
                "display_name": "Alice",
                // 这两个字段不在 DTO 里：必须被忽略，而不是"顺便改掉"。
                "plan_tier": 9,
                "created_at": "2000-01-01T00:00:00Z",
            }),
        )
        .await;
    assert_eq!(first.status(), StatusCode::CREATED);
    assert_eq!(location(first.headers()), "/api/v1/users/me");
    let first = body_json(first).await;
    assert_eq!(first["id"], user_id(ALICE));
    assert_eq!(first["display_name"], "Alice");
    assert_eq!(first["plan_tier"], 0, "plan_tier 只能由内部接口改");
    assert_ne!(first["created_at"], "2000-01-01T00:00:00Z");

    // 第二次：ensure 语义 → 200，且 created_at / plan_tier 不变。
    let second = harness
        .post(
            "/api/v1/users",
            ALICE,
            &json!({"display_name": "Alice L.", "plan_tier": 0}),
        )
        .await;
    assert_eq!(second.status(), StatusCode::OK);
    let second = body_json(second).await;
    assert_eq!(second["display_name"], "Alice L.");
    assert_eq!(second["created_at"], first["created_at"]);
    assert_eq!(second["plan_tier"], 0);
}

#[tokio::test]
async fn auth_sync_is_idempotent_and_protects_plan_tier() {
    let harness = Harness::new();
    let body = json!({
        // 请求体里的 sub 不是权威：以 Bearer token 派生的 principal 为准。
        "sub": "somebody-else",
        "display_name": "Synced",
        "plan_tier": 7,
        "created_at": "2000-01-01T00:00:00Z",
    });
    let first = harness.post("/api/v1/auth/sync", ALICE, &body).await;
    assert_eq!(first.status(), StatusCode::OK);
    let first = body_json(first).await;
    assert_eq!(first["id"], user_id(ALICE));
    assert_eq!(first["plan_tier"], 0);
    assert_ne!(first["created_at"], "2000-01-01T00:00:00Z");

    let second = harness.post("/api/v1/auth/sync", ALICE, &body).await;
    assert_eq!(second.status(), StatusCode::OK);
    let second = body_json(second).await;
    assert_eq!(second["id"], first["id"], "两次 sync 只有一行");
    assert_eq!(second["created_at"], first["created_at"]);
    assert_eq!(second["plan_tier"], 0, "请求体改不动 plan_tier");

    // 资料只有一份：GET /me 与 sync 的返回一致。
    let me = harness.get_json("/api/v1/users/me", ALICE).await;
    assert_eq!(me["created_at"], first["created_at"]);
    assert_eq!(me["display_name"], "Synced");

    // 别的用户 sync 是另一行。
    let bob = harness.post("/api/v1/auth/sync", BOB, &json!({})).await;
    assert_eq!(body_json(bob).await["id"], user_id(BOB));
}

// ---------------------------------------------------------------- 偏好重置

#[tokio::test]
async fn delete_preferences_resets_to_default() {
    let harness = Harness::new();
    let payload = json!({"theme": "dark", "model_preference": {"default_model": "echo"}});
    assert_eq!(
        harness
            .put("/api/v1/users/me/preferences", ALICE, &payload)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        harness
            .get_json("/api/v1/users/me/preferences", ALICE)
            .await,
        payload
    );

    let reset = harness.delete("/api/v1/users/me/preferences", ALICE).await;
    assert_eq!(reset.status(), StatusCode::NO_CONTENT);

    // 重置 = 回到默认值 {}（与"新用户读到空对象"同一形状），不是 404。
    let after = harness.get("/api/v1/users/me/preferences", ALICE).await;
    assert_eq!(after.status(), StatusCode::OK);
    assert_eq!(body_json(after).await, json!({}));
}

// ---------------------------------------------------------------- 持仓

#[tokio::test]
async fn portfolio_crud_and_valuation_is_null_without_quotes() {
    let harness = Harness::new();
    let created = harness
        .post(
            "/api/v1/users/me/portfolio",
            ALICE,
            &json!({"symbol": " aapl ", "shares": 10.0, "cost_basis": 150.0}),
        )
        .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created_holding = body_json(created).await;
    let holding_id = created_holding["id"].as_str().expect("id").to_owned();
    assert_eq!(created_holding["symbol"], "AAPL", "symbol 规范化为大写");
    assert_eq!(created_holding["shares"], 10.0);
    assert_eq!(created_holding["cost_basis"], 150.0);
    assert_eq!(created_holding["currency"], "USD");
    // **核心语义**：没有行情就没有估值，null 而不是 0，更不是 cost_basis。
    assert_eq!(created_holding["market_value"], Value::Null);
    assert_eq!(created_holding["unrealized_pnl"], Value::Null);
    assert_eq!(created_holding["price_as_of"], Value::Null);

    let list = harness.get_json("/api/v1/users/me/portfolio", ALICE).await;
    let holdings = list["holdings"].as_array().expect("holdings 数组");
    assert_eq!(holdings.len(), 1);
    assert_eq!(holdings[0]["id"], holding_id.as_str());
    assert_eq!(
        holdings[0]["market_value"],
        Value::Null,
        "无行情时 market_value 必须是 null"
    );

    // 部分更新：只改 shares，cost_basis 不动，估值仍是 null。
    let updated = harness
        .put(
            &format!("/api/v1/users/me/portfolio/{holding_id}"),
            ALICE,
            &json!({"shares": 12.5}),
        )
        .await;
    assert_eq!(updated.status(), StatusCode::OK);
    let updated = body_json(updated).await;
    assert_eq!(updated["shares"], 12.5);
    assert_eq!(updated["cost_basis"], 150.0);
    assert_eq!(updated["market_value"], Value::Null);

    let deleted = harness
        .delete(&format!("/api/v1/users/me/portfolio/{holding_id}"), ALICE)
        .await;
    assert_eq!(deleted.status(), StatusCode::NO_CONTENT);
    let list = harness.get_json("/api/v1/users/me/portfolio", ALICE).await;
    assert_eq!(list["holdings"], json!([]));
}

#[tokio::test]
async fn portfolio_duplicate_symbol_is_409() {
    let harness = Harness::new();
    let first = harness
        .post(
            "/api/v1/users/me/portfolio",
            ALICE,
            &json!({"symbol": "MSFT", "shares": 1.0, "cost_basis": 300.0}),
        )
        .await;
    assert_eq!(first.status(), StatusCode::CREATED);

    // 大小写不同但规范化后同一个 symbol：同样 409。
    let duplicate = harness
        .post(
            "/api/v1/users/me/portfolio",
            ALICE,
            &json!({"symbol": "msft", "shares": 2.0, "cost_basis": 310.0}),
        )
        .await;
    assert_eq!(duplicate.status(), StatusCode::CONFLICT);
    let json = body_json(duplicate).await;
    assert_eq!(json["detail"]["code"], "holding_exists");
    assert_eq!(json["detail"]["symbol"], "MSFT");
}

#[tokio::test]
async fn portfolio_is_scoped_per_user() {
    let harness = Harness::new();
    let created = harness
        .post(
            "/api/v1/users/me/portfolio",
            ALICE,
            &json!({"symbol": "NVDA", "shares": 3.0, "cost_basis": 100.0}),
        )
        .await;
    let holding_id = body_json(created).await["id"]
        .as_str()
        .expect("id")
        .to_owned();

    // 同一个 symbol 在别人的仓里是独立的一行。
    assert_eq!(
        harness
            .post(
                "/api/v1/users/me/portfolio",
                BOB,
                &json!({"symbol": "NVDA", "shares": 1.0, "cost_basis": 90.0}),
            )
            .await
            .status(),
        StatusCode::CREATED
    );

    let bob_list = harness.get_json("/api/v1/users/me/portfolio", BOB).await;
    assert_eq!(bob_list["holdings"].as_array().expect("数组").len(), 1);
    assert_ne!(bob_list["holdings"][0]["id"], holding_id.as_str());

    // 改 / 删别人的持仓：404（不区分"不存在"与"不是你的"）。
    assert_eq!(
        harness
            .put(
                &format!("/api/v1/users/me/portfolio/{holding_id}"),
                BOB,
                &json!({"shares": 99.0}),
            )
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        harness
            .delete(&format!("/api/v1/users/me/portfolio/{holding_id}"), BOB)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}

// ---------------------------------------------------------------- 自选股

#[tokio::test]
async fn watchlist_crud_roundtrip() {
    let harness = Harness::new();
    let created = harness
        .post(
            "/api/v1/users/me/watchlists",
            ALICE,
            &json!({"name": "  关注  "}),
        )
        .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let watchlist = body_json(created).await;
    let watchlist_id = watchlist["id"].as_str().expect("id").to_owned();
    assert_eq!(watchlist["name"], "关注", "name 去首尾空白");
    assert_eq!(watchlist["position"], 0);

    let list = harness.get_json("/api/v1/users/me/watchlists", ALICE).await;
    assert_eq!(list["watchlists"].as_array().expect("数组").len(), 1);

    let updated = harness
        .put(
            &format!("/api/v1/users/me/watchlists/{watchlist_id}"),
            ALICE,
            &json!({"name": "长期跟踪", "position": 5}),
        )
        .await;
    assert_eq!(updated.status(), StatusCode::OK);
    let updated = body_json(updated).await;
    assert_eq!(updated["name"], "长期跟踪");
    assert_eq!(updated["position"], 5);

    assert_eq!(
        harness
            .delete(
                &format!("/api/v1/users/me/watchlists/{watchlist_id}"),
                ALICE
            )
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        harness.get_json("/api/v1/users/me/watchlists", ALICE).await["watchlists"],
        json!([])
    );
}

#[tokio::test]
async fn watchlist_item_add_is_idempotent() {
    let harness = Harness::new();
    let watchlist_id = new_watchlist(&harness, ALICE).await;

    let first = harness
        .post(
            &format!("/api/v1/users/me/watchlists/{watchlist_id}/items"),
            ALICE,
            &json!({"symbol": "aapl", "note": "长期"}),
        )
        .await;
    assert_eq!(first.status(), StatusCode::CREATED);
    let first = body_json(first).await;
    let item_id = first["id"].as_str().expect("id").to_owned();
    assert_eq!(first["symbol"], "AAPL");

    // 重复添加（大小写不同、note 不同）→ **200 幂等**，不是 409。
    let second = harness
        .post(
            &format!("/api/v1/users/me/watchlists/{watchlist_id}/items"),
            ALICE,
            &json!({"symbol": "AAPL", "note": "会被忽略", "position": 99}),
        )
        .await;
    assert_eq!(second.status(), StatusCode::OK);
    let second = body_json(second).await;
    assert_eq!(second["id"], item_id.as_str(), "返回已存在的那一条");
    assert_eq!(second["note"], "长期", "幂等不能覆盖已有 note");
    assert_eq!(second["position"], first["position"]);

    let items = harness
        .get_json(
            &format!("/api/v1/users/me/watchlists/{watchlist_id}/items"),
            ALICE,
        )
        .await;
    assert_eq!(items["items"].as_array().expect("数组").len(), 1);
}

#[tokio::test]
async fn watchlist_items_can_be_reordered_and_edited() {
    let harness = Harness::new();
    let watchlist_id = new_watchlist(&harness, ALICE).await;
    let mut ids = Vec::new();
    for symbol in ["AAA", "BBB", "CCC"] {
        let response = harness
            .post(
                &format!("/api/v1/users/me/watchlists/{watchlist_id}/items"),
                ALICE,
                &json!({"symbol": symbol, "note": "初版"}),
            )
            .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        ids.push(body_json(response).await["id"].as_str().unwrap().to_owned());
    }

    // 把最后一条挪到最前。
    let updated = harness
        .put(
            &format!(
                "/api/v1/users/me/watchlists/{watchlist_id}/items/{}",
                ids[2]
            ),
            ALICE,
            &json!({"position": -1, "note": "置顶"}),
        )
        .await;
    assert_eq!(updated.status(), StatusCode::OK);
    let updated = body_json(updated).await;
    assert_eq!(updated["position"], -1);
    assert_eq!(updated["note"], "置顶");

    let items = harness
        .get_json(
            &format!("/api/v1/users/me/watchlists/{watchlist_id}/items"),
            ALICE,
        )
        .await;
    let items = items["items"].as_array().expect("数组");
    assert_eq!(items[0]["id"], ids[2].as_str(), "position 升序");
    assert_eq!(
        items
            .iter()
            .map(|item| item["symbol"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["CCC", "AAA", "BBB"]
    );

    // 显式 `note: null` 清空。
    let cleared = harness
        .put(
            &format!(
                "/api/v1/users/me/watchlists/{watchlist_id}/items/{}",
                ids[0]
            ),
            ALICE,
            &json!({"note": null}),
        )
        .await;
    assert_eq!(cleared.status(), StatusCode::OK);
    assert_eq!(body_json(cleared).await["note"], Value::Null);

    assert_eq!(
        harness
            .delete(
                &format!(
                    "/api/v1/users/me/watchlists/{watchlist_id}/items/{}",
                    ids[0]
                ),
                ALICE,
            )
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    let items = harness
        .get_json(
            &format!("/api/v1/users/me/watchlists/{watchlist_id}/items"),
            ALICE,
        )
        .await;
    assert_eq!(items["items"].as_array().expect("数组").len(), 2);
}

#[tokio::test]
async fn watchlist_cross_user_is_404() {
    let harness = Harness::new();
    let watchlist_id = new_watchlist(&harness, ALICE).await;
    let added_item = harness
        .post(
            &format!("/api/v1/users/me/watchlists/{watchlist_id}/items"),
            ALICE,
            &json!({"symbol": "TSLA"}),
        )
        .await;
    let item_id = body_json(added_item).await["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // 别人读写同一个 watchlist：一律 404，且 detail 里带机器可读码。
    let items = harness
        .get(
            &format!("/api/v1/users/me/watchlists/{watchlist_id}/items"),
            BOB,
        )
        .await;
    assert_eq!(items.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(items).await["detail"]["code"],
        "watchlist_not_found"
    );

    for (method, uri, payload) in [
        (
            "PUT",
            format!("/api/v1/users/me/watchlists/{watchlist_id}"),
            Some(json!({"name": "hijack"})),
        ),
        (
            "POST",
            format!("/api/v1/users/me/watchlists/{watchlist_id}/items"),
            Some(json!({"symbol": "AMZN"})),
        ),
        (
            "PUT",
            format!("/api/v1/users/me/watchlists/{watchlist_id}/items/{item_id}"),
            Some(json!({"note": "hijack"})),
        ),
    ] {
        let response = harness
            .send(method, &uri, Some(BOB), payload.as_ref())
            .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{method} {uri}");
    }
    assert_eq!(
        harness
            .delete(&format!("/api/v1/users/me/watchlists/{watchlist_id}"), BOB)
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        harness
            .delete(
                &format!("/api/v1/users/me/watchlists/{watchlist_id}/items/{item_id}"),
                BOB,
            )
            .await
            .status(),
        StatusCode::NOT_FOUND
    );

    // 原主人还看得到，说明越权的删除没有生效。
    let still_there = harness.get_json("/api/v1/users/me/watchlists", ALICE).await;
    assert_eq!(still_there["watchlists"].as_array().expect("数组").len(), 1);
}

async fn new_watchlist(harness: &Harness, token: &str) -> String {
    let response = harness
        .post(
            "/api/v1/users/me/watchlists",
            token,
            &json!({"name": "关注"}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    body_json(response).await["id"]
        .as_str()
        .expect("watchlist id")
        .to_owned()
}

// ---------------------------------------------------------------- 变更流

#[tokio::test]
async fn thread_events_page_and_only_return_own() {
    let harness = Harness::new();
    // 直接写事件：分页与隔离要在可控数据上断言（写入点另有测试）。
    for (user, thread) in [
        (user_id(ALICE), THREAD_A),
        (user_id(ALICE), THREAD_A),
        (user_id(ALICE), THREAD_B),
        (user_id(BOB), THREAD_B),
    ] {
        harness
            .center
            .record_thread_event(NewThreadEvent {
                user_id: &user,
                thread_id: thread,
                kind: ThreadEventKind::ThreadCreated,
                payload: json!({ "thread_id": thread }),
            })
            .await
            .expect("写变更流");
    }

    let page = harness
        .get_json("/api/v1/users/me/thread-events", ALICE)
        .await;
    let events = page["events"].as_array().expect("events 数组");
    assert_eq!(events.len(), 3, "只返回自己的事件");
    assert_eq!(page["next_after"], events[2]["id"]);
    assert_eq!(events[0]["kind"], "thread_created");
    assert_eq!(events[0]["thread_id"], THREAD_A);
    assert!(events[0]["created_at"].as_str().is_some());

    // `?after=` 翻页：拿到第一页最后一条之后的两条。
    let first_id = events[1]["id"].as_i64().expect("id");
    let rest = harness
        .get_json(
            &format!("/api/v1/users/me/thread-events?after={first_id}&limit=2"),
            ALICE,
        )
        .await;
    let rest_events = rest["events"].as_array().expect("events 数组");
    assert_eq!(rest_events.len(), 1, "after 是开区间");
    assert_eq!(rest_events[0]["thread_id"], THREAD_B);

    // 页大小上限：limit 被 clamp 到 200，负数 / 0 被 clamp 到 1。
    let capped = harness
        .get_json("/api/v1/users/me/thread-events?limit=0", ALICE)
        .await;
    assert_eq!(capped["events"].as_array().expect("数组").len(), 1);

    // 别的用户只看到自己的那一条。
    let bob = harness
        .get_json("/api/v1/users/me/thread-events", BOB)
        .await;
    let bob_events = bob["events"].as_array().expect("数组");
    assert_eq!(bob_events.len(), 1);
    assert_eq!(bob_events[0]["thread_id"], THREAD_B);
    assert_ne!(bob_events[0]["id"], events[0]["id"]);
}

#[tokio::test]
async fn thread_events_capture_thread_created_and_turn_finished() {
    let harness = Harness::new();
    let response = harness
        .post(
            &format!("/api/v1/threads/{THREAD_A}/messages"),
            ALICE,
            &json!({"message": "hi"}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);

    let feed = harness.wait_events(ALICE, 2).await;
    let events = feed["events"].as_array().expect("events 数组");
    let kinds: Vec<&str> = events
        .iter()
        .map(|event| event["kind"].as_str().expect("kind"))
        .collect();
    assert!(
        kinds.contains(&"thread_created"),
        "线程创建要进变更流: {kinds:?}"
    );
    assert!(
        kinds.contains(&"turn_finished"),
        "回合结束要进变更流: {kinds:?}"
    );
    assert!(events.iter().all(|event| event["thread_id"] == THREAD_A));

    // 第二个回合复用同一个线程：不能再冒出一条"新线程"。
    let response = harness
        .post(
            &format!("/api/v1/threads/{THREAD_A}/messages"),
            ALICE,
            &json!({"message": "again"}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    harness.wait_events(ALICE, 3).await;
    let feed = harness
        .get_json("/api/v1/users/me/thread-events", ALICE)
        .await;
    let created = feed["events"]
        .as_array()
        .expect("数组")
        .iter()
        .filter(|event| event["kind"] == "thread_created")
        .count();
    assert_eq!(created, 1, "同一线程只产生一条 thread_created");

    // 隔离：另一个用户看不到这个线程的任何事件。
    let bob = harness
        .get_json("/api/v1/users/me/thread-events", BOB)
        .await;
    assert_eq!(bob["events"], json!([]));
}

// ---------------------------------------------------------------- 推送设备（#325）

#[tokio::test]
async fn push_devices_register_list_and_delete_without_echoing_the_token() {
    let harness = Harness::new();
    let token = "fcm-token-abc-123";

    let response = harness
        .post(
            "/api/v1/users/me/push-devices",
            ALICE,
            &json!({
                "token": token,
                "platform": "ios",
                "device_name": "Alice 的 iPhone",
                "app_version": "1.2.3",
            }),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let location = location(response.headers()).to_owned();
    let created = body_json(response).await;
    let device_id = created["id"].as_str().expect("id").to_owned();
    assert_eq!(
        location,
        format!("/api/v1/users/me/push-devices/{device_id}")
    );
    assert_eq!(created["platform"], "ios");
    assert_eq!(created["device_name"], "Alice 的 iPhone");
    let fingerprint = created["fingerprint"].as_str().expect("fingerprint");
    assert!(!fingerprint.is_empty());
    // 明文 token 与密文都不在响应体里。
    let serialized = created.to_string();
    assert!(!serialized.contains(token), "响应不能回显明文 token");
    assert!(!serialized.contains("token_sealed"));

    // 同一用户同一 token 幂等：只有一行，状态 200，id 不变。
    let response = harness
        .post(
            "/api/v1/users/me/push-devices",
            ALICE,
            &json!({"token": token, "platform": "ios", "device_name": "renamed"}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let repeated = body_json(response).await;
    assert_eq!(repeated["id"], device_id);
    assert_eq!(repeated["device_name"], "renamed", "重复注册更新元数据");

    let listed = harness
        .get_json("/api/v1/users/me/push-devices", ALICE)
        .await;
    let devices = listed["devices"].as_array().expect("devices 数组");
    assert_eq!(devices.len(), 1, "同 token 不产生第二行");
    assert_eq!(devices[0]["id"], device_id);
    assert_eq!(devices[0]["fingerprint"], fingerprint);
    assert!(!listed.to_string().contains(token));

    let response = harness
        .delete(&format!("/api/v1/users/me/push-devices/{device_id}"), ALICE)
        .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);
    let listed = harness
        .get_json("/api/v1/users/me/push-devices", ALICE)
        .await;
    assert_eq!(listed["devices"], json!([]));
}

#[tokio::test]
async fn push_devices_are_isolated_by_user() {
    let harness = Harness::new();
    let response = harness
        .post(
            "/api/v1/users/me/push-devices",
            ALICE,
            &json!({"token": "alice-device-token", "platform": "android"}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let device_id = body_json(response).await["id"]
        .as_str()
        .expect("id")
        .to_owned();

    // Bob 看不到 Alice 的设备。
    let bob = harness.get_json("/api/v1/users/me/push-devices", BOB).await;
    assert_eq!(bob["devices"], json!([]));

    // Bob 也不能注销 Alice 的设备（越权与不存在同形 404）。
    let response = harness
        .delete(&format!("/api/v1/users/me/push-devices/{device_id}"), BOB)
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = body_json(response).await;
    assert_eq!(body["detail"]["code"], "push_device_not_found");

    // Alice 的行仍在。
    let alice = harness
        .get_json("/api/v1/users/me/push-devices", ALICE)
        .await;
    assert_eq!(alice["devices"].as_array().expect("数组").len(), 1);
}

#[tokio::test]
async fn push_device_token_is_validated() {
    let harness = Harness::new();
    let response = harness
        .post(
            "/api/v1/users/me/push-devices",
            ALICE,
            &json!({"token": "   "}),
        )
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

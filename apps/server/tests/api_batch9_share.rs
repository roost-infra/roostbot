//! 批次 9a 契约测试：分享链接（匿名只读 + 撤销立即 404）、公开文件面、
//! `features` / `providers` / `subagents` / `keys` 的形状。
//!
//! 全部离网：`AppState::builder(..., None)` 落到内存存储，模型目录注入测试清单，
//! 工作区文件走 `FakeSource`，所以 `cargo test` 不碰数据库与真实文件系统。

use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::artifacts::{FakeSource, is_share_code};
use roostbot_api::ratelimit::public_limit;
use roostbot_api::{AppState, ModelCatalog};
use roostbot_core::{Env, ItemId, RunId, Settings, ThreadId, TurnId, WorkspaceId};
use roostbot_protocol::item::ThreadSettings;
use roostbot_protocol::workspace::{Workspace, WorkspaceAccess, WorkspaceStatus};
use roostbot_protocol::{Item, ItemKind, ItemStatus, Thread};
use roostbot_store::ThreadEvent;
use serde_json::{Value, json};
use tower::ServiceExt;

const ALICE: &str = "alice-token";
const BOB: &str = "bob-token";

/// 与 `auth::Principal` 的派生规则一致：`user-<token 前 12 字节>`。
fn user_id(token: &str) -> String {
    format!("user-{}", &token[..token.len().min(12)])
}

fn test_settings() -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
        data_dir: std::path::PathBuf::from("./data"),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
    }
}

/// 测试清单：`local` 永远可用；`deepseek` 的 key 没配（`available: false`），
/// `premium` 需要 tier 3（默认用户 tier 0 → `locked`）。
const TEST_CATALOG: &str = r#"
{
  "default": "echo",
  "models": [
    {"key":"echo","display_name":"Echo (dev)","provider":"local","model_id":"echo",
     "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]},
    {"key":"free-deepseek","display_name":"Free DeepSeek","provider":"deepseek",
     "model_id":"deepseek-chat","tier":0,"visible":true,
     "context_window":128000,"reasoning_efforts":[]},
    {"key":"premium-deepseek","display_name":"Premium DeepSeek","provider":"deepseek",
     "model_id":"deepseek-chat","tier":3,"visible":true,
     "context_window":128000,"reasoning_efforts":["low"]}
  ],
  "providers": {
    "local": {"base_url":"http://localhost:0","api_key_env":"ROOSTBOT_LOCAL_API_KEY"},
    "deepseek": {"base_url":"https://api.deepseek.com/v1","api_key_env":"ROOSTBOT_TEST_MISSING_KEY"}
  }
}
"#;

/// 每个 Harness 一个独立 IP：进程级限流器在测试之间不互相干扰。
static NEXT_IP: AtomicU32 = AtomicU32::new(1);

struct Harness {
    app: Router,
    state: AppState,
    source: Arc<FakeSource>,
    workspace: WorkspaceId,
    ip: String,
}

impl Harness {
    async fn new() -> Self {
        let source = Arc::new(FakeSource::new());
        let catalog = ModelCatalog::from_json(TEST_CATALOG).expect("测试清单合法");
        let state = AppState::builder(test_settings(), None)
            .with_artifact_source(source.clone())
            .with_catalog(Arc::new(catalog))
            .build();
        let app = roostbot_api::router(state.clone());
        let ip = format!("10.9.0.{}", NEXT_IP.fetch_add(1, Ordering::Relaxed));

        let workspace = WorkspaceId::now();
        state
            .stores
            .workspace
            .create(Workspace {
                id: workspace,
                owner_id: user_id(ALICE),
                name: "share".to_owned(),
                description: None,
                access: WorkspaceAccess::WorkspaceWrite,
                status: WorkspaceStatus::Ready,
                computer_id: None,
                dir_name: workspace.to_string(),
                root_path: format!("./data/workspaces/{workspace}"),
                created_at: String::new(),
                updated_at: String::new(),
            })
            .await
            .expect("内存工作区建种子失败");

        Self {
            app,
            state,
            source,
            workspace,
            ip,
        }
    }

    async fn call(
        &self,
        method: Method,
        uri: impl Into<String>,
        token: Option<&str>,
        body: Option<Value>,
    ) -> Response {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri.into())
            // 限流键：没有 ConnectInfo 时用 XFF 首跳（见 `ratelimit::client_ip`）。
            .header("x-forwarded-for", &self.ip);
        if let Some(token) = token {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = match body {
            Some(value) => {
                builder = builder.header(header::CONTENT_TYPE, "application/json");
                Body::from(value.to_string())
            }
            None => Body::empty(),
        };
        self.app
            .clone()
            .oneshot(builder.body(body).expect("测试请求可构造"))
            .await
            .expect("路由不应 panic")
    }

    async fn get(&self, uri: impl Into<String>, token: &str) -> Response {
        self.call(Method::GET, uri, Some(token), None).await
    }

    async fn anon_get(&self, uri: impl Into<String>) -> Response {
        self.call(Method::GET, uri, None, None).await
    }

    /// 建一个线程；`parent` 非空即子代理线程。
    async fn seed_thread(&self, title: &str, parent: Option<ThreadId>) -> ThreadId {
        let thread_id = ThreadId::now();
        self.state
            .stores
            .thread
            .create(
                Thread {
                    id: thread_id,
                    workspace_id: self.workspace,
                    title: Some(title.to_owned()),
                    parent_thread_id: parent,
                    bot_id: None,
                    settings: ThreadSettings {
                        model: Some("echo".to_owned()),
                        ..ThreadSettings::default()
                    },
                    updated_at: "2026-11-27T00:00:00Z".to_owned(),
                },
                &user_id(ALICE),
            )
            .await
            .expect("内存线程存储建线程失败");
        thread_id
    }

    /// 往线程里塞一轮问答（user + agent 两个 item）。
    async fn seed_turn(&self, thread_id: ThreadId, question: &str, answer: &str) {
        let run_id = RunId::now();
        let turn_id = TurnId::now();
        for (kind, status) in [
            (
                ItemKind::UserMessage {
                    text: question.to_owned(),
                    images: Vec::new(),
                },
                ItemStatus::Completed,
            ),
            (
                ItemKind::AgentMessage {
                    text: answer.to_owned(),
                },
                ItemStatus::Completed,
            ),
        ] {
            self.state
                .stores
                .thread
                .append(
                    thread_id,
                    ThreadEvent::ItemUpserted {
                        run_id,
                        item: Item {
                            id: ItemId::now(),
                            turn_id,
                            status,
                            seq: None,
                            kind,
                        },
                    },
                )
                .await
                .expect("内存线程存储写 item 失败");
        }
    }

    /// 建一条分享链接，返回 (code, 响应体)。
    async fn create_share_link(&self, thread: Option<ThreadId>) -> (String, Value) {
        let body = match thread {
            Some(thread_id) => json!({ "thread_id": thread_id.to_string() }),
            None => json!({}),
        };
        let response = self
            .call(
                Method::POST,
                format!("/api/v1/workspaces/{}/share-links", self.workspace),
                Some(ALICE),
                Some(body),
            )
            .await;
        assert_eq!(response.status(), StatusCode::CREATED);
        let location = response
            .headers()
            .get(header::CONTENT_LOCATION)
            .and_then(|value| value.to_str().ok())
            .expect("建分享必须回 Content-Location")
            .to_owned();
        let body = body_json(response).await;
        let code = body["code"].as_str().expect("响应里有 code").to_owned();
        assert_eq!(location, format!("/api/v1/share-links/{code}"));
        assert!(
            is_share_code(&code),
            "分享码应复用批次 4 的 8 位 base32: {code}"
        );
        (code, body)
    }
}

async fn body_json(response: Response) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("响应体可读")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("响应体是 JSON")
}

async fn body_text(response: Response) -> String {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("响应体可读")
        .to_bytes();
    String::from_utf8(bytes.to_vec()).expect("响应体是 UTF-8")
}

// ---------------------------------------------------------------- 分享链接

#[tokio::test]
async fn share_link_is_anonymously_readable_and_revocation_is_immediate() {
    let harness = Harness::new().await;
    let thread_id = harness.seed_thread("对比 AAPL 与 MSFT", None).await;
    harness
        .seed_turn(thread_id, "帮我对比一下", "AAPL 的估值更高。")
        .await;

    let (code, view) = harness.create_share_link(Some(thread_id)).await;
    assert_eq!(view["permissions"], json!(["read"]));
    assert_eq!(view["revoked"], json!(false));
    assert_eq!(view["thread_id"], json!(thread_id.to_string()));

    // 匿名可读。
    let response = harness
        .anon_get(format!("/api/v1/public/shared/{code}"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store",
        "匿名响应必须禁止中间层缓存，否则撤销后还能看到旧内容"
    );
    let raw = body_text(response).await;
    let public: Value = serde_json::from_str(&raw).expect("匿名响应是 JSON");

    assert_eq!(public["share_code"], json!(code));
    assert_eq!(public["permissions"], json!(["read"]));
    assert_eq!(
        public["thread"]["turns"][0]["items"][0]["text"],
        json!("帮我对比一下")
    );
    assert_eq!(
        public["thread"]["turns"][0]["items"][1]["text"],
        json!("AAPL 的估值更高。")
    );

    // 公开响应里不能出现任何内部标识（user_id / workspace uuid / thread uuid）。
    assert!(
        !raw.contains(&thread_id.to_string()),
        "公开响应泄露线程 id: {raw}"
    );
    assert!(
        !raw.contains(&harness.workspace.to_string()),
        "公开响应泄露工作区 id: {raw}"
    );
    assert!(!raw.contains(&user_id(ALICE)), "公开响应泄露用户 id: {raw}");
    assert!(
        !raw.contains("workspace_id"),
        "公开响应不应带工作区字段: {raw}"
    );
    assert!(!raw.contains("created_by"), "公开响应不应带创建者: {raw}");

    // 撤销 → 立即 404（下次请求就读库判定，不靠缓存过期）。
    let revoked = harness
        .call(
            Method::PATCH,
            format!(
                "/api/v1/workspaces/{}/share-links/{code}",
                harness.workspace
            ),
            Some(ALICE),
            Some(json!({ "revoked": true })),
        )
        .await;
    assert_eq!(revoked.status(), StatusCode::OK);
    let revoked = body_json(revoked).await;
    assert_eq!(revoked["revoked"], json!(true));
    assert!(revoked["revoked_at"].as_str().is_some());

    let after = harness
        .anon_get(format!("/api/v1/public/shared/{code}"))
        .await;
    assert_eq!(
        after.status(),
        StatusCode::NOT_FOUND,
        "撤销后匿名访问必须立即 404"
    );

    // 公开面的**所有**路由一起失效（撤销是链接级的，不是单个响应缓存）。
    for suffix in ["/files", "/files/read?path=a.md", "/replay"] {
        let after = harness
            .anon_get(format!("/api/v1/public/shared/{code}{suffix}"))
            .await;
        assert_eq!(
            after.status(),
            StatusCode::NOT_FOUND,
            "撤销后 {suffix} 也必须 404"
        );
    }

    // 已撤销的链接仍留在工作区列表里（前端要展示"已撤销"状态）。
    let listed = harness
        .get(
            format!("/api/v1/workspaces/{}/share-links", harness.workspace),
            ALICE,
        )
        .await;
    let listed = body_json(listed).await;
    assert_eq!(listed["share_links"][0]["revoked"], json!(true));
}

#[tokio::test]
async fn anonymous_requests_never_get_write_access() {
    let harness = Harness::new().await;
    let thread_id = harness.seed_thread("只读", None).await;
    let (code, _) = harness.create_share_link(Some(thread_id)).await;

    for method in [Method::PUT, Method::DELETE, Method::PATCH] {
        let response = harness
            .call(
                method.clone(),
                format!("/api/v1/public/shared/{code}"),
                None,
                Some(json!({})),
            )
            .await;
        assert_eq!(
            response.status(),
            StatusCode::METHOD_NOT_ALLOWED,
            "匿名 {method} 公开面必须 405"
        );
    }

    // 公开文件面只有 GET + resolve(POST)：其余方法不允许。
    for method in [Method::PUT, Method::DELETE] {
        let response = harness
            .call(
                method.clone(),
                format!("/api/v1/public/shared/{code}/files/resolve"),
                None,
                Some(json!({})),
            )
            .await;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    }

    // 管理面没有 Bearer 一律 401。
    for (method, uri) in [
        (
            Method::GET,
            format!("/api/v1/workspaces/{}/share-links", harness.workspace),
        ),
        (
            Method::PATCH,
            format!(
                "/api/v1/workspaces/{}/share-links/{code}",
                harness.workspace
            ),
        ),
        (Method::GET, format!("/api/v1/share-links/{code}")),
    ] {
        let response = harness.call(method.clone(), uri, None, None).await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "匿名 {method} 管理面必须 401"
        );
    }
}

#[tokio::test]
async fn share_links_are_scoped_to_their_workspace_owner() {
    let harness = Harness::new().await;
    let (code, _) = harness.create_share_link(None).await;

    // 别人的链接：不存在。
    let response = harness
        .get(format!("/api/v1/share-links/{code}"), BOB)
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // 别人的工作区：列表 404（不泄露存在性）。
    let response = harness
        .get(
            format!("/api/v1/workspaces/{}/share-links", harness.workspace),
            BOB,
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // 自己能看到。
    let response = harness
        .get(format!("/api/v1/share-links/{code}"), ALICE)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let view = body_json(response).await;
    assert_eq!(view["url"], json!(format!("/api/v1/public/shared/{code}")));
    assert!(
        view["thread_id"].is_null(),
        "workspace 级分享没有 thread_id"
    );

    // 非法分享码：404，且不回显输入。
    let response = harness.get("/api/v1/share-links/not-a-code", ALICE).await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

// ---------------------------------------------------------------- 公开文件面

#[tokio::test]
async fn public_files_are_read_only_and_path_checked() {
    let harness = Harness::new().await;
    harness.source.insert(
        harness.workspace.as_uuid(),
        "README.md",
        b"# readme".to_vec(),
    );
    harness.source.insert(
        harness.workspace.as_uuid(),
        "reports/a.md",
        b"# \xe5\x85\x89\xe6\xa8\xa1\xe5\x9d\x97".to_vec(),
    );
    let (code, _) = harness.create_share_link(None).await;
    let base = format!("/api/v1/public/shared/{code}");

    // 列文件：相对工作区根，按路径排序。
    let listed = harness.anon_get(format!("{base}/files")).await;
    assert_eq!(listed.status(), StatusCode::OK);
    let listed = body_json(listed).await;
    assert_eq!(listed["share_code"], json!(code));
    let paths: Vec<&str> = listed["files"]
        .as_array()
        .expect("files 是数组")
        .iter()
        .map(|file| file["path"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(paths, vec!["README.md", "reports/a.md"]);

    // 读文本。
    let read = harness
        .anon_get(format!("{base}/files/read?path=reports/a.md"))
        .await;
    assert_eq!(read.status(), StatusCode::OK);
    let read = body_json(read).await;
    assert_eq!(read["content"], json!("# 光模块"));
    assert_eq!(read["encoding"], json!("utf-8"));

    // 下载：附件 + 原始字节。
    let download = harness
        .anon_get(format!("{base}/files/download?path=README.md"))
        .await;
    assert_eq!(download.status(), StatusCode::OK);
    assert_eq!(
        download
            .headers()
            .get(header::CONTENT_DISPOSITION)
            .and_then(|value| value.to_str().ok()),
        Some("attachment; filename=\"README.md\"")
    );
    assert_eq!(body_text(download).await, "# readme");

    // 内联直链：按扩展名给 content-type。
    let serve = harness
        .anon_get(format!("{base}/files/serve/README.md"))
        .await;
    assert_eq!(serve.status(), StatusCode::OK);
    assert_eq!(
        serve
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/markdown; charset=utf-8")
    );
    assert_eq!(body_text(serve).await, "# readme");

    // resolve：文件给 size，目录给 entries。
    let resolve = harness
        .call(
            Method::POST,
            format!("{base}/files/resolve"),
            None,
            Some(json!({ "path": "reports/a.md" })),
        )
        .await;
    assert_eq!(resolve.status(), StatusCode::OK);
    let resolve = body_json(resolve).await;
    assert_eq!(resolve["kind"], json!("file"));
    assert!(resolve["size"].as_u64().unwrap() > 0);

    let resolve = harness
        .call(
            Method::POST,
            format!("{base}/files/resolve"),
            None,
            Some(json!({ "path": "reports" })),
        )
        .await;
    assert_eq!(resolve.status(), StatusCode::OK);
    let resolve = body_json(resolve).await;
    assert_eq!(resolve["kind"], json!("directory"));
    assert_eq!(resolve["entries"], json!(1));

    // 路径穿越：先拒绝，不碰文件系统。
    let escape = harness
        .anon_get(format!("{base}/files/read?path=../secret.txt"))
        .await;
    assert_eq!(escape.status(), StatusCode::BAD_REQUEST);

    // 缺 path 是 400，不是 500。
    let missing = harness.anon_get(format!("{base}/files/read")).await;
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn public_share_without_thread_has_no_chat_content() {
    let harness = Harness::new().await;
    let (code, _) = harness.create_share_link(None).await;

    let response = harness
        .anon_get(format!("/api/v1/public/shared/{code}"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let public = body_json(response).await;
    assert!(public["thread"].is_null(), "workspace 级分享没有对话内容");
    assert_eq!(public["share_code"], json!(code));
}

#[tokio::test]
async fn public_replay_streams_shared_items_without_internal_ids() {
    let harness = Harness::new().await;
    let thread_id = harness.seed_thread("回放", None).await;
    harness.seed_turn(thread_id, "问一句", "答一句").await;
    let (code, _) = harness.create_share_link(Some(thread_id)).await;

    let response = harness
        .anon_get(format!("/api/v1/public/shared/{code}/replay"))
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("text/event-stream")
    );

    let raw = body_text(response).await;
    assert!(raw.contains("event: replay_started"), "{raw}");
    assert!(raw.contains("event: item_completed"), "{raw}");
    assert!(raw.contains("event: replay_completed"), "{raw}");
    assert!(raw.contains("答一句"), "{raw}");
    assert!(raw.contains("id: replay:started"), "SSE 帧必须带 id: {raw}");
    assert!(
        !raw.contains(&thread_id.to_string()),
        "回放帧不能泄露线程 id: {raw}"
    );
}

#[tokio::test]
async fn public_rate_limit_returns_429_with_retry_after() {
    let harness = Harness::new().await;
    // 格式合法但不存在：处理函数回 404，限流仍按请求计数。
    let uri = "/api/v1/public/shared/AAAAAAAA";

    let limit = public_limit();
    for index in 0..limit {
        let response = harness.anon_get(uri).await;
        assert_ne!(
            response.status(),
            StatusCode::TOO_MANY_REQUESTS,
            "第 {index} 次请求不该被限流"
        );
    }
    let limited = harness.anon_get(uri).await;
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry_after = limited
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .expect("429 必须带 Retry-After");
    assert!(retry_after.parse::<u64>().unwrap() >= 1);
}

// ---------------------------------------------------------------- features / providers

#[tokio::test]
async fn features_are_static_but_overridable() {
    let harness = Harness::new().await;
    let features = harness.get("/api/v1/features", ALICE).await;
    assert_eq!(features.status(), StatusCode::OK);
    let features = body_json(features).await;
    // P0.3：`features` 是对象数组（每条带 key/label/...），不再是 {key: bool}。
    let flag = |features: &Value, key: &str| -> Value {
        features["features"]
            .as_array()
            .expect("features 必须是数组")
            .iter()
            .find(|feature| feature["key"] == key)
            .unwrap_or_else(|| panic!("缺开关 {key}: {features}"))["enabled"]
            .clone()
    };
    assert_eq!(flag(&features, "public_share"), json!(true));
    assert_eq!(flag(&features, "share_links"), json!(true));
    assert_eq!(
        flag(&features, "billing"),
        json!(false),
        "计费归 roost-console，这里明确不做"
    );
    assert_eq!(flag(&features, "wechat"), json!(false));
    // A7：电脑（P2.1/P2.2）已落地。行情上游没配时 `market` 现在由原生数据源
    // （东方财富）兜底，所以默认为 true；新闻 / 市场 / 研究仍只来自上游，保持 false。
    assert_eq!(flag(&features, "computers"), json!(true));
    assert_eq!(flag(&features, "market"), json!(true));
    assert_eq!(flag(&features, "news"), json!(false));

    let put = harness
        .call(
            Method::PUT,
            "/api/v1/features/calendar",
            Some(ALICE),
            Some(json!({ "enabled": true })),
        )
        .await;
    assert_eq!(put.status(), StatusCode::OK);
    let refreshed = body_json(put).await;
    assert_eq!(
        flag(&refreshed, "calendar"),
        json!(true),
        "PUT 也必须回全量列表"
    );

    let features = body_json(harness.get("/api/v1/features", ALICE).await).await;
    assert_eq!(flag(&features, "calendar"), json!(true));

    // 未知开关：400，不凭空创建。
    let unknown = harness
        .call(
            Method::PUT,
            "/api/v1/features/not_a_feature",
            Some(ALICE),
            Some(json!({ "enabled": true })),
        )
        .await;
    assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn providers_are_read_from_the_catalog() {
    let harness = Harness::new().await;

    // local：永远可用、不锁套餐。
    let models = harness.get("/api/v1/providers/local/models", ALICE).await;
    assert_eq!(models.status(), StatusCode::OK);
    let models = body_json(models).await;
    assert_eq!(models["provider"], json!("local"));
    assert_eq!(models["models"][0]["key"], json!("echo"));
    assert_eq!(models["models"][0]["available"], json!(true));
    assert_eq!(models["models"][0]["locked"], json!(false));

    let available = harness
        .get("/api/v1/providers/local/available-models", ALICE)
        .await;
    let available = body_json(available).await;
    assert_eq!(available["models"][0]["key"], json!("echo"));

    // deepseek：key 没配 + 一个 tier 3 的模型。
    let models = body_json(
        harness
            .get("/api/v1/providers/deepseek/models", ALICE)
            .await,
    )
    .await;
    assert_eq!(models["models"].as_array().unwrap().len(), 2);
    assert_eq!(models["models"][0]["key"], json!("free-deepseek"));
    assert_eq!(
        models["models"][0]["available"],
        json!(false),
        "未配置 key 的 provider 诚实标 available:false"
    );
    let premium = &models["models"][1];
    assert_eq!(premium["key"], json!("premium-deepseek"));
    assert_eq!(
        premium["locked"],
        json!(true),
        "tier 3 对 tier 0 用户是 locked"
    );

    let available = body_json(
        harness
            .get("/api/v1/providers/deepseek/available-models", ALICE)
            .await,
    )
    .await;
    assert_eq!(available["models"], json!([]));

    // 未知 provider：404 + 机器可读码。
    let unknown = harness.get("/api/v1/providers/nope/models", ALICE).await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    let unknown = body_json(unknown).await;
    assert_eq!(unknown["detail"]["code"], json!("provider_not_found"));

    // 自定义模型：v1 不建表也不写回 models.json → 诚实 501；字段不全 400。
    let custom = harness
        .call(
            Method::POST,
            "/api/v1/providers/custom/models",
            Some(ALICE),
            Some(json!({
                "provider": "deepseek",
                "key": "my-model",
                "display_name": "My Model",
                "model_id": "deepseek-chat",
            })),
        )
        .await;
    assert_eq!(custom.status(), StatusCode::NOT_IMPLEMENTED);

    let invalid = harness
        .call(
            Method::POST,
            "/api/v1/providers/custom/models",
            Some(ALICE),
            Some(json!({ "provider": "deepseek" })),
        )
        .await;
    assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
}

// ---------------------------------------------------------------- subagents / keys

#[tokio::test]
async fn subagents_are_read_from_thread_parent_links() {
    let harness = Harness::new().await;
    let parent = harness.seed_thread("父线程", None).await;
    let child = harness.seed_thread("子代理：查估值", Some(parent)).await;
    harness.seed_turn(child, "查一下估值", "PE 24x").await;

    let listed = harness.get("/api/v1/subagents", ALICE).await;
    assert_eq!(listed.status(), StatusCode::OK);
    let listed = body_json(listed).await;
    let child_name = child.to_string();
    let names: Vec<&str> = listed["subagents"]
        .as_array()
        .expect("subagents 是数组")
        .iter()
        .map(|subagent| subagent["name"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(names, vec![child_name.as_str()]);
    assert_eq!(
        listed["subagents"][0]["parent_thread_id"],
        json!(parent.to_string())
    );

    // 按父线程过滤。
    let listed = body_json(
        harness
            .get(
                format!("/api/v1/subagents?parent_thread_id={parent}"),
                ALICE,
            )
            .await,
    )
    .await;
    assert_eq!(listed["subagents"].as_array().unwrap().len(), 1);

    // 详情：只读查询，给出回合/条目数。
    let detail = harness
        .get(format!("/api/v1/subagents/{child}"), ALICE)
        .await;
    assert_eq!(detail.status(), StatusCode::OK);
    let detail = body_json(detail).await;
    assert_eq!(detail["turns"], json!(1));
    assert_eq!(detail["items"], json!(2));

    let turns = body_json(
        harness
            .get(format!("/api/v1/subagents/{child}/turns"), ALICE)
            .await,
    )
    .await;
    assert_eq!(turns["turns"][0]["items"][0]["text"], json!("查一下估值"));
    assert_eq!(turns["turns"][0]["items"][1]["text"], json!("PE 24x"));

    // 不是子代理的线程 / 别人的子代理：都 404（不泄露存在性）。
    let parent_as_subagent = harness
        .get(format!("/api/v1/subagents/{parent}"), ALICE)
        .await;
    assert_eq!(parent_as_subagent.status(), StatusCode::NOT_FOUND);

    let other = body_json(harness.get("/api/v1/subagents", BOB).await).await;
    assert_eq!(other["subagents"], json!([]));
    let other = harness.get(format!("/api/v1/subagents/{child}"), BOB).await;
    assert_eq!(other.status(), StatusCode::NOT_FOUND);

    // 批次 6c：写面接上了。这个 child 没有登记行（批次 9a 的旧形状），
    // PUT 按"没有在跑的回合"幂等回 finished；DELETE 移除关联但保留线程。
    let response = harness
        .call(
            Method::PUT,
            format!("/api/v1/subagents/{child}"),
            Some(ALICE),
            Some(json!({ "enabled": false })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["status"], json!("finished"));

    let response = harness
        .call(
            Method::DELETE,
            format!("/api/v1/subagents/{child}"),
            Some(ALICE),
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::NO_CONTENT);

    let listed = body_json(
        harness
            .get(
                format!("/api/v1/subagents?parent_thread_id={parent}"),
                ALICE,
            )
            .await,
    )
    .await;
    assert_eq!(listed["subagents"], json!([]));
}

#[tokio::test]
async fn keys_list_byok_providers_without_secrets() {
    let harness = Harness::new().await;
    harness
        .state
        .stores
        .user
        .get_or_create(&user_id(ALICE))
        .await
        .expect("建用户");
    harness
        .state
        .stores
        .user
        .put_api_key(&user_id(ALICE), "anthropic", b"v0:c2VhbGVk", "sha256:abcd")
        .await
        .expect("写 BYOK key");

    let response = harness.get("/api/v1/keys", ALICE).await;
    assert_eq!(response.status(), StatusCode::OK);
    let raw = body_text(response).await;
    let body: Value = serde_json::from_str(&raw).expect("JSON");
    assert_eq!(body["providers"], json!(["anthropic"]));
    assert_eq!(body["keys"][0]["provider"], json!("anthropic"));
    assert!(
        !raw.contains("c2VhbGVk") && !raw.contains("ciphertext") && !raw.contains("\"key\""),
        "响应不得回显密文/明文: {raw}"
    );
}

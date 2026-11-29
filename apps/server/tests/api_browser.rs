//! browser-p2 契约测试：3 条 `sandbox/browser-*`（AGENTS.md 第 6 条）。
//!
//! 全部**离网、离沙箱**：`AppState::builder(...).with_browser_runtime(假实现)`，
//! 断言的是 HTTP 形状（状态码 + 响应体）与错误码，不是 Chrome 真的起来了。
//! 形状以 `apps/web/src/pages/ChatAgent/utils/api/sandbox.ts` 为准。

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::{
    AppState, BrowserCtx, BrowserError, BrowserRuntime, BrowserView, ControlRole, router,
};
use roostbot_core::{Env, Settings, WorkspaceId};
use serde_json::{Value, json};
use tower::ServiceExt;

const ALICE: &str = "Bearer alice-token";

/// 假浏览器：按配置回答 `view`，记录 start / control / navigate。
#[derive(Debug, Default)]
struct FakeBrowser {
    /// `true` = 所有调用都 `Unavailable`。
    unavailable: bool,
    view: Mutex<BrowserView>,
    starts: Mutex<Vec<bool>>,
    controls: Mutex<Vec<ControlRole>>,
    navigations: Mutex<Vec<String>>,
}

impl FakeBrowser {
    fn running() -> Arc<Self> {
        Arc::new(Self {
            view: Mutex::new(BrowserView::Running {
                url: "wss://view.example.com/b/tok".to_owned(),
            }),
            ..Self::default()
        })
    }

    fn starts(&self) -> Vec<bool> {
        self.starts.lock().unwrap().clone()
    }

    fn navigations(&self) -> Vec<String> {
        self.navigations.lock().unwrap().clone()
    }
}

#[async_trait]
impl BrowserRuntime for FakeBrowser {
    async fn view(&self, ctx: &BrowserCtx) -> Result<BrowserView, BrowserError> {
        if self.unavailable {
            return Err(BrowserError::Unavailable("fake: 没有浏览器".to_owned()));
        }
        self.starts.lock().unwrap().push(ctx.start);
        Ok(self.view.lock().unwrap().clone())
    }

    async fn control(&self, _ctx: &BrowserCtx, role: ControlRole) -> Result<(), BrowserError> {
        if self.unavailable {
            return Err(BrowserError::Unavailable("fake: 没有浏览器".to_owned()));
        }
        self.controls.lock().unwrap().push(role);
        Ok(())
    }

    async fn navigate(&self, _ctx: &BrowserCtx, url: &str) -> Result<(), BrowserError> {
        if self.unavailable {
            return Err(BrowserError::Unavailable("fake: 没有浏览器".to_owned()));
        }
        self.navigations.lock().unwrap().push(url.to_owned());
        Ok(())
    }

    async fn screenshot(&self, _ctx: &BrowserCtx) -> Result<Vec<u8>, BrowserError> {
        if self.unavailable {
            return Err(BrowserError::Unavailable("fake: 没有浏览器".to_owned()));
        }
        Ok(b"\x89PNG".to_vec())
    }

    async fn send_input(
        &self,
        _ctx: &BrowserCtx,
        _calls: &[(&'static str, Value)],
    ) -> Result<(), BrowserError> {
        if self.unavailable {
            return Err(BrowserError::Unavailable("fake: 没有浏览器".to_owned()));
        }
        Ok(())
    }
}

struct Harness {
    app: axum::Router,
    fake: Arc<FakeBrowser>,
    _data_dir: tempfile::TempDir,
}

impl Harness {
    fn configured() -> Self {
        Self::with_browser(Some(FakeBrowser::running()))
    }

    fn without_browser() -> Self {
        Self::with_browser(None)
    }

    fn with_browser(fake: Option<Arc<FakeBrowser>>) -> Self {
        let data_dir = tempfile::tempdir().expect("建临时 data_dir");
        let settings = Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            data_dir: data_dir.path().to_path_buf(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        };
        let builder = AppState::builder(settings, None);
        let builder = match &fake {
            Some(fake) => builder.with_browser_runtime(Arc::clone(fake) as Arc<dyn BrowserRuntime>),
            None => builder.without_browser_runtime(),
        };
        Self {
            app: router(builder.build()),
            fake: fake.unwrap_or_default(),
            _data_dir: data_dir,
        }
    }

    async fn send(&self, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let raw = body.map(|json| json.to_string().into_bytes());
        let mut builder = Request::builder()
            .method("POST")
            .uri(uri)
            .header(header::AUTHORIZATION, ALICE);
        if raw.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let response: Response = self
            .app
            .clone()
            .oneshot(
                builder
                    .body(raw.map_or_else(Body::empty, Body::from))
                    .unwrap(),
            )
            .await
            .expect("路由不应 panic");
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|err| {
                panic!(
                    "响应体必须是 JSON: {err}; {}",
                    String::from_utf8_lossy(&bytes)
                )
            })
        };
        (status, body)
    }

    async fn workspace(&self) -> String {
        let (status, body) = self
            .send("/api/v1/workspaces", Some(json!({ "name": "browser" })))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        body["id"].as_str().unwrap().to_owned()
    }
}

fn uri(workspace: &str, suffix: &str) -> String {
    format!("/api/v1/workspaces/{workspace}/sandbox/{suffix}")
}

fn code_of(body: &Value) -> &str {
    body["detail"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("错误体 detail 必须是对象: {body}"))
}

fn keys(value: &Value) -> Vec<String> {
    let mut keys: Vec<String> = value
        .as_object()
        .map(|object| object.keys().cloned().collect())
        .unwrap_or_default();
    keys.sort();
    keys
}

/// `browser-view`：running 恰好 `{state,url}`；`start` 原样传给运行时。
#[tokio::test]
async fn view_returns_the_frontend_answer() {
    let harness = Harness::configured();
    let workspace = harness.workspace().await;

    let (status, body) = harness
        .send(&uri(&workspace, "browser-view"), Some(json!({})))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(keys(&body), vec!["state", "url"]);
    assert_eq!(body["state"], json!("running"));
    assert_eq!(body["url"], json!("wss://view.example.com/b/tok"));

    // 再次请求带上 start：运行时看到 `ctx.start = true`。
    let (status, _) = harness
        .send(
            &uri(&workspace, "browser-view"),
            Some(json!({ "start": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(harness.fake.starts(), vec![false, true]);
}

/// 没有浏览器运行时：三条路由都是 501 `browser_unavailable`。
#[tokio::test]
async fn without_a_browser_every_route_is_501() {
    let harness = Harness::without_browser();
    let workspace = harness.workspace().await;
    for (suffix, body) in [
        ("browser-view", json!({})),
        (
            "browser-control",
            json!({ "holder": "h1", "action": "take" }),
        ),
        (
            "browser-navigate",
            json!({ "holder": "h1", "action": "open", "url": "https://example.com" }),
        ),
    ] {
        let (status, body) = harness.send(&uri(&workspace, suffix), Some(body)).await;
        assert_eq!(status, StatusCode::NOT_IMPLEMENTED, "{suffix}: {body}");
        assert_eq!(code_of(&body), "browser_unavailable", "{suffix}");
    }
}

/// `browser-control` + `browser-navigate`：拿租约才能导航，交还后回到 not_held。
#[tokio::test]
async fn control_and_navigate_follow_the_hold() {
    let harness = Harness::configured();
    let workspace = harness.workspace().await;

    let (status, body) = harness
        .send(
            &uri(&workspace, "browser-control"),
            Some(json!({ "holder": "h1", "action": "take" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "held": true }));

    let (status, body) = harness
        .send(
            &uri(&workspace, "browser-navigate"),
            Some(json!({ "holder": "h1", "action": "open", "url": "https://example.com/x" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["done"], json!(true));
    assert_eq!(
        body["history"],
        json!({
            "index": 0,
            "length": 1,
            "url": "https://example.com/x",
            "can_go_back": false,
            "can_go_forward": false,
        })
    );
    assert_eq!(harness.fake.navigations(), vec!["https://example.com/x"]);

    let (status, body) = harness
        .send(
            &uri(&workspace, "browser-control"),
            Some(json!({ "holder": "h1", "action": "release" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "held": false }));

    // 交还之后旧 holder 再导航：页面层面拒绝（200 `not_held`），不调运行时。
    let (status, body) = harness
        .send(
            &uri(&workspace, "browser-navigate"),
            Some(json!({ "holder": "h1", "action": "open", "url": "https://example.com" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "done": false, "reason": "not_held" }));
    assert_eq!(harness.fake.navigations().len(), 1);
}

/// back / forward / reload：走控制面的历史栈，边界是 409，响应带 `history`。
#[tokio::test]
async fn history_actions_follow_the_recorded_navigation() {
    let harness = Harness::configured();
    let workspace = harness.workspace().await;

    // agent 身份（不带 holder）打开两页：没有人的租约也可以导航。
    for url in ["https://example.com/a", "https://example.com/b"] {
        let (status, body) = harness
            .send(
                &uri(&workspace, "browser-navigate"),
                Some(json!({ "action": "open", "url": url })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["done"], json!(true));
    }

    let (status, body) = harness
        .send(
            &uri(&workspace, "browser-navigate"),
            Some(json!({ "action": "back" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["done"], json!(true));
    assert_eq!(body["history"]["index"], json!(0));
    assert_eq!(body["history"]["url"], json!("https://example.com/a"));
    assert_eq!(body["history"]["can_go_back"], json!(false));
    assert_eq!(body["history"]["can_go_forward"], json!(true));

    let (status, body) = harness
        .send(
            &uri(&workspace, "browser-navigate"),
            Some(json!({ "action": "reload" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["history"]["index"], json!(0));

    let (status, body) = harness
        .send(
            &uri(&workspace, "browser-navigate"),
            Some(json!({ "action": "forward" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["history"]["url"], json!("https://example.com/b"));

    let (status, body) = harness
        .send(
            &uri(&workspace, "browser-navigate"),
            Some(json!({ "action": "back" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["history"]["url"], json!("https://example.com/a"));

    // 到边界：409 + 稳定码 + 当前历史，且不再调运行时。
    let before = harness.fake.navigations().len();
    let (status, body) = harness
        .send(
            &uri(&workspace, "browser-navigate"),
            Some(json!({ "action": "back" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "browser_history_boundary");
    assert_eq!(body["detail"]["history"]["index"], json!(0));
    assert_eq!(harness.fake.navigations().len(), before);

    assert_eq!(
        harness.fake.navigations(),
        vec![
            "https://example.com/a",
            "https://example.com/b",
            "https://example.com/a",
            "https://example.com/a",
            "https://example.com/b",
            "https://example.com/a",
        ]
    );
}

/// 人持有页面时 agent（不带 holder）的导航：409 `browser_held_by_human`。
#[tokio::test]
async fn a_human_hold_refuses_the_agent() {
    let harness = Harness::configured();
    let workspace = harness.workspace().await;
    let (status, _) = harness
        .send(
            &uri(&workspace, "browser-control"),
            Some(json!({ "holder": "h1", "action": "take" })),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = harness
        .send(
            &uri(&workspace, "browser-navigate"),
            Some(json!({ "action": "open", "url": "https://example.com" })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "browser_held_by_human");
    assert!(harness.fake.navigations().is_empty(), "被拒的导航不该执行");
}

/// 出口策略 / 地址校验在调运行时之前：400 + 稳定码，什么都不拨。
#[tokio::test]
async fn bad_addresses_are_refused_before_the_runtime() {
    let harness = Harness::configured();
    let workspace = harness.workspace().await;

    let (status, body) = harness
        .send(
            &uri(&workspace, "browser-navigate"),
            Some(json!({ "url": "http://169.254.169.254/latest/meta-data" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(code_of(&body), "browser_egress_denied");
    assert_eq!(body["detail"]["reason"], json!("cloud_metadata"));

    let (status, body) = harness
        .send(
            &uri(&workspace, "browser-navigate"),
            Some(json!({ "url": "file:///etc/passwd" })),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(code_of(&body), "browser_bad_address");
    assert!(harness.fake.navigations().is_empty());
}

/// 归属：不存在 / 不是自己的工作区都是 404。
#[tokio::test]
async fn unknown_workspaces_are_404() {
    let harness = Harness::configured();
    let (status, body) = harness
        .send(
            &uri(&WorkspaceId::now().to_string(), "browser-view"),
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
}

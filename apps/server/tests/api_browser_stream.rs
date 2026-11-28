//! browser-p3 契约测试：WS 帧流 + 截图轮询兜底（AGENTS.md 第 6 条）。
//!
//! 全部**离网、离沙箱**：假 `BrowserRuntime` + 回环上的 `axum::serve`，WS 真的
//! 做一次升级握手并按帧收发。断言的是线上形状（帧消息 / 错误码 / 租约门槛），
//! 不是 Chrome 真的起来了。形状以
//! `apps/web/src/pages/ChatAgent/components/filePanel/browserProtocol.ts` 为准。

use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use http_body_util::BodyExt;
use roostbot_api::{
    AppState, BrowserCtx, BrowserError, BrowserRuntime, BrowserView, ControlRole, router,
};
use roostbot_core::{Env, Settings, WorkspaceId};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};
use tower::ServiceExt;

const ALICE: &str = "Bearer alice-token";
/// `auth.rs` 的 dev 主体：`user-` + token 前 12 个字符。
const ALICE_ID: &str = "user-alice-token";

/// 一帧浏览器流：`browserStream.ts` 的读法（`type:"frame"` + `data` + `metadata`）。
type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// 640x480 的 PNG 头（帧缓存只解析尺寸；像素数据不是本测试关心的事）。
fn png_header(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 2, 0, 0, 0]);
    bytes
}

/// 假浏览器：`running` 决定截图 / 输入是"有页面"还是"没开"。
#[derive(Debug, Default)]
struct FakeBrowser {
    running: bool,
    screenshots: AtomicUsize,
    inputs: Mutex<Vec<(String, Value)>>,
    navigations: Mutex<Vec<String>>,
}

impl FakeBrowser {
    fn running() -> Arc<Self> {
        Arc::new(Self {
            running: true,
            ..Self::default()
        })
    }

    fn idle() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn inputs(&self) -> Vec<(String, Value)> {
        self.inputs.lock().unwrap().clone()
    }
}

#[async_trait]
impl BrowserRuntime for FakeBrowser {
    async fn view(&self, _ctx: &BrowserCtx) -> Result<BrowserView, BrowserError> {
        if !self.running {
            return Ok(BrowserView::Idle);
        }
        // 真实实现的 URL 由运行时签发；这里只需要一个能解析的路径。
        Ok(BrowserView::Running {
            url: "/ws/v1/sandbox/ignored/browser?ticket=fake".to_owned(),
        })
    }

    async fn control(&self, _ctx: &BrowserCtx, _role: ControlRole) -> Result<(), BrowserError> {
        if !self.running {
            return Err(BrowserError::NotRunning);
        }
        Ok(())
    }

    async fn navigate(&self, _ctx: &BrowserCtx, url: &str) -> Result<(), BrowserError> {
        if !self.running {
            return Err(BrowserError::NotRunning);
        }
        self.navigations.lock().unwrap().push(url.to_owned());
        Ok(())
    }

    async fn screenshot(&self, _ctx: &BrowserCtx) -> Result<Vec<u8>, BrowserError> {
        if !self.running {
            return Err(BrowserError::NotRunning);
        }
        self.screenshots.fetch_add(1, Ordering::SeqCst);
        Ok(png_header(640, 480))
    }

    async fn send_input(
        &self,
        _ctx: &BrowserCtx,
        calls: &[(&'static str, Value)],
    ) -> Result<(), BrowserError> {
        if !self.running {
            return Err(BrowserError::NotRunning);
        }
        let mut inputs = self.inputs.lock().unwrap();
        for (tool, arguments) in calls {
            inputs.push(((*tool).to_owned(), arguments.clone()));
        }
        Ok(())
    }
}

struct Harness {
    state: AppState,
    app: axum::Router,
    fake: Arc<FakeBrowser>,
    _data_dir: tempfile::TempDir,
}

impl Harness {
    fn running() -> Self {
        Self::with_browser(FakeBrowser::running())
    }

    fn idle() -> Self {
        Self::with_browser(FakeBrowser::idle())
    }

    fn with_browser(fake: Arc<FakeBrowser>) -> Self {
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
        let state = AppState::builder(settings, None)
            .with_browser_runtime(Arc::clone(&fake) as Arc<dyn BrowserRuntime>)
            .build();
        Self {
            app: router(state.clone()),
            state,
            fake,
            _data_dir: data_dir,
        }
    }

    /// 建一个 `ALICE_ID` 的工作区（归属校验在 WS 升级前还要再判一次）。
    async fn workspace(&self) -> WorkspaceId {
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/v1/workspaces")
                    .header(header::AUTHORIZATION, ALICE)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(json!({ "name": "stream" }).to_string()))
                    .unwrap(),
            )
            .await
            .expect("建工作区");
        assert_eq!(response.status(), StatusCode::CREATED);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).expect("JSON");
        body["id"]
            .as_str()
            .expect("工作区 id")
            .parse()
            .expect("工作区 id 形状")
    }

    /// 观看票据（`browser-view` 里的真实现会签一张；测试直接调用同一入口）。
    fn ticket(&self, workspace: WorkspaceId) -> String {
        roostbot_api::browser_stream::encode_ticket(
            self.state.secrets.as_ref(),
            workspace,
            ALICE_ID,
            chrono::Utc::now().timestamp() + 60,
        )
    }

    async fn send_json(&self, uri: &str, body: Value) -> (StatusCode, Value) {
        let response: Response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header(header::AUTHORIZATION, ALICE)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_string()))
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

    /// 在本机回环上真的把路由跑起来（WS 需要一条 TCP 连接）。
    async fn serve(&self) -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定回环端口");
        let addr = listener.local_addr().expect("端口");
        let app = self.app.clone();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.expect("serve");
        });
        (addr, task)
    }

    fn path(workspace: WorkspaceId, query: &str) -> String {
        format!("/ws/v1/sandbox/{workspace}/browser?{query}")
    }
}

async fn connect(
    addr: SocketAddr,
    path: &str,
) -> Result<Socket, tokio_tungstenite::tungstenite::Error> {
    connect_async(format!("ws://{addr}{path}"))
        .await
        .map(|(socket, _)| socket)
}

/// 下一条文本消息（跳过 Ping/Pong/Close）；超时 → None。
async fn next_text(socket: &mut Socket, within: Duration) -> Option<Value> {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        match tokio::time::timeout(remaining, socket.next()).await {
            Ok(Some(Ok(Message::Text(text)))) => {
                return Some(serde_json::from_str(text.as_str()).expect("下行必须是 JSON"));
            }
            // Ping/Pong/Close 都不是我们的下行消息：继续等下一条。
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(_)) | None) | Err(_) => return None,
        }
    }
}

async fn wait_until(mut check: impl FnMut() -> bool, within: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        if check() {
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn take_url(workspace: WorkspaceId) -> String {
    format!("/api/v1/workspaces/{workspace}/sandbox/browser-control")
}

fn shot_url(workspace: WorkspaceId) -> String {
    format!("/api/v1/workspaces/{workspace}/sandbox/browser-screenshot")
}

/// 帧流：首帧形状对得上前端读取路径；`ack` 之后下一帧才来（pacing=ack）。
#[tokio::test]
async fn frames_arrive_in_the_frontends_shape_and_acks_pace_them() {
    let harness = Harness::running();
    let workspace = harness.workspace().await;
    let (addr, server) = harness.serve().await;
    let ticket = harness.ticket(workspace);
    let mut socket = connect(
        addr,
        &Harness::path(
            workspace,
            &format!("ticket={ticket}&holder=h1&pacing=ack&maxFps=2"),
        ),
    )
    .await
    .expect("WS 升级");

    let frame = next_text(&mut socket, Duration::from_secs(5))
        .await
        .expect("首帧");
    assert_eq!(frame["type"], json!("frame"));
    assert_eq!(frame["seq"], json!(0));
    assert_eq!(frame["mime"], json!("image/png"));
    assert_eq!(frame["metadata"]["deviceWidth"], json!(640));
    assert_eq!(frame["metadata"]["deviceHeight"], json!(480));
    let data = frame["data"].as_str().expect("base64 帧数据");
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(data)
            .expect("base64"),
        png_header(640, 480)
    );

    // 首帧不需要确认；之后每帧等到 ack（最多 ACK_TIMEOUT）再发下一帧。
    // 这里验证确认之后下一帧真的来，且序号递增。
    socket
        .send(Message::Text(
            json!({ "type": "ack", "seq": frame["seq"] })
                .to_string()
                .into(),
        ))
        .await
        .expect("发 ack");
    let second = next_text(&mut socket, Duration::from_secs(5))
        .await
        .expect("ack 之后的下一帧");
    assert_eq!(second["type"], json!("frame"));
    assert_eq!(second["seq"], json!(1), "同一工作区序号递增");

    drop(socket);
    server.abort();
}

/// 输入要过 `ControlLease`：没有人持票 / 别人持票 / 已交还都是 `browser_input_not_held`。
#[tokio::test]
async fn input_requires_the_control_lease() {
    let harness = Harness::running();
    let workspace = harness.workspace().await;
    let (addr, server) = harness.serve().await;
    let ticket = harness.ticket(workspace);
    let path = Harness::path(
        workspace,
        &format!("ticket={ticket}&holder=h1&pacing=ack&maxFps=1"),
    );
    let mut socket = connect(addr, &path).await.expect("WS 升级");
    let _first = next_text(&mut socket, Duration::from_secs(5))
        .await
        .expect("首帧");

    // 没有持票：拒绝，且不碰运行时。
    socket
        .send(Message::Text(
            json!({
                "type": "input_mouse", "eventType": "mousePressed",
                "x": 12, "y": 34, "button": "right", "clickCount": 1, "modifiers": 0,
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("发输入");
    let error = next_text(&mut socket, Duration::from_secs(5))
        .await
        .expect("拒绝消息");
    assert_eq!(error["type"], json!("error"));
    assert_eq!(error["code"], json!("browser_input_not_held"));
    assert!(harness.fake.inputs().is_empty(), "没持票不该碰页面");

    // 另一个人持票：这条连接的 holder 不是 holder。
    let (status, body) = harness
        .send_json(
            &take_url(workspace),
            json!({ "holder": "h2", "action": "take" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "held": true }));
    socket
        .send(Message::Text(
            json!({ "type": "input_keyboard", "eventType": "keyDown", "key": "a", "code": "KeyA" })
                .to_string()
                .into(),
        ))
        .await
        .expect("发按键");
    let error = next_text(&mut socket, Duration::from_secs(5))
        .await
        .expect("拒绝消息");
    assert_eq!(error["code"], json!("browser_input_not_held"));
    assert!(harness.fake.inputs().is_empty(), "别人持票不该碰页面");

    // h1 拿到租约之后同一条连接上的输入才会到运行时。
    let (status, body) = harness
        .send_json(
            &take_url(workspace),
            json!({ "holder": "h1", "action": "take" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "held": true }));
    socket
        .send(Message::Text(
            json!({
                "type": "input_mouse", "eventType": "mousePressed",
                "x": 12, "y": 34, "button": "right", "clickCount": 1, "modifiers": 0,
            })
            .to_string()
            .into(),
        ))
        .await
        .expect("发输入");
    assert!(
        wait_until(|| !harness.fake.inputs().is_empty(), Duration::from_secs(5)).await,
        "持票的输入应到达运行时"
    );
    assert_eq!(
        harness.fake.inputs(),
        vec![(
            "browser_mouse_down".to_owned(),
            json!({ "button": "right" })
        )]
    );

    // 交还之后旧 holder 的输入又被拒。
    let (status, body) = harness
        .send_json(
            &take_url(workspace),
            json!({ "holder": "h1", "action": "release" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "held": false }));
    socket
        .send(Message::Text(
            json!({ "type": "input_mouse", "eventType": "mouseMoved", "x": 1, "y": 2 })
                .to_string()
                .into(),
        ))
        .await
        .expect("发移动");
    let error = next_text(&mut socket, Duration::from_secs(5))
        .await
        .expect("拒绝消息");
    assert_eq!(error["code"], json!("browser_input_not_held"));
    assert_eq!(harness.fake.inputs().len(), 1, "交还之后不该再有输入");

    drop(socket);
    server.abort();
}

/// 观看票据不是可选的：缺失 / 篡改都在升级前就 401（不在 WS 打开后才说不让看）。
#[tokio::test]
async fn a_bad_ticket_is_refused_before_the_upgrade() {
    let harness = Harness::running();
    let workspace = harness.workspace().await;
    let (addr, server) = harness.serve().await;

    for query in ["", "ticket=not-a-ticket", "ticket=abc.deadbeef"] {
        let refused = connect(addr, &Harness::path(workspace, query)).await;
        let Err(error) = refused else {
            panic!("{query} 不该升级成功");
        };
        let response = match error {
            tokio_tungstenite::tungstenite::Error::Http(response) => response,
            other => panic!("应当是 HTTP 拒绝，而不是 {other}"),
        };
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED.as_u16());
    }

    // 别人的工作区：票据绑定的 workspace 不匹配 → 404（不泄露存在性）。
    let ticket = harness.ticket(WorkspaceId::now());
    let error = connect(addr, &Harness::path(workspace, &format!("ticket={ticket}")))
        .await
        .expect_err("别的工区不该能看");
    assert!(matches!(
        error,
        tokio_tungstenite::tungstenite::Error::Http(ref response)
            if response.status() == StatusCode::NOT_FOUND.as_u16()
    ));

    server.abort();
}

/// 截图兜底：与 WS 共用帧缓存（同一 TTL 内回同一帧，不重复截图）；没开时是
/// 确定性的 `{"state":"idle"}`，而不是 5xx。
#[tokio::test]
async fn the_screenshot_fallback_shares_the_frame_cache() {
    let harness = Harness::running();
    let workspace = harness.workspace().await;

    let (status, first) = harness.send_json(&shot_url(workspace), json!({})).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    assert_eq!(first["type"], json!("frame"));
    assert_eq!(first["metadata"]["deviceWidth"], json!(640));
    let (status, second) = harness.send_json(&shot_url(workspace), json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(second["seq"], first["seq"], "TTL 内复用同一帧");
    assert_eq!(second["data"], first["data"]);
    assert_eq!(
        harness.fake.screenshots.load(Ordering::SeqCst),
        1,
        "缓存命中不该再截图"
    );

    // 没开的浏览器：轮询不该有副作用（不拉起浏览器），回 idle。
    let idle = Harness::idle();
    let workspace = idle.workspace().await;
    let (status, body) = idle.send_json(&shot_url(workspace), json!({})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "state": "idle" }));
    assert_eq!(idle.fake.screenshots.load(Ordering::SeqCst), 0);
}

/// 断开一条观看连接时，它持有的租约立刻放掉（不等 60 秒超时）。
#[tokio::test]
async fn closing_the_stream_releases_the_watch_hold() {
    let harness = Harness::running();
    let workspace = harness.workspace().await;
    let (addr, server) = harness.serve().await;
    let (status, body) = harness
        .send_json(
            &take_url(workspace),
            json!({ "holder": "h1", "action": "take" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(harness.state.browser_lease.is_holder(workspace, "h1"));

    let ticket = harness.ticket(workspace);
    let mut socket = connect(
        addr,
        &Harness::path(workspace, &format!("ticket={ticket}&holder=h1")),
    )
    .await
    .expect("WS 升级");
    let _first = next_text(&mut socket, Duration::from_secs(5))
        .await
        .expect("首帧");
    drop(socket);

    assert!(
        wait_until(
            || !harness.state.browser_lease.is_holder(workspace, "h1"),
            Duration::from_secs(5)
        )
        .await,
        "断开后租约应立刻释放"
    );
    server.abort();
}

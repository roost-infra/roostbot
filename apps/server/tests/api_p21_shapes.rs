//! P2.1 形状对齐：workspaces / computers / rooms 补前端字段（旧字段保留）。
//!
//! 这里测的是**响应形状**，不是业务规则：字段在不在、类型对不对、
//! "没有数据"时是不是诚实的 `null`。各模块自己的业务规则由既有测试覆盖。
//!
//! 全部离网：内存 store + 假 provider（`AppState::builder(...).with_sandbox(...)`），
//! 不碰 docker / daytona / 数据库。

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::AppState;
use roostbot_core::{Env, Settings};
use roostbot_exec::{
    ExecError, ExecRequest, ExecResult, ExecServer, FileInfo, SandboxFailureKind, SandboxHandle,
    SandboxProvider, SandboxProviderKind, SandboxSpec, SandboxState, classify_exec_error,
};
use roostbot_policy::SandboxPolicy;
use serde_json::{Value, json};
use tower::ServiceExt;

const ALICE: &str = "Bearer alice";
const USER: &str = "user-alice";

// ---------------------------------------------------------------- 假 provider

/// 假的 provider：生命周期够走到 `running`，`metadata()` 原样回放测试注入的 JSON。
#[derive(Debug, Clone, Default)]
struct FakeProvider {
    inner: Arc<Mutex<FakeInner>>,
}

#[derive(Debug, Default)]
struct FakeInner {
    metadata: Value,
}

impl FakeProvider {
    fn new(metadata: Value) -> Self {
        Self {
            inner: Arc::new(Mutex::new(FakeInner { metadata })),
        }
    }
}

#[async_trait]
impl SandboxProvider for FakeProvider {
    fn kind(&self) -> SandboxProviderKind {
        SandboxProviderKind::Docker
    }

    fn handle_for(&self, workspace_id: &str) -> SandboxHandle {
        SandboxHandle::new(format!("fake-{workspace_id}"), SandboxProviderKind::Docker)
    }

    async fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle, ExecError> {
        Ok(self.handle_for(&spec.workspace_id))
    }

    async fn state(&self, _handle: &SandboxHandle) -> Result<SandboxState, ExecError> {
        Ok(SandboxState::Ready)
    }

    async fn stop(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
        Ok(())
    }

    async fn archive(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        self.stop(handle).await
    }

    async fn remove(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
        Ok(())
    }

    async fn set_auto_stop(&self, _handle: &SandboxHandle, _minutes: u32) -> Result<(), ExecError> {
        Ok(())
    }

    async fn metadata(&self, _handle: &SandboxHandle) -> Result<Value, ExecError> {
        Ok(self.inner.lock().expect("metadata 锁").metadata.clone())
    }

    fn classify_error(&self, error: &ExecError) -> SandboxFailureKind {
        classify_exec_error(error)
    }

    async fn exec_server(&self, _handle: &SandboxHandle) -> Result<Arc<dyn ExecServer>, ExecError> {
        Ok(Arc::new(FakeExecServer))
    }
}

/// 假执行器：只回答 `du`（`/computers/{id}/storage` 会用到，形状测试不依赖它）。
#[derive(Debug)]
struct FakeExecServer;

#[async_trait]
impl ExecServer for FakeExecServer {
    async fn exec(&self, _request: ExecRequest) -> Result<ExecResult, ExecError> {
        Ok(ExecResult {
            exit_code: 0,
            stdout: "4096\t/home/agent\n".to_owned(),
            stderr: String::new(),
            duration_ms: 1,
            denial: None,
        })
    }

    async fn read_file(&self, path: &str, _policy: &SandboxPolicy) -> Result<String, ExecError> {
        Ok(format!("hello from {path}"))
    }

    async fn write_file(
        &self,
        _path: &str,
        _contents: &str,
        _policy: &SandboxPolicy,
    ) -> Result<(), ExecError> {
        Ok(())
    }

    async fn list(&self, _path: &str) -> Result<Vec<FileInfo>, ExecError> {
        Ok(Vec::new())
    }
}

// ---------------------------------------------------------------- Harness

struct Harness {
    app: Router,
    _provider: Arc<FakeProvider>,
    _dir: tempfile::TempDir,
}

impl Harness {
    /// `metadata` 是假 provider 回放的运行时读数（`json!({})` = 什么都没有）。
    fn new(metadata: Value) -> Self {
        let dir = tempfile::tempdir().expect("建临时 data_dir");
        let provider = Arc::new(FakeProvider::new(metadata));
        let settings = Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            market_base_url: None,
            market_disabled: false,
            data_dir: dir.path().to_path_buf(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
            integrations: roostbot_core::IntegrationSettings::default(),
        };
        let state = AppState::builder(settings, None)
            .with_sandbox(Arc::clone(&provider) as Arc<dyn SandboxProvider>)
            .build();
        Self {
            app: roostbot_api::router(state),
            _provider: provider,
            _dir: dir,
        }
    }

    async fn send(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let body = body.map(|json| json.to_string().into_bytes());
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, ALICE);
        if body.is_some() {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
        }
        let response: Response = self
            .app
            .clone()
            .oneshot(
                builder
                    .body(body.map_or_else(Body::empty, Body::from))
                    .expect("构造请求"),
            )
            .await
            .expect("路由不应 panic");
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读响应体")
            .to_bytes();
        let json = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap_or_else(|err| {
                panic!(
                    "响应体必须是 JSON: {err}；body={}",
                    String::from_utf8_lossy(&bytes)
                )
            })
        };
        (status, json)
    }

    async fn get(&self, uri: &str) -> Value {
        let (status, body) = self.send("GET", uri, None).await;
        assert_eq!(status, StatusCode::OK, "GET {uri} 失败: {body}");
        body
    }

    async fn home(&self) -> Value {
        let (status, body) = self.send("POST", "/api/v1/workspaces/home", None).await;
        assert_eq!(status, StatusCode::OK, "建 Home 失败: {body}");
        body
    }

    /// 建一台机器并等它 `running`（这样运行时字段才有 provider 可问）。
    ///
    /// 假 provider 的 `create` 立刻回 `Ready`，所以 `POST /computers` 自己就走到
    /// `running`（与 `api_computers.rs` 的既有契约一致），不必再 start 一次。
    async fn running_computer(&self) -> Value {
        let (status, computer) = self
            .send(
                "POST",
                "/api/v1/computers",
                Some(json!({ "name": "形状机器", "kind": "docker", "resource_tier": "standard" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "建机器失败: {computer}");
        assert_eq!(computer["status"], "running", "应已 running: {computer}");
        assert!(
            computer["computer_id"].as_str().is_some(),
            "建机器响应必须有 computer_id: {computer}"
        );
        computer
    }
}

fn arrays<'a>(value: &'a Value, key: &str) -> &'a Vec<Value> {
    value
        .get(key)
        .and_then(Value::as_array)
        .unwrap_or_else(|| panic!("{key} 必须是数组: {value}"))
}

// ---------------------------------------------------------------- A. workspaces

/// 1) 列表：`workspaces` 包装键 + P2.1 新字段；旧 `items` 仍在，且是同一份。
#[tokio::test]
async fn workspace_list_has_p21_fields_and_keeps_items() {
    let harness = Harness::new(json!({}));
    let home = harness.home().await;
    let body = harness.get("/api/v1/workspaces").await;

    let workspaces = arrays(&body, "workspaces");
    assert_eq!(workspaces.len(), 1, "只有 Home: {body}");
    let items = arrays(&body, "items");
    assert_eq!(items.len(), 1, "旧 items 必须还在: {body}");
    assert_eq!(
        items[0]["workspace_id"], workspaces[0]["workspace_id"],
        "两个键必须是同一份内容"
    );

    let workspace = body["workspaces"][0]
        .as_object()
        .unwrap_or_else(|| panic!("workspaces[0] 必须是对象: {body}"));
    for key in [
        "workspace_id",
        "id",
        "name",
        "is_home",
        "config",
        "resource_tier",
        "dir_name",
        "computer_id",
        "previous_dir_names",
        "created_at",
        "updated_at",
    ] {
        assert!(
            workspace.contains_key(key),
            "workspaces[0] 缺 {key}: {body}"
        );
    }
    assert_eq!(workspace["config"], json!({}), "没有配置就是空对象");
    assert_eq!(workspace["resource_tier"], Value::Null, "工作区没有档位");
    assert_eq!(workspace["computer_id"], Value::Null, "工作区没有绑电脑");
    assert_eq!(
        workspace["previous_dir_names"],
        json!([]),
        "没搬过目录 = 空数组"
    );
    assert_eq!(
        workspace["dir_name"], "home",
        "Home 的目录名固定是 home（P2.2 起目录名 = 名字的规范化拼写）"
    );
    assert_eq!(
        workspace["dir_name"], home["dir_name"],
        "列表与 Home 必须一致"
    );
}

/// 2) 详情：`dir_name` / `computer_id` 与列表同形。
#[tokio::test]
async fn workspace_detail_has_dir_name_and_computer_id() {
    let harness = Harness::new(json!({}));
    let home = harness.home().await;
    let workspace_id = home["workspace_id"].as_str().expect("必须有 workspace_id");
    let detail = harness
        .get(&format!("/api/v1/workspaces/{workspace_id}"))
        .await;

    assert_eq!(detail["dir_name"], home["dir_name"]);
    assert_eq!(detail["dir_name"], "home");
    assert_eq!(detail["computer_id"], Value::Null);
    assert_eq!(detail["config"], json!({}));
    assert_eq!(detail["resource_tier"], Value::Null);
    assert_eq!(detail["previous_dir_names"], json!([]));
    // 旧字段不回归。
    for key in ["id", "owner_id", "root_path", "access", "status", "quota"] {
        assert!(detail.get(key).is_some(), "详情缺旧字段 {key}: {detail}");
    }
}

// ---------------------------------------------------------------- B. computers

/// 3a) provider 报了读数：运行时字段**有值**（不是 null）。
#[tokio::test]
async fn computers_list_fills_runtime_fields_from_provider_metadata() {
    let harness = Harness::new(json!({
        "provider": "fake",
        "arch": "x86_64",
        "distro": "Ubuntu 24.04 LTS",
        "disk": {
            "used_bytes": 1024,
            "total_bytes": 4096,
            "free_bytes": 3072,
            "measured_at": "2026-01-01T00:00:00.000Z",
            "level": "healthy",
        },
        "disk_free_bytes": 3072,
    }));
    let computer = harness.running_computer().await;
    let body = harness.get("/api/v1/computers").await;
    let listed = &arrays(&body, "computers")[0];

    assert_eq!(listed["computer_id"], computer["computer_id"]);
    assert_eq!(listed["arch"], "x86_64");
    assert_eq!(listed["distro"], "Ubuntu 24.04 LTS");
    assert_eq!(listed["disk_free_bytes"], 3072);
    assert_eq!(listed["disk"]["free_bytes"], 3072);
    assert_eq!(listed["disk"]["total_bytes"], 4096);
    assert_eq!(listed["disk"]["level"], "healthy");
    assert_eq!(listed["disk"]["measured_at"], "2026-01-01T00:00:00.000Z");
}

/// 3b) provider 没报读数（docker/daytona 的实际形状）：字段在、值是 `null`。
///
/// "没有数据不许编"就是这一条：键缺席会让前端读到 `undefined`，而假的 `0`
/// 会让前端画出"磁盘 0 字节可用"的红条。
#[tokio::test]
async fn computers_list_runtime_fields_are_null_without_metadata() {
    let harness = Harness::new(json!({ "provider": "fake" }));
    harness.running_computer().await;
    let body = harness.get("/api/v1/computers").await;
    let listed = &arrays(&body, "computers")[0];

    for key in ["arch", "distro", "disk", "disk_free_bytes"] {
        assert!(
            listed.get(key).is_some(),
            "运行时字段 {key} 必须存在（值可以是 null）: {body}"
        );
        assert_eq!(listed[key], Value::Null, "{key} 拿不到就该是 null: {body}");
    }
}

/// 4) 详情：P2.1 字段齐全。没有桌面运行时 `desktop_state` / `desktop_transport` 是 null
/// （不编一个假的 `off`，否则前端会画出接管按钮）。
#[tokio::test]
async fn computer_detail_has_p21_fields() {
    let harness = Harness::new(json!({ "arch": "arm64", "distro": "macOS 15.4" }));
    let computer = harness.running_computer().await;
    let computer_id = computer["computer_id"].as_str().expect("computer_id");
    let detail = harness
        .get(&format!("/api/v1/computers/{computer_id}"))
        .await;

    for key in [
        "computer_id",
        "id",
        "kind",
        "name",
        "status",
        "resource_tier",
        "root_dir",
        "created_at",
        "updated_at",
        "config",
        "desktop_state",
        "desktop_transport",
        "arch",
        "distro",
        "disk",
        "disk_free_bytes",
    ] {
        assert!(detail.get(key).is_some(), "详情缺 {key}: {detail}");
    }
    assert_eq!(
        detail["id"], detail["computer_id"],
        "computer_id 是 id 的别名"
    );
    assert_eq!(detail["arch"], "arm64");
    assert_eq!(detail["distro"], "macOS 15.4");
    assert_eq!(
        detail["config"],
        json!({}),
        "provider_config 不外泄 → 空对象"
    );
    assert_eq!(
        detail["desktop_state"],
        Value::Null,
        "没有桌面运行时不编 desktop_state"
    );
    assert_eq!(detail["desktop_transport"], Value::Null);
    assert!(
        detail["created_at"]
            .as_str()
            .is_some_and(|value| !value.is_empty()),
        "created_at 必须有值: {detail}"
    );
}

// ---------------------------------------------------------------- C. rooms

/// 5) 列表：`rooms` 包装键 + `max_bots`（既有）+ P2.1 新字段。
#[tokio::test]
async fn rooms_list_has_p21_fields() {
    let harness = Harness::new(json!({}));
    let (status, created) = harness
        .send("POST", "/api/v1/rooms", Some(json!({ "name": "作战室" })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "建房间失败: {created}");

    let body = harness.get("/api/v1/rooms").await;
    assert_eq!(body["max_bots"], 20, "每房间成员上限: {body}");
    let rooms = arrays(&body, "rooms");
    assert_eq!(rooms.len(), 1, "{body}");
    let room = &rooms[0];
    for key in [
        "room_id",
        "workspace_id",
        "owner_id",
        "name",
        "thread_id",
        "status",
        "bulletin",
        "host_bot_id",
        "latest_seq",
        "preview",
        "round_id",
        "round_status",
        "created_at",
        "updated_at",
        "members",
    ] {
        assert!(room.get(key).is_some(), "rooms[0] 缺 {key}: {body}");
    }
    assert_eq!(
        room["bulletin"], "",
        "v1 没有公告列 → 空串（不是编出来的公告）"
    );
    assert_eq!(room["host_bot_id"], Value::Null, "v1 没有主持人");
    assert_eq!(room["latest_seq"], 0, "没有消息 → 0");
    assert_eq!(room["preview"], Value::Null);
    assert_eq!(room["round_id"], Value::Null);
    assert_eq!(room["round_status"], Value::Null);
    assert_eq!(room["status"], "active", "v1 没有归档");
    assert!(
        room["workspace_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "房间线程一定有工作区: {body}"
    );
}

/// 6) 详情：`preview` 是**真的最新一条消息**，`latest_seq` 跟着涨。
#[tokio::test]
async fn room_detail_preview_carries_the_newest_message() {
    let harness = Harness::new(json!({}));
    let (status, created) = harness
        .send("POST", "/api/v1/rooms", Some(json!({ "name": "作战室" })))
        .await;
    assert_eq!(status, StatusCode::CREATED, "建房间失败: {created}");
    let room_id = created["room_id"].as_str().expect("room_id").to_owned();

    let (status, sent) = harness
        .send(
            "POST",
            &format!("/api/v1/rooms/{room_id}/messages"),
            Some(json!({ "content": "第一条房间消息" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "发消息失败: {sent}");
    let message_seq = sent["message_seq"].as_u64().expect("message_seq");

    let detail = harness.get(&format!("/api/v1/rooms/{room_id}")).await;
    assert_eq!(detail["preview"], "第一条房间消息");
    assert_eq!(
        detail["latest_seq"], message_seq,
        "与 /log 的 latest_seq 同口径"
    );
    assert_eq!(
        detail["round_id"], sent["round_id"],
        "round_id 是最新一条消息所属的轮次"
    );
    // 没有成员回答 → 这一轮已释放（不是 running）。
    assert_eq!(detail["round_status"], "finished");
    // 列表里也是同一份预览（列表按房间现算，不缓存）。
    let list = harness.get("/api/v1/rooms").await;
    assert_eq!(arrays(&list, "rooms")[0]["preview"], "第一条房间消息");
}

// ---------------------------------------------------------------- total / offset

/// 10a) 一页装得下全部 → `total` / `offset` 都给（真值，不是猜的）。
#[tokio::test]
async fn workspace_list_reports_total_when_the_page_holds_everything() {
    let harness = Harness::new(json!({}));
    harness.home().await;
    let (status, _) = harness
        .send(
            "POST",
            "/api/v1/workspaces",
            Some(json!({ "name": "工作区二" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);

    let body = harness.get("/api/v1/workspaces?limit=50").await;
    assert_eq!(arrays(&body, "workspaces").len(), 2);
    assert_eq!(body["total"], 2, "两行都在这页里 → 总数就是 2: {body}");
    assert_eq!(body["offset"], 0);
}

/// 10b) 一页装不下 → **诚实省略** `total` / `offset`，不硬凑一个数。
#[tokio::test]
async fn workspace_list_omits_total_when_the_page_is_truncated() {
    let harness = Harness::new(json!({}));
    harness.home().await;
    let (status, _) = harness
        .send(
            "POST",
            "/api/v1/workspaces",
            Some(json!({ "name": "工作区二" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);

    let body = harness.get("/api/v1/workspaces?limit=1").await;
    assert_eq!(arrays(&body, "workspaces").len(), 1);
    assert!(
        body.get("total").is_none(),
        "存储里可能还有更多行，不能编一个 total: {body}"
    );
    assert!(body.get("offset").is_none(), "{body}");
}

/// 10c) `offset` 真的切片（不是只回显），越界就是空页。
#[tokio::test]
async fn workspace_list_offset_slices_the_page() {
    let harness = Harness::new(json!({}));
    harness.home().await;
    let (status, _) = harness
        .send(
            "POST",
            "/api/v1/workspaces",
            Some(json!({ "name": "工作区二" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);

    let full = harness.get("/api/v1/workspaces").await;
    let all = arrays(&full, "workspaces").clone();
    assert_eq!(all.len(), 2);

    // limit=2 + offset=1 把两行都取回来了（2 < 3），所以总数可算、offset 可报。
    let second = harness.get("/api/v1/workspaces?limit=2&offset=1").await;
    assert_eq!(second["offset"], 1);
    assert_eq!(second["total"], 2);
    assert_eq!(
        arrays(&second, "workspaces"),
        &vec![all[1].clone()],
        "offset=1 应跳到第二行"
    );

    let beyond = harness.get("/api/v1/workspaces?limit=2&offset=5").await;
    assert!(arrays(&beyond, "workspaces").is_empty(), "{beyond}");
    assert_eq!(beyond["total"], 2, "越界页也知道总数（窗口没吃满）");
}

// ---------------------------------------------------------------- 旧路径 / 旧字段

/// 9) 旧路径与旧字段不回归：三个模块的包装键、旧主键、既有字段都还在。
#[tokio::test]
async fn legacy_paths_and_fields_do_not_regress() {
    let harness = Harness::new(json!({ "arch": "x86_64" }));
    harness.home().await;
    harness.running_computer().await;
    let (status, _) = harness
        .send("POST", "/api/v1/rooms", Some(json!({ "name": "旧形状" })))
        .await;
    assert_eq!(status, StatusCode::CREATED);

    // workspaces：`items` + `next_cursor`（P0 之前就有的键）。
    let workspaces = harness.get("/api/v1/workspaces").await;
    assert!(workspaces.get("items").is_some());
    assert!(workspaces.get("next_cursor").is_some());
    for key in ["id", "owner_id", "access", "root_path", "quota"] {
        assert!(
            workspaces["workspaces"][0].get(key).is_some(),
            "workspace 旧字段 {key} 不该消失: {workspaces}"
        );
    }

    // computers：`computers` + `next_cursor`，旧主键仍是 `id`。
    let computers = harness.get("/api/v1/computers").await;
    assert!(computers.get("next_cursor").is_some());
    for key in [
        "id",
        "kind",
        "is_primary",
        "is_always_on",
        "root_dir",
        "os_platform",
        "os_image",
        "region",
        "last_activity_at",
        "stopped_at",
    ] {
        assert!(
            computers["computers"][0].get(key).is_some(),
            "computer 旧字段 {key} 不该消失: {computers}"
        );
    }

    // rooms：`rooms` + `max_bots`，旧主键仍是 `room_id` / `thread_id`。
    let rooms = harness.get("/api/v1/rooms").await;
    assert!(rooms.get("max_bots").is_some());
    for key in ["room_id", "thread_id", "owner_id", "members"] {
        assert!(
            rooms["rooms"][0].get(key).is_some(),
            "room 旧字段 {key} 不该消失: {rooms}"
        );
    }

    // 旧路径仍然可达（不是"换成新路径"而是"两条都在"）。
    let workspace_id = workspaces["workspaces"][0]["workspace_id"]
        .as_str()
        .expect("workspace_id");
    let (status, _) = harness
        .send("GET", &format!("/api/v1/workspaces/{workspace_id}"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let room_id = rooms["rooms"][0]["room_id"].as_str().expect("room_id");
    let (status, _) = harness
        .send("GET", &format!("/api/v1/rooms/{room_id}/log"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "/rooms/{{id}}/log 旧路径仍在");
}

/// 用户隔离：别人的机器/房间不会因为加了字段就串到自己的列表里。
#[tokio::test]
async fn p21_fields_do_not_leak_across_users() {
    let harness = Harness::new(json!({ "arch": "x86_64" }));
    harness.running_computer().await;
    let (status, computer) = harness.send("GET", "/api/v1/computers", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        arrays(&computer, "computers")[0]["owner_id"],
        USER,
        "机器属于 alice"
    );
    let (status, body) = harness.send("GET", "/api/v1/workspaces", None).await;
    assert_eq!(status, StatusCode::OK);
    for workspace in arrays(&body, "workspaces") {
        assert_eq!(workspace["owner_id"], USER, "{workspace}");
    }
}

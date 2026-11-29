//! 批次 6b 的契约测试：**bot 身份层**（对齐 dsalpha `112_bots_rooms.py`）。
//!
//! 覆盖的验收路径：
//! - `POST/PATCH/GET /bots` 的新字段与 PATCH 的三重语义
//!   （缺省 = 不改，`null` = 清空/恢复默认，值 = 改）；
//! - 线程的 `bot_id`（issue #61）：**只有** `POST /threads` 显式带 `bot_id`
//!   （Bot 卡片 / `/chat?bot=`）才绑定；普通新建对话保持 generic，不落到工作区
//!   默认 analyst，也不懒创建 Home CoS。已带身份的线程在 bot 被删后仍按地方默认
//!   改绑；legacy 线程不会被"首次使用"静默盖章；
//! - `paused` 的 bot：发送 409 `bot_paused`，但线程/历史仍然 200；
//! - 模型优先级：`PATCH /bots` 改的 model **下一回合生效**（用假工厂断言拿到的是
//!   哪个 key），且不写回线程设置。
//!
//! 全部离网：`AppState::builder` 注入内存存储、临时 `data_dir`、进程内 echo 模型
//! 与一个记录 key 的假工厂。

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_agent::model::{Model, ModelError};
use roostbot_api::catalog::ResolvedModel;
use roostbot_api::demo_model::EchoModel;
use roostbot_api::{AppState, ModelCatalog, ModelFactory};
use roostbot_core::{Env, Settings, ThreadId, WorkspaceId};
use roostbot_protocol::TurnStatus;
use roostbot_protocol::item::ThreadSettings;
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const ALICE: &str = "alice-6b";
const BOB: &str = "bob-6b";

/// 模型目录：两个 tier 0 的本地模型，默认 `m1`。
const CATALOG: &str = r#"
{
  "default": "m1",
  "providers": {"local": {"base_url": "", "api_key_env": "UNUSED"}},
  "models": [
    {"key":"m1","display_name":"M1","provider":"local","model_id":"m1",
     "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]},
    {"key":"m2","display_name":"M2","provider":"local","model_id":"m2",
     "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]}
  ]
}
"#;

/// 记录"这一次构造的是哪个模型 key"的工厂（测试断言模型优先级的唯一手段）。
#[derive(Debug)]
struct RecordingFactory {
    seen: Arc<Mutex<Vec<String>>>,
}

impl ModelFactory for RecordingFactory {
    fn build(&self, resolved: &ResolvedModel) -> Result<Arc<dyn Model>, ModelError> {
        self.seen
            .lock()
            .expect("记录锁未被毒化")
            .push(resolved.key.clone());
        Ok(Arc::new(EchoModel))
    }
}

struct Harness {
    app: Router,
    state: AppState,
    /// 只为了在测试期间保活临时目录（字段本身不读）。
    #[allow(dead_code)]
    data_dir: tempfile::TempDir,
    seen_models: Arc<Mutex<Vec<String>>>,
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
        let seen_models: Arc<Mutex<Vec<String>>> = Arc::default();
        let catalog = Arc::new(ModelCatalog::from_json(CATALOG).expect("测试目录应合法"));
        let state = AppState::builder(settings, None)
            .with_catalog(catalog)
            .with_model_factory(Arc::new(RecordingFactory {
                seen: seen_models.clone(),
            }))
            .build();
        let app = roostbot_api::router(state.clone());
        Self {
            app,
            state,
            data_dir,
            seen_models,
        }
    }

    async fn send(&self, method: Method, uri: &str, user: &str, body: Option<Value>) -> Response {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {user}"));
        let body = if let Some(body) = body {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        } else {
            Body::empty()
        };
        self.app
            .clone()
            .oneshot(builder.body(body).expect("构造请求"))
            .await
            .expect("路由不应 panic")
    }

    /// 发消息（`POST /threads/{id}/messages`），返回状态码与响应体。
    async fn send_message(&self, user: &str, thread_id: ThreadId) -> (StatusCode, Value) {
        let response = self
            .send(
                Method::POST,
                &format!("/api/v1/threads/{thread_id}/messages"),
                user,
                Some(json!({ "message": "你好" })),
            )
            .await;
        let status = response.status();
        (status, body_json(response).await)
    }

    async fn create_workspace(&self, user: &str, name: &str) -> WorkspaceId {
        let response = self
            .send(
                Method::POST,
                "/api/v1/workspaces",
                user,
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(response.status(), StatusCode::CREATED, "建工作区应 201");
        let json = body_json(response).await;
        json["workspace_id"]
            .as_str()
            .or_else(|| json["id"].as_str())
            .expect("workspace id")
            .parse()
            .expect("workspace id 是 UUID")
    }

    async fn create_bot(&self, user: &str, body: Value) -> Value {
        let response = self
            .send(Method::POST, "/api/v1/bots", user, Some(body))
            .await;
        assert_eq!(response.status(), StatusCode::CREATED, "建 bot 应 201");
        body_json(response).await
    }

    async fn patch_bot(&self, user: &str, bot_id: &str, body: Value) -> (StatusCode, Value) {
        let response = self
            .send(
                Method::PATCH,
                &format!("/api/v1/bots/{bot_id}"),
                user,
                Some(body),
            )
            .await;
        let status = response.status();
        (status, body_json(response).await)
    }

    async fn get_thread(&self, user: &str, thread_id: ThreadId) -> (StatusCode, Value) {
        let response = self
            .send(
                Method::GET,
                &format!("/api/v1/threads/{thread_id}"),
                user,
                None,
            )
            .await;
        let status = response.status();
        (status, body_json(response).await)
    }

    async fn list_bots(&self, user: &str) -> Vec<Value> {
        let response = self.send(Method::GET, "/api/v1/bots", user, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        let json = body_json(response).await;
        json["bots"].as_array().cloned().expect("bots 是数组")
    }

    /// 直接落一条**不带身份**的线程（用于 legacy / generic 路径）。
    async fn seed_thread(&self, user: &str, workspace_id: WorkspaceId) -> ThreadId {
        self.seed_thread_with_bot(user, workspace_id, None).await
    }

    /// 直接落一条线程；`bot_id` 是显式身份（模拟 Bot 卡片入口建出来的行）。
    async fn seed_thread_with_bot(
        &self,
        user: &str,
        workspace_id: WorkspaceId,
        bot_id: Option<Uuid>,
    ) -> ThreadId {
        let thread_id = ThreadId::now();
        self.state
            .stores
            .thread
            .create(
                roostbot_protocol::Thread {
                    id: thread_id,
                    workspace_id,
                    title: None,
                    parent_thread_id: None,
                    bot_id: bot_id.map(roostbot_core::BotId::from_uuid),
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                // 与 `auth.rs` 的派生一致：HTTP 面的 owner 是 `user-<token>`。
                &format!("user-{user}"),
            )
            .await
            .expect("落线程");
        thread_id
    }

    /// `POST /threads`（HTTP 面），返回 201 响应体。
    async fn create_thread(
        &self,
        user: &str,
        workspace_id: WorkspaceId,
        bot_id: Option<Uuid>,
    ) -> Value {
        let mut body = json!({
            "workspace_id": workspace_id.to_string(),
            "title": "新对话",
        });
        if let Some(bot_id) = bot_id {
            body["bot_id"] = json!(bot_id.to_string());
        }
        let response = self
            .send(Method::POST, "/api/v1/threads", user, Some(body))
            .await;
        assert_eq!(response.status(), StatusCode::CREATED, "建线程应 201");
        body_json(response).await
    }

    /// 线程行上的身份（存储是真相；HTTP 面也会回显，见 `get_thread`）。
    async fn thread_bot(&self, thread_id: ThreadId) -> Option<Uuid> {
        self.state
            .stores
            .thread
            .load(thread_id)
            .await
            .expect("线程应存在")
            .thread
            .expect("线程行应存在")
            .bot_id
            .map(|bot_id| bot_id.as_uuid())
    }

    /// 用户的 Home 工作区 id（`GET /workspaces/home` 幂等）。
    async fn home_workspace_id(&self, user: &str) -> WorkspaceId {
        let response = self
            .send(Method::GET, "/api/v1/workspaces/home", user, None)
            .await;
        assert_eq!(response.status(), StatusCode::OK);
        let json = body_json(response).await;
        json["id"].as_str().expect("home id").parse().expect("UUID")
    }

    /// 等到这条线程上没有在跑的回合：同一线程的第二次发送会被 409
    /// `turn_in_progress` 挡住，而回合在后台跑，所以测试必须先等它收尾。
    async fn wait_idle(&self, thread_id: ThreadId) {
        for _ in 0..500 {
            let stored = self
                .state
                .stores
                .thread
                .load(thread_id)
                .await
                .expect("线程应存在");
            let running = stored
                .turns
                .iter()
                .any(|turn| turn.status == TurnStatus::Running);
            if !running {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("回合没有在 5 秒内收尾");
    }

    fn taken_models(&self) -> Vec<String> {
        self.seen_models.lock().expect("记录锁未被毒化").clone()
    }
}

async fn body_json(response: Response) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("读响应体")
        .to_bytes();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

fn bot_id_of(view: &Value) -> Uuid {
    view["bot_id"]
        .as_str()
        .expect("bot_id")
        .parse()
        .expect("bot_id 是 UUID")
}

/// `GET /threads/{id}` 里所有 `system_message` 的正文（按 seq 顺序）。
fn system_messages(view: &Value) -> Vec<String> {
    view["items"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter(|item| item["type"].as_str() == Some("system_message"))
                .filter_map(|item| item["text"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// **会话级** system 的正文：排除每回合的 `[System context update]` 时间戳
/// （issue #188）。头部不变量（只写一次、不因身份变化以外的原因追加）只看这一层。
fn session_systems(view: &Value) -> Vec<String> {
    system_messages(view)
        .into_iter()
        .filter(|text| !text.starts_with(roostbot_api::runtime_context::STAMP_MARKER))
        .collect()
}

/// 每回合的 `[System context update]` 时间戳（按 seq 顺序）。
fn turn_stamps(view: &Value) -> Vec<String> {
    system_messages(view)
        .into_iter()
        .filter(|text| text.starts_with(roostbot_api::runtime_context::STAMP_MARKER))
        .collect()
}

// ------------------------------------------------------------------ 表与视图

/// 建 bot 时的新字段全部落库、全部回显；响应里没有内部列。
#[tokio::test]
async fn create_and_read_bot_carries_the_identity_fields() {
    let harness = Harness::new();
    let view = harness
        .create_bot(
            ALICE,
            json!({
                "name": "交易分析师",
                "persona": "你只做风控",
                "avatar": {"emoji": "🧮"},
                "provider": "local",
                "model": "m1",
                "skills": ["memo", "market"],
                "tools_allow": ["read_file"],
                "tools_deny": ["write_file"],
                "approval": "edits",
                "memory_scopes": ["workspace", "user"],
            }),
        )
        .await;

    assert_eq!(view["name"], "交易分析师");
    assert_eq!(view["persona"], "你只做风控");
    assert_eq!(view["avatar"], json!({"emoji": "🧮"}));
    assert_eq!(view["provider"], "local");
    assert_eq!(view["model"], "m1");
    assert_eq!(view["skills"], json!(["memo", "market"]));
    assert_eq!(view["tools_allow"], json!(["read_file"]));
    assert_eq!(view["tools_deny"], json!(["write_file"]));
    assert_eq!(view["approval"], "edits");
    assert_eq!(view["memory_scopes"], json!(["workspace", "user"]));
    assert_eq!(view["status"], "active");
    assert_eq!(view["role"], "analyst");
    // `user_id` 是鉴权层派生的（`user-<token>`），`created_by` 与它一致 = 用户手建。
    assert_eq!(
        view["created_by"], view["user_id"],
        "用户手建的 bot 记在自己名下"
    );
    assert!(
        view["user_id"]
            .as_str()
            .is_some_and(|user_id| user_id.ends_with(ALICE)),
        "user_id 来自鉴权"
    );
    // Home 的 bot 也有归属：省略 workspace_id 时落在用户的 Home。
    let workspace_id = view["workspace_id"].as_str().expect("workspace_id");
    assert_eq!(
        workspace_id,
        harness.home_workspace_id(ALICE).await.to_string(),
        "省略 workspace 时落在 Home"
    );

    // 响应里没有内部列（软删标记、密钥类字段）。
    for key in ["deleted_at", "password", "api_key", "token", "secret"] {
        assert!(view.get(key).is_none(), "响应不该包含内部列 {key}");
    }

    // 详情与列表带同一份字段。
    let detail = harness
        .send(
            Method::GET,
            &format!("/api/v1/bots/{}", bot_id_of(&view)),
            ALICE,
            None,
        )
        .await;
    assert_eq!(detail.status(), StatusCode::OK);
    let detail = body_json(detail).await;
    assert_eq!(detail["persona"], "你只做风控");
    assert_eq!(detail["approval"], "edits");

    let bots = harness.list_bots(ALICE).await;
    assert_eq!(bots.len(), 1);
    assert_eq!(bots[0]["bot_id"], view["bot_id"]);
    assert_eq!(bots[0]["tools_deny"], json!(["write_file"]));
}

/// PATCH 的三重语义：缺省 = 不改，`null` = 清空/恢复默认，值 = 改。
#[tokio::test]
async fn patch_bot_is_partial_with_three_way_semantics() {
    let harness = Harness::new();
    let created = harness
        .create_bot(
            ALICE,
            json!({
                "name": "待改",
                "persona": "旧语气",
                "provider": "local",
                "model": "m1",
                "tools_deny": ["write_file"],
                "approval": "edits",
                "memory_scopes": ["workspace", "user"],
            }),
        )
        .await;
    let bot_id = bot_id_of(&created);

    // 1) 缺省 = 不改：只改名字，其它字段原样。
    let (status, updated) = harness
        .patch_bot(ALICE, &bot_id.to_string(), json!({ "name": "改过名" }))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["name"], "改过名");
    assert_eq!(updated["persona"], "旧语气");
    assert_eq!(updated["model"], "m1");
    assert_eq!(updated["provider"], "local");
    assert_eq!(updated["approval"], "edits");
    assert_eq!(updated["tools_deny"], json!(["write_file"]));

    // 2) 值 = 改。
    let (status, updated) = harness
        .patch_bot(
            ALICE,
            &bot_id.to_string(),
            json!({ "approval": "full", "tools_deny": [], "persona": "新语气" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["approval"], "full");
    assert_eq!(updated["tools_deny"], json!([]));
    assert_eq!(updated["persona"], "新语气");

    // 3) `null` = 清空可空列 / 恢复默认。
    let (status, updated) = harness
        .patch_bot(
            ALICE,
            &bot_id.to_string(),
            json!({
                "model": null,
                "provider": null,
                "persona": null,
                "approval": null,
                "memory_scopes": null,
                "avatar": null,
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["model"], Value::Null, "null 清空模型");
    assert_eq!(updated["provider"], Value::Null);
    assert_eq!(updated["persona"], "", "persona 的 null 恢复默认空串");
    assert_eq!(updated["approval"], "ask", "approval 的 null 恢复 ask");
    assert_eq!(
        updated["memory_scopes"],
        json!(["workspace"]),
        "memory_scopes 的 null 恢复默认"
    );
    assert_eq!(updated["avatar"], json!({}), "avatar 的 null 恢复空对象");

    // 非法取值是 400，不是 500。
    let (status, detail) = harness
        .patch_bot(
            ALICE,
            &bot_id.to_string(),
            json!({ "approval": "sometimes" }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(detail["detail"]["code"], "invalid_approval");
}

/// 别人的 bot 一律 404（不区分"不存在"与"无权"）。
#[tokio::test]
async fn bots_are_owner_scoped() {
    let harness = Harness::new();
    let created = harness.create_bot(ALICE, json!({ "name": "私房" })).await;
    let bot_id = bot_id_of(&created);

    let response = harness
        .send(Method::GET, &format!("/api/v1/bots/{bot_id}"), BOB, None)
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(harness.list_bots(BOB).await.is_empty());
}

// ------------------------------------------------------------------ 线程身份

/// issue #61：Home 的普通新建对话（不带 `bot_id`）→ 线程无身份，不懒创建 CoS。
#[tokio::test]
async fn home_thread_without_a_bot_id_stays_generic() {
    let harness = Harness::new();
    let home = harness.home_workspace_id(ALICE).await;
    let created = harness.create_thread(ALICE, home, None).await;
    assert!(
        created["bot_id"].is_null(),
        "不带 bot_id 的新线程没有身份：{created}"
    );
    let thread_id: ThreadId = created["thread_id"]
        .as_str()
        .expect("thread_id")
        .parse()
        .expect("UUID");

    // 不预创建、也不因为普通新建对话懒创建 CoS。
    assert!(
        harness
            .list_bots(ALICE)
            .await
            .iter()
            .all(|bot| bot["role"] != "chief_of_staff"),
        "新建普通对话不该创建 CoS"
    );

    let (status, body) = harness.send_message(ALICE, thread_id).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body:?}");
    assert_eq!(
        harness.thread_bot(thread_id).await,
        None,
        "第一回合也不能静默盖章"
    );
    let (status, view) = harness.get_thread(ALICE, thread_id).await;
    assert_eq!(status, StatusCode::OK);
    assert!(view["thread"]["bot_id"].is_null(), "HTTP 面同样无身份");
}

/// issue #61：显式 `bot_id`（Bot 卡片 / `/chat?bot=`）保持绑定，首回合就用它的模型。
#[tokio::test]
async fn explicit_bot_id_on_create_is_bound() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "显式入口").await;
    let analyst = harness
        .create_bot(
            ALICE,
            json!({
                "name": "显式分析师",
                "workspace_id": workspace_id.to_string(),
                "model": "m2",
            }),
        )
        .await;
    let bot_id = bot_id_of(&analyst);

    let created = harness
        .create_thread(ALICE, workspace_id, Some(bot_id))
        .await;
    assert_eq!(created["bot_id"], bot_id.to_string(), "201 回显身份");
    let thread_id: ThreadId = created["thread_id"]
        .as_str()
        .expect("thread_id")
        .parse()
        .expect("UUID");

    let (status, body) = harness.send_message(ALICE, thread_id).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body:?}");
    assert_eq!(harness.thread_bot(thread_id).await, Some(bot_id));
    assert_eq!(harness.taken_models(), vec!["m2"], "身份带的模型生效");
}

/// issue #61：非 Home 工作区有 analyst，普通新建对话仍然不自动绑它。
#[tokio::test]
async fn workspace_thread_without_a_bot_id_stays_generic() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "项目甲").await;
    let analyst = harness
        .create_bot(
            ALICE,
            json!({
                "name": "项目甲分析师",
                "workspace_id": workspace_id.to_string(),
                "model": "m2",
            }),
        )
        .await;
    let analyst_id = bot_id_of(&analyst);

    let created = harness.create_thread(ALICE, workspace_id, None).await;
    assert!(
        created["bot_id"].is_null(),
        "普通新建对话不带身份：{created}"
    );
    let thread_id: ThreadId = created["thread_id"]
        .as_str()
        .expect("thread_id")
        .parse()
        .expect("UUID");

    let (status, body) = harness.send_message(ALICE, thread_id).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body:?}");
    assert_eq!(
        harness.thread_bot(thread_id).await,
        None,
        "工作区有 analyst 也不能静默绑定"
    );
    assert_eq!(
        harness.taken_models(),
        vec!["m1"],
        "走目录默认模型，不是 analyst 的 m2"
    );
    assert!(
        harness
            .list_bots(ALICE)
            .await
            .iter()
            .any(|bot| bot_id_of(bot) == analyst_id),
        "analyst 仍然存在，只是没被选中"
    );
}

/// issue #57：Bot 身份进会话 system，且 `GET /threads/{id}` 能读到这条 system。
///
/// 验收：
/// 1. 身份段含 name / role / persona，位置在基础提示之后；
/// 2. 同一身份第二回合**不追加**——两次请求的 system 逐字节一致；
/// 3. `PATCH /bots` 改 persona 只追加一条新 system，旧头部不变。
#[tokio::test]
async fn thread_system_message_exposes_the_bot_identity() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "身份项目").await;
    let analyst = harness
        .create_bot(
            ALICE,
            json!({
                "name": "风控分析师",
                "persona": "你只做风控，先问清仓位。",
                "workspace_id": workspace_id.to_string(),
            }),
        )
        .await;
    let bot_id = bot_id_of(&analyst);
    // issue #61：普通新建对话不再自动绑 Bot；身份测试走**显式 bot_id** 入口。
    let thread = harness
        .seed_thread_with_bot(ALICE, workspace_id, Some(bot_id))
        .await;

    let (status, body) = harness.send_message(ALICE, thread).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body:?}");
    harness.wait_idle(thread).await;

    let (status, view) = harness.get_thread(ALICE, thread).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(view["thread"]["bot_id"], bot_id.to_string(), "线程带身份");
    let first = session_systems(&view);
    assert_eq!(first.len(), 1, "同一身份只写一条会话 system");
    assert!(
        first[0].starts_with(&roostbot_api::system_prompt::base()),
        "身份段在基础提示之后"
    );
    assert!(
        first[0].contains("你的身份：风控分析师（analyst）"),
        "{}",
        first[0]
    );
    assert!(first[0].contains("你只做风控，先问清仓位。"));

    // 第二回合：同一身份 → system 不追加、字节不变（前缀稳定）。
    let (status, body) = harness.send_message(ALICE, thread).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body:?}");
    harness.wait_idle(thread).await;
    let (_, view) = harness.get_thread(ALICE, thread).await;
    assert_eq!(
        session_systems(&view),
        first,
        "两次请求的会话 system 必须逐字节相同"
    );
    // issue #188：每回合的绝对时间走单独的 `[System context update]`，不进头部。
    let stamps = turn_stamps(&view);
    assert!(!stamps.is_empty(), "回合 system 里必须有当前时间");
    assert!(stamps[0].contains("当前时间："), "{}", stamps[0]);
    assert!(
        stamps[0].contains("UTC"),
        "没有设置时区时诚实写 UTC: {}",
        stamps[0]
    );
    assert!(
        first[0].contains(roostbot_api::runtime_context::STAMP_MARKER),
        "稳定段要告诉模型去哪里看当前时间"
    );

    // 改 persona：下一回合只追加一条，旧头部逐字节不动（T8b）。
    let (status, updated) = harness
        .patch_bot(
            ALICE,
            &bot_id.to_string(),
            json!({ "persona": "现在只做执行。" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["persona"], "现在只做执行。");
    let (status, body) = harness.send_message(ALICE, thread).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body:?}");
    harness.wait_idle(thread).await;
    let (_, view) = harness.get_thread(ALICE, thread).await;
    let changed = session_systems(&view);
    assert_eq!(changed.len(), 2, "persona 变化只追加一条");
    assert_eq!(changed[0], first[0], "会话头部不能被改写");
    assert!(changed[1].contains("现在只做执行。"), "{}", changed[1]);
    assert!(!changed[1].contains("先问清仓位"));
}

/// 无 bot 的 legacy 线程：不注入身份段（issue #68 起技能清单照常出现）。
#[tokio::test]
async fn legacy_thread_system_has_no_identity_section() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "没有分析师的地方").await;
    let thread = harness.seed_thread(ALICE, workspace_id).await;

    let (status, body) = harness.send_message(ALICE, thread).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body:?}");
    harness.wait_idle(thread).await;
    assert_eq!(harness.thread_bot(thread).await, None, "没有身份");

    let (status, view) = harness.get_thread(ALICE, thread).await;
    assert_eq!(status, StatusCode::OK);
    let system = session_systems(&view);
    assert_eq!(system.len(), 1);
    assert!(
        system[0].starts_with(&roostbot_api::system_prompt::base()),
        "基础提示必须在头部"
    );
    assert!(!system[0].contains("你的身份"));
}

/// issue #61：legacy 线程（`bot_id = null`）首次使用后仍然无身份，不盖章。
#[tokio::test]
async fn legacy_thread_without_a_bot_stays_unbound() {
    let harness = Harness::new();
    let thread = ThreadId::now();
    let (status, _) = harness.send_message(ALICE, thread).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(harness.thread_bot(thread).await, None, "首次使用也不盖章");

    harness.wait_idle(thread).await;
    let (status, body) = harness.send_message(ALICE, thread).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body:?}");
    assert_eq!(harness.thread_bot(thread).await, None, "第二次仍然无身份");
}

/// paused：发送 409 `bot_paused`，GET 线程与历史仍 200（threads stay readable）。
#[tokio::test]
async fn paused_bot_refuses_sends_but_thread_stays_readable() {
    let harness = Harness::new();
    let home = harness.home_workspace_id(ALICE).await;
    let paused = harness
        .create_bot(ALICE, json!({ "name": "打烊分析师" }))
        .await;
    let bot_id = bot_id_of(&paused);
    let created = harness.create_thread(ALICE, home, Some(bot_id)).await;
    let thread: ThreadId = created["thread_id"]
        .as_str()
        .expect("thread_id")
        .parse()
        .expect("UUID");

    let (status, _) = harness.send_message(ALICE, thread).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(harness.thread_bot(thread).await, Some(bot_id));

    let (status, updated) = harness
        .patch_bot(ALICE, &bot_id.to_string(), json!({ "status": "paused" }))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["status"], "paused");

    harness.wait_idle(thread).await;
    let (status, body) = harness.send_message(ALICE, thread).await;
    assert_eq!(status, StatusCode::CONFLICT, "paused 的 bot 不回答");
    assert_eq!(body["detail"]["code"], "bot_paused");
    assert_eq!(body["detail"]["bot_id"], bot_id.to_string());

    // 读路径不受影响。
    let (status, view) = harness.get_thread(ALICE, thread).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(view["thread"]["bot_id"], bot_id.to_string());
    assert!(
        view["items"]
            .as_array()
            .is_some_and(|items| !items.is_empty()),
        "历史仍然可读"
    );

    // 恢复后又能发。
    let (status, updated) = harness
        .patch_bot(ALICE, &bot_id.to_string(), json!({ "status": "active" }))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["status"], "active");
    harness.wait_idle(thread).await;
    let (status, body) = harness.send_message(ALICE, thread).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body:?}");
}

// ------------------------------------------------------------------ 模型

/// `PATCH /bots` 改的 model 下一回合就生效；它不写回线程设置。
#[tokio::test]
async fn bot_model_change_takes_effect_next_turn() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "模型项目").await;
    let analyst = harness
        .create_bot(
            ALICE,
            json!({
                "name": "模型分析师",
                "workspace_id": workspace_id.to_string(),
                "model": "m1",
            }),
        )
        .await;
    let bot_id = bot_id_of(&analyst);
    let thread = harness
        .seed_thread_with_bot(ALICE, workspace_id, Some(bot_id))
        .await;

    let (status, body) = harness.send_message(ALICE, thread).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body:?}");
    assert_eq!(harness.taken_models(), vec!["m1"], "第一轮用 bot 的模型");

    let (status, updated) = harness
        .patch_bot(ALICE, &bot_id.to_string(), json!({ "model": "m2" }))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(updated["model"], "m2");

    harness.wait_idle(thread).await;
    let (status, body) = harness.send_message(ALICE, thread).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body:?}");
    assert_eq!(
        harness.taken_models(),
        vec!["m1", "m2"],
        "下一回合真的用新模型（不需要新线程）"
    );

    // 身份带的模型不落线程设置：线程自己的 model 仍然是空。
    let stored = harness.state.stores.thread.load(thread).await.unwrap();
    assert_eq!(
        stored.thread.unwrap().settings.model,
        None,
        "bot 的模型不属于线程设置"
    );

    // 身份带模型时，请求里的 model 不覆盖它（issue #30：也不再 409）。
    let pinned = harness
        .seed_thread_with_bot(ALICE, workspace_id, Some(bot_id))
        .await;
    harness
        .state
        .stores
        .thread
        .set_settings(
            pinned,
            ThreadSettings {
                model: Some("m1".to_owned()),
                ..ThreadSettings::default()
            },
        )
        .await
        .unwrap();
    let response = harness
        .send(
            Method::POST,
            &format!("/api/v1/threads/{pinned}/messages"),
            ALICE,
            Some(json!({ "message": "换模型", "model": "m1" })),
        )
        .await;
    assert_eq!(
        response.status(),
        StatusCode::ACCEPTED,
        "请求不再被 409 拒掉"
    );
    harness.wait_idle(pinned).await;
    assert_eq!(
        harness.taken_models().last().map(String::as_str),
        Some("m2"),
        "bot 身份模型仍然优先"
    );
    let stored = harness.state.stores.thread.load(pinned).await.unwrap();
    assert_eq!(
        stored.thread.unwrap().settings.model.as_deref(),
        Some("m1"),
        "bot 的模型不写回线程设置"
    );

    // 没有 bot 身份的地方：请求里的 model 就是线程切换（issue #30）。
    let bare = harness.create_workspace(ALICE, "没有分析师的地方").await;
    let switchable = harness.seed_thread(ALICE, bare).await;
    harness
        .state
        .stores
        .thread
        .set_settings(
            switchable,
            ThreadSettings {
                model: Some("m1".to_owned()),
                ..ThreadSettings::default()
            },
        )
        .await
        .unwrap();
    let response = harness
        .send(
            Method::POST,
            &format!("/api/v1/threads/{switchable}/messages"),
            ALICE,
            Some(json!({ "message": "换模型", "model": "m2" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    harness.wait_idle(switchable).await;
    let stored = harness.state.stores.thread.load(switchable).await.unwrap();
    assert_eq!(
        stored.thread.unwrap().settings.model.as_deref(),
        Some("m2"),
        "请求切换后写回线程设置"
    );
}

/// 没有 bot 身份的工作区：线程照旧能发（legacy 行为），模型走目录默认。
#[tokio::test]
async fn legacy_workspace_without_bot_still_runs() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "没有分析师的地方").await;
    let thread = harness.seed_thread(ALICE, workspace_id).await;

    let (status, body) = harness.send_message(ALICE, thread).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body:?}");
    assert_eq!(harness.thread_bot(thread).await, None, "没有身份，不盖章");
    assert_eq!(harness.taken_models(), vec!["m1"], "目录默认模型");
}

/// 权限：列表按工作区过滤（`?workspace_id=`）。
#[tokio::test]
async fn list_bots_filters_by_workspace() {
    let harness = Harness::new();
    let workspace_id = harness.create_workspace(ALICE, "过滤项目").await;
    harness
        .create_bot(
            ALICE,
            json!({ "name": "在项目甲", "workspace_id": workspace_id.to_string() }),
        )
        .await;
    let home_bot = harness
        .create_bot(ALICE, json!({ "name": "在 Home" }))
        .await;

    let response = harness
        .send(
            Method::GET,
            &format!("/api/v1/bots?workspace_id={workspace_id}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    let bots = json["bots"].as_array().cloned().unwrap_or_default();
    assert_eq!(bots.len(), 1, "只返回该工作区的 bot");
    assert_eq!(bots[0]["name"], "在项目甲");

    let response = harness.send(Method::GET, "/api/v1/bots", ALICE, None).await;
    let json = body_json(response).await;
    assert_eq!(
        json["bots"].as_array().map(Vec::len),
        Some(2),
        "不带过滤时全部返回（含 Home 里的 {}）",
        home_bot["name"]
    );
}

/// 建 bot 时指定别人的工作区 → 400（不泄露工作区是否存在）。
#[tokio::test]
async fn create_bot_rejects_a_foreign_workspace() {
    let harness = Harness::new();
    let bob_workspace = harness.create_workspace(BOB, "Bob 的地方").await;
    let response = harness
        .send(
            Method::POST,
            "/api/v1/bots",
            ALICE,
            Some(json!({
                "name": "越界",
                "workspace_id": bob_workspace.to_string(),
            })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let detail = body_json(response).await;
    assert_eq!(detail["detail"]["code"], "workspace_not_found");
}

/// 已删 bot：软删后读接口 404，线程照旧可读（`on delete set null` 不会删线程）。
#[tokio::test]
async fn deleted_bot_disappears_from_reads() {
    let harness = Harness::new();
    let created = harness.create_bot(ALICE, json!({ "name": "要删的" })).await;
    let bot_id = bot_id_of(&created);
    let response = harness
        .send(
            Method::DELETE,
            &format!("/api/v1/bots/{bot_id}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let response = harness
        .send(Method::GET, &format!("/api/v1/bots/{bot_id}"), ALICE, None)
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert!(harness.list_bots(ALICE).await.is_empty());
}

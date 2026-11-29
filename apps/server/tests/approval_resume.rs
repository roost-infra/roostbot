//! 审批的**终态中断 + 续跑**（HTTP 端到端，全部离网）。
//!
//! 旧语义：`ApprovalGate::before_tool` 阻塞等 300s → 回合挂住、占着 run 槽位，
//! 用户点停止要等满超时。新语义：
//!
//! ```text
//! 中断：before_tool 落 pending + 发 ApprovalRequested → Flow::Interrupt
//!       → 回合立刻以 Interrupted 终态结束（不占槽）
//! 作答：POST /approvals/{id}/answer → 结算 + 起一个**续跑回合**
//!       → 202 + Content-Location: /api/v1/runs/{run_id}
//! ```
//!
//! 这里断言的重点是**跨回合的历史形状**：`assistant.tool_calls` 与 `role=tool`
//! 必须成对（OpenAI 兼容接口的硬约束），而且续跑**不伪造用户消息**。

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use chrono::{TimeDelta, Utc};
use http_body_util::BodyExt;
use roostbot_agent::message::{Message, Role, ToolCall};
use roostbot_agent::model::{Model, ModelError, ModelRequest, ModelResponse, Usage};
use roostbot_api::AppState;
use roostbot_api::catalog::{FixedModelFactory, ModelCatalog};
use roostbot_api::turn::{StartTurn, start_turn};
use roostbot_core::{Env, Settings, ThreadId, WorkspaceId};
use roostbot_protocol::TurnStatus;
use roostbot_protocol::item::{Item, ItemKind, ThreadSettings};
use roostbot_store::{Approval, HistoryProjection, ProjectionPolicy};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const TOKEN: &str = "owner-token";
const OTHER_TOKEN: &str = "intruder-token";

/// 与 `auth::Principal` 的派生规则一致：`user-<token 前 12 字节>`。
fn user_id_of(token: &str) -> String {
    format!("user-{}", &token[..token.len().min(12)])
}

fn user_id() -> String {
    user_id_of(TOKEN)
}

const CATALOG: &str = r#"
{
  "default": "echo",
  "providers": {
    "local": {"base_url": "", "api_key_env": "UNUSED"}
  },
  "models": [
    {"key":"echo","display_name":"Echo","provider":"local","model_id":"echo",
     "tier":0,"visible":true,"context_window":128000,"reasoning_efforts":[]}
  ]
}
"#;

// ------------------------------------------------------------------ 假模型

/// 按脚本返回的模型：顺带记下**真正发给它的请求**（断言续跑带上了 tool 结果）。
#[derive(Debug, Default)]
struct ScriptedModel {
    steps: Mutex<VecDeque<ModelResponse>>,
    requests: Mutex<Vec<ModelRequest>>,
}

impl ScriptedModel {
    fn new(steps: Vec<ModelResponse>) -> Self {
        Self {
            steps: Mutex::new(steps.into()),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().expect("锁未被毒化").clone()
    }
}

#[async_trait]
impl Model for ScriptedModel {
    async fn complete(&self, request: &ModelRequest) -> Result<ModelResponse, ModelError> {
        self.requests
            .lock()
            .expect("锁未被毒化")
            .push(request.clone());
        self.steps
            .lock()
            .expect("锁未被毒化")
            .pop_front()
            .ok_or_else(|| ModelError::Upstream("脚本已耗尽".to_owned()))
    }
}

fn text(text: &str) -> ModelResponse {
    ModelResponse {
        text: Some(text.to_owned()),
        usage: Usage::default(),
        ..ModelResponse::default()
    }
}

fn call(id: &str, name: &str, args: Value) -> ToolCall {
    ToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        args,
    }
}

fn tool_call_response(calls: Vec<ToolCall>) -> ModelResponse {
    ModelResponse {
        tool_calls: calls,
        usage: Usage::default(),
        ..ModelResponse::default()
    }
}

fn write_args(path: &str) -> Value {
    json!({ "path": path, "content": "hello" })
}

fn write_call(id: &str, path: &str) -> ModelResponse {
    tool_call_response(vec![call(id, "write_file", write_args(path))])
}

// ------------------------------------------------------------------ 夹具

struct Harness {
    app: Router,
    state: AppState,
    model: Arc<ScriptedModel>,
    thread: ThreadId,
    // 目录要活到测试结束：data_dir 里是工作区与文件工具的真实根。
    _dir: tempfile::TempDir,
}

/// 这批测试用 `write_file` 当"需要审批的工具"；而默认守卫名单（沙箱执行面）
/// 自权限收敛后只剩 `publish_artifact`。用环境变量把 `write_file` 加回，
/// 保证测试验的是审批机制本身，不是某次名单调整。
fn ensure_guarded_write_file() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // 本仓 `unsafe_code=forbid`，不能在测试里 `set_var`；用 broker 提供的
        // 测试覆盖点（生产路径不调用）。
        roostbot_api::approval_broker::set_guarded_tools_override(vec!["write_file".to_owned()]);
    });
}

impl Harness {
    fn new(steps: Vec<ModelResponse>) -> Self {
        ensure_guarded_write_file();
        let dir = tempfile::tempdir().expect("建临时 data_dir");
        let settings = Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            data_dir: dir.path().to_path_buf(),
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        };
        let model = Arc::new(ScriptedModel::new(steps));
        let state = AppState::builder(settings, None)
            .with_catalog(Arc::new(
                ModelCatalog::from_json(CATALOG).expect("测试目录合法"),
            ))
            .with_model_factory(Arc::new(FixedModelFactory::new(model.clone())))
            .build();
        let app = roostbot_api::router(state.clone());
        let thread = ThreadId::now();
        Self {
            app,
            state,
            model,
            thread,
            _dir: dir,
        }
    }

    /// 起一个普通用户回合（第一回合会顺手把线程 / 工作区建出来）。
    async fn start_turn(&self, prompt: &str) -> Uuid {
        start_turn(&self.state, StartTurn::user(self.thread, user_id(), prompt))
            .await
            .expect("回合应被接受")
            .run_id
            .as_uuid()
    }

    /// 手工建线程，`workspace_id` 指向一个不存在的工作区（续跑没有文件工具用）。
    async fn create_thread_without_workspace(&self) {
        self.state
            .stores
            .thread
            .create(
                roostbot_protocol::Thread {
                    id: self.thread,
                    workspace_id: WorkspaceId::now(),
                    title: None,
                    parent_thread_id: None,
                    bot_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                &user_id(),
            )
            .await
            .expect("建线程");
    }

    async fn stored(&self) -> roostbot_store::StoredThread {
        self.state
            .stores
            .thread
            .load(self.thread)
            .await
            .expect("线程可读")
    }

    async fn pending(&self) -> Vec<Approval> {
        self.state
            .stores
            .approval
            .list_pending(self.thread)
            .await
            .expect("审批可读")
    }

    /// 等到线程上有 `count` 个回合，且最后一个已经到终态。
    async fn wait_turns(&self, count: usize) -> Vec<roostbot_protocol::Turn> {
        for _ in 0..1200 {
            if let Ok(stored) = self.state.stores.thread.load(self.thread).await
                && stored.turns.len() == count
                && stored
                    .turns
                    .last()
                    .is_some_and(|turn| turn.status != TurnStatus::Running)
            {
                return stored.turns;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("12s 内没有等到 {count} 个回合结束");
    }

    async fn workspace_root(&self) -> PathBuf {
        let thread = self
            .state
            .stores
            .thread
            .load_thread(self.thread)
            .await
            .expect("线程可读")
            .expect("线程存在");
        let workspace = self
            .state
            .stores
            .workspace
            .get(thread.workspace_id)
            .await
            .expect("工作区可读")
            .expect("工作区存在");
        self.state.workspace_root(&workspace)
    }

    async fn answer(&self, id: Uuid, decision: &str, reason: Option<&str>) -> Response {
        let mut body = json!({ "decision": decision });
        if let Some(reason) = reason {
            body["reason"] = json!(reason);
        }
        self.post(format!("/api/v1/approvals/{id}/answer"), Some(body), TOKEN)
            .await
    }

    async fn cancel(&self) -> Response {
        self.post(
            format!("/api/v1/threads/{}/cancel", self.thread),
            None,
            TOKEN,
        )
        .await
    }

    async fn post(&self, uri: String, body: Option<Value>, token: &str) -> Response {
        let mut builder = Request::builder()
            .method(Method::POST)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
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

// ------------------------------------------------------------------ 断言

fn approval_items(items: &[Item]) -> Vec<&Item> {
    items
        .iter()
        .filter(|item| matches!(item.kind, ItemKind::ApprovalRequest { .. }))
        .collect()
}

fn tool_results(items: &[Item]) -> Vec<(String, bool, String)> {
    items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::ToolResult {
                call_id,
                ok,
                preview,
                ..
            } => Some((call_id.clone(), *ok, preview.clone())),
            _ => None,
        })
        .collect()
}

fn agent_texts(items: &[Item]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::AgentMessage { text }
                if item.status == roostbot_protocol::item::ItemStatus::Completed =>
            {
                Some(text.clone())
            }
            _ => None,
        })
        .collect()
}

/// OpenAI 兼容接口的硬约束：`assistant.tool_calls` 后面必须紧跟应答**每一个**
/// 调用 id 的 tool 消息；孤立的 tool 消息同样非法。
fn assert_history_is_self_consistent(messages: &[Message]) {
    let mut index = 0;
    while index < messages.len() {
        let message = &messages[index];
        if message.role != Role::Assistant || message.tool_calls.is_empty() {
            assert_ne!(
                message.role,
                Role::Tool,
                "出现没有 assistant.tool_calls 的孤立 tool 消息: {messages:?}"
            );
            index += 1;
            continue;
        }
        let expected: Vec<&str> = message
            .tool_calls
            .iter()
            .map(|call| call.id.as_str())
            .collect();
        index += 1;
        let mut answered: Vec<String> = Vec::new();
        while index < messages.len() && messages[index].role == Role::Tool {
            answered.push(
                messages[index]
                    .tool_call_id
                    .clone()
                    .expect("tool 消息必须带 tool_call_id"),
            );
            index += 1;
        }
        for call_id in &expected {
            assert!(
                answered.iter().any(|answered| answered == call_id),
                "tool_call {call_id} 没有对应的 tool 消息；历史: {messages:?}"
            );
        }
        for answered_id in &answered {
            assert!(
                expected.contains(&answered_id.as_str()),
                "tool 消息 {answered_id} 没有对应的 assistant.tool_calls；历史: {messages:?}"
            );
        }
    }
}

fn projected(harness_stored: &roostbot_store::StoredThread) -> Vec<Message> {
    let messages = HistoryProjection::project(&harness_stored.items, &ProjectionPolicy::default());
    assert_history_is_self_consistent(&messages);
    messages
}

// --------------------------------------------------------------- 1. 中断

/// 需要审批的工具 → 回合以 `Interrupted` 终态结束；审批行 pending；
/// 卡片 item 的 id 就是审批 id；**没有**悬挂的 tool_call。
#[tokio::test]
async fn approval_required_tool_ends_the_turn_interrupted() {
    let harness = Harness::new(vec![write_call("c1", "a.txt")]);
    harness.start_turn("帮我写个文件").await;

    let turns = harness.wait_turns(1).await;
    assert_eq!(
        turns[0].status,
        TurnStatus::Interrupted,
        "审批不是 Cancel、不是 Failed：它是可续跑的终态"
    );

    let pending = harness.pending().await;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].tool, "write_file");
    assert_eq!(pending[0].arguments["path"], "a.txt");

    let stored = harness.stored().await;
    let cards = approval_items(&stored.items);
    assert_eq!(cards.len(), 1);
    assert_eq!(
        cards[0].id.as_uuid(),
        pending[0].id,
        "approval_request item 的 id 必须等于审批 id（作答靠它对齐）"
    );
    assert!(
        matches!(&cards[0].kind, ItemKind::ApprovalRequest { decision: None, action, .. } if action == "write_file"),
        "待决卡片要带工具名与 decision=null"
    );
    assert!(
        !stored
            .items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::ToolCall { .. })),
        "中断发生在任何 ToolCallStarted 之前：不能留悬挂的 tool_call"
    );
    projected(&stored);
}

// --------------------------------------------------------------- 2. approve

/// approve 续跑：工具执行、落 tool_result、新回合继续产出 agent 文本；
/// 响应是 202 + `Content-Location`，续跑是**新 run**。
#[tokio::test]
async fn answer_approve_resumes_and_runs_the_tool() {
    let harness = Harness::new(vec![write_call("c1", "a.txt"), text("写好了")]);
    harness.start_turn("帮我写个文件").await;
    harness.wait_turns(1).await;
    let before = harness.stored().await;
    let interrupted_run = before.turns[0].run_id;

    let approval = harness.pending().await.remove(0);
    let response = harness.answer(approval.id, "approve", None).await;
    assert_eq!(
        response.status(),
        StatusCode::ACCEPTED,
        "作答返回 202（与发消息一致），而不是 200"
    );
    let location = response
        .headers()
        .get(header::CONTENT_LOCATION)
        .expect("必须回 Content-Location")
        .to_str()
        .expect("头是 ASCII")
        .to_owned();
    let body = body_json(response).await;
    assert_eq!(body["status"], "approved");
    assert_eq!(body["decision"], "approve");
    let resumed_run = body["run_id"].as_str().expect("回续跑的 run_id").to_owned();
    assert_eq!(location, format!("/api/v1/runs/{resumed_run}"));
    assert_ne!(
        resumed_run,
        interrupted_run.to_string(),
        "续跑必须开新 run（旧 run 已经是终态）"
    );

    let turns = harness.wait_turns(2).await;
    assert_eq!(turns[1].status, TurnStatus::Completed);
    assert_eq!(turns[1].run_id.to_string(), resumed_run);

    let stored = harness.stored().await;
    let results = tool_results(&stored.items);
    assert_eq!(results.len(), 1, "批准后必须落一条 tool_result");
    assert!(results[0].1, "工具应执行成功: {results:?}");
    assert!(results[0].2.contains("已写入"), "{results:?}");
    assert_eq!(
        results[0].0, "c1",
        "tool_result 必须与模型的真实 tool_call id 成对；审批 id 只是卡片/作答的键"
    );
    assert!(
        agent_texts(&stored.items)
            .iter()
            .any(|text| text == "写好了"),
        "续跑回合要真的继续跑出 agent 文本: {:?}",
        agent_texts(&stored.items)
    );
    assert!(
        harness.workspace_root().await.join("a.txt").exists(),
        "工具真的执行了（文件应落盘）"
    );

    let messages = projected(&stored);
    assert_eq!(
        messages
            .iter()
            .filter(|message| message.role == Role::User)
            .count(),
        1,
        "续跑不伪造用户消息: {messages:?}"
    );
    assert!(
        messages
            .iter()
            .any(|message| message.role == Role::Tool && message.content.contains("已写入")),
        "{messages:?}"
    );

    // 模型第二次请求带上了 assistant(tool_calls) + tool（它看得到自己发起过这次调用）。
    let requests = harness.model.requests();
    assert_eq!(requests.len(), 2);
    let second = &requests[1];
    assert!(
        second
            .messages
            .iter()
            .any(|message| message.role == Role::Assistant && !message.tool_calls.is_empty()),
        "第二次请求缺 assistant(tool_calls): {:?}",
        second.messages
    );
    assert!(
        second
            .messages
            .iter()
            .any(|message| message.role == Role::Tool && message.content.contains("已写入")),
        "第二次请求缺 tool 结果: {:?}",
        second.messages
    );
}

// ----------------------------------------------------------------- 3. deny

/// deny 续跑：不执行工具、tool_result 是拒绝理由、模型基于拒绝继续回答。
#[tokio::test]
async fn answer_deny_lands_the_reason_and_does_not_run_the_tool() {
    let harness = Harness::new(vec![write_call("c1", "a.txt"), text("那我不改了")]);
    harness.start_turn("帮我写个文件").await;
    harness.wait_turns(1).await;

    let approval = harness.pending().await.remove(0);
    let response = harness
        .answer(approval.id, "deny", Some("这是别人的文件"))
        .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(body_json(response).await["decision"], "deny");

    let turns = harness.wait_turns(2).await;
    assert_eq!(turns[1].status, TurnStatus::Completed);

    let stored = harness.stored().await;
    let results = tool_results(&stored.items);
    assert_eq!(results.len(), 1);
    assert!(!results[0].1, "拒绝必须是失败结果");
    assert_eq!(results[0].2, "用户拒绝执行 write_file：这是别人的文件");
    assert!(
        !harness.workspace_root().await.join("a.txt").exists(),
        "拒绝之后工具绝不能执行"
    );
    assert!(
        agent_texts(&stored.items)
            .iter()
            .any(|text| text == "那我不改了"),
        "模型要基于拒绝继续回答: {:?}",
        agent_texts(&stored.items)
    );
    let messages = projected(&stored);
    assert!(
        messages.iter().any(|message| {
            message.role == Role::Tool
                && message
                    .content
                    .contains("用户拒绝执行 write_file：这是别人的文件")
        }),
        "拒绝理由要进上下文: {messages:?}"
    );
}

// ------------------------------------------------------- 4. approve_always

/// approve_always：规则写入；同线程后续同名工具**不再中断**。
#[tokio::test]
async fn approve_always_stops_further_interrupts_for_the_same_tool() {
    let harness = Harness::new(vec![
        write_call("c1", "a.txt"),
        text("第一次写好了"),
        write_call("c2", "b.txt"),
        text("第二次写好了"),
    ]);
    harness.start_turn("写 a").await;
    harness.wait_turns(1).await;

    let approval = harness.pending().await.remove(0);
    let response = harness.answer(approval.id, "approve_always", None).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(body_json(response).await["decision"], "approve_always");
    assert!(
        harness
            .state
            .stores
            .approval
            .has_rule(harness.thread, "write_file")
            .await
            .expect("规则表可读"),
        "approve_always 必须写线程规则"
    );

    harness.wait_turns(2).await;
    assert!(harness.pending().await.is_empty());

    // 同一线程再发一条消息：同名工具不再问，直接执行。
    harness.start_turn("再写 b").await;
    let turns = harness.wait_turns(3).await;
    assert_eq!(
        turns[2].status,
        TurnStatus::Completed,
        "规则命中后不该再中断（Interrupted 说明又问了一次）"
    );
    let stored = harness.stored().await;
    assert_eq!(
        approval_items(&stored.items).len(),
        1,
        "只有第一轮该有审批卡片"
    );
    let results = tool_results(&stored.items);
    assert_eq!(results.len(), 2, "{results:?}");
    assert!(results.iter().all(|result| result.1), "{results:?}");
    assert!(harness.workspace_root().await.join("b.txt").exists());
    projected(&stored);
}

// ---------------------------------------------------------------- 5. 批量

/// 一次响应里两个需要审批的调用：一个中断带两条 `action_requests`，
/// 逐个作答逐个续跑，**都**能被处理（不出现悬挂）。
#[tokio::test]
async fn batch_of_guarded_calls_is_processable_one_by_one() {
    let harness = Harness::new(vec![
        tool_call_response(vec![
            call("c1", "write_file", write_args("a.txt")),
            call("c2", "write_file", write_args("b.txt")),
        ]),
        text("第一个写好了"),
        text("两个都写好了"),
    ]);
    harness.start_turn("写两个文件").await;
    let turns = harness.wait_turns(1).await;
    assert_eq!(turns[0].status, TurnStatus::Interrupted);

    let pending = harness.pending().await;
    assert_eq!(
        pending.len(),
        2,
        "同一次响应里的两个需审批调用都要落成 pending（不能只留第一个）"
    );
    let stored = harness.stored().await;
    assert_eq!(approval_items(&stored.items).len(), 2, "两条卡片各自可作答");

    // 第一个：批准 → 续跑。
    let response = harness.answer(pending[0].id, "approve", None).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let turns = harness.wait_turns(2).await;
    assert_eq!(turns[1].status, TurnStatus::Completed);
    // 第二个仍然 pending（没有被丢掉）。
    assert_eq!(harness.pending().await.len(), 1);

    // 第二个：批准 → 再续跑一次。
    let response = harness.answer(pending[1].id, "approve", None).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let turns = harness.wait_turns(3).await;
    assert_eq!(turns[2].status, TurnStatus::Completed);

    assert!(harness.pending().await.is_empty(), "两条都结算了");
    let stored = harness.stored().await;
    let results = tool_results(&stored.items);
    assert_eq!(results.len(), 2, "两次调用都要有结果: {results:?}");
    assert!(results.iter().all(|result| result.1), "{results:?}");
    assert!(harness.workspace_root().await.join("a.txt").exists());
    assert!(harness.workspace_root().await.join("b.txt").exists());
    projected(&stored);
}

// ---------------------------------------------------------------- 6. 取消

/// 中断后的回合已经是终态：`/cancel` 回 200 `no_active_run`（幂等）。
#[tokio::test]
async fn cancel_on_an_interrupted_turn_is_a_noop() {
    let harness = Harness::new(vec![write_call("c1", "a.txt")]);
    harness.start_turn("帮我写个文件").await;
    harness.wait_turns(1).await;

    let response = harness.cancel().await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["cancelled"], false);
    assert_eq!(body["state"], "no_active_run");
    // 审批还在：取消一个终态回合不该吞掉待决审批。
    assert_eq!(harness.pending().await.len(), 1);
}

// ---------------------------------------------------------------- 7. 过期

/// 清扫把 pending 标成 expired 之后作答 → 409 `approval_expired`（不续跑）。
#[tokio::test]
async fn swept_approval_cannot_be_answered() {
    let harness = Harness::new(vec![write_call("c1", "a.txt"), text("不该跑到这里")]);
    harness.start_turn("帮我写个文件").await;
    harness.wait_turns(1).await;

    let approval = harness.pending().await.remove(0);
    // worker 的 sweep 语义：`expires_at <= now` 的 pending → expired/timeout。
    let swept = harness
        .state
        .stores
        .approval
        .expire_overdue(Utc::now() + TimeDelta::seconds(3600))
        .await
        .expect("清扫可跑");
    assert_eq!(swept, 1);

    let response = harness.answer(approval.id, "approve", None).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "approval_expired"
    );
    // 没有续跑：回合数还是 1。
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(harness.stored().await.turns.len(), 1);
}

// ---------------------------------------------------------------- 8. 越权

/// 别人的审批作答 → 403（不泄露内容），审批保持 pending。
#[tokio::test]
async fn other_users_approval_is_not_answerable() {
    let harness = Harness::new(vec![write_call("c1", "a.txt")]);
    harness.start_turn("帮我写个文件").await;
    harness.wait_turns(1).await;
    let approval = harness.pending().await.remove(0);

    let response = harness
        .post(
            format!("/api/v1/approvals/{}/answer", approval.id),
            Some(json!({ "decision": "approve" })),
            OTHER_TOKEN,
        )
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let body = body_json(response).await;
    assert_eq!(body["detail"]["code"], "approval_forbidden");
    assert!(body.get("tool").is_none(), "越权响应不能带审批内容");
    assert_eq!(harness.pending().await.len(), 1, "越权作答不能改动状态");
    assert!(!harness.workspace_root().await.join("a.txt").exists());
}

// ------------------------------------------------- 9. 工具不在当前工具面

/// 续跑时该工具已经不在工具面（deny 规则 / 装配失败）→ 落**失败结果**，不是 500。
#[tokio::test]
async fn tool_missing_from_the_surface_lands_a_failure_result() {
    // 线程挂在一个不存在的工作区上：本回合装配不出文件工具（与 deny 规则
    // 移除同名工具走同一条 `surface.get` 分支）。
    let harness = Harness::new(vec![write_call("c1", "a.txt"), text("工具没了")]);
    harness.create_thread_without_workspace().await;
    harness.start_turn("帮我写个文件").await;
    harness.wait_turns(1).await;

    let approval = harness.pending().await.remove(0);
    let response = harness.answer(approval.id, "approve", None).await;
    assert_eq!(
        response.status(),
        StatusCode::ACCEPTED,
        "工具面缺失是**结果**，不是请求错误"
    );

    let turns = harness.wait_turns(2).await;
    assert_eq!(turns[1].status, TurnStatus::Completed);
    let stored = harness.stored().await;
    let results = tool_results(&stored.items);
    assert_eq!(results.len(), 1);
    assert!(!results[0].1, "不在工具面 = 失败结果: {results:?}");
    assert!(
        results[0].2.contains("不在本步工具面内"),
        "失败原因要能定位: {results:?}"
    );
    projected(&stored);
}

// ------------------------------------------------------------ 10. 重复作答

/// 重复作答 → 409 + 上一次的结论；不会因为"再答一次"又开一个续跑回合。
#[tokio::test]
async fn double_answer_is_409_and_does_not_start_another_run() {
    let harness = Harness::new(vec![write_call("c1", "a.txt"), text("写好了")]);
    harness.start_turn("帮我写个文件").await;
    harness.wait_turns(1).await;
    let approval = harness.pending().await.remove(0);

    assert_eq!(
        harness.answer(approval.id, "approve", None).await.status(),
        StatusCode::ACCEPTED
    );
    harness.wait_turns(2).await;

    let response = harness.answer(approval.id, "deny", None).await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = body_json(response).await;
    assert_eq!(body["detail"]["code"], "approval_already_decided");
    assert_eq!(body["detail"]["decision"], "approve");

    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        harness.stored().await.turns.len(),
        2,
        "重复作答不能再起一个续跑回合"
    );
}

// --------------------------------------------------- 9. 提问（ask_user，#189）

/// 问题卡：`ask_user` 抬成一次中断 → 卡片 payload 带 `type=ask_user_question`
/// → 回答走 `POST /threads/{id}/messages` 的 `hitl_response` → 续跑把答案当成
/// 这次调用的结果（前端 `resumeSettlement.ts` 只认这两个字面量）。
#[tokio::test]
async fn hitl_response_answers_the_question_and_resumes_the_turn() {
    let harness = Harness::new(vec![
        tool_call_response(vec![call(
            "q1",
            "ask_user",
            json!({"question": "用哪个云厂商？", "options": ["云厂商 A", "云厂商 B"]}),
        )]),
        text("那我按 A 做"),
    ]);
    harness.start_turn("帮我选一个云厂商").await;
    harness.wait_turns(1).await;

    let pending = harness.pending().await;
    assert_eq!(pending.len(), 1, "ask_user 要落一条待决审批行");
    assert_eq!(pending[0].tool, "ask_user");

    // 卡片分支由 item payload 的 `type` 决定（前端 QUESTION_TYPES）。
    let stored = harness.stored().await;
    let cards = approval_items(&stored.items);
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].id.as_uuid(), pending[0].id);
    assert!(
        matches!(
            &cards[0].kind,
            ItemKind::ApprovalRequest { payload, .. }
                if payload["type"] == "ask_user_question"
                    && payload["question"] == "用哪个云厂商？"
                    && payload["options"][0] == "云厂商 A"
        ),
        "卡片要能被前端认成问题卡: {:?}",
        cards[0].kind
    );

    // 作答：前端问题卡的通道是 messages + `hitl_response`（按中断 id 索引）。
    let mut hitl = serde_json::Map::new();
    hitl.insert(
        pending[0].id.to_string(),
        json!({"decisions": [{"type": "approve", "message": "云厂商 A"}]}),
    );
    let response = harness
        .post(
            format!("/api/v1/threads/{}/messages", harness.thread),
            Some(json!({ "hitl_response": hitl, "messages": [] })),
            TOKEN,
        )
        .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let location = response
        .headers()
        .get(header::CONTENT_LOCATION)
        .expect("必须回 Content-Location")
        .to_str()
        .expect("头是 ASCII")
        .to_owned();
    let body = body_json(response).await;
    let resumed_run = body["run_id"].as_str().expect("回续跑的 run_id").to_owned();
    assert_eq!(location, format!("/api/v1/runs/{resumed_run}"));

    harness.wait_turns(2).await;
    let stored = harness.stored().await;
    let results = tool_results(&stored.items);
    assert!(
        results.iter().any(|(call_id, ok, preview)| call_id == "q1"
            && *ok
            && preview == "User answered: 云厂商 A"),
        "答案要作为这次调用的结果进历史（且 ok=true，前缀不可改）: {results:?}"
    );
    assert!(
        agent_texts(&stored.items)
            .iter()
            .any(|text| text == "那我按 A 做"),
        "回答后回合要继续跑: {:?}",
        agent_texts(&stored.items)
    );
    // 历史不变量：`assistant.tool_calls` 与 `role=tool` 成对。
    projected(&stored);

    // 消费端契约：续跑那次请求里，模型**真的**拿到了这次调用与它的答案
    // （只看 items 投影不足以证明请求组装没漏）。
    let requests = harness.model.requests();
    let resumed = requests.last().expect("续跑至少发过一次请求");
    assert!(
        resumed
            .messages
            .iter()
            .any(|message| message.role == Role::Assistant
                && message.tool_calls.iter().any(|call| call.id == "q1")),
        "续跑请求里要有 q1 的 assistant.tool_calls: {:?}",
        resumed.messages
    );
    assert!(
        resumed
            .messages
            .iter()
            .any(|message| message.role == Role::Tool
                && message.tool_call_id.as_deref() == Some("q1")
                && message.content.contains("User answered: 云厂商 A")),
        "续跑请求里要有配对的 role=tool 消息与答案: {:?}",
        resumed.messages
    );
}

/// 跳过（前端 `handleSkipQuestion` 发 `reject`）：历史里是 `User skipped`。
#[tokio::test]
async fn hitl_response_marks_a_skipped_question() {
    let harness = Harness::new(vec![
        tool_call_response(vec![call(
            "q2",
            "ask_user",
            json!({"question": "用哪个？"}),
        )]),
        text("那我先按默认来"),
    ]);
    harness.start_turn("你定吧").await;
    harness.wait_turns(1).await;
    let pending = harness.pending().await;
    let mut hitl = serde_json::Map::new();
    hitl.insert(
        pending[0].id.to_string(),
        json!({"decisions": [{"type": "reject"}]}),
    );
    let response = harness
        .post(
            format!("/api/v1/threads/{}/messages", harness.thread),
            Some(json!({ "hitl_response": hitl })),
            TOKEN,
        )
        .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    harness.wait_turns(2).await;

    let stored = harness.stored().await;
    let results = tool_results(&stored.items);
    assert!(
        results
            .iter()
            .any(|(call_id, ok, preview)| call_id == "q2" && *ok && preview == "User skipped"),
        "跳过不是失败结果: {results:?}"
    );
}

/// 不认识的中断 id：404（与"审批不存在"同一个码），且不起回合。
#[tokio::test]
async fn hitl_response_with_an_unknown_interrupt_is_404() {
    let harness = Harness::new(vec![text("第一回合")]);
    harness.start_turn("你好").await;
    harness.wait_turns(1).await;
    let mut hitl = serde_json::Map::new();
    hitl.insert(
        Uuid::now_v7().to_string(),
        json!({"decisions": [{"type": "approve", "message": "答案"}]}),
    );
    let response = harness
        .post(
            format!("/api/v1/threads/{}/messages", harness.thread),
            Some(json!({ "hitl_response": hitl })),
            TOKEN,
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = body_json(response).await;
    assert_eq!(body["detail"]["code"], "approval_not_found");
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        harness.stored().await.turns.len(),
        1,
        "没有结算就不该起续跑回合"
    );
}

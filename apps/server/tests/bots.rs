//! 多智能体的 HTTP 契约测试：全部离网、内存存储。
//!
//! 覆盖批次 6 的验收路径：
//! - 建 bot → 建 room → 拉 bot 进 room → 发消息 → 从 log / SSE 看到 item；
//! - dm：邀请 → 接受 → 双向发消息；被拉黑后发送 403；
//! - 非成员访问房间 403；不存在的 room / bot 404（对象 detail）。
//!
//! `AppState::new(..., None)` 落到 `MemoryBotStore` + `MemoryThreadStore`，
//! 房间回合用进程内 `echo` 模型，不依赖数据库与网络。

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use axum::response::Response;
use futures_util::StreamExt;
use http_body_util::BodyExt;
use roostbot_api::AppState;
use roostbot_api::bot_resolver::SYSTEM_CREATOR;
use roostbot_core::{Env, RunId, Settings, ThreadId, TurnId};
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus};
use roostbot_protocol::{Notification, TurnStatus};
use roostbot_store::{ApprovalMode, BotStatus, DEFAULT_MEMORY_SCOPES, NewBot, ROLE_CHIEF_OF_STAFF};
use serde_json::{Value, json};
use tower::ServiceExt;
use uuid::Uuid;

const OWNER: &str = "owner-token";
const PEER: &str = "peer-token";
const INTRUDER: &str = "intruder-token";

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
        data_dir: std::env::temp_dir().join("roostbot-bot-tests"),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
    }
}

struct Harness {
    app: Router,
    state: AppState,
}

impl Harness {
    fn new() -> Self {
        let state = AppState::new(test_settings(), None);
        let app = roostbot_api::router(state.clone());
        Self { app, state }
    }

    async fn send(&self, method: Method, uri: &str, token: &str, body: Option<Value>) -> Response {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, format!("Bearer {token}"));
        let body = if let Some(body) = body {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(body.to_string())
        } else {
            Body::empty()
        };
        self.app
            .clone()
            .oneshot(builder.body(body).unwrap())
            .await
            .unwrap()
    }
}

async fn body_json(response: Response) -> Value {
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

async fn create_bot(harness: &Harness, token: &str, name: &str) -> Uuid {
    let response = harness
        .send(
            Method::POST,
            "/api/v1/bots",
            token,
            Some(json!({ "name": name })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED, "建 bot 应 201");
    let json = body_json(response).await;
    Uuid::parse_str(json["bot_id"].as_str().expect("bot_id")).unwrap()
}

async fn create_room(
    harness: &Harness,
    token: &str,
    name: &str,
    bots: &[Uuid],
) -> (Uuid, ThreadId) {
    let response = harness
        .send(
            Method::POST,
            "/api/v1/rooms",
            token,
            Some(json!({
                "name": name,
                "member_bot_ids": bots.iter().map(Uuid::to_string).collect::<Vec<_>>(),
            })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED, "建房间应 201");
    let json = body_json(response).await;
    (
        Uuid::parse_str(json["room_id"].as_str().expect("room_id")).unwrap(),
        json["thread_id"]
            .as_str()
            .expect("thread_id")
            .parse()
            .unwrap(),
    )
}

/// 等房间线程的这一轮真正跑完（内存存储里不再是 running）。
async fn wait_for_finished_turns(state: &AppState, thread_id: ThreadId, expected: usize) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let finished = state
            .stores
            .thread
            .load(thread_id)
            .await
            .map(|stored| {
                stored
                    .turns
                    .iter()
                    .filter(|turn| turn.status != TurnStatus::Running)
                    .count()
            })
            .unwrap_or(0);
        if finished >= expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "房间回合未在 5s 内结束（已完成 {finished} 个）"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ------------------------------------------------------------------ bots

#[tokio::test]
async fn bot_crud_round_trip() {
    let harness = Harness::new();
    let bot_id = create_bot(&harness, OWNER, "研究员").await;

    // 详情
    let response = harness
        .send(Method::GET, &format!("/api/v1/bots/{bot_id}"), OWNER, None)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["bot_id"], bot_id.to_string());
    assert_eq!(json["name"], "研究员");
    assert_eq!(json["role"], "analyst");
    assert_eq!(json["runtime"], "harness");

    // 列表
    let response = harness.send(Method::GET, "/api/v1/bots", OWNER, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["bots"].as_array().unwrap().len(), 1);
    assert_eq!(json["max_bots"], 20);

    // 重名 → 409（唯一索引的业务表现）
    let response = harness
        .send(
            Method::POST,
            "/api/v1/bots",
            OWNER,
            Some(json!({ "name": "研究员" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);

    // PATCH 只改带上的字段
    let response = harness
        .send(
            Method::PATCH,
            &format!("/api/v1/bots/{bot_id}"),
            OWNER,
            Some(json!({ "name": "首席研究员", "model": "echo" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["name"], "首席研究员");
    assert_eq!(json["model"], "echo");
    assert_eq!(json["runtime"], "harness", "没带的字段保持不变");

    // DELETE 是软删：再读 404
    let response = harness
        .send(
            Method::DELETE,
            &format!("/api/v1/bots/{bot_id}"),
            OWNER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let response = harness
        .send(Method::GET, &format!("/api/v1/bots/{bot_id}"), OWNER, None)
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let json = body_json(response).await;
    assert_eq!(json["detail"]["code"], "bot_not_found");
}

#[tokio::test]
async fn bot_belongs_to_its_owner_only() {
    let harness = Harness::new();
    let bot_id = create_bot(&harness, OWNER, "mine").await;

    // 别人的 bot → 404（不泄露存在性），对象 detail
    let response = harness
        .send(
            Method::GET,
            &format!("/api/v1/bots/{bot_id}"),
            INTRUDER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_json(response).await["detail"]["code"], "bot_not_found");

    // 不存在的 bot → 404
    let response = harness
        .send(
            Method::GET,
            &format!("/api/v1/bots/{}", Uuid::now_v7()),
            OWNER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_json(response).await["detail"]["code"], "bot_not_found");

    // 非法 UUID → 400
    let response = harness
        .send(Method::GET, "/api/v1/bots/not-a-uuid", OWNER, None)
        .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

/// 直接落一行 system bot：Home 的 CoS 由 resolver 懒创建，HTTP 不能建。
async fn seed_system_bot(harness: &Harness) -> Uuid {
    harness
        .state
        .stores
        .bots
        .create_bot(NewBot {
            id: Uuid::now_v7(),
            user_id: format!("user-{OWNER}"),
            workspace_id: None,
            name: "Chief of Staff".to_owned(),
            role: ROLE_CHIEF_OF_STAFF.to_owned(),
            runtime: "harness".to_owned(),
            persona: String::new(),
            avatar: json!({}),
            provider: None,
            model: None,
            skills: Vec::new(),
            tools_allow: Vec::new(),
            tools_deny: Vec::new(),
            approval: ApprovalMode::Ask,
            memory_scopes: DEFAULT_MEMORY_SCOPES
                .iter()
                .map(|scope| (*scope).to_owned())
                .collect(),
            status: BotStatus::Active,
            primary_thread_id: None,
            created_by: SYSTEM_CREATOR.to_owned(),
        })
        .await
        .expect("落 system bot")
        .id
}

/// 读版本接口，断言 200 并回响应体。
async fn bot_versions(harness: &Harness, bot_id: Uuid, token: &str) -> Value {
    let response = harness
        .send(
            Method::GET,
            &format!("/api/v1/bots/{bot_id}/versions"),
            token,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK, "读版本应 200");
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok()),
        Some("application/json"),
        "版本接口的关键响应头：JSON Content-Type"
    );
    body_json(response).await
}

/// 版本行压成 `(field, value)` 并排序：一次修改的多行时间戳相同，
/// 断言不应该依赖行间顺序。
fn version_pairs(json: &Value) -> Vec<(String, Value)> {
    let mut pairs: Vec<(String, Value)> = json["versions"]
        .as_array()
        .expect("versions 是数组")
        .iter()
        .map(|version| {
            (
                version["field"].as_str().expect("field").to_owned(),
                version["value"].clone(),
            )
        })
        .collect();
    pairs.sort_by(|left, right| {
        left.0
            .cmp(&right.0)
            .then_with(|| left.1.to_string().cmp(&right.1.to_string()))
    });
    pairs
}

/// `created_by = system` 的 Home CoS：读得到、改不了、删不了（issue #240 验收 1）。
#[tokio::test]
async fn system_bot_is_read_only_over_http() {
    let harness = Harness::new();
    let bot_id = seed_system_bot(&harness).await;

    // 列表 / 详情照常：前端靠 created_by 把它画成只读。
    let response = harness.send(Method::GET, "/api/v1/bots", OWNER, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["bots"].as_array().unwrap().len(), 1);
    assert_eq!(json["bots"][0]["created_by"], SYSTEM_CREATOR);
    let response = harness
        .send(Method::GET, &format!("/api/v1/bots/{bot_id}"), OWNER, None)
        .await;
    assert_eq!(response.status(), StatusCode::OK);

    // PATCH → 404（与「别人的 bot」同口径，不泄露可写性），且字段没被改。
    let response = harness
        .send(
            Method::PATCH,
            &format!("/api/v1/bots/{bot_id}"),
            OWNER,
            Some(json!({ "persona": "被改了" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_json(response).await["detail"]["code"], "bot_not_found");
    let response = harness
        .send(Method::GET, &format!("/api/v1/bots/{bot_id}"), OWNER, None)
        .await;
    assert_eq!(
        body_json(response).await["persona"],
        "",
        "system bot 的字段不能被改"
    );

    // DELETE → 404，行还在。
    let response = harness
        .send(
            Method::DELETE,
            &format!("/api/v1/bots/{bot_id}"),
            OWNER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let response = harness
        .send(Method::GET, &format!("/api/v1/bots/{bot_id}"), OWNER, None)
        .await;
    assert_eq!(response.status(), StatusCode::OK, "system bot 不能被删");
}

/// 版本审计：只写真变化的字段、actor 正确、同值不写、软删后保留（验收 2/3）。
#[tokio::test]
async fn bot_edits_write_one_version_row_per_changed_field() {
    let harness = Harness::new();
    let bot_id = create_bot(&harness, OWNER, "版本研究员").await;

    // 新 bot 还没有任何编辑。
    let json = bot_versions(&harness, bot_id, OWNER).await;
    assert_eq!(json["versions"].as_array().unwrap().len(), 0);

    // 改 persona → 一行：actor = 当前用户，value = 新值，带 bot_id/version_id/时间。
    let response = harness
        .send(
            Method::PATCH,
            &format!("/api/v1/bots/{bot_id}"),
            OWNER,
            Some(json!({ "persona": "看盘" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let json = bot_versions(&harness, bot_id, OWNER).await;
    assert_eq!(json["versions"].as_array().unwrap().len(), 1);
    let row = &json["versions"][0];
    assert_eq!(row["field"], "persona");
    assert_eq!(row["value"], "看盘");
    assert_eq!(row["actor"], format!("user-{OWNER}"));
    assert_eq!(row["bot_id"], bot_id.to_string());
    assert!(row["version_id"].as_str().is_some());
    assert!(row["created_at"].as_str().is_some());

    // 同一个值再 PATCH → 不写（同值不是编辑）。
    let response = harness
        .send(
            Method::PATCH,
            &format!("/api/v1/bots/{bot_id}"),
            OWNER,
            Some(json!({ "persona": "看盘" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        bot_versions(&harness, bot_id, OWNER).await["versions"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "同值 PATCH 不产生版本行"
    );

    // 一次改两个字段 → 每个字段各一行（不是整行快照）。
    let response = harness
        .send(
            Method::PATCH,
            &format!("/api/v1/bots/{bot_id}"),
            OWNER,
            Some(json!({ "approval": "edits", "status": "paused" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);

    // 设置再清空可空列：两次都是真实变化，清空记 JSON null。
    for patch in [json!({ "model": "echo" }), json!({ "model": null })] {
        let response = harness
            .send(
                Method::PATCH,
                &format!("/api/v1/bots/{bot_id}"),
                OWNER,
                Some(patch),
            )
            .await;
        assert_eq!(response.status(), StatusCode::OK);
    }
    assert_eq!(
        version_pairs(&bot_versions(&harness, bot_id, OWNER).await),
        vec![
            ("approval".to_owned(), json!("edits")),
            ("model".to_owned(), json!("echo")),
            ("model".to_owned(), Value::Null),
            ("persona".to_owned(), json!("看盘")),
            ("status".to_owned(), json!("paused")),
        ]
    );

    // 非 owner 读版本 → 404（与 bot 详情同口径）。
    let response = harness
        .send(
            Method::GET,
            &format!("/api/v1/bots/{bot_id}/versions"),
            INTRUDER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // 软删后：API 读不到（bot 404），库里的审计行保留。
    let response = harness
        .send(
            Method::DELETE,
            &format!("/api/v1/bots/{bot_id}"),
            OWNER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let response = harness
        .send(
            Method::GET,
            &format!("/api/v1/bots/{bot_id}/versions"),
            OWNER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let retained = harness
        .state
        .stores
        .bots
        .list_bot_versions(bot_id, 50)
        .await
        .expect("读保留的审计行");
    assert_eq!(retained.len(), 5, "软删不删审计行");
}

// ------------------------------------------------------------------ rooms

#[tokio::test]
async fn room_round_trip_members_see_the_item_stream() {
    let harness = Harness::new();
    let bot_id = create_bot(&harness, OWNER, "host").await;
    let (room_id, thread_id) = create_room(&harness, OWNER, "作战室", &[bot_id]).await;

    // 详情带成员
    let response = harness
        .send(
            Method::GET,
            &format!("/api/v1/rooms/{room_id}"),
            OWNER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["members"].as_array().unwrap().len(), 1);
    assert_eq!(json["members"][0]["bot_id"], bot_id.to_string());

    // 发消息 → 202 + round/turn 信息
    let response = harness
        .send(
            Method::POST,
            &format!("/api/v1/rooms/{room_id}/messages"),
            OWNER,
            Some(json!({ "content": "大家好" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let json = body_json(response).await;
    let run_id = json["run_id"].as_str().expect("run_id").to_owned();
    let round_id = json["round_id"].as_str().expect("round_id").to_owned();
    assert_eq!(json["thread_id"], thread_id.to_string());
    assert!(json["message_seq"].as_u64().unwrap() >= 1);

    // 成员从 SSE 看到这一轮的 item 流（与 threads 同一套帧）
    let response = harness
        .send(
            Method::GET,
            &format!("/api/v1/rooms/{room_id}/stream?run_id={run_id}"),
            OWNER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes);
    assert!(
        text.contains("event: turn_started"),
        "缺 turn_started: {text}"
    );
    assert!(text.contains("event: item_started"), "缺 item_started");
    assert!(text.contains("event: item_completed"), "缺 item_completed");
    assert!(text.contains("event: turn_completed"), "缺 turn_completed");
    assert!(text.contains("收到：大家好"), "bot 回复没进 item 流");

    // 等后台回合收尾，再读日志
    wait_for_finished_turns(&harness.state, thread_id, 1).await;
    let response = harness
        .send(
            Method::GET,
            &format!("/api/v1/rooms/{room_id}/log?since_seq=0"),
            OWNER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    let entries = json["entries"].as_array().expect("entries");
    assert!(entries.len() >= 2, "至少 user + agent 两条: {entries:?}");
    assert_eq!(entries[0]["sender_type"], "user");
    assert_eq!(entries[0]["content"], "大家好");
    assert_eq!(entries[0]["round_id"], round_id);
    let agent = entries
        .iter()
        .find(|entry| entry["sender_type"] == "bot")
        .expect("应有 bot 回复");
    assert_eq!(agent["sender_id"], bot_id.to_string());
    assert!(json["latest_seq"].as_u64().unwrap() >= 2);
}

/// PR #308 review（issue #306）（安全/受众）：房间 SSE **不**转发子代理卡片帧。
///
/// 子线程历史是 owner-only（`owned_child`），房间 SSE 的受众却是所有房间成员；
/// `subagent_*` 携带子代理的工具参数/结果与正文，进房间流会扩大读取面。父 run
/// 自己的帧照常发。这里同时覆盖**实时段**（先连、后发）与**回放段**（后连、读回放）。
#[tokio::test]
async fn room_stream_filters_subagent_frames_but_keeps_normal_ones() {
    let harness = Harness::new();
    let bot_id = create_bot(&harness, OWNER, "host").await;
    let (room_id, thread_id) = create_room(&harness, OWNER, "作战室", &[bot_id]).await;
    // 房间线程的 run + 帧通道：直接往 hub 里发帧，不依赖引擎。
    let run = RunId::now();
    harness
        .state
        .stores
        .thread
        .begin_run(thread_id, run)
        .await
        .expect("占住房间线程");
    harness.state.runs.open(thread_id, run);

    // 1) 先连上 → 之后的帧走**实时段**。
    let request = Request::builder()
        .method(Method::GET)
        .uri(format!("/api/v1/rooms/{room_id}/stream?run_id={run}"))
        .header(header::AUTHORIZATION, format!("Bearer {OWNER}"))
        .body(Body::empty())
        .expect("构造房间 SSE 请求");
    let response = harness
        .app
        .clone()
        .oneshot(request)
        .await
        .expect("路由不应 panic");
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body().into_data_stream();

    let agent = "task:sa-1a2b3c4d".to_owned();
    let _ = harness.state.runs.emit_live(
        run,
        Notification::SubAgentStarted {
            agent: agent.clone(),
            parent_run_id: run,
            child_thread_id: ThreadId::now(),
            child_run_id: RunId::now(),
            role: "research".to_owned(),
            title: "子任务".to_owned(),
            tool_call_id: "call-1".to_owned(),
        },
    );
    let _ = harness.state.runs.emit_live(
        run,
        Notification::SubAgentMessage {
            agent,
            parent_run_id: run,
            item_id: ItemId::now(),
            kind: "agent_message".to_owned(),
            phase: "delta".to_owned(),
            delta: "子代理的内部正文".to_owned(),
        },
    );
    // 普通帧必须照常透传（这里是父 run 自己的 item）。
    let _ = harness.state.runs.emit_live(
        run,
        Notification::ItemCompleted {
            item: Item {
                id: ItemId::now(),
                seq: None,
                turn_id: TurnId::now(),
                status: ItemStatus::Completed,
                kind: ItemKind::AgentMessage {
                    text: "父回合正文".to_owned(),
                },
            },
        },
    );
    let _ = harness.state.runs.emit_live(
        run,
        Notification::TurnCompleted {
            turn_id: TurnId::now(),
            status: TurnStatus::Completed,
            error: None,
            usage: None,
            cache_hit_ratio: None,
            next_turn_queued: false,
            token_totals: None,
            recovery: None,
        },
    );

    let mut live_text = String::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !live_text.contains("event: turn_completed") {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "等房间 SSE 超时: {live_text}");
        let chunk = tokio::time::timeout(remaining, body.next())
            .await
            .expect("等房间 SSE 数据超时")
            .expect("房间 SSE 提前结束")
            .expect("读房间 SSE 数据");
        live_text.push_str(&String::from_utf8_lossy(&chunk));
    }
    assert!(
        !live_text.contains("subagent_"),
        "实时段不能出现子代理帧: {live_text}"
    );
    assert!(
        live_text.contains("event: item_completed"),
        "普通 item 帧必须照常发: {live_text}"
    );
    assert!(
        live_text.contains("父回合正文"),
        "普通正文必须照常发: {live_text}"
    );
    assert!(
        live_text.contains("event: turn_completed"),
        "回合终态必须照常发: {live_text}"
    );

    // 2) 再连一次（不带游标）→ 读**回放段**：同一套过滤。
    let request = Request::builder()
        .method(Method::GET)
        .uri(format!("/api/v1/rooms/{room_id}/stream?run_id={run}"))
        .header(header::AUTHORIZATION, format!("Bearer {OWNER}"))
        .body(Body::empty())
        .expect("构造房间 SSE 请求");
    let response = harness
        .app
        .clone()
        .oneshot(request)
        .await
        .expect("路由不应 panic");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("读回放")
        .to_bytes();
    let replay_text = String::from_utf8_lossy(&bytes);
    assert!(
        !replay_text.contains("subagent_"),
        "回放段不能出现子代理帧: {replay_text}"
    );
    assert!(
        replay_text.contains("event: item_completed"),
        "回放段的普通 item 帧必须照常发: {replay_text}"
    );
    assert!(
        replay_text.contains("event: turn_completed"),
        "回放段的回合终态必须照常发: {replay_text}"
    );
}

#[tokio::test]
async fn room_access_is_membership_based() {
    let harness = Harness::new();
    let bot_id = create_bot(&harness, OWNER, "host").await;
    let (room_id, _) = create_room(&harness, OWNER, "私密房间", &[bot_id]).await;

    // 非成员 → 403（房间是共享资源，不隐藏存在性）
    let response = harness
        .send(
            Method::GET,
            &format!("/api/v1/rooms/{room_id}"),
            INTRUDER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "room_forbidden"
    );

    // 非成员发消息 → 403
    let response = harness
        .send(
            Method::POST,
            &format!("/api/v1/rooms/{room_id}/messages"),
            INTRUDER,
            Some(json!({ "content": "插一句" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // 不存在的房间 → 404（对象 detail）
    let response = harness
        .send(
            Method::GET,
            &format!("/api/v1/rooms/{}", Uuid::now_v7()),
            OWNER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "room_not_found"
    );

    // 非 owner 不能改房间
    let response = harness
        .send(
            Method::PATCH,
            &format!("/api/v1/rooms/{room_id}"),
            INTRUDER,
            Some(json!({ "name": "改个名" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn room_member_add_and_remove() {
    let harness = Harness::new();
    let first = create_bot(&harness, OWNER, "a").await;
    let second = create_bot(&harness, OWNER, "b").await;
    let (room_id, _) = create_room(&harness, OWNER, "房间", &[first]).await;

    let response = harness
        .send(
            Method::POST,
            &format!("/api/v1/rooms/{room_id}/members"),
            OWNER,
            Some(json!({ "bot_id": second })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["members"].as_array().unwrap().len(), 2);

    // 移除
    let response = harness
        .send(
            Method::DELETE,
            &format!("/api/v1/rooms/{room_id}/members/{second}"),
            OWNER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["ok"], true);

    // 再移除 → 404（对象 detail）
    let response = harness
        .send(
            Method::DELETE,
            &format!("/api/v1/rooms/{room_id}/members/{second}"),
            OWNER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "room_member_not_found"
    );

    // 不存在的 bot 加不进去 → 404
    let response = harness
        .send(
            Method::POST,
            &format!("/api/v1/rooms/{room_id}/members"),
            OWNER,
            Some(json!({ "bot_id": Uuid::now_v7() })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

// --------------------------------------------------------------------- dm

/// 建两个属于不同用户的 bot，各自返回 id。
async fn two_bots(harness: &Harness) -> (Uuid, Uuid) {
    let mine = create_bot(harness, OWNER, "my-bot").await;
    let peer = create_bot(harness, PEER, "peer-bot").await;
    (mine, peer)
}

async fn invite_peer(harness: &Harness, mine: Uuid, peer: Uuid) -> Uuid {
    let response = harness
        .send(
            Method::POST,
            "/api/v1/dm/invites",
            OWNER,
            Some(json!({
                "bot_id": mine,
                "peer_bot_id": peer,
                "expires_in_hours": 24,
                "max_uses": 1,
            })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::CREATED, "铸邀请应 201");
    let json = body_json(response).await;
    assert_eq!(json["bot_id"], mine.to_string());
    assert!(json["expires_at"].is_string());
    Uuid::parse_str(json["invite_id"].as_str().expect("invite_id")).unwrap()
}

#[tokio::test]
async fn dm_invite_accept_then_bidirectional_messaging() {
    let harness = Harness::new();
    let (mine, peer) = two_bots(&harness).await;
    let invite_id = invite_peer(&harness, mine, peer).await;

    // 对方在 /dm/requests 看到请求
    let response = harness
        .send(Method::GET, "/api/v1/dm/requests", PEER, None)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    let requests = json["contacts"].as_array().expect("contacts");
    assert_eq!(requests.len(), 1, "应有一条待接受请求: {json}");
    assert_eq!(requests[0]["peer_bot_id"], mine.to_string());
    assert_eq!(requests[0]["status"], "pending");

    // 接受
    let response = harness
        .send(
            Method::POST,
            &format!("/api/v1/dm/requests/{mine}/accept"),
            PEER,
            Some(json!({ "bot_id": peer })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["contact_status"], "accepted");

    // 双向发消息：同一条 DM 线程
    let response = harness
        .send(
            Method::POST,
            &format!("/api/v1/dm/contacts/{peer}/send"),
            OWNER,
            Some(json!({ "bot_id": mine, "content": "你好，我是 A" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let first = body_json(response).await;
    let thread_id = first["thread_id"].as_str().expect("thread_id").to_owned();
    assert_eq!(first["status"], "delivered");

    let response = harness
        .send(
            Method::POST,
            &format!("/api/v1/dm/contacts/{mine}/send"),
            PEER,
            Some(json!({ "bot_id": peer, "content": "收到，我是 B" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let second = body_json(response).await;
    assert_eq!(second["thread_id"], thread_id, "一对 bot 只有一条 DM 线程");

    // 两条消息都进了 thread 的 items（DM 的每段对话是一条 thread）
    let stored = harness
        .state
        .stores
        .thread
        .load(thread_id.parse().unwrap())
        .await
        .expect("DM 线程应存在");
    let user_messages: Vec<_> = stored
        .items
        .iter()
        .filter(|item| matches!(item.kind, roostbot_protocol::ItemKind::UserMessage { .. }))
        .collect();
    assert_eq!(user_messages.len(), 2, "两条消息都在线程历史里");

    // A 的收件箱同时看到"发出去"和"收到"的消息
    let response = harness
        .send(Method::GET, "/api/v1/bots/messages", OWNER, None)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    let messages = json["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 2, "收 + 发都在收件箱: {json}");
    assert_eq!(
        messages[0]["from_id"],
        peer.to_string(),
        "最新的在前（B 回的）"
    );

    // /dm/sent 只列发出的
    let response = harness
        .send(Method::GET, "/api/v1/dm/sent", OWNER, None)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json["messages"].as_array().unwrap().len(), 1);
    assert_eq!(json["messages"][0]["to_bot_id"], peer.to_string());

    // 撤回邀请
    let response = harness
        .send(
            Method::DELETE,
            &format!("/api/v1/dm/invites/{invite_id}"),
            OWNER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn dm_block_makes_send_403() {
    let harness = Harness::new();
    let (mine, peer) = two_bots(&harness).await;
    invite_peer(&harness, mine, peer).await;
    let response = harness
        .send(
            Method::POST,
            &format!("/api/v1/dm/requests/{mine}/accept"),
            PEER,
            Some(json!({ "bot_id": peer })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);

    // A 拉黑 B
    let response = harness
        .send(
            Method::POST,
            &format!("/api/v1/dm/contacts/{peer}/block"),
            OWNER,
            Some(json!({ "bot_id": mine })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["contact_status"], "blocked");

    // B 再发 → 403 + 对象 detail
    let response = harness
        .send(
            Method::POST,
            &format!("/api/v1/dm/contacts/{mine}/send"),
            PEER,
            Some(json!({ "bot_id": peer, "content": "还能发吗" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(body_json(response).await["detail"]["code"], "dm_blocked");

    // 被拉黑的一侧（A）也不能再发
    let response = harness
        .send(
            Method::POST,
            &format!("/api/v1/dm/contacts/{peer}/send"),
            OWNER,
            Some(json!({ "bot_id": mine, "content": "我拉黑了你但我也想发" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn dm_send_requires_accepted_contact() {
    let harness = Harness::new();
    let (mine, peer) = two_bots(&harness).await;

    // 没有任何联系人关系 → 403
    let response = harness
        .send(
            Method::POST,
            &format!("/api/v1/dm/contacts/{peer}/send"),
            OWNER,
            Some(json!({ "bot_id": mine, "content": "在吗" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "dm_not_accepted"
    );

    // 邀请被拒绝后，请求消失，仍然发不出去
    invite_peer(&harness, mine, peer).await;
    let response = harness
        .send(
            Method::POST,
            &format!("/api/v1/dm/requests/{mine}/decline"),
            PEER,
            Some(json!({ "bot_id": peer })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["contact_status"], "declined");
    let response = harness
        .send(Method::GET, "/api/v1/dm/requests", PEER, None)
        .await;
    assert_eq!(
        body_json(response).await["contacts"]
            .as_array()
            .unwrap()
            .len(),
        0
    );
    let response = harness
        .send(
            Method::POST,
            &format!("/api/v1/dm/contacts/{peer}/send"),
            OWNER,
            Some(json!({ "bot_id": mine, "content": "再试一次" })),
        )
        .await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn dm_invite_list_and_revoke_is_owner_only() {
    let harness = Harness::new();
    let (mine, peer) = two_bots(&harness).await;
    let invite_id = invite_peer(&harness, mine, peer).await;

    let response = harness
        .send(
            Method::GET,
            &format!("/api/v1/dm/invites?bot_id={mine}"),
            OWNER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let json = body_json(response).await;
    assert_eq!(json.as_array().unwrap().len(), 1);
    assert_eq!(json[0]["invite_id"], invite_id.to_string());

    // 别人的邀请 → 404
    let response = harness
        .send(
            Method::DELETE,
            &format!("/api/v1/dm/invites/{invite_id}"),
            INTRUDER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(response).await["detail"]["code"],
        "dm_invite_not_found"
    );

    // owner 撤销两次：第二次 404（幂等失败）
    let response = harness
        .send(
            Method::DELETE,
            &format!("/api/v1/dm/invites/{invite_id}"),
            OWNER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let response = harness
        .send(
            Method::DELETE,
            &format!("/api/v1/dm/invites/{invite_id}"),
            OWNER,
            None,
        )
        .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn bot_messages_stream_is_sse() {
    let harness = Harness::new();
    let response = harness
        .send(Method::GET, "/api/v1/bots/messages/stream", OWNER, None)
        .await;
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .expect("SSE 必须有 Content-Type")
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        content_type.starts_with("text/event-stream"),
        "Content-Type = {content_type}"
    );
    // 不消费 body：连接会随响应体 drop 归还准入槽。
}

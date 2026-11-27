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
use http_body_util::BodyExt;
use roostbot_api::AppState;
use roostbot_core::{Env, Settings, ThreadId};
use roostbot_protocol::TurnStatus;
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

//! 崩溃恢复（issue #55）的 **HTTP 契约**：内存存储，不需要数据库。
//!
//! 事故形状：进程死在回合中途 → `runs` 永远 `running` → 线程再也起不了新回合。
//! 收口之后必须满足两件事：
//!
//! 1. `POST /threads/{id}/messages` 真的开新回合（202 + `run_id`），而不是被塞进
//!    收件箱（T9 之后"忙线程"的形状是 `202 {disposition:"steered"}`，不是 409——
//!    但消息会被一个**不存在的消费者**永远留着，出口一样）；
//! 2. `GET /threads/{id}` 的历史里有一条 `error` item，解释"这个回合为什么断了"，
//!    模型上下文不受影响（`error` 在投影时被丢掉）。
//!
//! 真库的同一组语义（含收口 `runs` 行本身）见 `scripts/pg-smoke.sh` §4c/§5b 与
//! `crates/roostbot-store/src/thread/mod.rs` 的 `recovery_tests`。

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use roostbot_api::{Admission, AppState};
use roostbot_core::{Env, RunId, Settings, ThreadId, TurnId, WorkspaceId};
use roostbot_protocol::item::{ItemKind, ThreadSettings};
use roostbot_protocol::{Thread, Turn, TurnStatus};
use roostbot_store::{INTERRUPTED_ITEM_MESSAGE, ThreadEvent};
use serde_json::Value;
use tower::ServiceExt;

const TOKEN: &str = "test-token";

fn test_settings() -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        data_dir: std::env::temp_dir().join("roostbot-run-recovery-test"),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
    }
}

async fn post_message(state: &AppState, thread_id: ThreadId) -> (StatusCode, Value) {
    let response = roostbot_api::router(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/threads/{thread_id}/messages"))
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"message":"重试"}"#))
                .unwrap(),
        )
        .await
        .expect("POST 失败");
    let status = response.status();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&body).expect("202 的 body 是 JSON"),
    )
}

#[tokio::test]
async fn reaped_thread_accepts_a_real_new_turn_and_explains_the_gap() {
    let state = AppState::with_admission(test_settings(), None, Admission::with_limit(4));
    let thread_id = ThreadId::now();
    let store = state.stores.thread.clone();
    store
        .create(
            Thread {
                id: thread_id,
                workspace_id: WorkspaceId::now(),
                title: Some("崩溃恢复".to_owned()),
                parent_thread_id: None,
                bot_id: None,
                settings: ThreadSettings::default(),
                updated_at: String::new(),
            },
            &format!("user-{TOKEN}"),
        )
        .await
        .expect("建线程");

    // 模拟"进程死在回合中途"：run 在跑、turn 已经开始，但没有任何进程会收尾。
    let dead_run = RunId::now();
    let dead_turn = TurnId::now();
    store
        .begin_run(thread_id, dead_run)
        .await
        .expect("占住线程");
    store
        .append(
            thread_id,
            ThreadEvent::TurnStarted(Turn {
                id: dead_turn,
                thread_id,
                run_id: dead_run,
                index: 1,
                status: TurnStatus::Running,
            }),
        )
        .await
        .expect("写 turn");

    // 收口之前：线程是忙的。T9 的语义是"进收件箱"，但那条消息没有消费者。
    let (status, body) = post_message(&state, thread_id).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(
        body["disposition"], "steered",
        "收口之前线程必须仍然算忙（HTTP 400/409 的语义来源是 begin_run 的 Conflict）"
    );
    assert!(body["run_id"].is_null(), "收口之前不能真的开新回合：{body}");

    // 清扫：租约 15 分钟，判定点推到 16 分钟后。
    let reaped = roostbot_api::run_lease::reap_stale(
        &state,
        chrono::Utc::now() + chrono::TimeDelta::minutes(16),
        chrono::TimeDelta::minutes(15),
    )
    .await
    .expect("清扫");
    assert_eq!(reaped.len(), 1, "过期的 run 必须被收口");
    assert_eq!(reaped[0].run_id, dead_run);

    // 历史里补了一条 error item：用户能读懂"为什么断了"。
    let stored = store.load(thread_id).await.expect("读历史");
    let error = stored
        .items
        .iter()
        .find(|item| matches!(item.kind, ItemKind::Error { .. }))
        .expect("清扫必须写一条 error item");
    assert_eq!(error.turn_id, dead_turn);
    assert!(
        matches!(&error.kind, ItemKind::Error { message } if message == INTERRUPTED_ITEM_MESSAGE),
        "item 正文必须自解释"
    );

    // 收口之后：同一个 POST 真的开回合（202 + run_id + Content-Location）。
    let response = roostbot_api::router(state.clone())
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(format!("/api/v1/threads/{thread_id}/messages"))
                .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"message":"重试"}"#))
                .unwrap(),
        )
        .await
        .expect("POST 失败");
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert!(
        response.headers().contains_key(header::CONTENT_LOCATION),
        "真的开了回合就必须带 Content-Location"
    );
    let body = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&body).expect("JSON");
    let new_run = body["run_id"]
        .as_str()
        .expect("202 必须回 run_id")
        .to_owned();
    assert_ne!(new_run, dead_run.to_string(), "必须是新的 run");
    assert!(body.get("inbox_id").is_none(), "不是进收件箱：{body}");

    // 新回合会真的跑完（echo 模型），线程重新空闲。
    // 5 秒上限：CI 上引擎装配（工作区 / 技能物化）比本机慢，别让断言跑在装配前面。
    for _ in 0..500 {
        if store
            .running_run(thread_id)
            .await
            .expect("读 running")
            .is_none()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        store.running_run(thread_id).await.expect("读 running"),
        None,
        "新回合必须正常收尾"
    );
}

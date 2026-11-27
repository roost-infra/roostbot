//! `GET /api/v1/runs/{id}` 的 `turn_id`（P1.5 #5）。
//!
//! 取消流程（前端 Stop）要先知道"这个 run 是哪个回合"，才能打
//! `POST /threads/{id}/turns/{turn_id}/interrupt`。以前得先 GET 最新 turn ——
//! 两次读之间可能又开了一回合（竞态）。`runs.turn_id` 列早就有（迁移 `0019`），
//! 只是没透出。
//!
//! 这条断言需要真实数据库（`runs` 表 + `RunRepo` 的 SELECT 列），所以
//! `DATABASE_URL` 未设置时跳过：不设置也**不假过**，而是明确打印 skip 原因。
//! 响应形状的映射另有不需要数据库的单元测试（`routes/threads.rs` 的
//! `run_view_exposes_turn_id` 与 `roostbot-client` 的 `RunView` 解析测试）。

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use roostbot_api::catalog::FixedModelFactory;
use roostbot_api::{Admission, AppState, EchoModel, ModelCatalog, router};
use roostbot_core::{Env, RunId, Settings, ThreadId, TurnId, WorkspaceId};
use roostbot_db::RunRepo;
use roostbot_protocol::Thread;
use roostbot_protocol::item::ThreadSettings;
use roostbot_store::{PgThreadStore, ThreadStore};
use serde_json::Value;
use tower::ServiceExt;

fn settings() -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: std::env::var("DATABASE_URL").ok(),
        db_max_connections: 2,
        data_dir: std::env::temp_dir().join("roostbot-runs-turn-id-test"),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
    }
}

#[tokio::test]
async fn run_lookup_returns_turn_id() {
    let Some(settings) = settings_with_database() else {
        eprintln!(
            "skip: DATABASE_URL 未设置，/runs/{{id}}.turn_id 的 SQL 断言未跑（形状映射已有单元测试）"
        );
        return;
    };
    let pool = roostbot_db::connect(&settings)
        .await
        .expect("连接数据库失败");
    roostbot_db::migrate(&pool).await.expect("迁移失败");

    // 线程先落库（runs.thread_id 有外键）。
    let store = PgThreadStore::new(pool.clone());
    let thread_id = ThreadId::now();
    store
        .create(
            Thread {
                id: thread_id,
                workspace_id: WorkspaceId::now(),
                title: Some("runs.turn_id 测试".to_owned()),
                parent_thread_id: None,
                bot_id: None,
                settings: ThreadSettings::default(),
                updated_at: "2026-11-27T00:00:00Z".to_owned(),
            },
            "user-runs-turn-id",
        )
        .await
        .expect("建线程");

    // 已落 turn 的 run：`TurnStarted` 之后 `runs.turn_id` 就是它。
    let run_id = RunId::now();
    let turn_id = TurnId::now();
    RunRepo::start_with_id(&pool, run_id, thread_id, Some(turn_id))
        .await
        .expect("写 run");

    // 另一个线程上"刚准入、还没落 turn"的 run：该列是 NULL。
    let pending_thread = ThreadId::now();
    store
        .create(
            Thread {
                id: pending_thread,
                workspace_id: WorkspaceId::now(),
                title: Some("刚准入".to_owned()),
                parent_thread_id: None,
                bot_id: None,
                settings: ThreadSettings::default(),
                updated_at: "2026-11-27T00:00:00Z".to_owned(),
            },
            "user-runs-turn-id",
        )
        .await
        .expect("建线程");
    let pending_run = RunId::now();
    RunRepo::start_with_id(&pool, pending_run, pending_thread, None)
        .await
        .expect("写 run");

    let state = AppState::builder(settings, Some(pool))
        .with_admission(Admission::with_limit(4))
        .with_catalog(Arc::new(ModelCatalog::dev_echo()))
        .with_model_factory(Arc::new(FixedModelFactory::new(Arc::new(EchoModel))))
        .build();
    let app = router(state);

    let (status, body) = get_json(&app, &format!("/api/v1/runs/{run_id}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["turn_id"].as_str(),
        Some(turn_id.to_string().as_str()),
        "/runs/{{id}} 必须告诉客户端这是哪个回合（取消不必先查最新 turn）"
    );

    let (status, body) = get_json(&app, &format!("/api/v1/runs/{pending_run}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["turn_id"],
        Value::Null,
        "还没落 turn 的 run 是 null（不是空串、不是 404）"
    );
}

fn settings_with_database() -> Option<Settings> {
    if std::env::var("DATABASE_URL").is_err() {
        return None;
    }
    Some(settings())
}

async fn get_json(app: &axum::Router, uri: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(uri)
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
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
    let body = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).expect("响应必须是 JSON")
    };
    (status, body)
}

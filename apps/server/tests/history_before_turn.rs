//! `GET /api/v1/threads/{id}?before_turn=N` 的契约（P1.5 #6）。
//!
//! 前端（dsalpha 的对话页）用 `before_turn` 翻旧页，而我们的分页游标是 `seq`：
//! 以前这个参数**被静默忽略**，于是"向上加载"看似成功、实际返回的还是最新一页。
//!
//! 这里锁三件事：
//! - `before_turn=N` 返回 `turn_index < N` 的**最后 `limit` 条**（升序）；
//! - 与 `before` / `after` 同时给 → 400 `cursor_conflict`（不静默忽略）；
//! - 不存在的回合（0 / 超出末回合）→ 200 空页，不是 500、也不是整条线程。
//!
//! 全部离网：内存存储 + 独立 `AppState`，不碰数据库。

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use roostbot_api::{Admission, AppState, EchoModel};
use roostbot_core::{Env, RunId, Settings, ThreadId, TurnId, WorkspaceId};
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus, ThreadSettings};
use roostbot_protocol::{Thread, Turn, TurnStatus};
use roostbot_store::{MemoryThreadStore, ThreadEvent, ThreadStore};
use serde_json::Value;
use tower::ServiceExt;

const TOKEN: &str = "test-token";
const OWNER: &str = "user-test-token";

fn test_settings() -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        data_dir: std::env::temp_dir().join("roostbot-before-turn-test"),
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        market_base_url: None,
        market_disabled: false,
        integrations: roostbot_core::IntegrationSettings::default(),
    }
}

struct Harness {
    app: Router,
}

impl Harness {
    /// 路由 + 一个已 seed 过的内存存储（同一个实例，测试才能看见写入）。
    fn memory_with(store: Arc<dyn ThreadStore>) -> Self {
        let state = AppState::with_components(
            test_settings(),
            None,
            Admission::with_limit(4),
            store,
            Arc::new(EchoModel),
        );
        Self {
            app: roostbot_api::router(state),
        }
    }

    async fn get(&self, thread_id: ThreadId, query: &str) -> (StatusCode, Value) {
        let response = self
            .app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(format!("/api/v1/threads/{thread_id}{query}"))
                    .header(header::AUTHORIZATION, format!("Bearer {TOKEN}"))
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
}

fn thread(thread_id: ThreadId) -> Thread {
    Thread {
        id: thread_id,
        workspace_id: WorkspaceId::now(),
        title: Some("before_turn 测试".to_owned()),
        parent_thread_id: None,
        bot_id: None,
        settings: ThreadSettings::default(),
        updated_at: "2026-11-27T00:00:00Z".to_owned(),
    }
}

fn message(turn_id: TurnId, text: &str) -> Item {
    Item {
        id: ItemId::now(),
        turn_id,
        status: ItemStatus::Completed,
        seq: None,
        kind: ItemKind::UserMessage {
            text: text.to_owned(),
            images: Vec::new(),
        },
    }
}

/// 建线程 + `turns` 个回合，每回合 3 条 item（seq 连续，1 起）。
///
/// 返回 `(thread_id, 每回合的 turn_id)`。回合的 `index` 与
/// `GET /threads/{id}/turns` 的 `turn_index` 一致（1、2、3…）。
async fn seed(store: &dyn ThreadStore, turns: u32) -> (ThreadId, Vec<TurnId>) {
    let thread_id = ThreadId::now();
    store
        .create(thread(thread_id), OWNER)
        .await
        .expect("建线程");
    let mut turn_ids = Vec::new();
    for index in 1..=turns {
        let run_id = RunId::now();
        let turn_id = TurnId::now();
        turn_ids.push(turn_id);
        store.begin_run(thread_id, run_id).await.expect("抢占回合");
        store
            .append(
                thread_id,
                ThreadEvent::TurnStarted(Turn {
                    id: turn_id,
                    thread_id,
                    run_id,
                    index,
                    status: TurnStatus::Running,
                }),
            )
            .await
            .expect("写 turn");
        let items = (0..3)
            .map(|offset| message(turn_id, &format!("第{index}回合-{offset}")))
            .collect();
        store
            .append(thread_id, ThreadEvent::ItemsUpserted { run_id, items })
            .await
            .expect("写 items");
        store
            .append(
                thread_id,
                ThreadEvent::TurnFinished {
                    run_id,
                    turn_id,
                    status: TurnStatus::Completed,
                    usage: None,
                },
            )
            .await
            .expect("收尾回合");
    }
    (thread_id, turn_ids)
}

fn seqs_of(body: &Value) -> Vec<u64> {
    body["items"]
        .as_array()
        .unwrap_or_else(|| panic!("items 必须是数组: {body}"))
        .iter()
        .map(|item| item["seq"].as_u64().expect("item 必须带 seq"))
        .collect()
}

fn turn_ids_of(body: &Value) -> Vec<String> {
    body["items"]
        .as_array()
        .unwrap_or_else(|| panic!("items 必须是数组: {body}"))
        .iter()
        .map(|item| {
            item["turn_id"]
                .as_str()
                .expect("item 必须带 turn_id")
                .to_owned()
        })
        .collect()
}

/// 3 个回合 × 3 条 item，seq = 1..=9。
///
/// - `before_turn=2` → 第 1 个回合的 3 条（seq 1..=3），升序；
/// - `before_turn=3` → 第 1、2 个回合的 6 条；
/// - 带 `limit=2` → "最后 2 条"（seq 2..=3），不是最早的 2 条。
#[tokio::test]
async fn before_turn_returns_the_last_page_of_earlier_turns() {
    let store = MemoryThreadStore::new();
    let (thread_id, turn_ids) = seed(&store, 3).await;
    let harness = Harness::memory_with(Arc::new(store));

    // 第 2 个回合之前 = 只有第 1 个回合。
    let (status, body) = harness.get(thread_id, "?before_turn=2&limit=50").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(seqs_of(&body), vec![1, 2, 3], "只应回第 1 个回合的 items");
    assert!(
        turn_ids_of(&body)
            .iter()
            .all(|turn| turn == &turn_ids[0].to_string()),
        "第 2 个回合的 item 不能出现: {body}"
    );
    // 本页的 turns 也只剩第 1 个回合。
    assert_eq!(
        body["turns"].as_array().map(Vec::len),
        Some(1),
        "分页后 turns 只派生本页的回合: {body}"
    );

    // 第 3 个回合之前 = 前两个回合。
    let (status, body) = harness.get(thread_id, "?before_turn=3&limit=50").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(seqs_of(&body), vec![1, 2, 3, 4, 5, 6]);

    // 最后一页语义：取的是**离锚点最近的 K 条**（seq 2、3），不是最早的 2 条。
    let (status, body) = harness.get(thread_id, "?before_turn=2&limit=2").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        seqs_of(&body),
        vec![2, 3],
        "limit 是最后 K 条，不是最早 K 条"
    );
    assert!(
        body["prev_cursor"].as_u64().is_some(),
        "还有更旧的页 → prev_cursor 必须给出: {body}"
    );

    // 第 1 个回合之前没有 item：空页（不 500）。
    let (status, body) = harness.get(thread_id, "?before_turn=1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(seqs_of(&body).is_empty(), "第 1 个回合之前是空页: {body}");
}

/// `before_turn` 与 `before`（或 `after`）同时给 → 400 `cursor_conflict`。
///
/// 以前 `before_turn` 被静默忽略、`before` 生效：前端以为在按回合翻页，实际
/// 拿到的是另一段历史。明确报错比"猜一个"诚实。
#[tokio::test]
async fn before_turn_with_a_seq_cursor_is_a_conflict() {
    let store = MemoryThreadStore::new();
    let (thread_id, _) = seed(&store, 2).await;
    let harness = Harness::memory_with(Arc::new(store));

    for query in ["?before_turn=2&before=5", "?before_turn=2&after=5"] {
        let (status, body) = harness.get(thread_id, query).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        assert_eq!(
            body["detail"]["code"], "cursor_conflict",
            "错误码必须明确（前端据此提示/回退）: {body}"
        );
        assert!(
            body["detail"]["message"]
                .as_str()
                .is_some_and(|m| !m.is_empty()),
            "错误体必须带 message: {body}"
        );
    }

    // 对照：只给 before 仍然可用（旧行为不回归）。
    let (status, body) = harness.get(thread_id, "?before=5&limit=2").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(seqs_of(&body), vec![3, 4]);
}

/// 不存在的回合 → 200 空页（不是 500，也不是"整条线程"）。
///
/// 两种"不存在"：`before_turn=0`（序号从 1 起）与超出末回合的 `before_turn=99`。
/// 都拿不到锚点，所以回空页；前端只有在拿到真实 `turn_index` 时才会用它翻页。
#[tokio::test]
async fn before_turn_without_that_turn_is_an_empty_page() {
    let store = MemoryThreadStore::new();
    let (thread_id, _) = seed(&store, 3).await;
    let harness = Harness::memory_with(Arc::new(store));

    for query in ["?before_turn=0", "?before_turn=99"] {
        let (status, body) = harness.get(thread_id, query).await;
        assert_eq!(status, StatusCode::OK, "{query} 不能 500: {body}");
        assert!(seqs_of(&body).is_empty(), "{query} 没有锚点 → 空页: {body}");
    }

    // 不存在的线程仍然是 404（空页不等于"线程可以不存在"）。
    let (status, _) = harness.get(ThreadId::now(), "?before_turn=1").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

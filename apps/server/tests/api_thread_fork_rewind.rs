//! 对话分叉 / 回溯的契约测试（issue #195 / ADR 0031）。
//!
//! 离网：`AppState::builder(..., None)` + 显式注入 `MemoryThreadStore`，模型目录用
//! `dev_echo`。断言状态码 + 响应体 + 关键响应头，覆盖：
//! - fork 到某条 item 的历史逐条一致，源线程不变，新线程能继续对话；
//! - 未完成 run 时 fork / rewind → 409，且不留脏状态；
//! - rewind 的确认、边界、审计、retry 不可续跑；
//! - 非 owner / 跨线程 item 一律 404。

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode, header};
use axum::response::Response;
use http_body_util::BodyExt;
use roostbot_api::catalog::FixedModelFactory;
use roostbot_api::{Admission, AppState, EchoModel, ModelCatalog, router};
use roostbot_core::{Env, ItemId, RunId, Settings, ThreadId, TurnId, WorkspaceId};
use roostbot_protocol::item::{ImageRef, Item, ItemKind, ItemStatus, Thread, ThreadSettings};
use roostbot_protocol::{Turn, TurnStatus};
use roostbot_store::{MemoryThreadStore, ThreadEvent, ThreadStore};
use serde_json::{Value, json};
use tower::ServiceExt;

const ALICE: &str = "Bearer alice-token";
const BOB: &str = "Bearer bob-token";

fn settings(data_dir: PathBuf) -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        market_base_url: None,
        market_disabled: false,
        data_dir,
        jwks_url: None,
        jwt_audience: "authenticated".to_owned(),
        service_token: None,
        integrations: roostbot_core::IntegrationSettings::default(),
    }
}

struct Harness {
    app: Router,
    threads: Arc<MemoryThreadStore>,
    _dir: tempfile::TempDir,
}

impl Harness {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("建临时 data_dir");
        let threads = Arc::new(MemoryThreadStore::new());
        let state = AppState::builder(settings(dir.path().to_path_buf()), None)
            .with_thread_store(threads.clone())
            .with_admission(Admission::with_limit(8))
            .with_catalog(Arc::new(ModelCatalog::dev_echo()))
            .with_model_factory(Arc::new(FixedModelFactory::new(Arc::new(EchoModel))))
            .build();
        Self {
            app: router(state),
            threads,
            _dir: dir,
        }
    }

    async fn send(
        &self,
        method: &str,
        uri: &str,
        token: &str,
        body: Option<Value>,
    ) -> (StatusCode, HeaderMap, Value) {
        let body = body.map(|json| json.to_string().into_bytes());
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::AUTHORIZATION, token);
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
        let headers = response.headers().clone();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读响应体")
            .to_bytes()
            .to_vec();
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
        (status, headers, json)
    }

    async fn create_thread(&self, token: &str, title: &str) -> ThreadId {
        let (status, body_headers, body) = self
            .send(
                "POST",
                "/api/v1/threads",
                token,
                Some(json!({ "title": title })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "建线程失败: {body}");
        assert!(body_headers.contains_key(header::CONTENT_LOCATION));
        body["id"]
            .as_str()
            .expect("线程 id")
            .parse::<ThreadId>()
            .expect("合法 UUID")
    }

    async fn get_items(&self, token: &str, thread_id: ThreadId) -> Vec<Value> {
        let (status, _, body) = self
            .send("GET", &format!("/api/v1/threads/{thread_id}"), token, None)
            .await;
        assert_eq!(status, StatusCode::OK, "读历史失败: {body}");
        body["items"].as_array().expect("items").clone()
    }

    async fn wait_for_user_message(&self, token: &str, thread_id: ThreadId, text: &str) {
        for _ in 0..100 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let items = self.get_items(token, thread_id).await;
            if items
                .iter()
                .any(|item| item["type"] == "user_message" && item["text"].as_str() == Some(text))
            {
                return;
            }
        }
        panic!("5s 内没看到新线程里的用户消息: {text}");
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

fn agent_message(turn_id: TurnId, text: &str) -> Item {
    Item {
        id: ItemId::now(),
        turn_id,
        status: ItemStatus::Completed,
        seq: None,
        kind: ItemKind::AgentMessage {
            text: text.to_owned(),
        },
    }
}

async fn append_turn(
    harness: &Harness,
    thread_id: ThreadId,
    items: Vec<Item>,
    status: TurnStatus,
) -> (RunId, TurnId) {
    let run_id = RunId::now();
    let turn_id = items.first().map_or_else(TurnId::now, |item| item.turn_id);
    harness
        .threads
        .begin_run(thread_id, run_id)
        .await
        .expect("占住线程");
    harness
        .threads
        .append(
            thread_id,
            ThreadEvent::TurnStarted(Turn {
                id: turn_id,
                thread_id,
                run_id,
                index: 1,
                status: TurnStatus::Running,
            }),
        )
        .await
        .expect("写 turn");
    harness
        .threads
        .append(thread_id, ThreadEvent::ItemsUpserted { run_id, items })
        .await
        .expect("写 items");
    harness
        .threads
        .append(
            thread_id,
            ThreadEvent::TurnFinished {
                run_id,
                turn_id,
                status,
                usage: None,
            },
        )
        .await
        .expect("收口 run");
    (run_id, turn_id)
}

fn code_of(body: &Value) -> &str {
    body["detail"]["code"]
        .as_str()
        .unwrap_or_else(|| panic!("错误体 detail 必须是对象: {body}"))
}

/// fork：历史逐条一致、源线程不变、新线程能继续对话。
#[tokio::test]
async fn fork_copies_history_up_to_the_item_and_continues() {
    let harness = Harness::new();
    let thread_id = harness.create_thread(ALICE, "原线程").await;
    let turn = TurnId::now();
    let first = message(turn, "第一句");
    let second = agent_message(turn, "第一条回复");
    let third = message(turn, "第三句");
    let from_item = second.id;
    append_turn(
        &harness,
        thread_id,
        vec![first.clone(), second.clone(), third.clone()],
        TurnStatus::Completed,
    )
    .await;

    let before = harness.get_items(ALICE, thread_id).await;
    assert_eq!(before.len(), 3);

    let (status, headers, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{thread_id}/fork?from_item={from_item}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "fork 失败: {body}");
    let new_id = body["thread_id"].as_str().expect("thread_id");
    assert_eq!(body["id"], new_id, "id 与 thread_id 必须一致");
    assert_ne!(body["id"], thread_id.to_string(), "必须是新线程");
    assert_eq!(body["forked_from_thread_id"], thread_id.to_string());
    assert_eq!(body["forked_from_item_id"], from_item.to_string());
    assert_eq!(body["item_count"], 2);
    assert_eq!(body["title"], "原线程");
    assert_eq!(
        headers
            .get(header::CONTENT_LOCATION)
            .expect("201 必须带 Content-Location")
            .to_str()
            .expect("头值"),
        format!("/api/v1/threads/{new_id}")
    );

    let forked = harness
        .get_items(ALICE, new_id.parse::<ThreadId>().expect("UUID"))
        .await;
    assert_eq!(forked.len(), 2, "只复制到 from_item（含）");
    assert_eq!(forked[0]["id"], first.id.to_string());
    assert_eq!(forked[1]["id"], second.id.to_string());
    assert_eq!(forked[1]["seq"], 2, "seq 原样保留");

    // 源线程一个字节都不改。
    assert_eq!(harness.get_items(ALICE, thread_id).await, before);

    // 新线程能继续对话：用户消息落在新线程，源线程仍是 3 条。
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{new_id}/messages"),
            ALICE,
            Some(json!({ "message": "fork 之后" })),
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "新线程起回合失败: {body}");
    harness
        .wait_for_user_message(
            ALICE,
            new_id.parse::<ThreadId>().expect("UUID"),
            "fork 之后",
        )
        .await;
    let source_after = harness.get_items(ALICE, thread_id).await;
    assert_eq!(source_after.len(), 3, "源线程不能被继续对话写入");
}

/// 未完成 run：fork → 409，不产生新线程。
#[tokio::test]
async fn fork_rejects_unfinished_run_without_dirty_state() {
    let harness = Harness::new();
    let thread_id = harness.create_thread(ALICE, "正在跑").await;
    let turn = TurnId::now();
    let item = message(turn, "等一等");
    let run_id = RunId::now();
    harness
        .threads
        .begin_run(thread_id, run_id)
        .await
        .expect("占住线程");
    harness
        .threads
        .append(
            thread_id,
            ThreadEvent::ItemUpserted {
                run_id,
                item: item.clone(),
            },
        )
        .await
        .expect("写 item");

    let threads_before = harness.threads.list(100).await.expect("列线程").len();
    let items_before = harness.get_items(ALICE, thread_id).await;

    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{thread_id}/fork?from_item={}", item.id),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "必须明确 409: {body}");
    assert_eq!(code_of(&body), "thread_busy");
    assert_eq!(
        harness.threads.list(100).await.expect("列线程").len(),
        threads_before,
        "被拒的 fork 不能留下半个新线程"
    );
    assert_eq!(harness.get_items(ALICE, thread_id).await, items_before);
}

/// fork 的 404 / 400 边界。
#[tokio::test]
async fn fork_rejects_foreign_item_and_missing_param() {
    let harness = Harness::new();
    let first_thread = harness.create_thread(ALICE, "线程一").await;
    let second_thread = harness.create_thread(ALICE, "线程二").await;
    let turn = TurnId::now();
    let own = message(turn, "自己的");
    append_turn(
        &harness,
        first_thread,
        vec![own.clone()],
        TurnStatus::Completed,
    )
    .await;
    let foreign = message(turn, "别的线程");
    append_turn(
        &harness,
        second_thread,
        vec![foreign.clone()],
        TurnStatus::Completed,
    )
    .await;

    let (status, _, body) = harness
        .send(
            "POST",
            &format!(
                "/api/v1/threads/{first_thread}/fork?from_item={}",
                foreign.id
            ),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(code_of(&body), "fork_item_not_found");

    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{first_thread}/fork"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(code_of(&body), "missing_item_id");

    // 非 owner：与读历史同一个 404，不泄露存在性。
    let (status, _, _) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{first_thread}/fork?from_item={}", own.id),
            BOB,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// rewind：删到 to_item（含保留），边界 / 审计 / 不可 retry。
#[tokio::test]
async fn rewind_truncates_audits_and_blocks_old_turn_retry() {
    let harness = Harness::new();
    let thread_id = harness.create_thread(ALICE, "要回退").await;
    let turn1 = TurnId::now();
    let first = message(turn1, "一");
    let second = agent_message(turn1, "二");
    append_turn(
        &harness,
        thread_id,
        vec![first.clone(), second.clone()],
        TurnStatus::Completed,
    )
    .await;
    let turn2 = TurnId::now();
    let third = message(turn2, "三");
    let fourth = agent_message(turn2, "四");
    append_turn(
        &harness,
        thread_id,
        vec![third.clone(), fourth.clone()],
        TurnStatus::Failed,
    )
    .await;

    // 没确认：400，且一条都不删。
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{thread_id}/rewind?to_item={}", second.id),
            ALICE,
            Some(json!({})),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(code_of(&body), "rewind_confirmation_required");
    assert_eq!(harness.get_items(ALICE, thread_id).await.len(), 4);

    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{thread_id}/rewind?to_item={}", second.id),
            ALICE,
            Some(json!({ "confirm": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "rewind 失败: {body}");
    assert_eq!(body["thread_id"], thread_id.to_string());
    assert_eq!(body["to_item_id"], second.id.to_string());
    assert_eq!(body["to_seq"], 2);
    assert_eq!(body["removed_items"], 2);

    // 旧 item 不可见。
    let remaining = harness.get_items(ALICE, thread_id).await;
    assert_eq!(remaining.len(), 2);
    assert_eq!(remaining[0]["id"], first.id.to_string());
    assert_eq!(remaining[1]["id"], second.id.to_string());

    // 有审计记录（内存实现暴露给测试；PG 侧是 `thread_rewinds` 行）。
    assert_eq!(harness.threads.rewind_count(thread_id), 1);

    // 被截掉的 turn 的 run 仍在账本里，但 turn_id 已清空 → retry 不能借旧 run 续跑。
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{thread_id}/retry"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "旧 turn 不能 retry: {body}");
    assert_eq!(code_of(&body), "retry_no_turn");

    // 边界：再回退到当前最后一条 = 删 0 条（幂等，不是错误）。
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{thread_id}/rewind?to_item={}", second.id),
            ALICE,
            Some(json!({ "confirm": true })),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["removed_items"], 0);
    assert_eq!(harness.threads.rewind_count(thread_id), 2);

    // 已删的 item 再作为锚点：404。
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{thread_id}/rewind?to_item={}", third.id),
            ALICE,
            Some(json!({ "confirm": true })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(code_of(&body), "rewind_item_not_found");
}

/// rewind 遇到 running run：409，不删任何 item。
#[tokio::test]
async fn rewind_rejects_unfinished_run() {
    let harness = Harness::new();
    let thread_id = harness.create_thread(ALICE, "正在跑").await;
    let turn = TurnId::now();
    let item = message(turn, "保留");
    let run_id = RunId::now();
    harness
        .threads
        .begin_run(thread_id, run_id)
        .await
        .expect("占住线程");
    harness
        .threads
        .append(
            thread_id,
            ThreadEvent::ItemUpserted {
                run_id,
                item: item.clone(),
            },
        )
        .await
        .expect("写 item");

    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{thread_id}/rewind?to_item={}", item.id),
            ALICE,
            Some(json!({ "confirm": true })),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(code_of(&body), "thread_busy");
    assert_eq!(harness.get_items(ALICE, thread_id).await.len(), 1);
    assert_eq!(harness.threads.rewind_count(thread_id), 0);
}

/// rewind 的归属与 item 边界。
#[tokio::test]
async fn rewind_rejects_foreign_thread_and_item() {
    let harness = Harness::new();
    let thread_id = harness.create_thread(ALICE, "线程一").await;
    let other_id = harness.create_thread(ALICE, "线程二").await;
    let turn = TurnId::now();
    let item = message(turn, "一");
    append_turn(
        &harness,
        thread_id,
        vec![item.clone()],
        TurnStatus::Completed,
    )
    .await;
    let foreign = message(turn, "二");
    append_turn(
        &harness,
        other_id,
        vec![foreign.clone()],
        TurnStatus::Completed,
    )
    .await;

    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{thread_id}/rewind?to_item={}", foreign.id),
            ALICE,
            Some(json!({ "confirm": true })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(code_of(&body), "rewind_item_not_found");

    let (status, _, _) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{thread_id}/rewind?to_item={}", item.id),
            BOB,
            Some(json!({ "confirm": true })),
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(harness.get_items(ALICE, thread_id).await.len(), 1);
}

/// fork 复制的是引用：图片 / artifact 的 path / payload 原样带过去，没有内联字节。
#[tokio::test]
async fn fork_preserves_artifact_and_image_references_without_copying_files() {
    let harness = Harness::new();
    let thread_id = harness.create_thread(ALICE, "引用").await;
    let turn = TurnId::now();
    let image = ImageRef {
        id: "019a-image".to_owned(),
        media_type: "image/png".to_owned(),
        path: ".agents/uploads/019a-image.png".to_owned(),
        url: String::new(),
        description: "GOOGL 1D".to_owned(),
        width: Some(800),
        height: Some(600),
    };
    let user = Item {
        id: ItemId::now(),
        turn_id: turn,
        status: ItemStatus::Completed,
        seq: None,
        kind: ItemKind::UserMessage {
            text: "看图".to_owned(),
            images: vec![image.clone()],
        },
    };
    let artifact = json!({
        "type": "chart_annotation",
        "op": "add",
        "chart_id": "GOOGL:1day",
        "annotations": [{"annotation_id": "ann-1", "price": 205.0}],
    });
    let tool = Item {
        id: ItemId::now(),
        turn_id: turn,
        status: ItemStatus::Completed,
        seq: None,
        kind: ItemKind::ToolResult {
            call_id: "c1".to_owned(),
            ok: true,
            preview: "已画 1 条".to_owned(),
            artifact: Some(artifact.clone()),
        },
    };
    append_turn(&harness, thread_id, vec![user, tool], TurnStatus::Completed).await;

    let items = harness.get_items(ALICE, thread_id).await;
    let last = items[1]["id"].as_str().expect("item id").to_owned();
    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{thread_id}/fork?from_item={last}"),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let new_id = body["id"].as_str().expect("id");
    let forked = harness
        .get_items(ALICE, new_id.parse::<ThreadId>().expect("UUID"))
        .await;
    assert_eq!(forked.len(), 2);
    // 图片是同一个 path 的引用，不是复制的字节。
    assert_eq!(
        forked[0]["images"][0]["path"],
        ".agents/uploads/019a-image.png"
    );
    assert!(forked[0]["images"][0].get("data").is_none());
    // artifact 引用逐字段一致（卡片能在新线程里继续渲染）。
    assert_eq!(forked[1]["artifact"], artifact);
}

/// fork 复制的线程元数据：workspace / settings / parent / bot 一并带过去。
#[tokio::test]
async fn fork_copies_thread_metadata() {
    let harness = Harness::new();
    let thread_id = harness.create_thread(ALICE, "元数据").await;
    let parent = ThreadId::now();
    let workspace_id = WorkspaceId::now();
    // 直接建一条带完整元数据的线程（API 没有暴露 settings / parent 的写入）。
    harness
        .threads
        .create(
            Thread {
                id: thread_id,
                workspace_id,
                title: Some("元数据".to_owned()),
                parent_thread_id: Some(parent),
                bot_id: None,
                settings: ThreadSettings {
                    model: Some("dev_echo".to_owned()),
                    subagents_allowed: Some(false),
                    ..ThreadSettings::default()
                },
                updated_at: String::new(),
            },
            "user-alice-token",
        )
        .await
        .expect("建线程");
    let turn = TurnId::now();
    let item = message(turn, "一");
    append_turn(
        &harness,
        thread_id,
        vec![item.clone()],
        TurnStatus::Completed,
    )
    .await;

    let (status, _, body) = harness
        .send(
            "POST",
            &format!("/api/v1/threads/{thread_id}/fork?from_item={}", item.id),
            ALICE,
            None,
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["workspace_id"], workspace_id.to_string());
    assert_eq!(body["llm_model"], "dev_echo");
    assert_eq!(body["subagents_allowed"], false);
    let new_id = body["id"].as_str().expect("id").to_owned();
    let (status, _, history) = harness
        .send("GET", &format!("/api/v1/threads/{new_id}"), ALICE, None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(history["thread"]["parent_thread_id"], parent.to_string());
    assert_eq!(history["thread"]["settings"]["model"], "dev_echo");
}

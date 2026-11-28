//! `GET /api/v1/threads/{id}` 的游标分页契约。
//!
//! 两套存储跑**同一组断言**（`assert_store_contract` / `seed_and_read_page`）：
//! - 内存实现：默认就跑，不需要数据库；
//! - PG 实现：`DATABASE_URL` 存在才跑，否则打印 skip 原因后返回。
//!
//! 关键不变量：
//! - 两个方向都返回**升序** items（前端不必按方向重排）；
//! - 游标是排他 seq（不会重复边界那条）；
//! - 默认（无游标）是**最新一页**，不是最旧一页；
//! - 一页只取 `limit + 1` 行（多的一条只用于判断方向），长线程打开不随总条数变慢。

use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use roostbot_api::{Admission, AppState, EchoModel};
use roostbot_core::{Env, RunId, Settings, ThreadId, TurnId, WorkspaceId};
use roostbot_db::repo::items::ItemPageCursor;
use roostbot_protocol::item::{Item, ItemId, ItemKind, ItemStatus, ThreadSettings};
use roostbot_protocol::{Thread, Turn, TurnStatus};
use roostbot_store::thread::{PageCursor, StoredPage};
use roostbot_store::{MemoryThreadStore, PgThreadStore, StoreError, ThreadEvent, ThreadStore};
use serde_json::{Value, json};
use tower::ServiceExt;

const TOKEN: &str = "test-token";
const OWNER: &str = "user-test-token";

// ------------------------------------------------------------------ 夹具

fn test_settings() -> Settings {
    Settings {
        env: Env::Dev,
        addr: "127.0.0.1:0".to_owned(),
        log_filter: "info".to_owned(),
        database_url: None,
        db_max_connections: 1,
        data_dir: std::env::temp_dir().join("roostbot-history-pagination-test"),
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
    store: Arc<dyn ThreadStore>,
}

impl Harness {
    /// 内存存储 + 独立 `AppState`：路由层测试不碰数据库。
    fn memory() -> Self {
        let store: Arc<dyn ThreadStore> = Arc::new(MemoryThreadStore::new());
        let state = AppState::with_components(
            test_settings(),
            None,
            Admission::with_limit(4),
            store.clone(),
            Arc::new(EchoModel),
        );
        Self {
            app: roostbot_api::router(state),
            store,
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
        title: Some("分页测试".to_owned()),
        parent_thread_id: None,
        bot_id: None,
        settings: ThreadSettings::default(),
        updated_at: "2026-11-27T00:00:00Z".to_owned(),
    }
}

fn message(turn_id: TurnId, index: usize) -> Item {
    Item {
        id: ItemId::now(),
        turn_id,
        status: ItemStatus::Completed,
        seq: None,
        kind: ItemKind::UserMessage {
            text: format!("消息{index}"),
            images: Vec::new(),
        },
    }
}

/// 建线程 + 回合，再一次性写入 `count` 条 item（seq = 1..=count）。
async fn seed(store: &dyn ThreadStore, count: usize) -> (ThreadId, TurnId) {
    let thread_id = ThreadId::now();
    let run_id = RunId::now();
    let turn_id = TurnId::now();
    store
        .create(thread(thread_id), OWNER)
        .await
        .expect("建线程");
    store.begin_run(thread_id, run_id).await.expect("抢占回合");
    store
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
    if count > 0 {
        let items = (0..count).map(|index| message(turn_id, index)).collect();
        store
            .append(thread_id, ThreadEvent::ItemsUpserted { run_id, items })
            .await
            .expect("写 items");
    }
    (thread_id, turn_id)
}

fn seqs(page: &StoredPage) -> Vec<u64> {
    page.items
        .iter()
        .map(|item| item.seq.expect("从存储读出的 item 必须带 seq"))
        .collect()
}

fn seqs_of(body: &Value) -> Vec<u64> {
    body["items"]
        .as_array()
        .unwrap_or_else(|| panic!("items 必须是数组: {body}"))
        .iter()
        .map(|item| item["seq"].as_u64().expect("item 必须带 seq"))
        .collect()
}

// ------------------------------------------------------- 存储层：同一组断言

/// 两套实现共用的分页语义。任何一条在 PG 上漂移，PG 测试都会失败。
async fn assert_store_contract(store: &dyn ThreadStore) {
    // 1. 空线程：items 空、两个游标都是 None，但线程元数据在。
    let (empty_thread, _) = seed(store, 0).await;
    let empty = store
        .load_page(empty_thread, PageCursor::default(), 5)
        .await
        .expect("读空线程");
    assert!(empty.items.is_empty(), "空线程不该有 items");
    assert_eq!(empty.next_cursor, None);
    assert_eq!(empty.prev_cursor, None);
    assert!(empty.thread.is_some(), "空线程仍要返回线程元数据");

    // 不存在的线程 → NotFound（路由据此回 404）。
    let missing = store
        .load_page(ThreadId::now(), PageCursor::default(), 5)
        .await;
    assert!(
        matches!(missing, Err(StoreError::NotFound(_))),
        "不存在的线程必须 NotFound: {missing:?}"
    );

    // 2. 20 条、limit=5、无游标 → 最新 5 条（升序），prev 指向更旧。
    let (thread_id, _) = seed(store, 20).await;
    let newest = store
        .load_page(thread_id, PageCursor::default(), 5)
        .await
        .expect("读最新一页");
    assert_eq!(seqs(&newest), vec![16, 17, 18, 19, 20]);
    assert_eq!(newest.next_cursor, None, "最新一页后面没有更新的");
    assert_eq!(newest.prev_cursor, Some(16), "prev 应指向更旧页的边界");

    // 3. before 连续翻到最旧：每页 5 条、无重复无遗漏，最后 prev=None。
    let mut pages = vec![seqs(&newest)];
    let mut cursor = newest.prev_cursor;
    while let Some(before) = cursor {
        let older = store
            .load_page(
                thread_id,
                PageCursor {
                    after: None,
                    before: Some(before),
                },
                5,
            )
            .await
            .expect("向前翻页");
        assert_eq!(older.items.len(), 5, "中间页应满 5 条");
        assert_eq!(
            older.next_cursor,
            older.items.last().and_then(|item| item.seq),
            "更旧页的 next_cursor 应指回更新方向"
        );
        pages.push(seqs(&older));
        cursor = older.prev_cursor;
    }
    let mut collected: Vec<u64> = pages.iter().rev().flatten().copied().collect();
    assert_eq!(
        collected,
        (1..=20).collect::<Vec<_>>(),
        "before 翻页必须无重复、无遗漏"
    );
    collected.sort_unstable();
    collected.dedup();
    assert_eq!(collected.len(), 20, "不能有重复的 item");

    // 4. after 向后翻：与旧的 `after` 语义一致（兼容）。
    let forward = store
        .load_page(
            thread_id,
            PageCursor {
                after: Some(10),
                before: None,
            },
            5,
        )
        .await
        .expect("向后翻页");
    assert_eq!(seqs(&forward), vec![11, 12, 13, 14, 15]);
    assert_eq!(forward.next_cursor, Some(15));
    let tail = store
        .load_page(
            thread_id,
            PageCursor {
                after: Some(15),
                before: None,
            },
            5,
        )
        .await
        .expect("再向后翻页");
    assert_eq!(seqs(&tail), vec![16, 17, 18, 19, 20]);
    assert_eq!(tail.next_cursor, None, "到了最新一条就没有下一页");

    // 5. 边界：limit 超过总数、limit=1。
    let (small_thread, _) = seed(store, 7).await;
    let whole = store
        .load_page(small_thread, PageCursor::default(), 50)
        .await
        .expect("limit 大于总数");
    assert_eq!(seqs(&whole), (1..=7).collect::<Vec<_>>());
    assert_eq!(whole.next_cursor, None);
    assert_eq!(whole.prev_cursor, None);

    let single = store
        .load_page(thread_id, PageCursor::default(), 1)
        .await
        .expect("limit=1");
    assert_eq!(seqs(&single), vec![20]);
    assert_eq!(single.prev_cursor, Some(20));
    assert_eq!(single.next_cursor, None);

    // 6. 游标正好落在某条 seq 上 → 不重复该条（排他）。
    let before_on_seq = store
        .load_page(
            thread_id,
            PageCursor {
                after: None,
                before: Some(16),
            },
            5,
        )
        .await
        .expect("before 落在已有 seq");
    assert_eq!(seqs(&before_on_seq), vec![11, 12, 13, 14, 15]);
    assert!(
        !seqs(&before_on_seq).contains(&16),
        "before 是排他游标，不能重复边界 item"
    );
    let after_on_seq = store
        .load_page(
            thread_id,
            PageCursor {
                after: Some(16),
                before: None,
            },
            5,
        )
        .await
        .expect("after 落在已有 seq");
    assert_eq!(seqs(&after_on_seq), vec![17, 18, 19, 20]);
    assert!(!seqs(&after_on_seq).contains(&16));

    // 两个游标同时给：存储层按区间交集处理（HTTP 层会拒绝，返回 400）。
    let window = store
        .load_page(
            thread_id,
            PageCursor {
                after: Some(5),
                before: Some(10),
            },
            3,
        )
        .await
        .expect("区间交集");
    assert_eq!(seqs(&window), vec![6, 7, 8]);
}

/// `turn_start_seqs`：每个回合的首个 seq，按 seq 升序（`before_turn` 的锚点）。
///
/// 两个实现必须给出同一组锚点：内存是"遍历 items 分组"，PG 是一条
/// `group by turn_id` + `min(seq)` 的聚合。
async fn assert_turn_start_contract(store: &dyn ThreadStore) {
    // 空线程（有 turn 行、没有 item）：空表，不是 NotFound。
    let (empty_thread, _) = seed(store, 0).await;
    let empty = store
        .turn_start_seqs(empty_thread)
        .await
        .expect("读空线程的回合锚点");
    assert!(empty.is_empty(), "没有 item 就没有锚点");

    // 3 个回合 × 2 条 item → 首 seq = 1 / 3 / 5。
    let thread_id = ThreadId::now();
    store
        .create(thread(thread_id), OWNER)
        .await
        .expect("建线程");
    let mut turn_ids = Vec::new();
    for index in 1..=3_u32 {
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
        let items = (0..2)
            .map(|offset| message(turn_id, index as usize * 10 + offset))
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

    let starts = store.turn_start_seqs(thread_id).await.expect("读回合锚点");
    assert_eq!(
        starts.iter().map(|(_, seq)| *seq).collect::<Vec<_>>(),
        vec![1, 3, 5],
        "每个回合的首个 seq，按 seq 升序"
    );
    assert_eq!(
        starts
            .iter()
            .map(|(turn_id, _)| *turn_id)
            .collect::<Vec<_>>(),
        turn_ids,
        "锚点按回合的阅读顺序排列（= turn_index 的顺序）"
    );

    // before_turn 的用法：第 2 个回合的首 seq = 3 → `seq < 3` 只剩第 1 回合。
    let first_turn = store
        .load_page(
            thread_id,
            PageCursor {
                after: None,
                before: Some(starts[1].1),
            },
            10,
        )
        .await
        .expect("用锚点翻旧页");
    assert_eq!(seqs(&first_turn), vec![1, 2]);
}

/// 5000 条线程只读一页：返回条数 = limit（不是 5000），统计仍能读出总量。
async fn seed_and_read_one_page(store: &dyn ThreadStore) -> ThreadId {
    const TOTAL: usize = 5_000;
    const LIMIT: usize = 5;
    let (thread_id, _) = seed(store, TOTAL).await;

    let page = store
        .load_page(thread_id, PageCursor::default(), LIMIT)
        .await
        .expect("读长线程的一页");
    assert_eq!(
        page.items.len(),
        LIMIT,
        "5000 条的线程也只能返回一页（{LIMIT} 条），不能全量加载后切片"
    );
    assert_eq!(seqs(&page), (4_996..=5_000).collect::<Vec<_>>());
    assert_eq!(page.prev_cursor, Some(4_996));
    assert_eq!(page.next_cursor, None);

    // 总量仍然来自 `count(*)`，不靠加载 items 得到。
    let stats = store.stats(thread_id).await.expect("读统计");
    assert_eq!(stats.item_count, TOTAL as u64);
    thread_id
}

#[tokio::test]
async fn memory_store_matches_pagination_contract() {
    let store = MemoryThreadStore::new();
    assert_store_contract(&store).await;
    assert_turn_start_contract(&store).await;
    let thread_id = seed_and_read_one_page(&store).await;

    // 长线程翻到中段也只返回一页，且方向、游标正确。
    let middle = store
        .load_page(
            thread_id,
            PageCursor {
                after: None,
                before: Some(2_500),
            },
            5,
        )
        .await
        .expect("翻到中段");
    assert_eq!(seqs(&middle), vec![2_495, 2_496, 2_497, 2_498, 2_499]);
}

#[tokio::test]
async fn pg_store_matches_memory_pagination_contract() {
    let Some(mut settings) = pg_settings() else {
        eprintln!("skip: DATABASE_URL 未设置，PG 分页契约未跑（内存实现已覆盖同一组断言）");
        return;
    };
    settings.db_max_connections = 2;
    let pool = roostbot_db::connect(&settings)
        .await
        .expect("连接数据库失败");
    roostbot_db::migrate(&pool).await.expect("迁移失败");
    let store = PgThreadStore::new(pool.clone());

    assert_store_contract(&store).await;
    assert_turn_start_contract(&store).await;
    let thread_id = seed_and_read_one_page(&store).await;

    // #8 的直接断言：SQL 侧一页只取 `limit + 1` 行（多的一条用于判断方向）。
    let repo_page =
        roostbot_db::ItemRepo::list_page(&pool, thread_id, ItemPageCursor::default(), 5)
            .await
            .expect("仓储分页查询");
    assert_eq!(
        repo_page.items.len(),
        6,
        "SQL 只应取 limit+1 行，实际 {} 行",
        repo_page.items.len()
    );
    assert!(repo_page.has_older, "5000 条的线程最新页前面必然还有");
    assert!(!repo_page.has_newer, "最新页后面没有更新的行");
    assert_eq!(
        repo_page.items.last().and_then(|item| item.seq),
        Some(5_000)
    );
}

fn pg_settings() -> Option<Settings> {
    let url = std::env::var("DATABASE_URL").ok()?;
    let mut settings = test_settings();
    settings.database_url = Some(url);
    Some(settings)
}

// ------------------------------------------------------------ 路由层：HTTP 契约

#[tokio::test]
async fn get_thread_empty_thread_has_no_cursors() {
    let harness = Harness::memory();
    let (thread_id, _) = seed(&*harness.store, 0).await;

    let (status, body) = harness.get(thread_id, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"].as_array().unwrap().len(), 0);
    assert!(body["turns"].as_array().unwrap().is_empty());
    assert_eq!(body["next_cursor"], Value::Null);
    assert_eq!(body["prev_cursor"], Value::Null);
    assert_eq!(body["thread"]["id"], json!(thread_id.to_string()));
}

#[tokio::test]
async fn get_thread_default_returns_newest_page() {
    let harness = Harness::memory();
    let (thread_id, _) = seed(&*harness.store, 20).await;

    let (status, body) = harness.get(thread_id, "?limit=5").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(seqs_of(&body), vec![16, 17, 18, 19, 20]);
    assert_eq!(body["next_cursor"], json!(null));
    assert_eq!(body["prev_cursor"], json!(16));
    // 返回体字段不变，另加 prev_cursor。
    assert!(body.get("thread").is_some());
    assert!(body.get("turns").is_some());
    assert_eq!(body["turns"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn get_thread_before_walks_to_oldest_without_gaps() {
    let harness = Harness::memory();
    let (thread_id, _) = seed(&*harness.store, 20).await;

    let (status, body) = harness.get(thread_id, "?limit=5").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut pages = vec![seqs_of(&body)];
    let mut cursor = body["prev_cursor"].as_u64();

    while let Some(before) = cursor {
        let (status, page) = harness
            .get(thread_id, &format!("?limit=5&before={before}"))
            .await;
        assert_eq!(status, StatusCode::OK, "{page}");
        let page_seqs = seqs_of(&page);
        assert_eq!(page_seqs.len(), 5);
        assert!(
            page_seqs.windows(2).all(|pair| pair[0] < pair[1]),
            "每页都必须升序: {page_seqs:?}"
        );
        cursor = page["prev_cursor"].as_u64();
        pages.push(page_seqs);
    }

    let collected: Vec<u64> = pages.iter().rev().flatten().copied().collect();
    assert_eq!(collected, (1..=20).collect::<Vec<_>>());
}

#[tokio::test]
async fn get_thread_after_stays_compatible_with_old_after_cursor() {
    let harness = Harness::memory();
    let (thread_id, _) = seed(&*harness.store, 20).await;

    let (status, body) = harness.get(thread_id, "?limit=5&after=10").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(seqs_of(&body), vec![11, 12, 13, 14, 15]);
    assert_eq!(body["next_cursor"], json!(15));
    assert_eq!(body["prev_cursor"], json!(11));

    // 旧的翻页方式：拿 next_cursor 当 after 继续。
    let (status, tail) = harness.get(thread_id, "?limit=5&after=15").await;
    assert_eq!(status, StatusCode::OK, "{tail}");
    assert_eq!(seqs_of(&tail), vec![16, 17, 18, 19, 20]);
    assert_eq!(tail["next_cursor"], Value::Null);
}

#[tokio::test]
async fn get_thread_cursor_on_existing_seq_is_exclusive() {
    let harness = Harness::memory();
    let (thread_id, _) = seed(&*harness.store, 20).await;

    let (status, older) = harness.get(thread_id, "?limit=5&before=16").await;
    assert_eq!(status, StatusCode::OK, "{older}");
    assert_eq!(seqs_of(&older), vec![11, 12, 13, 14, 15]);

    let (status, newer) = harness.get(thread_id, "?limit=5&after=16").await;
    assert_eq!(status, StatusCode::OK, "{newer}");
    assert_eq!(seqs_of(&newer), vec![17, 18, 19, 20]);
}

#[tokio::test]
async fn get_thread_limit_edges_above_total_and_single() {
    let harness = Harness::memory();
    let (thread_id, _) = seed(&*harness.store, 7).await;

    let (status, whole) = harness.get(thread_id, "?limit=500").await;
    assert_eq!(status, StatusCode::OK, "{whole}");
    assert_eq!(seqs_of(&whole), (1..=7).collect::<Vec<_>>());
    assert_eq!(whole["next_cursor"], Value::Null);
    assert_eq!(whole["prev_cursor"], Value::Null);

    let (status, single) = harness.get(thread_id, "?limit=1").await;
    assert_eq!(status, StatusCode::OK, "{single}");
    assert_eq!(seqs_of(&single), vec![7]);
    assert_eq!(single["prev_cursor"], json!(7));
    assert_eq!(single["next_cursor"], Value::Null);
}

#[tokio::test]
async fn get_thread_rejects_after_and_before_together() {
    let harness = Harness::memory();
    let (thread_id, _) = seed(&*harness.store, 3).await;

    let (status, body) = harness.get(thread_id, "?after=1&before=3").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(
        body["detail"]["code"], "cursor_conflict",
        "同时给两个方向必须是明确的错误码: {body}"
    );
}

#[tokio::test]
async fn get_thread_on_5000_items_only_returns_one_page() {
    let harness = Harness::memory();
    let (thread_id, _) = seed(&*harness.store, 5_000).await;

    let (status, body) = harness.get(thread_id, "?limit=5").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["items"].as_array().unwrap().len(),
        5,
        "长线程打开只应返回一页，不能把 5000 条都塞进响应"
    );
    assert_eq!(seqs_of(&body), vec![4_996, 4_997, 4_998, 4_999, 5_000]);
    assert_eq!(body["prev_cursor"], json!(4_996));

    // 深翻也仍然是一页。
    let (status, deep) = harness.get(thread_id, "?limit=5&before=2500").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(seqs_of(&deep), vec![2_495, 2_496, 2_497, 2_498, 2_499]);
}

//! 真连 `nats-server -js` 的集成测试。
//!
//! 未设置 `ROOSTBOT_TEST_NATS_URL` 时**跳过**（打印原因、不失败）：默认门禁未必带 NATS。
//! 本机/带 NATS 的门禁跑法：
//!
//! ```bash
//! docker run -d --rm --name nats-frames -p 4222:4222 -p 8222:8222 nats:2.10-alpine -js -m 8222
//! ROOSTBOT_TEST_NATS_URL=nats://127.0.0.1:4222 cargo test -p roostbot-frame-nats
//! ```
//!
//! 测试之间只用各自的 run/thread id 隔离（stream 按 run、KV 按 thread），可以并行。

use std::time::Duration;

use roostbot_core::{ItemId, RunId, ThreadId};
use roostbot_frame_nats::{NatsFramesConfig, connect, connect_with};
use roostbot_protocol::{Frame, Notification};
use tokio::sync::broadcast;

fn test_url() -> Option<String> {
    let url = std::env::var("ROOSTBOT_TEST_NATS_URL")
        .ok()
        .filter(|url| !url.trim().is_empty());
    if url.is_none() {
        eprintln!(
            "跳过 NATS 集成测试：未设置 ROOSTBOT_TEST_NATS_URL（需要先起 `nats-server -js`，见文件头）"
        );
    }
    url
}

fn delta_frame(run_id: RunId, thread_id: ThreadId, delta: &str) -> Frame {
    Frame::new(
        run_id,
        thread_id,
        // 故意给个错的 seq：总线必须用服务端 stream sequence 覆盖它。
        0,
        Notification::ItemDelta {
            item_id: ItemId::now(),
            delta: delta.to_owned(),
            kind: "agent_message".to_owned(),
        },
    )
}

fn seqs(frames: &[Frame]) -> Vec<u64> {
    frames.iter().map(|frame| frame.seq).collect()
}

async fn collect_live(receiver: &mut broadcast::Receiver<Frame>, expected: usize) -> Vec<Frame> {
    let mut frames = Vec::with_capacity(expected);
    while frames.len() < expected {
        let frame = tokio::time::timeout(Duration::from_secs(5), receiver.recv())
            .await
            .expect("等待实时帧超时（5s）")
            .expect("实时广播通道提前关闭");
        frames.push(frame);
    }
    frames
}

/// 1. `emit` 后 `subscribe(None)` 拿到全部帧，seq 从 1 严格递增。
#[tokio::test]
async fn emit_then_subscribe_replays_everything() {
    let Some(url) = test_url() else { return };
    let bus = connect(&url).await.expect("连接 NATS");
    let (thread_id, run_id) = (ThreadId::now(), RunId::now());
    bus.open(thread_id, run_id);
    for text in ["a", "b", "c"] {
        bus.emit(run_id, delta_frame(run_id, thread_id, text));
    }

    let subscription = bus.subscribe(run_id, None).expect("流存在，应能订阅");
    assert_eq!(seqs(&subscription.replay), vec![1, 2, 3]);
    assert!(subscription.live.is_empty());

    bus.remove(run_id);
}

/// 2. `subscribe(Some(2))` 只拿 `seq > 2`。
#[tokio::test]
async fn after_cursor_only_returns_newer_frames() {
    let Some(url) = test_url() else { return };
    let bus = connect(&url).await.expect("连接 NATS");
    let (thread_id, run_id) = (ThreadId::now(), RunId::now());
    bus.open(thread_id, run_id);
    for text in ["a", "b", "c", "d"] {
        bus.emit(run_id, delta_frame(run_id, thread_id, text));
    }

    let subscription = bus.subscribe(run_id, Some(2)).expect("流存在，应能订阅");
    assert_eq!(seqs(&subscription.replay), vec![3, 4]);

    bus.remove(run_id);
}

/// 3. 回放与实时之间不漏帧：emit 3 → subscribe → emit 2 → 5 条、seq 连续。
#[tokio::test]
async fn replay_and_live_have_no_gap() {
    let Some(url) = test_url() else { return };
    let bus = connect(&url).await.expect("连接 NATS");
    let (thread_id, run_id) = (ThreadId::now(), RunId::now());
    bus.open(thread_id, run_id);
    for index in 0..3 {
        bus.emit(
            run_id,
            delta_frame(run_id, thread_id, &format!("历史 {index}")),
        );
    }

    let mut subscription = bus.subscribe(run_id, None).expect("流存在，应能订阅");
    assert_eq!(seqs(&subscription.replay), vec![1, 2, 3]);

    for index in 0..2 {
        bus.emit(
            run_id,
            delta_frame(run_id, thread_id, &format!("实时 {index}")),
        );
    }
    let live = collect_live(&mut subscription.live, 2).await;
    assert_eq!(seqs(&live), vec![4, 5]);

    let all: Vec<Frame> = subscription.replay.into_iter().chain(live).collect();
    assert_eq!(seqs(&all), vec![1, 2, 3, 4, 5], "回放+实时必须是连续 seq");
    bus.remove(run_id);
}

/// 4. `emit_live` 的 seq 接在引擎帧之后（同一条 stream sequence）。
#[tokio::test]
async fn emit_live_seq_follows_engine_frames() {
    let Some(url) = test_url() else { return };
    let bus = connect(&url).await.expect("连接 NATS");
    let (thread_id, run_id) = (ThreadId::now(), RunId::now());
    bus.open(thread_id, run_id);
    bus.emit(run_id, delta_frame(run_id, thread_id, "engine-1"));
    bus.emit(run_id, delta_frame(run_id, thread_id, "engine-2"));

    let live_notification = Notification::ItemDelta {
        item_id: ItemId::now(),
        delta: "subagent".to_owned(),
        kind: "agent_message".to_owned(),
    };
    let live = bus
        .emit_live(run_id, live_notification.clone())
        .expect("emit_live 应成功并分配 seq");
    assert_eq!(live.seq, 3, "emit_live 的 seq 接在引擎帧之后");
    assert_eq!(live.notification, live_notification);

    let subscription = bus.subscribe(run_id, None).expect("流存在，应能订阅");
    assert_eq!(seqs(&subscription.replay), vec![1, 2, 3]);
    assert_eq!(subscription.replay[2].notification, live_notification);
    bus.remove(run_id);
}

/// 5. 保留期后 `subscribe` 返回 `None`（小 `max_age`）。
#[tokio::test]
async fn subscribe_returns_none_after_retention() {
    let Some(url) = test_url() else { return };
    let bus = connect_with(
        &url,
        NatsFramesConfig {
            retention: Duration::from_secs(1),
            ..NatsFramesConfig::default()
        },
    )
    .await
    .expect("连接 NATS");
    let (thread_id, run_id) = (ThreadId::now(), RunId::now());
    bus.open(thread_id, run_id);
    bus.emit(run_id, delta_frame(run_id, thread_id, "会过期的帧"));

    // 保留期内仍能回放。
    assert_eq!(
        seqs(
            &bus.subscribe(run_id, None)
                .expect("保留期内应能订阅")
                .replay
        ),
        vec![1]
    );

    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        bus.subscribe(run_id, None).is_none(),
        "保留期后 subscribe 必须返回 None（调用方回落 GET /threads）"
    );
    bus.remove(run_id);
}

/// 6. 无人订阅时 `emit` 也必须成功（回合不能因为没人看而失败）。
#[tokio::test]
async fn emit_without_subscribers_succeeds() {
    let Some(url) = test_url() else { return };
    let bus = connect(&url).await.expect("连接 NATS");
    let (thread_id, run_id) = (ThreadId::now(), RunId::now());
    bus.open(thread_id, run_id);
    // 此刻没有任何 subscriber。
    bus.emit(run_id, delta_frame(run_id, thread_id, "a"));
    bus.emit(run_id, delta_frame(run_id, thread_id, "b"));

    // 后来者仍能完整回放：说明发布确实落进了 stream。
    let subscription = bus.subscribe(run_id, None).expect("流存在，应能订阅");
    assert_eq!(seqs(&subscription.replay), vec![1, 2]);
    bus.remove(run_id);
}

/// 7. `latest_for_thread` 返回该线程最近的 run（KV 指针）。
#[tokio::test]
async fn latest_for_thread_returns_most_recent_run() {
    let Some(url) = test_url() else { return };
    let bus = connect(&url).await.expect("连接 NATS");
    let thread_id = ThreadId::now();
    let first = RunId::now();
    let second = RunId::now();
    bus.open(thread_id, first);
    assert_eq!(bus.latest_for_thread(thread_id), Some(first));
    bus.open(thread_id, second);
    assert_eq!(bus.latest_for_thread(thread_id), Some(second));
    assert_eq!(bus.latest_for_thread(ThreadId::now()), None);

    bus.remove(first);
    bus.remove(second);
}

/// 8. 未知 run / 已删除 run 的订阅返回 `None`。
#[tokio::test]
async fn subscribe_unknown_or_removed_run_is_none() {
    let Some(url) = test_url() else { return };
    let bus = connect(&url).await.expect("连接 NATS");
    let unknown = RunId::now();
    assert!(bus.subscribe(unknown, None).is_none());

    let (thread_id, run_id) = (ThreadId::now(), RunId::now());
    bus.open(thread_id, run_id);
    bus.emit(run_id, delta_frame(run_id, thread_id, "a"));
    assert!(bus.subscribe(run_id, None).is_some());
    bus.remove(run_id);
    assert!(
        bus.subscribe(run_id, None).is_none(),
        "remove 后订阅必须为 None"
    );
}

/// 9. `retire_later` 在保留期后删流，本地 `len` 归零。
#[tokio::test]
async fn retire_later_deletes_stream_after_retention() {
    let Some(url) = test_url() else { return };
    let bus = connect_with(
        &url,
        NatsFramesConfig {
            retention: Duration::from_secs(1),
            ..NatsFramesConfig::default()
        },
    )
    .await
    .expect("连接 NATS");
    let (thread_id, run_id) = (ThreadId::now(), RunId::now());
    bus.open(thread_id, run_id);
    bus.emit(run_id, delta_frame(run_id, thread_id, "last"));
    assert_eq!(bus.len(), 1);
    bus.retire_later(run_id);

    // 保留期内仍可回放。
    assert!(bus.subscribe(run_id, None).is_some());

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !bus.is_empty() && std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(bus.len(), 0, "保留期后本地在飞计数应归零");
    let later = bus.subscribe(run_id, None);
    assert!(later.is_none(), "保留期后流已删除，订阅必须为 None");
}

/// 10. 未 `open` 的 run 也能 `emit`（多 worker：另一个 worker 可能先发布/后登记）。
#[tokio::test]
async fn emit_lazily_creates_stream_for_unopened_run() {
    let Some(url) = test_url() else { return };
    let bus = connect(&url).await.expect("连接 NATS");
    let (thread_id, run_id) = (ThreadId::now(), RunId::now());
    bus.emit(run_id, delta_frame(run_id, thread_id, "before-open"));

    let subscription = bus
        .subscribe(run_id, None)
        .expect("emit 懒创建流后应能订阅");
    assert_eq!(seqs(&subscription.replay), vec![1]);
    bus.remove(run_id);
}

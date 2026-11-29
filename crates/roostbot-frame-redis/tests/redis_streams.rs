//! 真实 Redis 的集成测试。
//!
//! 未设置 `ROOSTBOT_TEST_REDIS_URL` 时**跳过**（打印原因后直接返回）：CI/本地没有
//! Redis 时 `cargo test --workspace` 仍应全绿；要真跑这些用例：
//!
//! ```bash
//! docker run -d --rm --name rb-frames -p 56379:6379 redis:7-alpine
//! export ROOSTBOT_TEST_REDIS_URL=redis://127.0.0.1:56379
//! cargo test -p roostbot-frame-redis -- --nocapture
//! ```
//!
//! 每个测试用自己的 thread/run UUID，互不干扰，不需要 FLUSHDB。

use std::collections::BTreeMap;
use std::time::Duration;

use roostbot_core::{RunId, ThreadId, TurnId};
use roostbot_frame::FrameSubscription;
use roostbot_protocol::{Frame, Notification};
use tokio::sync::broadcast;

fn redis_url() -> Option<String> {
    std::env::var("ROOSTBOT_TEST_REDIS_URL")
        .ok()
        .map(|url| url.trim().to_owned())
        .filter(|url| !url.is_empty())
}

/// 没有 Redis 就打印原因并跳过。用运行时 skip 而不是 `#[ignore]`：不设置环境变量时
/// `cargo test --workspace` 仍然把它当通过（不是"被忽略"的噪声）。
macro_rules! redis_url_or_skip {
    () => {
        match redis_url() {
            Some(url) => url,
            None => {
                eprintln!(
                    "跳过 {}：未设置 ROOSTBOT_TEST_REDIS_URL（真实 Redis 集成测试）",
                    module_path!()
                );
                return;
            }
        }
    };
}

fn frame(run_id: RunId, thread_id: ThreadId, seq: u64) -> Frame {
    Frame::new(
        run_id,
        thread_id,
        seq,
        Notification::TurnStarted {
            turn_id: TurnId::now(),
        },
    )
}

fn seqs(frames: &[Frame]) -> Vec<u64> {
    frames.iter().map(|frame| frame.seq).collect()
}

/// 按 seq 收集：回放 + 实时，重复的 seq 覆盖（模拟 SSE `id:` 去重）。
async fn collect(subscription: FrameSubscription, want: usize) -> Vec<Frame> {
    let FrameSubscription { replay, mut live } = subscription;
    let mut by_seq: BTreeMap<u64, Frame> =
        replay.into_iter().map(|frame| (frame.seq, frame)).collect();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while by_seq.len() < want {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, live.recv()).await {
            Ok(Ok(frame)) => {
                by_seq.insert(frame.seq, frame);
            }
            Ok(Err(broadcast::error::RecvError::Lagged(skipped))) => {
                eprintln!("订阅者落后，跳过 {skipped} 帧（本测试的容量够，正常不会发生）");
            }
            Ok(Err(broadcast::error::RecvError::Closed)) => break,
            Err(_) => break,
        }
    }
    by_seq.into_values().collect()
}

async fn next_live(live: &mut broadcast::Receiver<Frame>) -> Frame {
    tokio::time::timeout(Duration::from_secs(10), live.recv())
        .await
        .expect("等待实时帧超时")
        .expect("实时通道意外关闭")
}

/// 等后台写任务把前 `want` 帧写进 Redis（`emit` 不阻塞，测试需要一个观测点）。
async fn wait_for_len(url: &str, run_id: RunId, want: usize) {
    let url = url.to_owned();
    let key = format!("rb:run:{run_id}");
    tokio::task::spawn_blocking(move || {
        let client = redis::Client::open(url.as_str()).expect("测试 Redis URL 合法");
        let mut connection = client.get_connection().expect("连接测试 Redis");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let len: usize = redis::cmd("XLEN")
                .arg(&key)
                .query(&mut connection)
                .expect("XLEN 失败");
            if len >= want {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "等待帧写入超时：XLEN={len} < {want}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    })
    .await
    .expect("等待任务不应 panic");
}

/// 等 run 的键真的被删掉（后台 Delete 是异步的）。
async fn wait_until_gone(url: &str, run_id: RunId) {
    let url = url.to_owned();
    let stream = format!("rb:run:{run_id}");
    let marker = format!("rb:run:{run_id}:thread");
    tokio::task::spawn_blocking(move || {
        let client = redis::Client::open(url.as_str()).expect("测试 Redis URL 合法");
        let mut connection = client.get_connection().expect("连接测试 Redis");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let left: usize = redis::cmd("EXISTS")
                .arg(&stream)
                .arg(&marker)
                .query(&mut connection)
                .expect("EXISTS 失败");
            if left == 0 {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "等待删除超时：还剩 {left} 个键"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    })
    .await
    .expect("等待任务不应 panic");
}

#[tokio::test]
async fn connect_failures_are_unavailable() {
    // 启动期必须快速失败（FramesError::Unavailable），不做事后降级。
    let unreachable = roostbot_frame_redis::connect("redis://127.0.0.1:1").await;
    assert!(
        matches!(
            unreachable,
            Err(roostbot_frame::FramesError::Unavailable(_))
        ),
        "连不上的 Redis 必须返回 Unavailable"
    );
    let malformed = roostbot_frame_redis::connect("not-a-redis-url").await;
    assert!(
        matches!(malformed, Err(roostbot_frame::FramesError::Unavailable(_))),
        "非法 URL 必须返回 Unavailable"
    );
}

#[tokio::test]
async fn emit_then_subscribe_replays_every_frame() {
    let url = redis_url_or_skip!();
    let bus = roostbot_frame_redis::connect(&url)
        .await
        .expect("连接 Redis");
    let thread = ThreadId::now();
    let run = RunId::now();
    bus.open(thread, run);
    for seq in 1..=5 {
        bus.emit(run, frame(run, thread, seq));
    }
    wait_for_len(&url, run, 5).await;

    let subscription = bus.subscribe(run, None).expect("run 在，应能订阅");
    assert_eq!(
        seqs(&subscription.replay),
        vec![1, 2, 3, 4, 5],
        "回放必须按 seq 升序给出全部帧"
    );
    let all = collect(subscription, 5).await;
    assert_eq!(seqs(&all), vec![1, 2, 3, 4, 5]);
}

#[tokio::test]
async fn subscribe_after_only_yields_greater_seq() {
    let url = redis_url_or_skip!();
    let bus = roostbot_frame_redis::connect(&url)
        .await
        .expect("连接 Redis");
    let thread = ThreadId::now();
    let run = RunId::now();
    bus.open(thread, run);
    for seq in 1..=5 {
        bus.emit(run, frame(run, thread, seq));
    }
    wait_for_len(&url, run, 5).await;

    let subscription = bus.subscribe(run, Some(2)).expect("run 在，应能订阅");
    assert_eq!(
        seqs(&subscription.replay),
        vec![3, 4, 5],
        "after=2 不能回放 1、2"
    );

    // 实时段同样只能收到 > after 的帧。
    let mut live = subscription.live;
    bus.emit(run, frame(run, thread, 6));
    let next = next_live(&mut live).await;
    assert_eq!(next.seq, 6);
}

#[tokio::test]
async fn replay_and_live_handoff_has_no_gap() {
    let url = redis_url_or_skip!();
    let bus = roostbot_frame_redis::connect(&url)
        .await
        .expect("连接 Redis");
    let thread = ThreadId::now();
    let run = RunId::now();
    bus.open(thread, run);
    for seq in 1..=3 {
        bus.emit(run, frame(run, thread, seq));
    }
    wait_for_len(&url, run, 3).await;

    let subscription = bus.subscribe(run, None).expect("run 在，应能订阅");
    assert_eq!(seqs(&subscription.replay), vec![1, 2, 3]);

    // 订阅之后写入的两帧：必须在实时段补上，不能和回放之间漏掉。
    bus.emit(run, frame(run, thread, 4));
    bus.emit(run, frame(run, thread, 5));
    let all = collect(subscription, 5).await;

    assert_eq!(
        seqs(&all),
        vec![1, 2, 3, 4, 5],
        "回放 + 实时必须覆盖连续 1..=5"
    );
    for pair in all.windows(2) {
        assert_eq!(pair[1].seq, pair[0].seq + 1, "序号必须连续、无缺口");
    }
}

#[tokio::test]
async fn one_run_poller_fans_out_to_multiple_subscriptions() {
    let url = redis_url_or_skip!();
    let bus = roostbot_frame_redis::connect(&url)
        .await
        .expect("连接 Redis");
    let thread = ThreadId::now();
    let run = RunId::now();
    bus.open(thread, run);
    for seq in 1..=3 {
        bus.emit(run, frame(run, thread, seq));
    }
    wait_for_len(&url, run, 3).await;

    let first = bus.subscribe(run, None).expect("第一个订阅");
    let second = bus.subscribe(run, Some(1)).expect("第二个订阅");
    assert_eq!(seqs(&first.replay), vec![1, 2, 3]);
    assert_eq!(seqs(&second.replay), vec![2, 3], "after=1 只回放 2、3");

    let FrameSubscription {
        replay: _,
        live: mut first_live,
    } = first;
    let FrameSubscription {
        replay: _,
        live: mut second_live,
    } = second;

    // 两条订阅共享同一个 run poller，各拿一份实时帧；after 过滤各自生效。
    bus.emit(run, frame(run, thread, 4));
    assert_eq!(next_live(&mut first_live).await.seq, 4);
    assert_eq!(next_live(&mut second_live).await.seq, 4);

    // 一条断开后，另一条继续收（poller 不会被第一个断开的订阅带走）。
    drop(first_live);
    bus.emit(run, frame(run, thread, 5));
    assert_eq!(next_live(&mut second_live).await.seq, 5);
}

#[tokio::test]
async fn emit_live_continues_the_engine_sequence() {
    let url = redis_url_or_skip!();
    let bus = roostbot_frame_redis::connect(&url)
        .await
        .expect("连接 Redis");
    let thread = ThreadId::now();
    let run = RunId::now();
    bus.open(thread, run);
    bus.emit(run, frame(run, thread, 1));
    bus.emit(run, frame(run, thread, 2));
    wait_for_len(&url, run, 2).await;

    let notification = Notification::TurnStarted {
        turn_id: TurnId::now(),
    };
    let live_frame = bus
        .emit_live(run, notification)
        .expect("run 在，应分配序号");
    assert_eq!(live_frame.seq, 3, "emit_live 必须接在引擎帧之后");
    bus.emit(run, frame(run, thread, 3));
    wait_for_len(&url, run, 4).await;

    let subscription = bus.subscribe(run, None).expect("run 在，应能订阅");
    assert_eq!(seqs(&subscription.replay), vec![1, 2, 3, 4]);
    assert_eq!(subscription.replay[2], live_frame);

    // 新 run 的第一帧由总线分配时从 1 开始（契约：seq 从 1 起）。
    let another_run = RunId::now();
    bus.open(thread, another_run);
    let first = bus
        .emit_live(
            another_run,
            Notification::TurnStarted {
                turn_id: TurnId::now(),
            },
        )
        .expect("另一个 run 也应分配序号");
    assert_eq!(first.seq, 1);
}

#[tokio::test]
async fn retention_expiry_makes_subscribe_return_none() {
    let url = redis_url_or_skip!();
    // 生产保留期是 300 秒；测试换成 1 秒。
    let bus = roostbot_frame_redis::connect_with_retention(&url, Duration::from_secs(1))
        .await
        .expect("连接 Redis");
    let thread = ThreadId::now();
    let run = RunId::now();
    bus.open(thread, run);
    bus.emit(run, frame(run, thread, 1));
    wait_for_len(&url, run, 1).await;
    assert!(bus.subscribe(run, None).is_some(), "保留期内应能订阅");

    bus.retire_later(run);
    // EXPIRE 是整秒：等 1.8 秒让 stream / marker / latest 都过期。
    tokio::time::sleep(Duration::from_millis(1_800)).await;

    assert!(
        bus.subscribe(run, None).is_none(),
        "保留期后 subscribe 必须返回 None（调用方回落 GET /threads）"
    );
    assert_eq!(
        bus.latest_for_thread(thread),
        None,
        "保留期后 latest 也应过期"
    );
    assert_eq!(bus.len(), 0, "本地状态也要按保留期清理");
}

#[tokio::test]
async fn emit_without_subscribers_still_succeeds() {
    let url = redis_url_or_skip!();
    let bus = roostbot_frame_redis::connect(&url)
        .await
        .expect("连接 Redis");
    let thread = ThreadId::now();
    let run = RunId::now();
    bus.open(thread, run);

    // 没有任何订阅者：emit 不返回错误，帧照样落到 stream 里。
    bus.emit(run, frame(run, thread, 1));
    wait_for_len(&url, run, 1).await;

    let subscription = bus.subscribe(run, None).expect("无人订阅也要能回放");
    assert_eq!(seqs(&subscription.replay), vec![1]);
    assert_eq!(bus.len(), 1, "len 是本进程 open 过的 run 数");
}

#[tokio::test]
async fn subscribe_before_first_frame_still_goes_live() {
    let url = redis_url_or_skip!();
    let bus = roostbot_frame_redis::connect(&url)
        .await
        .expect("连接 Redis");
    let thread = ThreadId::now();
    let run = RunId::now();
    bus.open(thread, run);

    // run 已 open、还没有任何帧：要返回 Some（空回放），而不是 None。
    let subscription = bus
        .subscribe(run, None)
        .expect("已 open 但还没发帧的 run 仍可订阅");
    assert!(subscription.replay.is_empty());
    let mut live = subscription.live;
    bus.emit(run, frame(run, thread, 1));
    let first = next_live(&mut live).await;
    assert_eq!(first.seq, 1);
}

#[tokio::test]
async fn latest_for_thread_returns_the_newest_run() {
    let url = redis_url_or_skip!();
    let bus = roostbot_frame_redis::connect(&url)
        .await
        .expect("连接 Redis");
    let thread = ThreadId::now();
    let first = RunId::now();
    let second = RunId::now();
    bus.open(thread, first);
    bus.open(thread, second);
    assert_eq!(
        bus.latest_for_thread(thread),
        Some(second),
        "latest 必须是最后 open 的 run"
    );

    // 别的线程不受影响。
    let other_thread = ThreadId::now();
    assert_eq!(bus.latest_for_thread(other_thread), None);
}

#[tokio::test]
async fn remove_makes_subscribe_none_immediately() {
    let url = redis_url_or_skip!();
    let bus = roostbot_frame_redis::connect(&url)
        .await
        .expect("连接 Redis");
    let thread = ThreadId::now();
    let run = RunId::now();
    bus.open(thread, run);
    bus.emit(run, frame(run, thread, 1));
    wait_for_len(&url, run, 1).await;
    assert!(bus.subscribe(run, None).is_some());

    bus.remove(run);
    assert_eq!(bus.len(), 0, "remove 立即清掉本地在飞计数");
    assert!(
        bus.subscribe(run, None).is_none(),
        "remove 之后订阅必须立刻为 None（墓碑先于后台删除生效）"
    );
    assert_eq!(bus.latest_for_thread(thread), None);
    wait_until_gone(&url, run).await;
}

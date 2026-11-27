//! 同步 [`FrameBus`] → 异步 NATS 的桥。
//!
//! 连接期起一条专属线程跑 NATS 的 current-thread runtime；trait 的同步方法在这里
//! 要么只入队（`emit`），要么用 `std::sync::mpsc` 等一次跨线程结果（其余方法）。

use std::collections::HashMap;
use std::sync::mpsc::{RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use roostbot_core::{RunId, ThreadId};
use roostbot_frame::{FrameBus, FrameSubscription, FramesError};
use roostbot_protocol::{Frame, Notification};
use tokio::sync::mpsc;

use crate::NatsFramesConfig;
use crate::worker::{Command, Subscribed, Worker};

/// 同步等待 NATS 结果的上限；超时只让本次调用失败（返回 `None`/记录日志），不影响回合。
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// 启动期等待「连上 + 建好 KV 桶」的上限：连不上就快速失败。
const SETUP_TIMEOUT: Duration = Duration::from_secs(10);

/// NATS 实现。句柄本身很轻：命令通道 + 本地在飞 run 表。
pub(crate) struct NatsFrameBus {
    commands: mpsc::UnboundedSender<Command>,
    /// 本地在飞 run（`len`）以及 `emit_live` 需要的 thread 归属。
    runs: Arc<Mutex<HashMap<RunId, ThreadId>>>,
}

impl NatsFrameBus {
    /// 起工作线程、连 NATS、等就绪。失败 → `Unavailable`（启动快速失败）。
    pub(crate) async fn start(url: &str, config: NatsFramesConfig) -> Result<Self, FramesError> {
        let (commands, receiver) = mpsc::unbounded_channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel(1);
        let runs = Arc::new(Mutex::new(HashMap::new()));
        let worker_runs = Arc::clone(&runs);
        let purge = commands.clone();
        let url = url.to_owned();
        let worker_config = config.clone();

        std::thread::Builder::new()
            .name("roostbot-frame-nats".to_owned())
            .spawn(move || {
                spawn_worker(url, worker_config, worker_runs, purge, ready_tx, receiver);
            })
            .map_err(|err| FramesError::Unavailable(format!("启动 NATS 工作线程失败：{err}")))?;

        // 在 blocking 池里等：工作线程独立于调用方 runtime，不会互相堵死。
        let ready = tokio::task::spawn_blocking(move || ready_rx.recv_timeout(SETUP_TIMEOUT))
            .await
            .map_err(|err| FramesError::Unavailable(format!("等待 NATS 连接结果失败：{err}")))?;
        match ready {
            Ok(Ok(())) => Ok(Self { commands, runs }),
            Ok(Err(err)) => Err(FramesError::Unavailable(err)),
            Err(RecvTimeoutError::Timeout) => Err(FramesError::Unavailable(format!(
                "连接 NATS 超时（{}s）",
                SETUP_TIMEOUT.as_secs()
            ))),
            Err(RecvTimeoutError::Disconnected) => {
                Err(FramesError::Unavailable("NATS 工作线程提前退出".to_owned()))
            }
        }
    }

    /// 投一条命令并等它的返回值。超时 / 工作线程退出都返回 `None`。
    fn call<T>(&self, operation: &str, build: impl FnOnce(SyncSender<T>) -> Command) -> Option<T> {
        let (reply, response) = std::sync::mpsc::sync_channel(1);
        if self.commands.send(build(reply)).is_err() {
            tracing::warn!(
                target: "roostbot_frame_nats",
                operation,
                "NATS 工作线程已退出，帧总线不可用"
            );
            return None;
        }
        match response.recv_timeout(CALL_TIMEOUT) {
            Ok(value) => Some(value),
            Err(err) => {
                tracing::warn!(
                    target: "roostbot_frame_nats",
                    operation,
                    error = %err,
                    "等待 NATS 结果失败"
                );
                None
            }
        }
    }
}

impl FrameBus for NatsFrameBus {
    fn open(&self, thread_id: ThreadId, run_id: RunId) {
        // 先登记本地：即使 NATS 侧失败，len 仍如实反映在飞 run。
        self.runs
            .lock()
            .expect("run 表锁未被毒化")
            .insert(run_id, thread_id);
        let failed = self.call("open", |reply| Command::Open {
            thread_id,
            run_id,
            reply,
        });
        if let Some(Err(err)) = failed {
            tracing::warn!(
                target: "roostbot_frame_nats",
                %run_id,
                error = %err,
                "登记 NATS 帧流失败（该 run 的 SSE 可能拿不到回放）"
            );
        }
    }

    fn emit(&self, run_id: RunId, frame: Frame) {
        // 热路径：只入队，不阻塞。worker 串行发布并等 ack，保证顺序可回放。
        if let Err(err) = self.commands.send(Command::Emit { run_id, frame }) {
            tracing::warn!(
                target: "roostbot_frame_nats",
                %run_id,
                error = %err,
                "NATS 工作线程已退出，帧丢弃"
            );
        }
    }

    fn emit_live(&self, run_id: RunId, notification: Notification) -> Option<Frame> {
        // 序号由总线分配：必须等服务端 ack 才知道 stream sequence（见 crate 文档）。
        let thread_id = {
            let runs = self.runs.lock().expect("run 表锁未被毒化");
            *runs.get(&run_id)?
        };
        self.call("emit_live", |reply| Command::EmitLive {
            run_id,
            thread_id,
            notification,
            reply,
        })
        .flatten()
    }

    fn subscribe(&self, run_id: RunId, after: Option<u64>) -> Option<FrameSubscription> {
        let subscribed: Subscribed = self.call("subscribe", |reply| Command::Subscribe {
            run_id,
            after,
            reply,
        })??;
        Some(FrameSubscription {
            replay: subscribed.replay,
            live: subscribed.live,
        })
    }

    fn latest_for_thread(&self, thread_id: ThreadId) -> Option<RunId> {
        self.call("latest_for_thread", |reply| Command::LatestForThread {
            thread_id,
            reply,
        })
        .flatten()
    }

    fn retire_later(&self, run_id: RunId) {
        if self.commands.send(Command::Retire { run_id }).is_err() {
            tracing::warn!(
                target: "roostbot_frame_nats",
                %run_id,
                "NATS 工作线程已退出，保留期回收不会执行"
            );
        }
    }

    fn remove(&self, run_id: RunId) {
        self.runs.lock().expect("run 表锁未被毒化").remove(&run_id);
        if self.commands.send(Command::Remove { run_id }).is_err() {
            tracing::warn!(
                target: "roostbot_frame_nats",
                %run_id,
                "NATS 工作线程已退出，帧流不会被删除"
            );
        }
    }

    fn len(&self) -> usize {
        self.runs.lock().expect("run 表锁未被毒化").len()
    }
}

/// 工作线程入口：建 runtime，连 NATS，跑命令循环。
fn spawn_worker(
    url: String,
    config: NatsFramesConfig,
    runs: Arc<Mutex<HashMap<RunId, ThreadId>>>,
    purge: mpsc::UnboundedSender<Command>,
    ready: SyncSender<Result<(), String>>,
    receiver: mpsc::UnboundedReceiver<Command>,
) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let Ok(runtime) = runtime else {
        let _ = ready.send(Err("无法创建 NATS 工作线程的 tokio runtime".to_owned()));
        return;
    };
    runtime.block_on(async move {
        match Worker::new(&url, config, runs, purge).await {
            Ok(worker) => {
                let _ = ready.send(Ok(()));
                worker.run(receiver).await;
            }
            Err(err) => {
                let _ = ready.send(Err(err));
            }
        }
    });
}

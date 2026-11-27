//! 在飞回合的**事件扇出**。
//!
//! 一个 run 一个广播通道：SSE 连接订阅它，引擎往它写。回合结束后通道关闭，
//! 流自然结束（晚到的订阅者得到 404，应当去 `GET /threads/{id}` 取历史）。
//!
//! 这不是持久化——真相在 `items` 表（ADR 0003）。这里是**传输层**。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use roostbot_core::{RunId, ThreadId};
use roostbot_protocol::{Frame, Notification};
use tokio::sync::broadcast;

/// 广播缓冲：够客户端慢一拍而不丢帧；再多说明客户端已经跟不上了。
const CHANNEL_CAPACITY: usize = 256;
/// 回合结束后通道再保留多久：这段时间内连进来的客户端仍可**回放**已发出的帧。
const RETAIN_AFTER_FINISH: Duration = Duration::from_secs(300);
/// 每个 run 保留的帧上限（超出后只保证"最后 N 帧"可回放）。
const MAX_RETAINED_FRAMES: usize = 10_000;
/// 超过这个时间仍未结束的通道视为泄漏，创建新 run 时顺手清掉。
const STALE_AFTER: Duration = Duration::from_secs(6 * 3600);

#[derive(Debug)]
struct Entry {
    thread_id: ThreadId,
    sender: broadcast::Sender<Frame>,
    /// 已发出的帧：支持 `after` / `Last-Event-ID` 回放。
    frames: Vec<Frame>,
    created_at: Instant,
}

#[derive(Debug, Clone, Default)]
pub struct RunHub {
    inner: Arc<Mutex<HashMap<RunId, Entry>>>,
}

impl RunHub {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// 为一个新 run 建立通道，返回用于注入给引擎的发送端。
    pub fn create(&self, thread_id: ThreadId, run_id: RunId) -> broadcast::Sender<Frame> {
        self.sweep();
        let (sender, _) = broadcast::channel(CHANNEL_CAPACITY);
        self.inner.lock().expect("run 表锁未被毒化").insert(
            run_id,
            Entry {
                thread_id,
                sender: sender.clone(),
                frames: Vec::new(),
                created_at: Instant::now(),
            },
        );
        sender
    }

    /// 记录一帧：既进回放缓冲，也广播给在线订阅者。
    pub fn emit(&self, run_id: RunId, frame: Frame) {
        let mut inner = self.inner.lock().expect("run 表锁未被毒化");
        if let Some(entry) = inner.get_mut(&run_id) {
            if entry.frames.len() >= MAX_RETAINED_FRAMES {
                entry.frames.remove(0);
            }
            entry.frames.push(frame.clone());
            // 无人订阅时 send 会失败，忽略即可。
            let _ = entry.sender.send(frame);
        }
    }

    /// 追加一条**运行期之外**的通知（子代理完成通知写父线程）并广播。
    ///
    /// `seq` 由 hub 分配：调用方拿不到 `WireMapper`，但帧的游标必须单调。
    /// 通道已经退役（回合结束超过保留期）时返回 `None`，调用方只落库即可。
    pub fn emit_live(&self, run_id: RunId, notification: Notification) -> Option<Frame> {
        let mut inner = self.inner.lock().expect("run 表锁未被毒化");
        let entry = inner.get_mut(&run_id)?;
        let seq = entry
            .frames
            .last()
            .map_or(1, |frame| frame.seq.saturating_add(1));
        let frame = Frame::new(run_id, entry.thread_id, seq, notification);
        if entry.frames.len() >= MAX_RETAINED_FRAMES {
            entry.frames.remove(0);
        }
        entry.frames.push(frame.clone());
        let _ = entry.sender.send(frame.clone());
        Some(frame)
    }

    /// 订阅：先给回放（`seq > after`），再给实时。
    ///
    /// `None` 表示 run 不存在（或已超过保留期）。
    #[must_use]
    pub fn subscribe(
        &self,
        run_id: RunId,
        after: Option<u64>,
    ) -> Option<(Vec<Frame>, broadcast::Receiver<Frame>)> {
        let inner = self.inner.lock().expect("run 表锁未被毒化");
        let entry = inner.get(&run_id)?;
        let replay: Vec<Frame> = entry
            .frames
            .iter()
            .filter(|frame| after.is_none_or(|seq| frame.seq > seq))
            .cloned()
            .collect();
        Some((replay, entry.sender.subscribe()))
    }

    /// 该线程最近创建的 run（前端不带 `run_id` 时用）。
    #[must_use]
    pub fn latest_for_thread(&self, thread_id: ThreadId) -> Option<RunId> {
        self.inner
            .lock()
            .expect("run 表锁未被毒化")
            .iter()
            .filter(|(_, entry)| entry.thread_id == thread_id)
            .max_by_key(|(_, entry)| entry.created_at)
            .map(|(run_id, _)| *run_id)
    }

    /// 回合结束：保留一段时间供回放，之后丢弃。
    ///
    /// 在线订阅者不受影响 —— 它们收到 `turn_completed` 就自己结束了。
    pub fn retire_later(&self, run_id: RunId) {
        let hub = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(RETAIN_AFTER_FINISH).await;
            hub.remove(run_id);
        });
    }

    pub fn remove(&self, run_id: RunId) {
        self.inner.lock().expect("run 表锁未被毒化").remove(&run_id);
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.inner.lock().expect("run 表锁未被毒化").len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// 清掉长期未关闭的通道（回合卡死时的兜底）。
    fn sweep(&self) {
        let mut inner = self.inner.lock().expect("run 表锁未被毒化");
        inner.retain(|_, entry| entry.created_at.elapsed() < STALE_AFTER);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frames_reach_subscribers() {
        let hub = RunHub::new();
        let thread = ThreadId::now();
        let run = RunId::now();
        hub.create(thread, run);

        let (_, mut rx) = hub.subscribe(run, None).expect("应能订阅");
        let frame = Frame::new(
            run,
            thread,
            1,
            roostbot_protocol::Notification::TurnStarted {
                turn_id: roostbot_core::TurnId::now(),
            },
        );
        hub.emit(run, frame.clone());

        let got = rx.recv().await.unwrap();
        assert_eq!(got, frame);
    }

    #[tokio::test]
    async fn replay_returns_frames_after_cursor() {
        let hub = RunHub::new();
        let thread = ThreadId::now();
        let run = RunId::now();
        hub.create(thread, run);
        for seq in 1..=3 {
            hub.emit(
                run,
                Frame::new(
                    run,
                    thread,
                    seq,
                    roostbot_protocol::Notification::TurnStarted {
                        turn_id: roostbot_core::TurnId::now(),
                    },
                ),
            );
        }

        let (replay, _) = hub.subscribe(run, Some(1)).unwrap();
        assert_eq!(replay.len(), 2);
        assert_eq!(replay[0].seq, 2);

        let (all, _) = hub.subscribe(run, None).unwrap();
        assert_eq!(all.len(), 3);
    }

    #[tokio::test]
    async fn latest_for_thread_picks_newest() {
        let hub = RunHub::new();
        let thread = ThreadId::now();
        let first = RunId::now();
        hub.create(thread, first);
        tokio::time::sleep(Duration::from_millis(5)).await;
        let second = RunId::now();
        hub.create(thread, second);

        assert_eq!(hub.latest_for_thread(thread), Some(second));
    }

    #[tokio::test]
    async fn remove_closes_live_streams() {
        let hub = RunHub::new();
        let thread = ThreadId::now();
        let run = RunId::now();
        hub.create(thread, run);
        let (_, mut rx) = hub.subscribe(run, None).unwrap();

        hub.remove(run);
        assert!(rx.recv().await.is_err(), "通道应已关闭");
        assert!(hub.subscribe(run, None).is_none());
    }
}

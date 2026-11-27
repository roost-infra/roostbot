# 事件总线（FrameBus）：现在内存，将来可换

> 代码：`crates/roostbot-api/src/frame_bus.rs`（trait）+ `runs.rs`（内存实现 + `Runs` 句柄）。

## 为什么抽

现在 SSE 扇出**只在一个进程里**：`RunHub` 用 `tokio::broadcast` + 每个 run 一个回放缓冲。
单进程没问题；**多 worker 时客户端连到 A、run 跑在 B，A 的订阅收不到任何帧**。

这不是性能优化，是迟早要还的功能缺口。抽成 trait 之后，换实现不动业务代码。

帧级持久化的正确位置是 FrameBus 的**外部实现**（下表的 NATS / Redis），不是
`events` 表：后者从未接线，已由 `0033_drop_events.sql` 删除。

## 契约（六条）

1. **序号单调**：同一 run 的 `Frame::seq` 严格递增，从 1 起；`after` = "只发 `seq > after`"。
2. **回放 + 实时**：`subscribe(after)` 先回放再实时，中间**不能漏帧**（内存实现是"先订阅、再取回放"）。
3. **无人订阅不算错**：`emit` 必须成功——回合不能因为没人看而失败。
4. **结束后可回放一段时间**（内存 5 分钟），由 `retire_later` 控制。
5. **可丢弃**：传输层不是真相（ADR 0003）。保留期后 404，调用方回落 `GET /threads/{id}`。
6. **`emit_live` 的序号由总线分配**：子代理完成通知拿不到 `WireMapper`，但游标必须同一条序列。

## 现在有什么

```rust
pub trait FrameBus: Send + Sync {
    fn open(&self, thread_id: ThreadId, run_id: RunId);
    fn emit(&self, run_id: RunId, frame: Frame);
    fn emit_live(&self, run_id: RunId, notification: Notification) -> Option<Frame>;
    fn subscribe(&self, run_id: RunId, after: Option<u64>) -> Option<FrameSubscription>;
    fn latest_for_thread(&self, thread_id: ThreadId) -> Option<RunId>;
    fn retire_later(&self, run_id: RunId);
    fn remove(&self, run_id: RunId);
    fn len(&self) -> usize;
}
```

- `MemoryFrameBus`：进程内（默认）
- `Runs`：应用持有的句柄，`AppState.runs: Runs`；`Runs::with_bus(Arc<dyn FrameBus>)` 可注入
- `RunHub`：`Runs` 的旧名别名（既有 `use` 不用改）

## 将来怎么接

| 实现 | 映射 |
|---|---|
| **NATS JetStream** | `open` = 创建/确认 stream `runs.{run_id}`；`emit` = `publish`；`subscribe` = `consumer` 按 seq 过滤；`retire_later` = stream `max_age` |
| **Redis Streams** | `XADD runs:{run_id}`；`subscribe` = `XRANGE` 回放 + `XREAD BLOCK` 实时；`retire_later` = `EXPIRE` |

两条路都不用改 `spawn_run`、SSE 路由、子代理等待逻辑。

## 测试

- 回放游标（`after`）正确
- 未知 run → `None`
- `emit_live` 序号接在引擎帧之后
- `latest_for_thread` 取最新
- `remove` 后订阅为 `None`
- **注入测试替身**：`Runs::with_bus(RecordingBus)` → 断言 publish 被转发（抽象真的成立）

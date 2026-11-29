# 事件总线（FrameBus）：内存 / Redis / NATS 三种后端

> 代码：`crates/roostbot-api/src/frame_bus.rs`（trait）+ `runs.rs`（`Runs` 句柄 +
> 后端选择）。实现：`crates/roostbot-frame-redis`、`crates/roostbot-frame-nats`。

## 为什么抽

`RunHub` 最初用 `tokio::broadcast` + 每个 run 一个回放缓冲，**SSE 扇出只在一个进程里**。
单进程没问题；**多 worker 时客户端连到 A、run 跑在 B，A 的订阅收不到任何帧**。

这不是性能优化，是迟早要还的功能缺口。抽成 trait 之后，换实现不动业务代码。

帧级持久化的正确位置是 FrameBus 的**外部实现**（Redis / NATS），不是 `events` 表：
后者从未接线，已由 `0033_drop_events.sql` 删除。

## 契约（六条）

1. **序号单调**：同一 run 的 `Frame::seq` 严格递增，从 1 起；`after` = "只发 `seq > after`"。
2. **回放 + 实时**：`subscribe(after)` 先回放再实时，中间**不能漏帧**。
3. **无人订阅不算错**：`emit` 必须成功——回合不能因为没人看而失败。
4. **结束后可回放一段时间**（默认 5 分钟），由 `retire_later` 控制。
5. **可丢弃**：传输层不是真相（ADR 0003）。保留期后 404，调用方回落 `GET /threads/{id}`。
6. **`emit_live` 的序号由总线分配**：子代理完成通知拿不到 `WireMapper`，但游标必须同一条序列。

外部实现是**至少一次**：网络重连/游标重投可能重复，订阅方按 `seq` 去重。

另有**瞬时帧**（`emit_transient`）不在这六条里：只进实时通道，不进回放缓冲、
不占保留额度、不推进 `seq`（复用最后一条真实帧的游标，没有真实帧时为 0）。
内容心跳走这条路径（ADR 0031）；内存实现已覆盖，Redis / NATS 暂回落到
`emit_live`。

## 现在有什么

```rust
pub trait FrameBus: Send + Sync {
    fn open(&self, thread_id: ThreadId, run_id: RunId);
    fn emit(&self, run_id: RunId, frame: Frame);
    fn emit_live(&self, run_id: RunId, notification: Notification) -> Option<Frame>;
    fn emit_transient(&self, run_id: RunId, notification: Notification) -> Option<Frame> {
        self.emit_live(run_id, notification) // 外部后端未覆盖时的回落
    }
    fn subscribe(&self, run_id: RunId, after: Option<u64>) -> Option<FrameSubscription>;
    fn latest_for_thread(&self, thread_id: ThreadId) -> Option<RunId>;
    fn retire_later(&self, run_id: RunId);
    fn remove(&self, run_id: RunId);
    fn len(&self) -> usize;
}
```

- `MemoryFrameBus`：进程内（默认）
- `RedisFrameBus`：Redis Streams（多 worker 用；本次端到端验证的就是它）
- `NatsFrameBus`：NATS JetStream（有实现与集成测试，本次没有起 `nats-server`）
- `Runs`：应用持有的句柄，`AppState.runs: Runs`；`Runs::with_bus(Arc<dyn FrameBus>)` 可注入
- `RunHub`：`Runs` 的旧名别名（既有 `use` 不用改）

## 后端选择与配置

```bash
# 默认：进程内，只适合单实例 / 本地开发
ROOSTBOT_FRAMES=memory

# 多实例：所有实例连同一个 Redis（/同一个 NATS）
ROOSTBOT_FRAMES=redis
ROOSTBOT_FRAMES_URL=redis://127.0.0.1:6379
```

| 后端 | 配置 | 键 / 布局 | 备注 |
|---|---|---|---|
| memory | 无 | 进程内 `broadcast` | 默认；多实例时 A/B 互相收不到帧 |
| redis | `ROOSTBOT_FRAMES=redis` + `ROOSTBOT_FRAMES_URL` | `rb:run:{run_id}`（Stream，字段 `seq` / `frame`）；`rb:run:{run_id}:thread`；`rb:thread:{thread_id}:latest` | 启动时连不上**快速失败**；run 结束后保留 300s |
| nats | `ROOSTBOT_FRAMES=nats` + `ROOSTBOT_FRAMES_URL` | stream `RUN_{run_id}`，subject `frames.{run_id}`；KV `threads` | JetStream；保留期默认 300s（`ROOSTBOT_FRAMES_RETAIN_SECS`） |

Redis 的 `seq` 直接编码在 stream ID 里（`XADD ... {seq}-0`），所以 `XRANGE (after+1` 就是 `after` 游标，不需要第二条计数器；引擎帧与 `emit_live` 共用同一条序列。

`Runs::from_settings` 是唯一的接线点：`spawn_run`、SSE 路由、子代理等待逻辑都不感知后端。

## 多实例端到端验证（2026-11-28）

脚本：`scripts/frames-multi-instance.sh`（起两个 `roostbot-server`，共用同一个
PostgreSQL 与 Redis，本地假模型让回合持续约 4.2s，方便在回合结束前订阅）。

```bash
# 1) 构建（或在有 target 的 checkout 里用现成二进制）
cargo build -p roostbot-server

# 2) 准备一个可写的库（示例用临时库；两个实例必须共用它）
createdb roostbot_frames_e2e

# 3) 跑
ROOSTBOT_SERVER_BIN="$PWD/target/debug/roostbot-server" \
DATABASE_URL=postgres://$USER@127.0.0.1:5432/roostbot_frames_e2e \
  bash scripts/frames-multi-instance.sh
```

实测（macOS / PostgreSQL 17.12 / Redis 8.12.0 本机，A=:8101、B=:8102，未使用 8099）：

| 断言 | 结果 |
|---|---|
| A、B 都连上 Redis 帧总线 | 两边日志都有 `Redis 帧总线已连接` |
| 共用 DB：B 能读到 A 建的线程 | `GET /threads/{id}` 200 |
| A 起回合后 A/B 同时订阅 | 各收到 **11 帧**，seq 完全一致（1..11） |
| 订阅确实跨过实时段 | 持续 **4.6s**（慢模型 7 chunk × 0.6s） |
| B 用 `?after=5` 回放 | 只收到 6..11 |
| B 用 `Last-Event-ID: run:...#5` 回放 | 只收到 6..11 |
| A 读到 #2 断开、B 用 `Last-Event-ID #2` 续读 | 并集 = 1..11，无重无漏 |
| Redis 里真的落了帧 | `XLEN rb:run:{run_id}` = 11 |
| run 只在 A 上跑 | A 日志有「接受回合」，B 没有 |

脚本退出码 0。`FRAMES_KEEP_TMP=1` 时保留日志 / SSE 原文 / 帧序号文件，便于失败时贴证据。

### 失败时会看到什么

- **只配了一个实例 `ROOSTBOT_FRAMES=redis`**：另一个仍是 memory；B 订阅自己的总线，
  拿不到 A 的 run，脚本在"帧数 / seq 一致"处失败。
- **两个实例没共用 `DATABASE_URL`**：B 读不到 A 的线程，`GET /threads/{id}` 404，
  脚本在前置检查处直接报"没有共用同一个 DATABASE_URL"。
- **Redis 不可达**：`Runs::from_settings` 在启动期返回 `FramesError::Unavailable`，
  服务快速失败（不会带着半接线的总线对外服务）。
- **保留期后重连**：`subscribe` 返回 `None` → API 404；客户端应回落
  `GET /threads/{id}` 拉历史（契约 5）。

## 测试

- 契约单测（`MemoryFrameBus`）：回放游标、`emit_live` 序号、瞬时帧不进回放 /
  不推进 seq / 不消耗 `MAX_RETAINED_FRAMES`、`latest_for_thread`、
  `remove` 后订阅为 `None`、`Runs::with_bus(RecordingBus)`。
- Redis 集成测试（需要 `ROOSTBOT_TEST_REDIS_URL`，未设置时跳过）：
  ```bash
  ROOSTBOT_TEST_REDIS_URL=redis://127.0.0.1:6379 cargo test -p roostbot-frame-redis
  ```
  2026-11-28 实测：3 个 wire 单测 + 11 个真实 Redis 用例全绿。
- NATS JetStream 集成测试：`crates/roostbot-frame-nats/tests/jetstream.rs`（需要
  `nats-server -js`；本次未跑）。
- 多实例脚本级验证：上面的 `scripts/frames-multi-instance.sh`（本次跑通）。

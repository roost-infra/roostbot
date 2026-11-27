# ADR 0003：事件日志是回放的唯一真相

- 状态：已被 ADR 0013 与 FrameBus 取代（2026-11-27 加注）
- 日期：2026-11-26

## 背景

Python 版用 LangGraph checkpoint 保存"图状态"，回放时再从 checkpoint 投影出事件。
代价是必须复刻 DeltaChannel 的合并逻辑，且回放顺序成为隐式契约（15 步投影）。

## 决策

- 每个事件一行：`events(run_id, seq, lane, payload)`，`(run_id, seq)` 主键。
- 回放 = 按 `run_id` 顺序读行；重连 = 从 `Last-Event-ID` 的 seq+1 继续读。
- 不再有"图状态快照"。需要恢复的是**回合级状态**（`runs` 行），不是模型上下文。

## 代价

- 事件行是只增不减的，需要保留策略（按线程 TTL 或冷存储归档）。
- 同一事件的 payload 一旦写入不可变，改字段等于写新事件版本。

## 何时重估

若将来需要"分叉/重放某一步"这类时间旅行能力，再考虑在事件之上加物化快照。

---

## 实际落地（2026-11-27 加注，不改写上面的背景与决策）

本 ADR 的决策**没有被实现**。职责由后来两份东西接走：

- **跨回合历史 = `items`**（ADR 0013）：模型上下文与前端历史都从 items 投影，
  items 是唯一真相。
- **run 内帧回放 = `FrameBus`**（`crates/roostbot-frame`）：实现选了进程内
  `MemoryFrameBus`（`crates/roostbot-api/src/runs.rs`，`tokio::broadcast` + 每 run
  一个回放 `Vec<Frame>`）；将来多 worker 走 Redis Streams / NATS JetStream 等
  外部实现（见 `docs/design/frame-bus.md`）。
- **`events` 表从未接线**：`RunRepo::append_event` 当时全仓没有任何调用方，生产路径
  一次也没写过这张表（该函数已随 0033 一起删除）。表已由
  `crates/roostbot-db/migrations/0033_drop_events.sql` 删除，
  `scripts/pg-smoke.sh` 断言 `to_regclass('events') is null`。

因此"事件日志是回放的唯一真相"不再成立：真相在 items，帧回放是可丢弃的传输层
（FrameBus 契约第 5 条）。若将来需要"重启后精确回放流式帧"，正确位置是 FrameBus
的外部实现，**不要重建 `events` 表**。

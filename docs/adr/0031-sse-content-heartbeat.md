# ADR 0031：SSE 内容心跳复用 run 租约 ticker

- 状态：接受
- 日期：2026-11-29
- 相关：issue #196、`docs/design/web-chat-protocol.md`、`docs/design/run-recovery.md`

## 结论

长模型调用 / 长工具执行期间，若本回合超过 `ROOSTBOT_SSE_HEARTBEAT_SECS`
（默认 10s，`0`/`off` 关闭）没有真正的 SSE 帧，就广播一条
`type: "heartbeat"` 的普通 Frame（带 `run_id` / `thread_id` / `seq` /
`turn_id` / `ts`）。

心跳**不另起定时器**：它挂在 `RunHeartbeat` 的同一个 ticker 上（间隔取租约心跳
与内容心跳中更短者），数据库续租仍按 `ROOSTBOT_RUN_HEARTBEAT_SECS` 节流。
`HubSink` 每发出一帧就 touch 一次活动时钟（`RunFinished` 终态关闭活动时钟，
失败 / 取消 / 中断同样生效），只有静默超过阈值才发心跳。

心跳是**瞬时帧**：走 `FrameBus::emit_transient`，只进实时通道，不 push 进回放
缓冲、不占 `MAX_RETAINED_FRAMES`、不推进 `seq`。`seq` 复用最后一条真实帧的
游标（还没有真实帧时为 0），所以 `Last-Event-ID` 续传不会因为心跳跳过真实帧；
断线重连的回放里永远看不到心跳。

## 代价

- 心跳仍占用实时广播通道的缓冲槽位（默认 10s 一帧，15 分钟回合约 90 帧 /
  25KB 从不落回放），慢订阅者理论上可能因心跳多丢一拍；量级远低于保留区。
- ticker 在内容心跳更密时会以更短的间隔唤醒（默认 10s），但续租写库仍按
  原间隔，数据库开销不变。
- 前端不新增状态：投影把 `heartbeat` 当未知通知忽略；连通性由现有的
  `watchStreamSilence` 用"字节到达"判定。
- Redis / NATS 后端暂未实现瞬时通道：`emit_transient` 默认回落到 `emit_live`，
  这两个部署里心跳仍会进入保留区（内存后端不受影响）。

## 何时重估

- 需要在前端显示"已静默 N 秒 / 正在执行某工具"时：给心跳加 `step` 或当前
  工具名，并在 `projectFrame` 里映射成一条状态事件（当前刻意不改 `web/`）。
- 跨进程总线（Redis / NATS）的流量或保留区被心跳影响时：让这两个后端实现
  真正的瞬时通道，而不是继续回落到 `emit_live`。
- 反代 / 客户端 idle timeout 无法统一到 > 心跳间隔时：把默认间隔调小，或让
  部署配置显式覆盖 `ROOSTBOT_SSE_HEARTBEAT_SECS`。

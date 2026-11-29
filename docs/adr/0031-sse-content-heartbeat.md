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
`HubSink` 每发出一帧就 touch 一次活动时钟，只有静默超过阈值才发心跳。

## 代价

- 心跳帧占用广播通道的 `seq` 并进入回放缓冲（默认 10s 一帧，15 分钟回合
  约 90 帧 / 25KB），重连时会重复回放几条心跳；客户端按未知类型忽略。
- ticker 在内容心跳更密时会以更短的间隔唤醒（默认 10s），但续租写库仍按
  原间隔，数据库开销不变。
- 前端不新增状态：投影把 `heartbeat` 当未知通知忽略；连通性由现有的
  `watchStreamSilence` 用"字节到达"判定。

## 何时重估

- 需要在前端显示"已静默 N 秒 / 正在执行某工具"时：给心跳加 `step` 或当前
  工具名，并在 `projectFrame` 里映射成一条状态事件（当前刻意不改 `web/`）。
- 内容心跳显著增加回放缓冲或跨进程总线流量时：给 `FrameBus` 增加不进回放的
  transient 发射口，而不是继续复用 `emit_live`。
- 反代 / 客户端 idle timeout 无法统一到 > 心跳间隔时：把默认间隔调小，或让
  部署配置显式覆盖 `ROOSTBOT_SSE_HEARTBEAT_SECS`。

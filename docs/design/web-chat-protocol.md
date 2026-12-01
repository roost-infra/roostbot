# 对话页协议适配（我们 → dsalpha 前端）

> 前端是 dsalpha `web/` 的 fork，它的对话页状态机消费的是一套**命名 SSE 事件**。
> 我们的后端发 **typed Frame**（8 个通知类型 + ItemKind 变体）。
> 这一层是**唯一需要改前端状态投影**的地方，放在 `apps/web/src/lib/roostbot/`。

## 我们的出口

```rust
// crates/roostbot-protocol/src/notification.rs
TurnStarted · Heartbeat · ItemStarted · ItemDelta · ItemUpdated · ItemCompleted
InboxSpliced · Retry · ModelFallback · Workflow* · TurnCompleted
SubAgentStarted · SubAgentToolCall · SubAgentToolResult · SubAgentMessage ·
SubAgentStatus · SubAgentDone
```

`subagent_*` 是 issue #306 的**传输层**帧（ADR 0047）：`spawn_agent` 后由
`subagent_spawner::watch` 订阅子 run 的 `RunHub`，包装成这些通知用**父 run** 的
`emit_live` 发在父回合 SSE 上（`agent: "task:sa-xxx"` + `parent_run_id`），
不落 items——子代理的真相在子线程历史里，刷新恢复走
`GET /api/v1/subagents?parent_thread_id=` 与 `/tasks/{task_id}/history`。

`ItemKind`：`UserMessage` / `AgentMessage` / `Reasoning` / `ToolCall` / `ToolResult` /
`ApprovalRequest` / `Plan` / `Error` / `CommandOutput` / `SubAgentResult` /
`Summary` / `Compaction` / `SeriesMarker` / `SystemMessage`。

## 前端期望（`apps/web/src/types/sse.ts:21` 的 `SSEEventType`，19 个）

| 前端事件 | 我们的来源 | 处理 |
|---|---|---|
| `metadata` | `TurnStarted` + `Frame`（run_id/thread_id/seq）| 直接映射 |
| `thread_created` | 线程已存在 | 流开头合成一条 |
| `message_chunk` | `ItemDelta` / `ItemCompleted`（AgentMessage）| 直接映射 |
| `reasoning_signal` | `ItemStarted` / `ItemCompleted`（Reasoning）| 映射成 start/complete |
| `reasoning_content` | `ItemDelta`（Reasoning）| 直接映射 |
| `tool_calls` | `ItemStarted` / `ItemCompleted`（ToolCall）| 直接映射 |
| `tool_call_result` | `ItemCompleted`（ToolResult）| 直接映射 |
| `tool_call_chunks` | 无（我们一次给完整参数）| 合成一条完整参数 |
| `user_message` | `ItemCompleted`（UserMessage）| 直接映射 |
| `artifact` | 制品事件 | 按需映射 |
| `interrupt` | `ItemCompleted`（ApprovalRequest）| 直接映射 |
| `error` | `ItemKind::Error` / `TurnCompleted`（failed）| 直接映射 |
| `steering_delivered` | `InboxSpliced`（steered）| 直接映射 |
| `workflow_status` | `ItemKind::SubAgentResult` | 部分映射 |
| `finish` | `TurnCompleted` | 直接映射 |
| `model_fallback` | `model_fallback`（瞬时帧）| issue #187：主模型失败后切链 |
| `model_retry` | 无（我们发的是 `retry`，回合已结束）| 语义不同，见 ADR 0023 / 0031 |
| `task_steering_accepted` | 子代理没有 steering | 恒不发 |
| `provenance` | `AgentEvent::Provenance`（#325）| 工具成功后发；一条来源一帧，不落 item |
| `subagent_started` / `subagent_status` / `subagent_done` | `SubAgent*`（#306）| 任务卡片建卡/收口；tool/message 复用上面三行并盖 `agent` |

**provenance 已由 #325 补上（工具成功后由运行层发，一条来源一帧）；仍恒不发的
只有 `task_steering_accepted`，`model_retry` 与我们 `retry` 语义不同（见下）。**

`model_fallback` 是**回合内**的事实（issue #187 / ADR 0031）：帧形状与前端
`ModelFallbackEvent`（`apps/web/src/types/sse.ts`）逐字对齐，字段为
`from_model` / `to_model` / `from_is_primary` / `error` / `attempts_on_from` /
`to_provider`。它**不**落 item、不改变终态——`turn_completed` 的 `status` 与
`recovery` 只由整条降级链的最终结果决定。

已知限制：随包的 Web 项目器（`apps/web/src/lib/roostbot/projectFrame.ts`）目前
显式丢弃这一帧，所以服务端已经把事实送到 SSE，浏览器里还看不到降级提示；
`processStreamEvent.ts` 侧已经能消费它，缺的是一次前端映射改动（`web/` 是契约，
不在本仓改动范围内）。

## 三个必须设计的点

### 1. 发消息的握手

```
我们：POST /threads/{id}/messages → 202 + Content-Location: /api/v1/runs/{run_id}
前端：POST 之后订阅 GET /threads/{id}/events?run_id=… ，把帧喂进同一个 handler
```

`Last-Event-ID: run:<run_id>#<seq>` 与我们的帧 seq 对齐，断线重连直接复用。

### 2. 历史（items → 对话状态）

前端的状态是从事件流长出来的。两条路：

- **A（选它）**：客户端把 items 合成为同一串事件，复用同一套 handler；
- B：服务端加 `/messages/replay` 端点，前端少写逻辑，但后端多一套 UI 形状。

选 A：合成逻辑与 `projectFrame` 是同一张映射表，后端保持干净。

#### 历史自洽不变量（恢复 = 重放历史的前提）

**每个 `assistant.tool_calls[*]` 都必须在同一个 assistant 消息之后紧跟一条
对应 `tool_call_id` 的 `role=tool` 消息。** 取消也要有结果，只是结果是
`ok=false` + `"已取消（user|timeout|shutdown）"`。

两条落地：

- **引擎**（根因）：取消 / 超时 / 中断收尾时，给"已发 `ToolCallStarted`、还没有
  结果"的调用补一条 `ToolCallFinished(ok=false, preview="已取消（原因）")`，
  且必须在回合终态事件（`RunFinished`）**之前**发，保证 items 顺序是
  `tool_call → tool_result → turn_completed`（`Engine::synthesize_cancelled_result`）；
- **投影**（兜底）：`HistoryProjection::project` 按 `call_id` 配对，跳过没有结果的
  `ToolCall`。这只会发生在**旧数据**上（上线前写坏的悬挂调用）；新数据由引擎补齐。
  变空的 assistant 消息整条不产出。

为什么这是"恢复"的前提：模型上下文每回合都由 items **重放**得到
（`HistoryProjection::project`），而不是内存里残留的 `Vec<Message>`。历史一旦
不满足上面的不变量，OpenAI 兼容接口会回 400
`An assistant message with 'tool_calls' must be followed by tool messages…`——
用户点过一次"停止"，下一句话就发不出去。dsalpha 的写法是
"A safe edge has no unanswered assistant tool call crossing it"（`compaction/README.md`），
我们是同一个约束：**历史里的工具对不许悬挂，也不许被窗口切散**。

### 3. 同一帧产出多个事件

`ItemCompleted(ToolCall)` 既结束工具行、又要落参数与状态；
`projectFrame` 返回 `Vec<Event>` 而不是单个事件。

### 4. 内容心跳（issue #196）

长模型调用 / 长工具执行期间 SSE 可能很久没有帧。`RunHeartbeat` 在**同一个 ticker**
上（数据库续租仍按 `ROOSTBOT_RUN_HEARTBEAT_SECS`）于静默超过
`ROOSTBOT_SSE_HEARTBEAT_SECS`（默认 10s，`0`/`off` 关闭）时广播：

```
id: run:<run_id>#<seq>
event: heartbeat
data: {"run_id":"…","thread_id":"…","seq":N,"type":"heartbeat",
       "turn_id":"…","ts":1700000000000}
```

- `seq` 复用最后一条真实帧的游标（还没有真实帧时为 0）：内存后端的心跳是
  **瞬时帧**，不推进 `seq`、不进回放缓冲、不占保留额度；`Last-Event-ID` 续传
  不会因为心跳跳过真实帧，断线重连的回放里也看不到它。Redis / NATS 后端暂回落到
  普通帧（`emit_transient` 的默认实现），心跳仍会占 `seq` 并进入回放（ADR 0031）。
- 前端投影把 `heartbeat` 当**未知通知**忽略（`projectFrame` 的 `default` → `[]`），
  不会渲染成消息；字节到达会喂 `watchStreamSilence`，所以长调用不会被误判成断流。
- 关掉心跳（`ROOSTBOT_SSE_HEARTBEAT_SECS=0`）时行为与加这一帧之前完全一致：
  仍然只有 axum 的 15s `keepalive` 注释/事件。
- **反代 / 客户端 idle timeout 必须大于心跳间隔**（建议 ≥ 3 倍，即 ≥ 30s）：
  否则模型还没输出第一帧，连接就先被反代掐断。nginx 示例：

  ```nginx
  proxy_read_timeout 60s;
  proxy_buffering off;   # 或依赖响应头 X-Accel-Buffering: no
  ```

## 落点与规则

```
apps/web/src/lib/roostbot/
  endpoints.ts        路径常量（唯一写死 /api/v1 的地方）
  projectFrame.ts     Frame → 前端事件（纯函数）
  projectHistory.ts   items → 历史事件序列
```

三条硬规则（与 `lib/roostbot/README.md` 一致）：纯函数、不补偿、不扩散。

## 验收

1. 发一条消息 → 逐字显示
2. 工具调用 → 卡片"运行中 → 完成"
3. 审批 → 弹窗，批准后回合继续
4. 断网 3 秒恢复 → 从 `Last-Event-ID` 续上，不丢不重
5. 刷新 → 历史完整重建

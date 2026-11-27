# 对话页协议适配（我们 → dsalpha 前端）

> 前端是 dsalpha `web/` 的 fork，它的对话页状态机消费的是一套**命名 SSE 事件**。
> 我们的后端发 **typed Frame**（7 个通知类型 + ItemKind 变体）。
> 这一层是**唯一需要改前端状态投影**的地方，放在 `apps/web/src/lib/roostbot/`。

## 我们的出口

```rust
// crates/roostbot-protocol/src/notification.rs
TurnStarted · ItemStarted · ItemDelta · ItemUpdated · ItemCompleted
InboxSpliced · TurnCompleted
```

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
| `model_retry` / `model_fallback` | 引擎有重试，但**不发事件** | 暂不发（UI 默认展示）|
| `task_steering_accepted` | 子代理没有 steering | 恒不发 |
| `provenance` | 我们没有 provenance 记录 | 恒不发 |

**13 直接映射 · 3 合成 · 3 不发（UI 自动降级）。**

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

### 3. 同一帧产出多个事件

`ItemCompleted(ToolCall)` 既结束工具行、又要落参数与状态；
`projectFrame` 返回 `Vec<Event>` 而不是单个事件。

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

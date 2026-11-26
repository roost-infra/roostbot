# Agent 运行时契约（四层模型）

> 对齐 `roost-cloud`（`docs/design/runtime-providers.md` 与 `packages/agent-runtime`）。
> 它已经把"同一套控制面跑不同 harness"验证到生产：ClaudeBot / CodexBot / DshBot / GrokBot
> 在同一个远程 Docker workspace 里、用同一个 DeepSeek key 各自跑通。
>
> 骨架实现见 `crates/roostbot-runtime`。本文是它和上层（API / Thread）之间的约定。

---

## 1. 四层，两层容易混

```text
Layer 1  Control Plane          房间 / 回合 / SSE / 事件 / token 签发
                                 → 我们的 roostbot-api + roostbot-store
Layer 2  WorkspaceRuntimeManager 编排：签 token → 构造 RuntimeSpec → 等 ready → 落库
                                 → 待建（属于 roostbot-runtime 的上层）
Layer 3  RuntimeProvider         计算与生命周期：docker / daytona / kubernetes / local
                                 → trait RuntimeProvider
Layer 4  AgentAdapter            容器里的 harness：dsh / claude-code / codex / grok-build
                                 → trait AgentAdapter
```

**关键**：Layer 3 与 Layer 4 **正交**。

```
             │ dsh      │ claude-code │ codex    │ grok-build
─────────────┼──────────┼─────────────┼──────────┼───────────
docker       │   ✅     │     ✅      │   ✅     │    ✅
daytona      │   ✅     │     ✅      │   ✅     │    ✅
kubernetes   │   ✅     │     ✅      │   ✅     │    ✅
local        │   ✅     │     ✅      │   ✅     │    ✅
```

所以"workspace / sandbox 跟谁对齐"的答案是：**资源模型跟 dsalpha（工作区是用户的目录 + 配额），
执行边界跟这套四层**。dsalpha 的 `provider` 概念对应 Layer 3；dsalpha 的 LangGraph 对应 Layer 4 的一个特例。

---

## 2. Layer 4：AgentAdapter

```rust
trait AgentAdapter {
    fn kind(&self) -> &AgentRuntimeKind;
    async fn probe(&self) -> Result<AgentProbe, AgentRuntimeError>;
    fn capabilities(&self) -> AgentCapabilities;
    async fn open_session(&self, spec: AgentSessionSpec) -> Result<Box<dyn AgentSession>, _>;
}

trait AgentSession {
    fn id(&self) -> &str;
    async fn send(&self, turn: AgentTurn, sink: &dyn RuntimeSink) -> Result<PromptOutcome, _>;
    async fn cancel(&self, turn_id: TurnId, reason: CancelReason) -> Result<(), _>;
    async fn close(&self) -> Result<(), _>;
    async fn snapshot(&self) -> Result<Option<serde_json::Value>, _>;
}
```

与 roost-cloud 的差异只有一处：它用 `AsyncIterable<AgentEvent>`，我们用 `RuntimeSink` 回调
（Rust 里回调更好接 axum 通道；语义等价）。

### 协议

| harness | 协议 | 入口 |
|---|---|---|
| DSH | **ACP**（Agent Client Protocol） | `dsh --profile acp` |
| Grok Build | ACP | `grok agent stdio` |
| Claude Code | ACP | `claude-code-acp` 适配器 |
| Codex | **自己的 app-server JSON-RPC** | `codex app-server` |
| Hermes | ACP | 待接入 |

**ACP 是三家共用的**，所以只需要一个 ACP 客户端；Codex 要单独适配器。
协议实现属于官方 SDK（TS 侧是 `@agentclientprotocol/sdk`，Rust 侧需要选型或自实现）。

---

## 3. 能力矩阵（决定 UI 能不能开某些功能）

| 能力 | dsh | claude-code | codex | grok-build | hermes |
|---|---|---|---|---|---|
| streaming | ✅ | — | — | ✅ | ✅ |
| tools | native | native | native | native | native |
| permissions | bridge | bridge | bridge | **native** | bridge |
| resume | ✅ | — | — | — | — |
| subagents | — | — | — | ✅ | — |
| mcp | ✅ | ✅ | ✅ | ✅ | ✅ |

UI 用法：

- `permissions == none` → 不显示审批卡片（harness 自己处理）；
- `resume == false` → 关闭"恢复会话"按钮；
- `streaming == false` → 用 `text.final` 一次渲染，不显示打字机效果。

---

## 4. 事件归一化

harness 的私有事件必须翻译成**我们的内部事件**（`roostbot-agent::AgentEvent`），
再由 `roostbot-wire` 映射成线上 item。三层职责不能混。

| harness 事件（ACP / Codex） | 我们的 `AgentEvent` | 线上表现 |
|---|---|---|
| `session/update` → agent message chunk | `TextDelta` | `item_started(agent_message)` + `item_delta` |
| thought / reasoning chunk | `Reasoning` | `reasoning` item（一次性） |
| tool call started | `ToolCallStarted` | `tool_call` item |
| tool call finished | `ToolCallFinished` | `tool_result` item |
| `session/request_permission` | `Interrupted` | `approval_request` item + `POST .../answer` |
| turn end / stopReason | `RunFinished` | `turn_completed` |
| usage 上报 | **暂无对应**（见 §6 缺口） | — |
| error | `RunFinished{status: Failed}` | `error` item + `turn_completed` |

**注意**：`usage` 目前没有内部事件承接。做计费前必须先补 `AgentEvent::Usage`，
否则 token 用量会丢。这条已记入缺口。

---

## 5. 与 dsalpha 的关系

| dsalpha | 新模型 |
|---|---|
| 只有一个运行时（LangGraph + `create_agent`） | **运行时是线程级选择**（`thread.runtime`） |
| `claude-code` 是一条独立支线（`claude_agent_sdk` 驱动 CLI） | 就是 `runtime = "claude-code"`，和别的 harness 同构 |
| `subagents_allowed` 控制子代理 | 保留，但语义变成"这个 runtime 能不能派子代理" |
| 模型由 `llm_model` 决定 | `thread.settings.model` 传给 harness，能力见 `capabilities.models` |

---

## 6. 已知缺口（来自 roost-cloud 的实测，必须写进我们的设计）

| 缺口 | 影响 | 我们的处置 |
|---|---|---|
| **ACP permission bridging 坏了**（SDK 内部 `-32603`，循环引用序列化失败） | 走 ACP 的 harness 询问权限时会被静默忽略，回合照常完成 | 我们的 `Interrupted` → `approval_request` 依赖这条；**必须先验证或用 DSH 自有审批路径** |
| **Codex 需要自己的适配器**（不speak ACP） | 选 Codex 时不能直接走 ACP 客户端 | 预留 `RuntimeProtocol::CodexAppServer`，实现放到后面 |
| **session resume 未实现** | 每个 bot 每次启动都是新会话，长任务上下文丢失 | 我们把 `resume_state` 放进 `AgentSessionSpec`，但 `capabilities.resume` 只在 DSH 为 true |
| **usage 未归一化** | 计费缺数据 | 先补 `AgentEvent::Usage` 再谈计费 |

---

## 7. Layer 3：RuntimeProvider

```rust
trait RuntimeProvider {
    fn id(&self) -> RuntimeProviderId;          // docker | daytona | kubernetes | local
    async fn ensure(&self, spec: RuntimeSpec) -> Result<RuntimeKey, String>;
    async fn status(&self, key: &RuntimeKey) -> Result<Option<RuntimeStatus>, String>;
    async fn stop(&self, key: &RuntimeKey) -> Result<(), String>;
    async fn logs(&self, key: &RuntimeKey) -> Result<String, String>;
    async fn exec(&self, key: &RuntimeKey, argv: &[String]) -> Result<String, String>;
}
```

**它不做的事**（写在 roost-cloud 文档里，同样适用）：不签 token、不写库、不碰模型 key、不产生房间事件。

`RuntimeSpec` 只描述"运行什么"：`image`、`command`、`env`、`secrets`（**只传引用**）、
`resources`、`network`（`none|host|bridge|private`）、`ready_timeout_ms`。

---

## 8. API 影响

| 变更 | 说明 |
|---|---|
| `Thread.runtime` | 新增字段：`"dsh" \| "claude-code" \| "codex" \| "grok-build" \| ...` |
| `Turn.runtime_session_id` | harness 侧的会话 id（用于 resume 与排障） |
| `GET /v1/runtimes` | 新增：返回各 harness 的 probe 结果与 capabilities，供前端做选择器 |
| `POST /v1/threads` | 请求体可带 `runtime`，省略时用账号默认值 |

前端影响：线程创建时多一个"用哪个 harness"的选择；不同 harness 的能力差异要在 UI 上体现
（比如 Codex 不支持 resume，就不显示"恢复"）。

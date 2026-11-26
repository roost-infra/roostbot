# Agent 运行时契约（四层模型）

> 对齐 `roost-cloud`（`docs/design/runtime-providers.md` 与 `packages/agent-runtime`）。
> 它已经把"同一套控制面跑不同 harness"验证到生产：ClaudeBot / CodexBot / DshBot / GrokBot
> 在同一个远程 Docker workspace 里、用同一个 DeepSeek key 各自跑通。
>
> 骨架实现见 `crates/roostbot-runtime`。本文是它和上层（API / Thread）之间的约定。

---

## 0. 默认 runtime 是自带 loop

决策见 ADR 0010：**`native`（`roostbot-agent` 的 loop）是默认**，ACP harness 是可选。
理由：差异化能力（平台工具、交易审批、PTC 沙箱执行、上下文策略、用量归因）只能在 loop 里；
ACP 的权限桥接当前是坏的，且 harness 自带工具会绕过我们的 ExecPolicy。

前端不需要知道这件事——`GET /v1/runtimes` 第一天就返回 `native` 一项，选择器形状不变。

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

执行位置见 `execution-placement.md`：默认一个 workspace 一个容器，native loop 与 ACP harness 都在容器内的 runner 里。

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
| **native**（平台自带 loop） | 进程内，无子进程 | `roostbot-agent` |
| DSH | **ACP**（Agent Client Protocol） | `dsh --profile acp` |
| Grok Build | ACP | `grok agent stdio` |
| Claude Code | ACP | `claude-code-acp` 适配器 |
| Codex | **自己的 app-server JSON-RPC** | `codex app-server` |
| Hermes | ACP | 待接入 |

**ACP 是三家共用的**，所以只需要一个 ACP 客户端；Codex 要单独适配器。
协议实现属于官方 SDK（TS 侧是 `@agentclientprotocol/sdk`，Rust 侧需要选型或自实现）。

---

## 3. 能力矩阵（决定 UI 能不能开某些功能）

| 能力 | **native** | dsh | claude-code | codex | grok-build | hermes |
|---|---|---|---|---|---|---|
| streaming | ✅ | ✅ | — | — | ✅ | ✅ |
| resume | ✅ | ✅ | — | — | — | — |
| subagents | ✅ | — | — | — | ✅ | — |
| tools | native | native | native | native | native | native |
| permissions | bridge | bridge | bridge | bridge | **native** | bridge |
| mcp | ✅ | ✅ | ✅ | ✅ | ✅ | ✅ |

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

## 8. `GET /v1/runtimes` —— capabilities 的唯一出口

前端的选择器、能力分支（要不要审批卡片、要不要"恢复会话"）只从这里取数据。
所以这个接口的形状要**小而且稳定**；内部模型的变化不能直接透出去。

### 8.1 请求

```
GET /v1/runtimes                        # 探测控制面本机
GET /v1/runtimes?workspace_id=<id>      # 探测该工作区容器内（需 workspace ready）
GET /v1/runtimes?refresh=true           # 绕过缓存强制重探
```

探测会 spawn 真实二进制，代价不小，所以服务端**必须带缓存**（见 §8.4）。

### 8.2 响应

```jsonc
{
  "runtimes": [
    {
      "kind": "dsh",
      "label": "DSH",
      "available": true,
      "auth": "ok",                       // ok | missing | unknown
      "version": "1.4.2",
      "capabilities": {
        "streaming": true,
        "tools": "native",                // native | platform | none
        "permissions": "bridge",          // native | bridge | none
        "resume": true,
        "subagents": false,
        "mcp": true,
        "images": { "input": true, "output": false },
        "max_context_tokens": 128000      // 可选；缺省 = 未知
      },
      "models": ["deepseek-chat"],        // 空数组 = 由 harness 自己决定
      "install_hint": null,               // 不可用时才有
      "problems": []                      // 已脱敏
    },
    {
      "kind": "codex",
      "label": "Codex",
      "available": false,
      "auth": "missing",
      "capabilities": { "...": "..." },
      "models": [],
      "install_hint": "安装 codex-cli 后重试",
      "problems": ["binary not found"]
    }
  ],
  "default": "dsh",
  "scope": { "type": "control_plane" },   // 或 { "type": "workspace", "workspace_id": "..." }
  "checked_at": "2026-11-26T21:30:00.000+08:00",
  "stale": false
}
```

### 8.3 字段语义

| 字段 | 含义 | 前端怎么用 |
|---|---|---|
| `available` | 二进制在、能完成握手 | 选择器只列 `available && auth != "missing"` 的项 |
| `auth` | `ok` 有可用凭据 / `missing` 没登录 / `unknown` 探测不出来（如 OAuth 会话） | `missing` 时引导登录；`unknown` 允许选但提示"可能不可用" |
| `capabilities.streaming` | 是否逐字流式 | false → 不显示打字机效果，等 `item_completed` 一次渲染 |
| `capabilities.permissions` | `native` 自己弹审批 / `bridge` 平台接管 / `none` 没有 | 只有 `bridge` 才渲染 `approval_request` 卡片并调 `/answer` |
| `capabilities.resume` | 能否恢复上一次会话 | false → 隐藏"恢复"按钮 |
| `capabilities.subagents` | harness 自己能派子代理 | 与平台的 `spawn_agent` 工具无关，只影响提示 |
| `capabilities.mcp` | 能挂 MCP server | false → 隐藏 MCP 配置入口 |
| `max_context_tokens` | 上下文窗口 | 算"还剩多少"；缺省时显示"未知"而不是 0 |
| `models` | harness 明确支持的模型 | 空数组表示"不枚举"，此时模型选择器用平台的 `GET /v1/models` |
| `install_hint` | 安装指引（**不含服务器路径**） | 直接展示 |
| `problems` | 探测问题（已脱敏） | 折叠展示，供用户自助排障 |
| `scope` | 这次探测是在哪做的 | 标签页切换工作区时要重新取 |
| `stale` | 是否来自缓存 | true 时显示"检测于 x 分钟前"+ 刷新按钮 |

### 8.4 缓存与并发

| 项 | 约定 |
|---|---|
| TTL | **60 秒**（`Cache-Control: private, max-age=60`） |
| 并发合并 | 同一 scope 的并发探测只跑一次（single-flight） |
| `refresh=true` | 绕过缓存，但服务端仍做 30 秒节流（防滥用），超频返回缓存 + `stale: true` |
| 缓存键 | `(scope, harness kind)`；`refresh` 不改变键，只让值失效 |
| 探测失败 | **不返回 5xx**；失败信息进 `problems`，`available: false` |

### 8.5 错误

| 码 | 何时 |
|---|---|
| 400 | `workspace_id` 不是合法 UUID |
| 404 | 指定了 `workspace_id` 但工作区不存在或无权访问 |
| 409 | 指定了 `workspace_id` 但工作区**未 ready**（`detail.code = "workspace_not_ready"`） |
| 200 | 其余一切，包括所有 harness 都探测失败 |

### 8.6 刻意不返回的东西

| 不返回 | 为什么 |
|---|---|
| `binary` 路径 | 暴露服务器文件系统结构 |
| `command` / `args` | 内部启动细节，属于 Layer 3/4 |
| `env` / 凭据状态细节 | 凭据是平台资产 |
| Provider（`docker` / `daytona`） | 部署形态，用户不该关心（见 `layering.md`） |
| 探测耗时、内部错误栈 | 只在服务端日志里 |

### 8.7 与内部类型的关系

内部 `roostbot_runtime::AgentCapabilities` 有 `models` 与更多字段；线上 `RuntimeCapabilities`
是它的**子集 + 一个可选窗口值**。映射在 `roostbot-wire` 做，与 `AgentEvent → Item` 同一条原则：
**内部模型变了，线上形状不动。**

---

## 9. 对 Thread / Turn 的连带约定

| 字段 | 位置 | 说明 |
|---|---|---|
| `runtime` | `Thread` | 线程级选择；创建后**不可改**（改 = 新建线程），因为 harness 的会话状态不可迁移 |
| `runtime_session_id` | `Turn` | harness 侧会话 id，排障与 resume 用；对用户只读 |
| `default` | `GET /v1/runtimes` | 账号级默认，创建线程时省略 `runtime` 就用它 |

**为什么 runtime 不可改**：每个 harness 有自己的会话文件/状态，换 harness 等于换上下文；
"改运行时"在产品上等价于"用另一个 bot 重开一段对话"，应当是新建线程。

# roostbot backend

dsalpha 后端的 Rust 重写。**前端未动**，所以 HTTP/SSE 契约必须与
`web/` 现有调用逐字节兼容；数据库、鉴权、内部编排全部重新设计。

## 现状

骨架 + 一条打通的最小链路：

```
HTTP (axum) ──► Engine (agent 循环) ──► EventSink ──► SSE
                    │
                    ├─ MiddlewareChain（6 个钩子）
                    ├─ ToolRegistry（本地工具 / 沙箱工具）
                    └─ Model（trait，provider 实现待接入）
```

已经能跑：`/health`、`/health/ready`、`POST /api/v1/threads/{id}/messages`（202 + `Content-Location`）、
`GET /api/v1/threads/{id}/events`（SSE，游标 `run:<id>#<seq>`）、`GET /api/v1/runs/{id}`。
worker 能认领 `jobs` 表里的任务（`SKIP LOCKED` + 租约 + 退避/死信）。

## 现在能跑什么

`POST /api/v1/threads/{id}/messages` 会真的起一个回合：准入 → 引擎跑 loop → 事件经 `RunHub`
扇出给 `GET …/events` 的 SSE 订阅者，回合结束后帧保留 300 秒可回放（`?after=` / `Last-Event-ID`）。

引擎已实现：流式增量、协作式取消、工具超时、审批（`ApprovalBroker`）、用量累计与预算、
系统提示词、步骤上限。模型目前是脚本替身（`ScriptedModel`），接真模型时只换 `Model` 实现。

## 进度看板

`docs/progress.html` 是按契约总表生成的进度看板（可直接用浏览器打开）：
`node scripts/gen-progress.mjs` 重新生成，数据来自 `contract/api-contract.json`
与 `--dump-routes`。

## 快速开始

```bash
just up            # 起 Postgres 17
cp .env.example .env
just serve         # http://localhost:8000/health
just test          # 单元测试 + 契约测试（不需要数据库）
just worker        # 另开一个终端跑后台任务
```

## Crate 划分

| crate | 职责 | 允许依赖 |
|---|---|---|
| `roostbot-core` | 领域类型、错误、时钟、配置、哈希 | 无（纯逻辑） |
| `roostbot-protocol` | 线上契约：Thread / Turn / Item、通知、帧与游标 | core |
| `roostbot-db` | 连接池、迁移、仓储 | core, protocol |
| `roostbot-agent` | agent 循环、消息、工具协议、中间件、子代理协议 | core, protocol |
| `roostbot-providers` | 真实模型适配：OpenAI 兼容（DeepSeek / OpenRouter / xAI / Groq / Ollama / vLLM）+ fixture 回放 | agent |
| `roostbot-tools` | 具体工具实现（多 agent 协作四件套） | agent, core |
| `roostbot-client` | 类型安全客户端：路径 + DTO + SSE 解码，传输层可替换（骨架） | core, protocol |
| `roostbot-wire` | 内部事件 → 线上帧的映射（纯函数，可单测） | agent, protocol |
| `roostbot-config` | 分层配置 + 溯源（骨架） | serde |
| `roostbot-policy` | 沙箱策略 / 命令规则 / guardian（骨架） | serde |
| `roostbot-store` | 线程持久化 trait + 历史投影（骨架） | core, protocol |
| `roostbot-exec` | 执行后端 trait（骨架，拒绝执行） | policy |
| `roostbot-patch` | 补丁格式解析（骨架） | 无 |
| `roostbot-code-mode` | 脚本调工具的运行时 trait（骨架） | agent |
| `roostbot-compaction` | 预算与摘要分层（骨架） | agent |
| `roostbot-api` | 路由、鉴权、错误映射、SSE 适配 | 以上全部 |
| `roostbot-server` | 进程入口（装配 + 优雅关停） | api, db |
| `roostbot-worker` | 后台任务进程 | db |

依赖方向单向：`core ← protocol ← db/agent ← tools/wire ← api ← apps`。
注意 `roostbot-agent` **不依赖** `roostbot-protocol`：引擎只发内部事件，映射在 `roostbot-wire`（ADR 0007）。**不允许反向，也不允许平级互赖。**

运行时策略见 ADR 0010：**只做一个 harness（自研 loop）**，外部 CLI 作为工具被调用。
多 agent 与"两套协议"的设计参考了本机 Codex 源码，取舍记录在
`docs/design/codex-notes.md`、ADR 0006（多 agent）与 ADR 0007（事件分层）。

还没实现、只搭了骨架的设计（配置分层、审批、沙箱策略、命令规则、补丁、执行后端、
历史投影、压缩、代码模式、guardian）见 `docs/design/skeletons.md`，里面列了每项"已搭什么 / 待实现什么 / 优先级"。

## 约定

- **错误体固定 `{"detail": "…"}`**（FastAPI 形状），状态码映射只写在 `roostbot-api/src/error.rs`。
- **SSE 帧必须带 `id`**，格式 `run:<run_id>#<seq>`；`event:` 行给旧客户端，`data.type` 给新客户端。
- **不压缩 SSE**：`compression-gzip` 只用于普通响应。
- **数据库是并发权威**：唯一约束 / 部分唯一索引 / `SKIP LOCKED` / CAS，不靠应用层约定。
- **时间只从 `Clock` 拿**，`Utc::now()` 只允许出现在 `SystemClock` 与迁移默认值里。
- **`unsafe` 禁止**（workspace lint），`unused_must_use` 为 deny。
- 构建**不需要数据库**：不用 `sqlx::query!` 宏，全部走显式 SQL + `FromRow`。

## 契约文档（当前阶段：只做契约与骨架，不写实现）

| 文档 | 内容 |
|---|---|
| `docs/contracts/api-v1.md` | **接口约定**：通用约定、对象（Thread/Turn/Item/Workspace）、SSE 事件流、7 条会话接口、资源化 REST 规则、前端必改项 |
| `docs/contracts/service-topology.md` | **服务拓扑**：模块化单体 + 最多 5 个进程、表所有权、三阶段拆分与触发条件、现在该做/别做 |
| `docs/contracts/execution-placement.md` | **执行位置**：runtime 跑在哪儿、容器模型、控制面↔runner 四端点协议、MVP 迁移路径 |
| `docs/contracts/layering.md` | **概念分层**：三套设计的可见性带、概念归属表、三处撞车裁决、接口评审三条检查 |
| `docs/contracts/loop-machinery.md` | **Loop 周边六件事**：压缩、运行时上下文、工具面冻结、记忆、子代理编排、沙箱工具（Codex 做法 + 我们的映射） |
| `docs/contracts/planning-and-goals.md` | **规划与目标**：回合级 plan（已实现）、线程级 goal（Codex 形状 + 自动续跑）、任务识别三层、落地清单 |
| `docs/contracts/ptc.md` | **PTC 契约**：沙箱内跑模型写的 Python、工具面生成、能力清单、产物回传 |
| `docs/contracts/computers.md` | **Computer 契约**：状态机、tier、28 条端点、错误码、与工作区的关系 |
| `docs/contracts/mcp.md` | **MCP**：工作区级配置、进程跑在沙箱、密钥只存引用、发现与缓存、与审批的关系 |
| `docs/contracts/artifacts.md` | **制品**：文件+分享码+版本快照+评论；12 条 v1 端点、版本三规则、与审批的边界 |
| `docs/contracts/approvals.md` | **审批**：生命周期、数据模型、三个端点、幂等与超时、跨实例限制、approve_always 作用域 |
| `docs/contracts/model-catalog.md` | **模型目录**：启动时清单、套餐 tier 过滤、`GET /v1/models`、线程选择与校验 |
| `docs/contracts/model-layer.md` | **模型层**：用哪个 SDK、`Model` trait 是唯一耦合点、SDK 不管的五件事、录制回放测试 |
| `docs/contracts/harness.md` | **Harness 契约**：只有一个 loop；外部 CLI 作为工具而非并列 runtime；为什么不做多 runtime |
| `docs/contracts/migration.md` | **迁移契约**：旧表/字段/状态/错误码/鉴权到新对象的逐项映射，明确丢弃了什么、为什么 |
| `contract/v1-scope.md` | 342 条路由逐条决策（替换/简化/保留/暂缓）+ P0/P1/P2 |
| `docs/design/skeletons.md` | 已搭骨架的 11 个设计，各自缺什么 |

## 前端契约

前端将同期重写（ADR 0008），dsalpha 的调用点降级为**行为参考清单**（不再强制逐条兼容）：

```bash
just contract      # 导出已实现路由 + 校验缺口（没装 just 就用下面两行）
# cargo run -q -p roostbot-server -- --dump-routes > contract/implemented-routes.json
# NODE_NO_WARNINGS=1 node scripts/check-contract.mjs
```

- `contract/api-contract.json` — dsalpha web 调用的 342 条接口，作为"别漏功能"的检查表
- `contract/implemented-routes.json` — 后端已实现的路由（由 `--dump-routes` 导出）
- `contract/coverage-budget.json` — 缺口报告（`enforced: false`，不阻断 CI）
- `contract/v1-scope.md` — **施工清单**：342 条逐条标 `替换/简化/保留/暂缓` + P0/P1/P2 优先级（由 `scripts/gen-scope.mjs` 生成）

路由表在 `crates/roostbot-api/src/contract.rs`，**既是 Router 的构建源，也是导出源**，
所以不会出现"实现了但没登记"或"登记了但没实现"。详见 `contract/README.md` 与 ADR 0005。

## 目录

```
crates/       库
apps/         可执行进程
  server/     HTTP 服务（含 tests/api_contract.rs 契约测试）
  worker/     后台任务
docs/adr/     架构决策记录（改设计先改 ADR）
```

## 与 dsalpha 的对应关系

- 设计依据：`/Users/hjx/Documents/deepseek/dsalpha-rust-rewrite/`（17 篇领域勘察 + 6 篇总览）
- 明确不做：LangGraph/LangChain、CLI、微信/AG-UI/Composio 渠道、历史数据迁移
- 明确保留：PTC 沙箱执行模型、子代理、行情与计费、web 的 338 条接口

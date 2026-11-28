<h1 align="center">roostbot</h1>

<h3 align="center">用 Rust 写的本地优先金融研究智能体工作台。</h3>

<p align="center">
  单循环、items 即真相，<a href="https://github.com/roost-infra/dsalpha">dsalpha</a>
  的前端一行协议都不用改，直接接到 Rust 后端。
</p>

<p align="center">
  <a href="#为什么是-roostbot"><strong>为什么</strong></a> ·
  <a href="#功能">功能</a> ·
  <a href="#harness-设计">Harness 设计</a> ·
  <a href="#架构">架构</a> ·
  <a href="#安全">安全</a> ·
  <a href="#快速开始">快速开始</a> ·
  <a href="#状态">状态</a>
  <br />
  <a href="README.md">English</a> · 简体中文
</p>

<p align="center">
  <img src="https://img.shields.io/badge/license-Apache%202.0-green?style=flat-square" alt="License: Apache 2.0" />
  <img src="https://img.shields.io/badge/rust-1.92+-orange?style=flat-square&logo=rust" alt="Rust 1.92+" />
  <img src="https://img.shields.io/badge/edition-2024-555?style=flat-square" alt="Rust edition 2024" />
  <img src="https://img.shields.io/badge/node-22-blue?style=flat-square&logo=nodedotjs" alt="Node 22" />
  <img src="https://img.shields.io/badge/status-beta-yellow?style=flat-square" alt="状态：beta" />
</p>

<p align="center">
  <img src="assets/readme/market-view.png" alt="市场中心：GOOGL 的 K 线、均线、成交量与 RSI，右侧是同一张图的对话面板" width="900" />
  <br />
  <sub>市场中心由 Rust 后端供热：多源行情、K 线、五档与逐笔，右侧是同一张图上的对话</sub>
</p>

## 为什么是 roostbot

dsalpha 验证了 harness：工作区、工具、记忆，以及一条能让一套投资逻辑活几周甚至几个月的循环。
roostbot 用 Rust 重写后端，不改变这个想法，也不改变跟它说话的前端。

三条信念：

- **Items 是真相。** 每个回合都是 item 流——用户消息、思考、工具调用、工具结果、制品；
  会话记录是它们的投影，而不是另写一份日志。刷新、回放、续跑读的是同一批行。
  （[ADR 0013](docs/adr/0013-items-as-history.md)）
- **只有一个循环。** 对话、行情面板、房间、自动化、子代理都进同一个 agent 循环，
  没有第二个引擎。（[ADR 0010](docs/adr/0010-single-harness.md)）
- **自主需要你划的边界。** 只有不可逆或昂贵的动作才询问，而且"询问"会**结束回合**，
  不是把线程挂在看不见的等待里；批准后从原地续跑。

## 功能

### 💬 对话经得起刷新和续跑

线程是无缝事件流（`run:<uuid>#<seq>`）：SSE 断了从游标续传，停下的回合可以逐 item 查看。
同一批数据同时喂模型上下文、侧栏和回放接口。

### 📊 不用 API key 的行情

报价、分时、日线、搜索、五档、逐笔、A 股资金流来自**多源链**：
东财 → 腾讯 → 新浪，每个源自带熔断。某个源被限流，面板不停；
响应里写明这次实际用的源。

<p align="center">
  <img src="assets/readme/dashboard.png" alt="仪表盘：市场概览、自选与组合组件" width="820" />
</p>

### 🖊️ 智能体能在图上画

`draw_chart_annotation` / `manage_chart_annotations` 把价位线、趋势线、区域、标记、
斐波那契和带日期的事件写进**用户正在看的那张图**。先落库再推 artifact 事件，
写失败不会留下幽灵线。

### ✅ 审批是结束回合，不是阻塞回合

被询问是一次中断：回合到真正的 `interrupted` 终态，待批事项变成 item，
作答后开一个续跑回合，用模型当初提的参数执行。`approve_always` 写线程规则；
用户级"永久允许"存偏好，在**提出调用时**读取，而不是执行时。

<p align="center">
  <img src="assets/readme/approval-before.png" alt="输入框上方的审批卡片：工具、参数与批准/始终允许/拒绝" width="48%" />
  <img src="assets/readme/approval-after.png" alt="批准之后：卡片落定，工具结果出现在对话里" width="48%" />
</p>

### 🧰 工具按能力开闸

仓库内 29 个工具：文件、shell、代码执行、子代理、行情、知识笔记、房间、bot 与交棒、
计划、制品、图表标注。**能力没配置的工具不注册**——模型看不到一个只会返回 503 的按钮。

### 🗂️ 工作区、知识、房间、制品

工作区拥有一个沙箱目录；知识笔记、房间、制品都在旁边。写路径与 HTTP 接口共用同一套服务层，
UI 和智能体不会对"这个文件是什么"产生分歧。

### 🤖 子代理是真线程

交棒开的是带身份的子线程，不是隐藏调用：它出现在侧栏、可以被 steer，结果以 item 回来。

### 🧪 沙箱是诚实的可选项

`docker`、`daytona`、`local` 是同一个 trait 的不同保证。做不到桌面或浏览器的 provider
直接说 `501 desktop_unavailable`，而不是给你一块黑屏。桌面接管（看画面 / 控制 / 截图）
接的是 Daytona `computer_use`；浏览器自动化跑在沙箱内的 Playwright MCP 上。

## Harness 设计

**什么进入模型、以什么形状、它能对什么动手。**

### 单循环

一个引擎（`roostbot-agent`）跑所有回合：preflight → 模型请求 → 工具调用 → 结果 → 下一步。
横切关注点（审批闸、计划跟踪、取消）走 middleware 钩子，而不是第二层编排。

### Items 即真相

`roostbot-protocol` 定义 item 类型与每线程无缝 `seq`。一个回合是一段 item；
模型上下文是它们的投影，严格遵守前缀纪律（第一条永远是会话系统消息，临时内容只放尾部），
这样 provider 的前缀缓存在多步之间不会失效。

### 上下文与前缀缓存

稳定前缀会被哈希并上报（`PrefixDiag`）；任何临时内容——技能正文、截图、刚产生的工具结果——
都追加在它之后。所以续跑回合与刷新后的线程发出去的请求完全一致。

### 工具

工具是薄的：schema、归属校验、调现有服务、错误翻译。没有第二套 HTTP 逻辑。
危险工具族在 `ActionKind` 里声明一次，审批闸决定是否询问。

### 技能

技能就是 `SKILL.md` 文件：内置 8 个（`assets/skills`），已按本仓真实存在的工具改写；
工作区与用户技能可以遮蔽它们。一条消息最多命名 3 个技能，作为临时尾部注入——永不进入稳定前缀。

### 模型

任何 OpenAI 兼容端点。开发用 DeepSeek：`ROOSTBOT_MODELS_PATH` + `ROOSTBOT_DEEPSEEK_API_KEY`，
演示接受 `deepseek-chat` 与 `deepseek-reasoner`。

### 确定性回放

三条关键链路——普通回合、工具调用、审批中断——在 `Model` trait 边界录制到
`contract/transcripts/*.json`（请求、流式片段、响应、usage）。CI 离网回放，
不需要 API key：

```bash
just replay
# = cargo test -p roostbot-providers --test transcript_replay
```

transcript 缺失、或 prompt / 工具 schema / 采样参数在录制后变了，测试直接失败；
回放**绝不回退到网络**。`ROOSTBOT_MODEL_MODE=replay` 让模型工厂只读 transcript、
不构造 provider client；`ROOSTBOT_TRANSCRIPT_DIR` 覆盖目录（默认
`contract/transcripts`）。录制一条真实链路：

```bash
ROOSTBOT_MODEL_MODE=record \
ROOSTBOT_TRANSCRIPT=my-flow \
cargo run -p roostbot-server
```

每次模型调用都会追加到 `contract/transcripts/my-flow.json`；提交后用
`ROOSTBOT_MODEL_MODE=replay ROOSTBOT_TRANSCRIPT=my-flow` 回放。三份引擎行为
fixture 可以离网重新生成：

```bash
just record-transcripts
# = cargo test -p roostbot-providers --test transcript_replay \
#     regenerate_transcripts -- --ignored
```

详见 `docs/adr/0021-transcript-replay.md`。

## 架构

```
apps/server ──► roostbot-api ──► roostbot-agent（循环）
                                 ├─ roostbot-tools   （29 个工具）
                                 ├─ roostbot-market  （多源行情）
                                 ├─ roostbot-sandbox （docker/daytona/local）
                                 └─ roostbot-providers（OpenAI 兼容）
               ├─ roostbot-store  （Postgres 或内存）
               ├─ roostbot-wire   （items ⇄ SSE 帧）
               └─ roostbot-frame  （memory / Redis / NATS 扇出）
apps/worker ──► 自动化、价格监控、唤醒
apps/web    ──► dsalpha 前端（协议不变）
```

| Crate | 负责 |
| --- | --- |
| `roostbot-core` | id、配置、共享类型 |
| `roostbot-protocol` | item 类型、线程/回合模型、事件 |
| `roostbot-agent` | 循环、middleware、审批闸 |
| `roostbot-tools` | 文件、执行、行情、知识、房间、bot、图表、计划 |
| `roostbot-market` | 源链、缓存、fixture |
| `roostbot-sandbox` | docker、daytona、local |
| `roostbot-store` / `roostbot-db` | 仓储与迁移（Postgres） |
| `roostbot-api` | 路由、SSE、桌面、浏览器、MCP |
| `roostbot-wire` / `frame-*` | 帧编码与扇出 |

## 安全

- **审批：** 只有守卫动作才询问（默认 `publish_artifact`；本地执行面额外加上
  `run_command` / `execute_code`）。作答要鉴权且只能由审批的归属人操作。
- **沙箱：** `unsafe_code = "forbid"`、release `panic = "abort"`、agent 挂载路径只读、
  容器默认无网络。
- **密钥：** provider key 与 MCP OAuth token 加密落库；API 从不返回明文，测试有断言。
- **诚实：** 未配置的能力返回稳定 code（`market_unconfigured` / `desktop_unavailable` /
  `browser_unavailable`），不返回空成功；404 不区分"不存在"与"不是你的"。

## 快速开始

前置：Rust 1.92+、Node 22+、pnpm 12+；想要持久化就再准备 Postgres（演示用内存存储）。

```bash
git clone https://github.com/roost-infra/roostbot.git
cd roostbot
cp .env.example .env

# 后端（http://127.0.0.1:8000）
cargo run -p roostbot-server

# 前端（http://127.0.0.1:5173，代理到后端）
pnpm --dir apps/web install
pnpm --dir apps/web dev
```

最小开发配置：

```bash
ROOSTBOT_DEV_NO_AUTH=1                    # 单本地用户，免登录
ROOSTBOT_SANDBOX_PROVIDER=local           # docker | daytona | local | none
ROOSTBOT_ALLOW_LOCAL_EXEC=1               # 允许 run_command/execute_code 落到宿主
ROOSTBOT_MODELS_PATH=/tmp/models.json     # OpenAI 兼容模型目录
ROOSTBOT_DEEPSEEK_API_KEY=sk-...          # provider key
ROOSTBOT_MARKET_SOURCES=eastmoney,tencent,sina   # 源链顺序
```

可选配置：

| 配置 | 解锁 |
| --- | --- |
| `DATABASE_URL` | 持久化线程、审批、工作区、桌面会话 |
| `ROOSTBOT_SANDBOX_PROVIDER=docker` | 容器执行（需要可用的 Docker daemon） |
| `ROOSTBOT_SANDBOX_PROVIDER=daytona` + `DAYTONA_API_KEY` | 云沙箱与桌面接管 |
| `ROOSTBOT_ASTOCK_MCP_URL` | 通过 [astock-data-mcp](docs/integrations/astock-data-mcp.md) 接 A 股深度数据（暴露 8 个工具） |
| `ROOSTBOT_BROWSER_MCP_URL` | 沙箱浏览器的 Playwright MCP 端点 |
| `ROOSTBOT_FRAMES=redis` + `ROOSTBOT_FRAMES_URL` | 多实例 SSE 扇出 |

改动后值得跑的验证：

```bash
cargo fmt --all -- --check
cargo check --workspace --all-targets
cargo test -p <affected-crate>
cargo run -q -p roostbot-server -- --dump-routes > /tmp/routes.json \
  && diff -u contract/implemented-routes.json /tmp/routes.json
```

## 状态

**Beta。** 前端、循环、工具、审批、行情、桌面接管、技能已经端到端可用；部分面是刻意半成品。

| 面 | 状态 |
| --- | --- |
| HTTP/SSE 契约（dsalpha 前端） | 304 / 342 条路由；缺口是明确的非目标或需要基础设施（备份） |
| 工具 | 29 个注册，按能力开闸 |
| 审批 | 中断 + 续跑、批量卡片、持久允许 |
| 行情 | 多源报价/日线/五档/逐笔/资金流；免 key |
| 桌面 | Daytona `computer_use`：会话、接管、截图（WS 下一批） |
| 浏览器 | 文档 + 出口策略 + Playwright MCP 接线；路由进行中 |
| 技能 | dsalpha 44 个中迁了 8 个并适配 |
| 自动化 | cron / once / 价格触发，结果回线程 |
| 实时推送 | 目前轮询；Redis 流式推送是下一步 |
| 非目标 | 券商下单、Claude Code、insights、vault reveal |

## 贡献

见 [CONTRIBUTING.md](CONTRIBUTING.md)。分支用 `feat/`、`fix/`、`docs/`、`chore/`、`refactor/`；
PR 在 CI（`rust`、`contract`、`deny`、`web`，允许容器时加 `pg`）通过后 squash 合并。

## 许可

Apache 2.0，见 [LICENSE](LICENSE)。

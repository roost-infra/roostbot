# pi_agent_rust 工程实践借鉴

> 对象：[`Dicklesworthstone/pi_agent_rust`](https://github.com/Dicklesworthstone/pi_agent_rust)（`0.9.0`，Rust 2024 edition，单 crate 的 pi coding agent CLI）。
> 对照：本仓库 `main`（26 个 workspace member：24 crates + 2 apps）。
> 方法：只读源码，不编译。所有「他们怎么做」的断言都带 `文件:行`；所有「我们现状」都指到具体文件。
> 本文不是功能对比（谁的工具多），而是**Rust 工程手段**对比：怎么切模块、怎么控制循环、怎么让错误/测试/发布可复制。

---

## 0. 结论先行

| 主题 | 我们的位置 | 值得学的 | 代价 |
|---|---|---|---|
| crate/模块划分 | **我们更对**（24 crates，方向由 cargo 强制） | 模块可达性门禁、依赖方向门禁 | 小 |
| agent loop | 我们保序/取消更严谨 | 步数预算「软着陆」、wall-clock 预算、上限常量纯函数化 | 小 |
| provider 抽象 | 我们 provider 少但目录纪律好 | 能力位集（capabilities）、catalog 漂移检查 | 中 |
| 工具系统 | 我们审批/沙箱更强 | 效果位集统一驱动并发+审批+审计、bash 非交互 env | 中 |
| 持久化/会话 | **我们更强**（items 真相 + PG） | 意外停止的分类与恢复语义产品化 | 小 |
| 零 unsafe | 我们已 workspace 级 `forbid`，无例外 | 只在「如何记录例外」上有参考价值 | 无 |
| 错误/遥测 | telemetry 我们更强 | 机器码 + remediation 文案、crash bundle 脱敏、doctor/gc 子命令 | 小-中 |
| 测试策略 | **差距最大** | 测试分层门禁、确定性回放、fuzz、bench 回归门 | 中 |
| TUI | 不适用（我们前端在 web） | 「不可信文本渲染前 sanitize」「pin 的理由写在依赖旁」 | 无 |
| 工程流水线 | 我们落后 | e2e 运行器、PR 证据门、定时 CI、性能基线 | 中 |

一句话：**pi_agent_rust 的架构不值得我们学（单 crate、1.14M 行、30k 行单文件），但它的"预算/效果分类/测试分层"三套约束值得我们抄。**

规模事实（本章所有数字都来自仓库当前 checkout）：

| 指标 | pi_agent_rust | roostbot |
|---|---|---|
| workspace member | 1 crate（+ 独立 `fuzz` crate + `vendor/rquickjs-sys`） | 26（24 crates + 2 apps） |
| `src/**/*.rs` 文件 / 行数 | 755 / 1,145,365 | — |
| 最大单文件 | `src/extensions_js.rs` 54,757 行；`src/agent.rs` 29,939；`src/tools.rs` 30,967 | `engine.rs` 3,136 |
| 集成测试文件 | 486 个 | 40（API 契约）+ 14（crate 级） |
| 测试属性总数 | — | 2,167 处 `#[test]` / `#[tokio::test]` |
| DB 迁移 | 无（JSONL + SQLite 会话文件） | 45 个 |

---

## 1. crate / 模块划分

### 1.1 pi_agent_rust 怎么做

- **单 crate**。`Cargo.toml:1` 只有 `[package]`，没有 `[workspace]`；`fuzz/Cargo.toml:21` 用一个空 `[workspace] members = ["."]` 把自己从父 crate 摘出去。业务上只有一个 lib `pi`（`Cargo.toml:43-45`）和一个 bin `pi`（`Cargo.toml:47-55`）。
- **模块靠约定，不靠编译器**。`src/lib.rs:117-121` 把所有内部根模块写成 `#[doc(hidden)] pub mod`，理由是「integration/bench 测试要能 `use pi::...`」；真正的稳定面被收敛到 `src/sdk.rs:1`（`pi::sdk`，文档里还写了 `compile_fail` doctest 来钉住「内部类型不属于该面」）。
- **单 crate 的代价他们已经付了**：0.9.0 里 `agent.rs` 29,939 行、`tools.rs` 30,967 行、`extensions_js.rs` 54,757 行；`src/` 44MB，`src/` 下 218 个顶层模块条目。
- **补丁是脚本而不是编译器**：`scripts/check_module_reachability.py:1-20` 的注释直接写了动机——2026-08-24 有 5 个模块「单测全绿、bead 已关、产品里从没被调用」，于是加了一条「`pub mod` 必须在 `src/` 里有非测试调用点，否则进 ALLOWLIST 并写理由」的门禁。
- **feature 是发布形态开关**，不是可选项堆砌：`tui`（charmed_rust 栈）、`ftui`（默认 TUI，`ftui` 蕴含 `tui`）、`profiler`、`url-pdf`、`fuzzing`、`internal-*`（`Cargo.toml` 的 `[features]` 段）。内部工具 bin 用 `required-features` 挡住 `cargo install`（`Cargo.toml:63-73`，`pi_legacy_capture` / `pi_mcp_fixture`）。

### 1.2 roostbot 现状

- 26 个 member（`Cargo.toml:3-30`），依赖方向由 cargo 强制：`roostbot-agent` 只依赖 `roostbot-core`（`crates/roostbot-agent/Cargo.toml`），`roostbot-tools` 依赖 `agent + core + exec + policy`，`roostbot-api` 是唯一「什么都依赖」的编排层。
- 分层是**文档契约**：`docs/contracts/layering.md` 用三条可见性带规定「哪个概念能进 API」，但没有机器检查——`roostbot-agent` 反向依赖 `roostbot-tools` 这类错误，cargo 只会在成环时报错，单向但错误的方向它不管。

### 1.3 结论与代价

**不要学单 crate。** 我们的 3,136 行 `engine.rs` 直接可读，是资产；pi 的 `agent.rs` 已经需要靠 30k 行里的注释和 486 个测试文件来维持可理解性。

**可学的只有一条**：把 `docs/contracts/layering.md` 的方向约束变成 CI 门禁。做法二选一：

- 纯脚本：解析每个 `crates/*/Cargo.toml` 的 `[dependencies]`，对「允许的边」做白名单，多一条边就红（约 80 行 node/bash）；
- `cargo-deny` 的 `[bans]` 只适合禁具体包，不适合表达方向，不推荐。

代价：小（半天 + 一个 CI job）。收益：防止「图省事直接在 `roostbot-agent` 里 `use roostbot_tools`」这种慢性腐化。

### 1.4 可拆 issue

- **I1**：`scripts/check-crate-layering.mjs` + CI job `layering`。

---

## 2. agent loop

### 2.1 pi_agent_rust 怎么做

**步数控制是三段式，而不是一个 `for`。**

- 默认 50（`src/agent.rs:596` `MAX_TOOL_ITERATIONS_DEFAULT`），硬顶 1,000（`:603` `MAX_TOOL_ITERATIONS_CEILING`）。
- 非法输入归一化并 `warn!`：环境变量版 `resolve_max_tool_iterations`（`:639`）、CLI 版 `clamp_max_tool_iterations`（`:674`）。0、非数字、超顶都有独立分支与日志——**配置错误在日志里可见，而不是静默变成默认值**。
- 80% 处一次性「软着陆」：纯函数 `should_warn_at_iteration_threshold`（`:704`）判定，`iteration_handoff_steering_text`（`:712`）生成 steering 文本，要求模型「提交当前进度、写一行状态、留下 incomplete-handoff」。注释还解释了为什么用整数分子分母（`:615-618`，热路径避免浮点）和为什么小上限不触发（`:621-623`）。
- 另一类循环上限被显式建模：Anthropic `pause_turn` 自动续跑最多 3 次（`:611`），注释说明「无上限会让远端工具把一个用户请求变成死循环」。
- **wall-clock 预算只在回合边界检查**，不在工具中途砍：`max_time` 取自 `--max-time`（`:4448`），到期写入一条 `[time cap reached]` marker 消息并 `break 'agent`（`:4462-4492`）。注释写明「never mid-tool-call」，且被中断的 steering 消息会 `restore_steering_front_lossless` 放回队首。

**取消是两路合并。**

- `AbortHandle` / `AbortSignal`（`:1842-1914`）：`AtomicBool` 闩锁 + `Notify`，`wait()` 用 `wait_until(|| is_aborted())` 先采样代际再检查闩锁，注释解释了为什么这个顺序能避免「检查完到注册 waiter 之间到达的 abort」丢失。
- `TurnCancellation`（`:1916`）把「回合所有者取消」和「UI abort」合并成一个 `reason()`，两者都不能替代对方。
- `wait_for_agent_cancellation`（`:1935`）在 provider/工具静默期间用 `select` + 25ms tick 双保险。

**工具并发按「效果」分批。**

- `ToolEffects` 是位集（`src/tools.rs:74-85`），`WRITE|APPEND|PROCESS|ORDERED` 组成 `BARRIER`——进程启动被当成调度屏障。
- `plan_tool_effect_batches`（`src/agent.rs:503`）把**相邻**可并行的调用切成批；`execute_tool_batch`（`:6561`）用 `buffer_unordered(parallelism)` 跑，但**先轮询结果再判取消**（`:6612-6625` 注释：「同一 poll 内完成的工作保留真实结果，绝不假回滚」）。
- 并行度按宿主核数夹取（`:178` `compatible_tool_parallelism_limit`，`:194` 的纯函数有 4 个单测钉住 8/32/64 与 override 行为）。

### 2.2 roostbot 现状

- 单层 `for step in 0..self.max_steps`（`crates/roostbot-agent/src/engine.rs:278`），`max_steps` 由构造参数给定（`:130`）。到顶后发 `RunFinished { status: Failed, error: "step limit" }` 并返回 `EngineError::StepLimit`（`:737-741`）——**硬砍，没有提前提示、没有优雅交接**。
- 取消：`Cancellation` trait 只有同步查询（`crates/roostbot-agent/src/cancel.rs`），引擎在等工具时 10ms 轮询（`engine.rs:56` `CANCEL_POLL_INTERVAL`）。
- 取消时**补合成 ToolResult**（调用点 `engine.rs:679-690`，实现 `:1023`），注释解释了不补会让下一回合出现「`tool_calls` 后面没有 `tool` 消息」的历史，OpenAI 兼容接口直接 400。这是我们比 pi 更细的一处。
- 工具并发用 `RwLock` 闸门（`engine.rs:558-640`）：`supports_parallel()` 为真拿读锁、其余拿写锁，**permit 在调度侧按调用顺序获取后移进 task**，所以串行工具之间的先后由循环决定，而不是 tokio 调度。
- 不变量写在文件头（`engine.rs:1-10`）：每回合恰好一个终态事件；工具失败不终止回合；事件按原始调用顺序发。

### 2.3 结论与代价

我们的**保序模型比 pi 强**：`buffer_unordered` + 结果轮询仍会让「事件顺序 = 完成顺序」在边界情况下依赖调度，而我们在调度侧取 permit，顺序是构造出来的。这部分不要动。

缺的是 pi 的**预算分层**：

1. 步数到 80% 时注入一次 steering（我们目前只在到顶时失败）——对一个会跑 20+ 步的任务，差别是「模型自己收尾」vs「任务被砍」。
2. run 级 wall-clock 预算，只在回合边界检查（`--max-steps` 管步数，没有东西管墙钟；`DEFAULT_TOOL_TIMEOUT` 只保护单次工具）。
3. 把上限做成 `pub const` + 纯函数（可单测），而不是散落在构造参数里。

代价：（1）需要决定 steering 文本进不进 item（我们要落库，pi 只是消息）；（2）需要一个新的 `RunBudget`，并让它跨 `start_turn` 的续跑传递（`crates/roostbot-api/src/turn.rs` 已有 run 级记录，可挂）。

### 2.4 可拆 issue

- **I2**：step budget 软着陆（80% 注入一次 handoff steering，落成 `ItemKind` 供前端显示）。
- **I3**：run 级 wall-clock 预算（回合边界检查 + 终态 marker item + 剩余 steering 无损放回）。

---

## 3. provider 抽象

### 3.1 pi_agent_rust 怎么做

- **一个 trait，能力用位集显式声明**：`Provider`（`src/provider.rs:99`）除了 `name/api/model_id/stream`，还有 `ProviderCapabilities`（`:28`：`multi_turn / tool_use / native_tool_wire / streaming / vision / authoritative_usage`）。`stream` 返回 `Pin<Box<dyn Stream<Item = Result<StreamEvent>>>>`（`:139-152`），`compact_native` 默认返回「不支持」（`:152`），由调用方 fail-open 到摘要压缩。
- **横切关注点用包装器，不塞进每个 provider**：`CostGuardedProvider` + `guard_with_cost_budget`（`src/provider.rs:174-318`）在 provider 边界做预算与用量计量，并把 `unguarded_provider()` 暴露出来，保证「换 session 时不嵌套两层计费」。这是很干净的 Rust 装饰器写法，目标是我们也能用：`Model` 外面套 `BudgetModel`，而不是让 OpenAI 适配器懂预算。
- **协议身份是数据，不是分支**：`Api` 枚举带 `Custom(String)`（`:1773`），`KnownProvider` 同理（`:1826`）；`ProviderMetadata`（`src/provider_metadata.rs:41`，表在 `:61`）集中 `canonical_id / aliases / auth_env_keys / routing_defaults / test_obligations`。加一家 provider = 加一行数据 + 一个实现。
- **模型发现是带 TTL 的缓存 + 静态回退**：`MODEL_CACHE_TTL = 5min`、`MODEL_CACHE_MAX_ENTRIES = 16`、单模型 id 上限 8MB（`src/providers/model_fetch.rs:84-87`）；`fetch_provider_model_catalog`（`:559`）→ 失败回退 `static_registry_models`（`:750`）→ 结果可 `persist_provider_model_catalog`（`:794`）。
- **漂移是被 CI 盯的**：`.github/workflows/model-catalog-drift.yml` 专门跑「registry 里的 model id vs 上游快照」的差异。

### 3.2 roostbot 现状

- `Model` trait 只有 `complete`/`stream`（`crates/roostbot-agent/src/model.rs:75-90`），`ModelRequest`（`:20`）/`ModelResponse`（`:30`）里**没有能力声明**——所以「这个模型不吃图片」「这个模型没有 reasoning」这类判断无处安放。
- 只有 OpenAI 兼容一家（`crates/roostbot-providers/src/lib.rs:1-7`，覆盖 DeepSeek/OpenRouter/xAI/Groq/Ollama/vLLM），`build_model` 工厂（`:70`）。
- 目录纪律很好：`models.json` 里**只放 `api_key_env` 变量名，不放密钥**；`tier` 是模型属性、按 `plan_tier` 现算（`crates/roostbot-api/src/catalog.rs:1-11`），`ModelFactory` trait（`:449`）让测试注入假工厂。
- 契约在 `docs/contracts/model-catalog.md` 与 `docs/contracts/model-layer.md`。

### 3.3 结论与代价

**不要为了「provider 数量」去学 pi**——我们只有一家是产品选择，加 Gemini/Anthropic 是产品决策而不是工程实践。

值得抄两条：

1. **`Model` 加 `capabilities()`**（默认全 `true`，OpenAI 适配器按配置覆盖），并在 prompt 组装处消费它：`vision=false` 时不要把历史里的图片块塞给模型，`native_tool_wire=false` 时不要在 schema 里声明工具。这比「参数校验失败再报错」便宜得多。
2. **catalog 漂移检查**：`models.json` 的 `model_id` 与厂商 `/models` 输出的差异做成每周定时任务（我们已有 market 的 multisource 健康检查可以复用形状）。不做的话，模型下线的第一现场是用户。

代价：（1）`Model` trait 加一个带默认实现的方法，29 个工具不受影响，但 `ReplayModel`/`EchoModel`/`OpenAiCompatModel` 要各自表态——半天；（2）漂移检查需要一把真 key，只能定时跑、不能进 PR 门禁——一天。

### 3.4 可拆 issue

- **I4**：`Model::capabilities()` + 在上下文投影处消费（图片/工具/推理档）。
- **I5**：`scripts/check-model-catalog-drift.mjs` + 每周定时 workflow（不进 PR 门禁）。

---

## 4. 工具系统

### 4.1 pi_agent_rust 怎么做

- **schema 手写**：`Tool::parameters()` 返回 `serde_json::Value`（`src/tools.rs:386-397`），每个工具自己拼 JSON、自己逐字段校验（例：`BashTool` 的 `spawnEnv` 处理，`src/tools.rs` 内 `impl Tool for BashTool` 段）。好处是能表达 `oneOf`/提示词；坏处是 schema 与解析器可以漂移，且校验样板极长。
- **工具间调用要有「借用权威」**：`ToolInvocationHost`（`src/tools.rs:302`）注释写明「实现必须强制活的 registry、审批、计划、取消与隐私策略；工具只能在本 invocations 内持有，不能存进解释器/快照/后台任务」。宿主还要 `tool_effects()`（`:318`）与 `tool_parallelism()`（`:323`）——**调度信息和执行权威是分开的两个东西**，注释明确「这还不是执行权威」。
- **审批是五步判定**（`src/approval.rs:315-460`）：① bash 硬策略门（`bash_mediation` 的 block 级规则，任何模式都不能越过）→ ② 危险命令类双确认（`dual_confirm_classes`，YOLO 下也要打字确认）→ ③ 纯只读放行 → ④ `--plan-yolo` 且写入目标被已批准 plan 的 `Files:` 覆盖 → ⑤ 三档模式（`always-ask` / `write` / `yolo`，`:41-56`）。每次自动批准都产出 `audit_payload`（定义 `:464`，调用点 `src/agent.rs:7225`），回答「是哪个模式放行的」。
- **硬门在审批之上**：`bash_mediation`（`src/bash_mediation.rs:1-11`）在 spawn 前分类命令，`dcg` 在 PATH 上时以它为准，缺席时用内置分类器；「守卫存在但跑不完」在 enforcing 模式下按拒绝处理（不是放行）。
- **子代理工作区隔离**：`worktree_iso`（`src/worktree_iso.rs:1-15`）用私有 index 做快照，拒绝 gitlink 与 sparse checkout，冲突从不强推。
- **工作区信任 TOFU**：`workspace_trust`（`src/workspace_trust.rs:1-30`）对「能执行代码的项目本地配置」（`.pi/settings.json`、`.pi/extensions/`、项目 MCP、`.pi/agents/`）做路径 + 内容摘要绑定，内容一变重新问；非交互启动**fail closed**。
- **bash 的非交互 env**（`src/bash_mediation.rs:46-60`）：`PAGER=cat`、`GIT_PAGER=cat`、`AWS_PAGER=`、`GH_PAGER=cat`……注释解释了为什么：没人往这些进程里打字，分页器一开就是挂死 + SIGTTIN 糊屏。

### 4.2 roostbot 现状

- `Tool` trait（`crates/roostbot-agent/src/tool.rs:169-200`）：`spec()` / `supports_parallel()` / `requires_approval()` / `action_kind()` / `call()`。**schema 由 `schemars` 从参数类型生成**（`:25` `ToolSpec::from_schema::<T>()`）——schema 不会与解析器漂移，这是我们比 pi 好的一点。
- 29 个内置工具在 `crates/roostbot-tools/src/`（`impl Tool for` 31 处，其中 2 处是测试替身）。
- `ToolSurface`（`tool.rs:287-300`）在每步开始时抓快照（`engine.rs:320`），步内注册/注销隔离到下一步（`engine.rs:1-10` 不变量 7）。
- 审批是「有 id 的请求-响应对」：`ApprovalId` + `ApprovalRequest` + `ApprovalDecision`（`crates/roostbot-agent/src/approval.rs:1-120`），产品路径落库（`roostbot-store` 的 `approval` 模块），超时与取消有独立 reason（`TIMEOUT_REASON` / `CANCELLED_REASON`）。
- 沙箱是真实隔离：`roostbot-sandbox` 有 `docker` / `daytona` / `desktop` / `local` 四种（`crates/roostbot-sandbox/src/`），策略在 `roostbot-policy`。

### 4.3 结论与代价

**我们的审批与沙箱比 pi 强**（真隔离 + 落库 + 用户级永久偏好），pi 的「审批」只是本机 CLI 的一个 modal。**不要**为了对齐 pi 去改审批模型。

值得抄三处：

1. **`supports_parallel()` 布尔 → 效果位集**。pi 用同一个位集同时决定「能不能并行」「要不要审批」「审计里怎么记」。我们现在是两套独立信号（`supports_parallel()` + `requires_approval()`），加第三类工具（比如「读网但不写」）时会出现组合爆炸。改成 `ToolEffects { read/write/append/network/process }` 后，`supports_parallel` 与审批档都能由它派生。代价：改 trait + 29 个工具表态 + 契约测试，约 2 天。
2. **审批审计载荷**。我们的审批行已落库，但缺少「凭哪个规则自动放行」的字段。pi 的 `audit_payload`（`approval.rs:464`，调用点 `agent.rs:7225`）把 mode + reason 一起写进审计。加一个 `auto_approved_reason` 字段即可。
3. **bash 非交互 env + 工作区信任 TOFU**。前者是纯收益（我们的 `RunCommand` 也会被分页器挂死），后者对应我们 `local` 沙箱的信任缺口：本地工作区的 `.roostbot/` 之类可执行配置目前没有 TOFU 门。前者小（半天），后者中（需要设计信任库位置与失效语义）。

### 4.4 可拆 issue

- **I6**：`ToolEffects` 位集（并发 + 审批 + 审计共用一份分类）。
- **I7**：`RunCommand` 注入非交互 env（`PAGER`/`GIT_PAGER`/`GH_PAGER`/`AWS_PAGER` …）+ 契约测试。
- **I8**（可选，需要先有 ADR）：本地工作区可执行配置的 TOFU 信任门。

---

## 5. 持久化 / 会话

### 5.1 pi_agent_rust 怎么做

- **主存储是 JSONL 树**：`SESSION_VERSION = 3`（`src/session.rs:55`），注释说明「a tree structure that enables branching and history navigation」（`:1-4`）。
- **同时有 SQLite 会话**：`src/session_sqlite.rs:118-136` 三张表（header / entries / meta），`journal_mode=WAL`、`synchronous=NORMAL`、`foreign_keys=ON`；写入前拒绝 symlink / 非普通文件（`:154-176`）。
- **v2 分段 append log + 侧车索引**（`src/session_store_v2.rs:1-10`）：段追加写、offset 索引、checksum + payload hash 校验；`reject_non_private_regular_file`（`:26`）要求权限 `0o077 == 0`，Windows 上拒绝 reparse point；`V2SourceState` 用「文件长度 + SHA-256 + file identity」判断源文件是否被外部改过（`src/session.rs:59-90`）。
- **恢复语义被产品化**：`src/turn_recovery.rs:1-45` 把「意外停止」分成 `EmptyResponse / BudgetTruncated / UnclosedStructure / SemanticPrematureStop` 四类（`RecoveryClass`），默认 `Conservative` 模式自动续最多 `MAX_AUTO_CONTINUATIONS = 2` 次，nudge 消息走正常持久化路径（前端可见）。

### 5.2 roostbot 现状

- **items 是模型上下文的唯一真相**（`crates/roostbot-store/src/lib.rs:1-12`，`src/thread/mod.rs:1-12`）：`ThreadStore` 只读写事实，`HistoryProjection` 负责装配「一个 turn 下有哪些 item、顺序如何」以及模型上下文，`RetentionPolicy` 负责归档。
- 关系型存储 + 游标：`PageCursor` 用线程内 `seq`（`thread/mod.rs:44-56`），45 个迁移（`crates/roostbot-db/migrations/`），内存/PG 双实现同 trait。
- 恢复目前只覆盖「取消」：`synthesize_cancelled_result`（`engine.rs:1023`，调用点 `:679-690`）补一条合成 tool result，避免悬挂调用。

### 5.3 结论与代价

**不要迁 JSONL**。pi 的 JSONL 是为了「一个本地 CLI 的会话能在编辑器里 grep」，我们要的是多租户 + 游标分页 + 引用完整性，关系型是对的。pi 的 v2 分段日志（checksum + 侧车索引 + 私有权限）是**本地单机**场景下的合理工程，我们的等价物是 PG。

值得抄的只有一条：**把「意外停止」做成一等分类**，而不是只有「正常完成 / 取消 / 失败」三态。具体：回合结束时跑一个零成本启发式分类（空响应 / `finish_reason=length` / 文本在未闭合代码块里切断 / 声明要做但没做），命中的话自动续最多 N 次，并把它落成 item（前端能显示「已自动续跑 1/2」）。pi 用常量 `TURN_RECOVERY_SCHEMA = "pi.turn_recovery.v1"` 把这个行为钉进契约（`turn_recovery.rs:18`），我们的等价物是 item `kind` + `docs/contracts/`。

代价：小-中。分类器本身 ~200 行纯函数（好测）；难点是「续跑时的 tool_call/tool_result 配对」——但我们已经解决过一次（取消路径）。

### 5.4 可拆 issue

- **I9**：turn 级意外停止分类 + 有限自动续跑（新 item kind，带 schema 常量，`docs/contracts/` 同步）。

---

## 6. 零 unsafe 的边界

### 6.1 pi_agent_rust 怎么做

- crate 级 `#![forbid(unsafe_code)]`（`src/lib.rs:20`），badge 也写进 README。
- **需要 unsafe 的东西放到独立 crate**：`vendor/rquickjs-sys` 是 `#![no_std]` + `include!(bindings)` 的 sys crate（`vendor/rquickjs-sys/src/lib.rs:1-20`），主 crate 只调它的安全 API。
- **需要新 std 能力时，宁可用 nightly feature 也不用 unsafe**：`src/lib.rs:21-25` 的 `#[cfg_attr(windows, feature(windows_process_extensions_raw_attribute))]`，注释解释了「用安全的 `spawn_with_attributes` 设 kill-on-close Job，让子进程的第一个后代也在取消边界内，同时不破坏 forbid」。
- **信号处理走安全封装**：`src/crash.rs:13-14` 注释「with `forbid(unsafe_code)` we use `signal-hook`'s safe registration」，并诚实说明 SIGSEGV 场景是 best-effort。
- 测试文件也各自 `#![forbid(unsafe_code)]`（大量 `tests/*.rs:1`）。

### 6.2 roostbot 现状

- workspace 级 `[workspace.lints.rust] unsafe_code = "forbid"`（`Cargo.toml:118-120`），每个 crate 都 `[lints] workspace = true`——**比 pi 更彻底**（pi 是 crate 级 + `fuzz` / `vendor/rquickjs-sys` 两个独立 crate；我们是全 workspace 无例外）。
- 依赖栈天然安全（tokio/axum/sqlx/reqwest 都 safe），没有需要 vendored sys crate 的东西。

### 6.3 结论与代价

**我们已经领先，不需要动作。** 唯一值得保留的习惯是 pi 的「例外必须写理由」：如果将来真的要开 `unsafe`（比如某个 sys crate 的 safe wrapper），不要直接 `allow(unsafe_code)`，而是新开一个 crate 且**不写** `[lints] workspace = true`，在它的 `lib.rs` 顶部写清为什么必须 `unsafe`、边界在哪，并在 PR 里引用这段理由。这条写进 `docs/reference/` 备查即可，不必现在建流程。

### 6.4 可拆 issue

- 无。

---

## 7. 错误 / 遥测 / 日志

### 7.1 pi_agent_rust 怎么做

- **单一 `Error` 枚举 + 构造函数**（`src/error.rs:12-60`）：`Config / Session / SessionNotFound / Provider / Auth / Tool / Validation / Extension / Io / Json / Sqlite / Aborted / CostCap / Api`，`Provider` 与 `Tool` 带上下文（`{provider, message}`），IO/SQLite 用 `Box<...>` 压小 enum 尺寸（`:42-52`）。
- **稳定机器码**：`AuthDiagnosticCode`（`:71`）带 `as_str()`（`auth.missing_api_key` …）与 `remediation()`（一句话怎么修），redaction policy 也挂在同一处。
- **面向用户的错误建议单独一层**：`ErrorHints`（`src/error.rs:446`）+ `hints_for_error`（`src/error_hints.rs:33`）+ `format_error_with_hints`（`:554`）+ `error_code`（`:595`）。分类靠 message 子串匹配（`src/error.rs:479-560`），粗糙但有效，且集中一处（auth/配额/额度/部署名/region）。
- **运维子命令三件套**：`pi doctor`（`src/doctor.rs:1-6`，配置/目录/auth/shell/会话 + `--fix`）、`pi gc`（`src/gc.rs:1-16`，默认 `--dry-run` + 迁移到 trash + `pi.gc.v1` 审计账本）、crash bundle（`src/crash.rs:1-22`，`pi.crash.v1`，落盘前过 `secrets::scan` 脱敏）。
- 日志是 `tracing` 结构化字段（`tracing::warn!(%error, "…")` 满仓），另有 `pmu_telemetry` / `profiler`（feature 门控 `pprof`）。

### 7.2 roostbot 现状

- **错误只有一个出口**：`ApiError` 只保留跨模块变体（`crates/roostbot-api/src/error/mod.rs:29-60`），模块自己的形状各自实现 `IntoResponse`（`error/artifact.rs`、`error/mcp.rs` …）；`status()`/`detail()` 集中在 `error/mod.rs`，`AGENTS.md` 第 5 条强制「handler 不允许拼状态码」。
- 遥测比 pi 强：OTLP/HTTP trace + Prometheus 文本指标 + RED 中间件 + SSE 连接守卫（`crates/roostbot-telemetry/src/lib.rs:1-45`），指标桶是常量（`crates/roostbot-telemetry/src/metrics.rs:29-49`），未配置时整体 no-op。
- 契约在 `docs/design/observability.md`。

### 7.3 结论与代价

我们不缺观测，缺的是**面向用户的错误可执行性**：

1. **错误码 + remediation 表**。我们已有 9 个错误码进契约，但没有「怎么修」的文案；pi 的 `AuthDiagnosticCode::remediation()` 是同一张表的本地版。加一个 `ApiError::code()` + `remediation()` 不需要改结构，只需要补一张表 + 契约测试。
2. **`roostbot doctor`**。我们现在分散在 `scripts/pg-smoke.sh`、`just check`、`.env` 校验里。一个只读子命令（DB 连通/迁移版本/模型目录可解析/沙箱可达/密钥缺失）能省掉一半部署支持成本。
3. **crash/panic 现场脱敏**。axum 已有 `catch-panic`，但落盘的 panic 现场没有 secret 扫描。pi 的「落盘前过 `secrets::scan`」是一条低成本规则。

代价：1 小（半天）；2 中（1-2 天，要做成只读且不泄漏密钥）；3 小（先做一个 40 行的正则/熵扫描，或复用 `roostbot-api` 里已有的密钥脱敏工具）。

### 7.4 可拆 issue

- **I10**：`ApiError` 增加 `code()` + `remediation()` 表（契约同步）。
- **I11**：`roostbot doctor` 只读自检子命令。

---

## 8. 测试策略（差距最大）

### 8.1 pi_agent_rust 怎么做

- **测试分层是硬门禁**：`tests/suite_classification.toml:1-15` 规定「每个 `tests/*.rs` 必须且只能属于 `unit` / `vcr` / `e2e` 之一」，CI 里有解析该文件的 guard（`.github/workflows/ci.yml:368-430`）。分层定义在 `docs/testing-policy.md`。
- **CI 默认跑回放**：`VCR_MODE: "playback"` + `VCR_CASSETTE_DIR: "tests/fixtures/vcr"`（`ci.yml:17-18`），280 个 cassette。
- **VCR 是生产代码不是测试代码**：`src/vcr.rs:1-40` 在 lib 里，`VCR_MODE` / `VCR_CASSETTE_DIR` 环境变量驱动，`[REDACTED]` 常量 + `RedactionSummary` 统计脱敏了多少 header/字段。
- **测试夹具基建**：`tests/common/harness.rs:1-30` 提供 temp dir + 测试日志 + 失败自动 dump + 计时；`tests/common/transcript_diff.rs:1-30` 定义 `pi.test.transcript.v1` JSONL 契约（字段字母序、时间戳相对毫秒、correlation id），对 expected/actual 做结构化 diff。
- **fuzz 是独立 crate**：`fuzz/Cargo.toml:1-20`，17 个 target（SSE parser/stream、session jsonl/entry、message deser/roundtrip、tool paths、grep pattern、edit match、provider event、config、rpc dispatch、model registry、hashline tag…），`default-features = false` + `features = ["fuzzing"]` 避免把 TUI 拖进来；`.github/workflows/fuzz.yml` 每日定时 + PR 快速档。
- **并发模型检查**：`loom` 作为 dev-dep 且**注释解释了为什么 pin 到 fork**（`Cargo.toml:431-437`：「0.7.2 硬编码 4KiB 根协程，来不及探索就爆栈」）。
- **性能回归**：`benches/` 8 个 `[[bench]]` target（含 `tui_perf.rs:1-5`），`tests/bench_schema.rs` 断言 CI 调用方式与 benchmark 存在性；`.github/workflows/bench.yml` 在 PR 上跑。
- **三 OS matrix**：`ci.yml:8-12`（ubuntu/macos/windows）。
- **PR DoD 证据门**：`ci.yml:54-120` 在 PR body 里强制「Definition of Done Evidence」+ 复选框 + ≥3 条 http 证据链接 + 三条可复现命令，缺失直接失败。

### 8.2 roostbot 现状

- 2,167 处 `#[test]`/`#[tokio::test]`；40 个 API 契约测试文件（`apps/server/tests/`）+ 14 个 crate 级集成测试；`crates/roostbot-providers/src/replay.rs:1-30` 有 provider 层 fixture 回放（**和 pi 的 VCR 同思路，但只在 provider 层**）。
- CI 有：fmt + clippy -D warnings + test（单 OS）、contract diff（路由导出）、`scripts/pg-smoke.sh`（真 PG 跑迁移 + 47 条端到端）、`cargo-deny`（`.github/workflows/ci.yml:26-61`）。
- **没有**：测试分层（真库测试靠 `--include-ignored` 手动跑，`justfile:38`）、fuzz、bench/性能门、跨 OS、PR 证据门、测试 transcript diff。

### 8.3 结论与代价

这是本报告里**唯一"我们明显落后"且收益立刻可量化**的一块。按性价比排序：

1. **测试分层 + guard**（半天）。三层：`unit`（无 DB/网络）、`db`（需要 PG，CI 有 pg job）、`live`（需要真 key）。用一个 `tests/suite_classification.toml` 的等价物 + 一个 `cargo test` 包装脚本，CI 里断言「每个测试文件恰好属于一层」。直接收益：`cargo test` 不再需要 `--include-ignored` 的隐性知识。
2. **fuzz 3-5 个入口**（1 天）。我们最值得 fuzz 的面不是 HTTP，而是：SSE 帧解析、`Item` 反序列化、工具参数（`serde_json::Value` → 各工具 `Args`）、`PageCursor` 解析。独立 `fuzz/` crate + `libfuzzer-sys`，与 pi 同形状。
3. **bench 回归门**（1-2 天）。criterion + 一个 `benches/` 目标（回合投影、`HistoryProjection` 装配、SSE 编码），CI 只跑「与基线比不超过 10%」。
4. **确定性回放**（2-3 天）。把 provider 层 fixture 回放升到 turn 层：录一次真实回合的 item 序列，回放时断言投影出的 `Vec<Message>` 与事件序列逐字节一致。这是「不靠真模型也能测 loop」的关键，pi 用 transcript diff 做的就是这个。

代价与风险：3 会拉长 CI（criterion 编译 + 运行，约 +10 分钟）；4 需要先定「什么算一条录制」（建议：只录 provider 请求/响应 + 时间戳归一化）。

### 8.4 可拆 issue

- **I12**：测试三层分类 + CI guard。
- **I13**：`fuzz/` crate（SSE / Item / 工具参数 / 游标四个入口）。
- **I14**：criterion 基线 + PR 性能门。
- **I15**：turn 级确定性回放（provider 录制 → 投影断言）。

---

## 9. TUI

### 9.1 pi_agent_rust 怎么做

- 默认 `ftui`（`src/interactive_ftui.rs:1-40`），`--classic` 回退 charmed_rust/bubbletea 栈；`tui`/`ftui` feature 门控（`Cargo.toml` 的 `[features]`），`--no-default-features` 时 lib 仍可编、bin 消失（`required-features = ["tui"]`）。
- **差分渲染的坑写进依赖注释**：`bubbletea`/`bubbles` 被 pin 到 `=0.2.0`，`Cargo.toml:272-281` 注释说明 0.2.1..0.2.4 的 renderer「只 diff 变化行，并覆盖超过终端宽度的软换行尾部，导致长状态行尾部被吃掉」，还给了 bead id 与「移除 pin 时会红哪个 e2e」。`glamour` 同理（宽字符截断修复）。
- **渲染前的 sanitize**：所有 agent/工具来源的文本先过 `ftui::render::sanitize`（模块文档 `interactive_ftui.rs:29-31`，导入在 `:48`），防止转义序列注入。
- **性能基准在 benches**：`benches/tui_perf.rs:1-5` 测 `build_conversation_content` / `view` / 消息生成随会话规模的变化。
- 视觉回归矩阵在 `src/gallery.rs`。

### 9.2 roostbot 现状

- 没有 TUI；前端是 `apps/web`（`AGENTS.md` 第 1 条：前端是契约，`web/` 不动）。

### 9.3 结论与代价

**不适用，不拆 issue。** 两条可迁移的习惯值得记下：

1. 「不可信文本在渲染前 sanitize」——我们 web 侧等价物是 markdown 渲染与 ANSI 转义，属于 `web/` 边界，不在本仓改动范围。
2. 「依赖 pin 的理由写在 `Cargo.toml` 注释里」——我们 `reqwest`/`sqlx` 版本注释已经在做（`Cargo.toml:111-114`），继续保持。

---

## 10. 我们明显落后的工程手段

按「收益/成本」排序，全部是**流水线**问题，不是代码问题。

| # | 手段 | pi 的证据 | 我们的现状 | 建议 |
|---|---|---|---|---|
| 1 | 统一 e2e 运行器 | `scripts/e2e/run_all.sh:1-40`：profile（quick/ci/full）、artifact 目录、`--rerun-from`、`--diff-from`、磁盘/inode 预检、`CARGO_TARGET_DIR` 按 agent 隔离 | `justfile` 只有 `ci` 一条 | 我们已有多脚本（`pg-smoke.sh` 等），缺一个汇总入口与 artifact 约定 |
| 2 | PR 证据门 | `ci.yml:54-120`：PR body 强制 DoD 小节 + 复选框 + ≥3 证据链接 + 3 条可复现命令 | `pull_request_template.md` 只是模板，无校验 | 只对「改 API 形状」的 PR 强制（与 AGENTS.md 第 1 条对齐） |
| 3 | 定时 CI | `fuzz.yml`（每日）、`model-catalog-drift.yml`、`weekly-*` | 只有 push/PR | 至少加「依赖新鲜度 + catalog 漂移」两条 |
| 4 | 性能基线 | `benches/baselines/` + `bench.yml` + `tests/bench_schema.rs` | 无 bench | 见 I14 |
| 5 | 发布流程 | DSR + minisign 签名 + 自更新 + `install.sh`（`README.md:30-32` install、`:79-83` DSR、`docs/releasing.md`） | docker compose（`justfile:5-20`） | 我们不是分发 CLI，**不抄**；但「发布产物可验证」这一点值得在镜像 digest 上做 |
| 6 | 模块可达性门禁 | `scripts/check_module_reachability.py` | 无（workspace 天然免疫大部分） | 见 I1 |
| 7 | 文档用途头校验 | `scripts/check_docs_purpose_headers.py` | 无 | 可选：要求 `docs/**/*.md` 首行有 H1 + 一句话用途 |

---

## 11. 明确不建议照搬的

1. **单 crate + 1.14M 行**。`src/agent.rs` 29,939 行、`src/tools.rs` 30,967 行、`src/extensions_js.rs` 54,757 行。我们已经用 24 个 crate 买到的东西（编译期分层、并行编译、越界即编译失败），不要为了「少写 `pub use`」还回去。
2. **自建运行时/终端生态**（`asupersync`、`rich_rust`、`ftui`、`charmed_*`）。它让 pi 能绕开 tokio 做结构化并发，也让它把 4 个无关生态焊在自己身上，并因此付了「pin 到 `=0.2.0` + 注释解释」的长期税。我们的 tokio/axum 栈是团队与招聘资产。
3. **486 个集成测试文件 + 17 个 fuzz target 全都要**。分层与 fuzz 值得抄，但「每个功能面都配一个 `tests/*.rs`」是 AI 生成 + 审计流程的副产物；我们按 suite 分类（I12）先拿到纪律，再按需加文件。
4. **`proper-lockfile` 兼容层**（`src/file_lock.rs:1-30`：目录锁 + stale 10s + 修复对方留下的普通文件）。这是「要和 TS 版共用同一个 `~/.pi/agent/`」才需要的；我们没有跨实现共享状态。
5. **bead/`bd` 工作图流程**。`AGENTS.md` 里 RULE 0.5 那套（12 类 reward hacking 命名、JSONL 真相、闭包必须引用 `HEAD` 证据）文档价值极高，但工具链成本也极高。我们已经有 ADR + 契约 + PR 流程，**只抄其中的"证据等级"概念**（static → unit → replay → live），不要抄工具。

---

## 12. 最值得学的三条（按顺序）

1. **步数预算要「软着陆」**：不是 `if step == max { fail }`，而是「上限是常量、非法值归一化并告警、80% 注入一次 handoff 提示、另有 wall-clock 预算在回合边界停止」。pi 把这件事拆成 4 个纯函数（`agent.rs:596/603/639/704`），每个都有单测——这是**可测的预算**，不是散在循环里的魔法数字。
2. **一个效果分类驱动三处消费**：`ToolEffects` 位集（`tools.rs:74`）同时决定调度分批（`agent.rs:503`）、并行度（`:178`）、审批档（`approval.rs:315`）。我们目前是 `supports_parallel` + `requires_approval` 两个独立布尔，第三类工具（网络只读）一出现就会组合爆炸。
3. **测试分层 + 确定性回放入 CI**：`suite_classification.toml`（每个测试文件恰好一层）+ `VCR_MODE=playback` 默认 + `pi.test.transcript.v1` 结构化 diff + fuzz 独立 crate。这一套让「不靠真模型也能测 loop」成立，而这正是我们最缺的（我们只有 provider 层回放）。

---

## 13. issue 草案（正文在 PR body，此处只列清单）

| ID | 标题 | 主题 | 代价 |
|---|---|---|---|
| I1 | 依赖方向门禁（`check-crate-layering`） | §1 | S |
| I2 | step budget 软着陆（80% handoff steering） | §2 | S |
| I3 | run 级 wall-clock 预算 | §2 | S |
| I4 | `Model::capabilities()` + 投影处消费 | §3 | M |
| I5 | 模型目录漂移检查（定时） | §3 | S |
| I6 | `ToolEffects` 位集统一并发/审批/审计 | §4 | M |
| I7 | `RunCommand` 非交互 env | §4 | S |
| I8 | 本地工作区可执行配置的 TOFU 信任门 | §4 | M |
| I9 | turn 级意外停止分类 + 有限自动续跑 | §5 | M |
| I10 | `ApiError::code()` + remediation 表 | §7 | S |
| I11 | `roostbot doctor` 只读自检 | §7 | M |
| I12 | 测试三层分类 + CI guard | §8 | S |
| I13 | `fuzz/` crate（4 个入口） | §8 | M |
| I14 | criterion 基线 + PR 性能门 | §8 | M |
| I15 | turn 级确定性回放 | §8 | L |

S ≈ 半天到 1 天；M ≈ 1-3 天；L ≈ 3 天以上。

---

## 附录 A：引用位置索引（pi_agent_rust）

| 位置 | 内容 |
|---|---|
| `Cargo.toml:1-30` | 单 crate（无 `[workspace]`）、`include` 打包清单 |
| `Cargo.toml:63-73` | 内部 bin 的 `required-features` 门控 |
| `Cargo.toml:272-281` | bubbletea/bubbles pin 到 `=0.2.0` 的理由 |
| `Cargo.toml:431-437` | loom pin 到 fork 的理由 |
| `src/lib.rs:20` | `#![forbid(unsafe_code)]` |
| `src/lib.rs:21-25` | 用 nightly feature 替代 unsafe（Windows Job） |
| `src/lib.rs:117-121` | `#[doc(hidden)] pub mod` + sdk 稳定面 |
| `src/sdk.rs:1-30` | 稳定 SDK 面（含 `compile_fail` doctest） |
| `src/agent.rs:596/603` | 步数默认 50 / 硬顶 1000 |
| `src/agent.rs:611` | `pause_turn` 续跑上限 3 |
| `src/agent.rs:639/674` | 非法上限归一化 + warn |
| `src/agent.rs:704/712` | 80% 软着陆判定与文案 |
| `src/agent.rs:178/194` | 并行度夹取与其单测 |
| `src/agent.rs:503` | `plan_tool_effect_batches` |
| `src/agent.rs:1842-1934` | `AbortHandle` / `AbortSignal` / `TurnCancellation` |
| `src/agent.rs:1935-1975` | 静默期取消（25ms tick + select） |
| `src/agent.rs:4331` | `run_loop_inner` |
| `src/agent.rs:4448-4492` | wall-clock 预算在回合边界停止 |
| `src/agent.rs:6561-6625` | `execute_tool_batch`（buffer_unordered + 先轮询结果） |
| `src/tools.rs:74-85` | `ToolEffects` 位集与 `BARRIER` |
| `src/tools.rs:302-386` | `ToolInvocationHost` 借用权威 |
| `src/tools.rs:386-410` | `Tool` trait（手写 schema） |
| `src/approval.rs:41-56` | 三档审批模式 |
| `src/approval.rs:315-460` | 五步审批判定 |
| `src/approval.rs:464` / `src/agent.rs:7225` | 审批审计载荷与其调用点 |
| `src/bash_mediation.rs:1-60` | 命令中介 + 非交互 env |
| `src/worktree_iso.rs:1-20` | 子代理工作区隔离 |
| `src/workspace_trust.rs:1-30` | 工作区信任 TOFU |
| `src/session.rs:55` | `SESSION_VERSION = 3`（`:59` 起是 v2 源状态） |
| `src/session_sqlite.rs:118-176` | SQLite 会话三表 + 文件安全检查 |
| `src/session_store_v2.rs:1-30` | 分段日志 + 校验 + 私有权限 |
| `src/turn_recovery.rs:1-45` | 意外停止分类 + 自动续跑上限 |
| `src/error.rs:12-71` | `Error` 枚举与 `AuthDiagnosticCode` |
| `src/error.rs:446/479` / `src/error_hints.rs:33/595` | 错误建议层、auth 分类、稳定码 |
| `src/doctor.rs:1-6` | `pi doctor` |
| `src/gc.rs:1-16` | `pi gc`（dry-run + 审计账本） |
| `src/crash.rs:1-22` | crash bundle + 脱敏 |
| `src/provider.rs:28/99/139/152/174` | 能力位集、trait、包装器 |
| `src/provider.rs:1773/1826` | `Api` / `KnownProvider` 枚举 |
| `src/provider_metadata.rs:41/61` | provider 数据表 |
| `src/providers/model_fetch.rs:84-87/559/750/794` | 模型发现缓存、回退、持久化 |
| `src/vcr.rs:1-40` | VCR（生产代码，环境变量驱动） |
| `tests/suite_classification.toml:1-15` | 测试三分层门禁 |
| `tests/common/harness.rs:1-30` | 测试夹具（temp dir + 失败 dump） |
| `tests/common/transcript_diff.rs:1-30` | `pi.test.transcript.v1` 结构化 diff |
| `fuzz/Cargo.toml:1-20` | fuzz 独立 crate + 17 target |
| `benches/tui_perf.rs:1-5` | 渲染性能基准 |
| `scripts/e2e/run_all.sh:1-40` | 统一 e2e 运行器 |
| `scripts/check_module_reachability.py:1-20` | 模块可达性门禁（含事故背景） |
| `.github/workflows/ci.yml:8-22` | 三 OS matrix + VCR playback |
| `.github/workflows/ci.yml:54-120` | PR DoD 证据门 |
| `.github/workflows/ci.yml:368-430` | suite 分类 guard |
| `.github/workflows/fuzz.yml:1-30` | 每日 fuzz |
| `clippy.toml:1-6` | `future-size-threshold = 65536`（不是 allow） |
| `rust-toolchain.toml:1-24` | nightly pin + 升级事故记录 |

## 附录 B：复现方法

```bash
# 规模（PI = 本次审阅的 pi_agent_rust checkout）
PI=/path/to/pi_agent_rust
ls "$PI/src" | wc -l                                # 218 个顶层模块条目
find "$PI/src" -name '*.rs' | wc -l                 # 755
find "$PI/src" -name '*.rs' -exec cat {} + | wc -l  # 1,145,365
ls "$PI/tests" | wc -l                              # 486

# 引用抽查
sed -n 596,620p "$PI/src/agent.rs"
sed -n 74,90p "$PI/src/tools.rs"
sed -n 1,20p "$PI/tests/suite_classification.toml"

# 本仓库侧
cargo metadata --no-deps --format-version 1 | python3 -c 'import json,sys; print(len(json.load(sys.stdin)["packages"]))'
wc -l crates/roostbot-agent/src/engine.rs
grep -rn '#\[test\]\|#\[tokio::test\]' --include='*.rs' crates apps | wc -l   # 2167
```

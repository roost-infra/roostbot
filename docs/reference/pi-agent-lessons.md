# pi-mono 设计借鉴与差距清单

> 状态：参考文档（不是 ADR，不改变任何现有决策）
> 日期：2026-11-28
> 对照对象：`badlogic/pi-mono`（只读源码，`packages/*`，约 24 万行 TS + 一个 Rust 守护进程）
> 对照主体：roostbot `main`（`crates/*`）
> 方法：读 `README.md` + `docs/` + 实际源码（`file:line` 引用见正文），不跑构建、不装依赖。

## 0. 一句话结论

pi-mono 和我们是**同一个问题的两个答案**：它把"agent 会话"做成了一个**会崩溃、会恢复、可被观察**的
持久化状态机；我们把它做成了一个**跑在 HTTP 请求里的循环 + 一张 items 表**。

差距不在功能多少，在**失败语义**：进程死掉之后，我们的 `runs` 行会永远停在 `running`，
那条线程从此对该用户永久返回 409。这不是一个待办，是一个线上事故的形状（见 §1.2）。

反过来，我们有三处**比它更成熟**，不要被"借鉴"两个字带偏：多租户技能物化（§9）、
内容无关的前缀指纹（§5.3）、事件总线的传输层抽象（§1.4）。

## 1. TL;DR 表

| # | 主题 | pi 的核心做法 | 我们的现状 | 结论 | 代价 |
|---|---|---|---|---|---|
| 1 | **durable** | 提交先于展示；任务 = 每 phase 一 checkpoint 的持久状态机；open 时把 `running` 翻回 `pending` 并计重启次数 | items 是真相 + FrameBus 可丢弃；**run 无恢复语义**，崩溃即永久 409 | 🔴 **必须学**（只学恢复与任务记录，不学它的 Session 内核） | 中：迁移 + 一个 worker 侧 reaper + 任务表 |
| 2 | **env** | 一个 4.4k 行 Rust 守护进程 + 173 行帧协议，SSH 部署，一份语义覆盖 Linux/macOS/Windows/Termux | 4 个 provider 共 4.6k 行，语义各自漂移；**没有 SSH/自有机器 provider** | 🔴 **值得学**（分两步：先 conformance，再 daemon） | 中高：协议 + 部署；可先只抄测试 |
| 3 | **codemode** | QuickJS-WASM，能力上限 = 只能调注入工具；声明渲染成 TS 塞进**一个**工具描述 | 曾有一个 105 行的 code-mode 骨架 crate（无依赖，已删除）；真实现是 `code_exec.rs` 2727 行 | 🟡 **部分学**：删死抽象、抄 `store/load` 与声明渲染 | 低 |
| 4 | **chord** | 7.1 万行跨进程对象运行时（contracts/documents/derives/jobs/links/reload） | 无对应物；FrameBus 是单向帧总线 | 🟢 **不学运行时**，只抄 2 个工具函数 | 低 |
| 5 | **agent** | AgentMessage/LlmMessage 分离；transcript 拥有 system prompt 与工具声明，差异写回 system message | 6 钩子中间件 + `TurnCtx`；前缀指纹做得比它好 | 🟡 **抄 2 条**：`prepareRequest` 与工具声明 diff | 低中 |
| 6 | **ai** | provider（目录+鉴权+流）= 运行时单位；API 实现（wire）分离；43 个 provider 目录 | `models.json` + 1 个 OpenAI 兼容适配器 | 🟡 **抄 schema 不抄规模** | 低（现在），高（若真接 43 家） |
| 7 | **schema** | 无 eval 的 JSON Schema（2222/2223 官方用例）+ 强制类型转换 | schemars **只生成** schema；校验靠 serde；MCP 工具参数**只检查是不是对象** | 🔴 **值得学且便宜** | 低 |
| 8 | **mcp** | 独立 client 包，传输无关，与 env 的 `openProcess` 组合出"远端 stdio" | MCP 逻辑在 `roostbot-api`（9358 行），stdio 在 direct 模式直接 409 | 🟡 **值得拆 crate** | 中 |
| 9 | **coding-agent** | extensions / skills / prompt-templates / packages / RPC / SDK | skills 物化比它成熟；缺 prompt templates、动态工具面 | 🟡 **抄 2 件** | 低 |
| 10 | **telemetry / tui** | spans-first、可插拔后端；终端差分渲染 | Prometheus 指标-first；Web GUI | 🟢 **不学**，抄一条纪律 | —— |

## 2. durable：崩溃恢复与任务记录

### 2.1 pi 怎么做

pi 的整个设计只有一句前提（`packages/durable/README.md:5`）：

> Conversations, model turns, tool calls, and your own state are committed to storage before
> anything is shown. If the process dies mid-turn, reopening the storage picks the work up where
> it stopped.

拆成四条可执行规则：

1. **一个原子提交线。** `Session` 只有一条 mutation line；一次 commit 同时写 entries（不可变 transcript）、
   task record（完整状态机快照）、Chord documents（可变 JSON）。规格见
   `packages/durable/docs/spec.md:42`（§1 Terms and invariants），核心不变量 1：
   "One Session commit is atomic across all record and document writes"。
2. **任务 = 持久状态机，phase 之间才是提交点。** `TaskState` 有
   `pending / running / waiting / sleeping / completing / terminal` 六态
   （`spec.md:2097` §5），每个 phase 结束提交一个 checkpoint。规格明确禁止 phase 内部睡眠：
   "There is no sleep in the middle of a phase: a phase reruns from its top after a restart"
   （`packages/durable/README.md`，Sleeping and Waking Up 节）。
3. **effect sandwich。** 有外部副作用的一步写成三段（`spec.md:2429` §5.2）：

   ```text
   commit intent phase
   perform external effect
   commit outcome or next phase
   ```

   重开落在 intent phase 就表示"副作用可能已经发生了"，所以要重试安全、轮询外部 handle、
   或记录"被打断"。这就是为什么它能容错"发了一半的模型请求"。
4. **打开即恢复，并且给重启计数。** `scheduler.ts:483` 的 `open()`：

   > Load live tasks and change surviving `running` tasks back to `pending`, counting the restart.

   `restarts` 计数 + `settings.restartLimit`（默认 5）把"崩溃循环"变成终态
   （`scheduler.ts:246-251`、`:2019-2024`）：反复杀死进程的任务在第 N 次之后结束为
   `faulted` / `interrupted`，而不是无限重启。还有 `abandonOnRestart`（`types.ts:443`）
   让某些子任务在父任务重启后直接放弃。
5. **只读会话。** 一个进程看、另一个进程驱动时用 `readOnly: true`，写操作与 `resume()` 全部拒绝
   （`packages/durable/README.md:120` 起）——这是"多副本旁观"的安全阀，我们完全没有对应概念。

代价它也写清楚了：一次普通工具调用的 run 要落 **12 个 commit**
（`packages/durable/docs/group-commit.md:9`），在 4ms 一次存储往返的模拟下只有
**26.8 runs/s**（32 并发会话），所以它不得不设计 group commit 把吞吐拉到 ~250 runs/s。
**这是"提交先于展示"的真实账单**，不是免费的。

### 2.2 我们的现状

我们的真相链是两段（`docs/adr/0013-items-as-history.md`）：

- **跨回合历史 = `items`**：一行一个 item 快照，`(thread_id, item_id)` 主键，
  `status` 走 `started → completed/failed`，**流式增量不落库**；
  `seq` 是每线程无空洞序号（`crates/roostbot-db/src/repo/items.rs:1-16`），批量写已有
  `upsert_many`（`items.rs:332`）。
- **run 内回放 = `FrameBus`**，契约明写"可丢弃，传输层不是真相"
  （`docs/design/frame-bus.md`，六条契约的第 3、5 条）。

这个拆分本身是**对的**，而且比 pi 更省：ADR 0013 的"不加 turns 表、turns 由 items 按 `turn_id` 分组派生"
避免了双写漂移。`docs/adr/0003-events-as-truth.md` 也已经诚实标注"决策未被实现"，
并明确"不要重建 `events` 表"。

**但我们缺的是 ADR 0013 第 4 条的另一半**：那一节只规定了"同线程并发 POST 必须挡"，
没有规定"挡住之后由谁解开"。

具体缺口，按可复现性排序：

**P0-a：崩溃后线程永久 409。**

- 准入时插 `runs(status='running')`，靠部分唯一索引 `runs_one_running_per_thread`
  挡第二次（`crates/roostbot-db/migrations/0001_init.sql:30`）；
- `begin_run` 把这个冲突翻译成 `StoreError::Conflict`
  （`crates/roostbot-store/src/thread/pg.rs:271`）；
- 全仓**唯一**一条 `update runs set status` 在 `RunRepo::finalize`
  （`crates/roostbot-db/src/repo/runs.rs:137`，函数在 `:129`），
  而它只有一个调用点：`crates/roostbot-store/src/thread/pg.rs:230`，
  由 `ThreadEvent::TurnFinished` 驱动——一个**进程内事件**，只在回合正常收尾时发出
  （同文件 `:5` 的模块注释自己写着这条链）。
- 于是：进程在回合中途死掉（OOM、部署、panic、机器重启）→ `runs` 行永远 `running`
  → 该线程此后每次 `POST …/turns` 都是 409 `turn_in_progress`，**没有任何代码会解开它**。
- 附带伤害：`workspace_has_running_run`（`pg.rs:427`）也会一直为真，
  拖住该 workspace 的其它操作。

对比 pi：同样的事故在 `scheduler.ts:483` 只是"下次 open 时把 `running` 翻回 `pending`，
`restarts += 1`"。差异不是实现难度，是**有没有把"进程会死"当成常态**。

**P0-b：`ROOSTBOT_TURN_LEASE_SECS` 看起来像解药，但它治不了这个病。**

`crates/roostbot-api/src/admission.rs:28-40` 的租约是**进程内 tokio 看门狗**，回收的是
`Semaphore` permit（内存里的背压槽位），**不碰数据库里的 `runs` 行**。
它保证"重启之后背压预算不会永久泄漏"，不保证"线程不会永久锁死"。
两个问题被同一个名字掩盖了，评审时极易误判为已解决。

**P0-c：`jobs` 有租约，`runs` 没有。**

`crates/roostbot-db/src/repo/jobs.rs:78-83` 的 `update … where status = 'running'
and locked_at < now() - make_interval(...)` 是标准的可抢占租约；
`automations` 也有 `settle_abandoned`（`crates/roostbot-db/src/repo/automations.rs:775`）
和 `abandoned_after()`（`crates/roostbot-api/src/automations.rs:676`）。
**只有 `runs` 这一条主线没有。** 也就是说正确模式在仓库里已经存在了三次，
只是没用到回合账本上。

**P0-d：子代理是"子线程 + 子 run"，继承同一个缺陷。**

ADR 0016 决策 1：spawn = 建子线程 + `turn::start_turn`；
决策 7 自己也写明"后台子回合没有可恢复语义"
（`docs/adr/0016-subagent-runtime.md`）。父任务用 `wait_agent` 在进程内等着——
进程一死，等待和子 run 一起消失，父 run 的 409 也一起发生。

### 2.3 值不值得学

**值得，但只学 30%。** 明确不要学的部分：

| pi 的做法 | 我们该不该做 | 理由 |
|---|---|---|
| Session 单 mutation line + 原子提交 entries+tasks+documents | ❌ 不学 | 我们没有"document"这一层；items + Postgres 事务已经够；引入单线会把并发写全串行化，正是 group-commit.md 记录的那笔账 |
| 每次 commit 都 fsync 的强持久化 | ❌ 不学 | 我们一次工具调用不落 12 个 commit；items 只在 `started`/`completed` 落两行 |
| **open 时恢复 `running` → `pending` + 重启计数** | ✅ 学 | 这是 P0-a 的正解；而且我们有 Postgres，比 JSONL 更好做 |
| **任务记录作为"结果收据"** | ✅ 学（形态简化） | 让"父任务等子任务"不占进程，见下 |
| effect sandwich（intent / effect / outcome） | ✅ 学 | 我们现在的 `run_command` / `code_exec` 重启后不知道副作用做到哪了 |
| `readOnly` 会话 | 🟡 观察 | 多副本旁观目前不是需求；但 `GET /threads` 读路径已经是只读，风险低 |
| sleeping / signals / wake | 🟡 部分 | 对 approvals（等人点头最多 300s）与 automations 有用，可以用我们的 `jobs` 表达，不必抄整套 |

**最值得借的一条具体机制**：pi 的子代理等待不是"父进程挂一个 watcher"，而是
**父任务 park 在 signal 上，子任务终态时投递一个值**（`packages/durable/README.md`，
Signals / Submissions 节：`notify: { taskId, key }`，"which is how a tool waits for a
subagent without holding a process"）。映射到我们：`wait_agent` 不该在进程里 `await`
一个 `RunHub` 订阅，而应该让父 run 以"等待子 run 的终态行"作为可恢复状态——
这样进程重启后父 run 重新 park，而不是丢掉等待。

### 2.4 issue 草案

见 §11 的 `#1`、`#2`、`#3`。

## 3. env：一份语义，多个宿主

### 3.1 pi 怎么做

`packages/env` 是"远程执行环境"，一句话（`packages/env/README.md:3`）：

> an agent's tools run on another machine, usually over SSH, while the Durable worker, its
> storage and credentials stay local.

结构是两层：

- **`packages/env/daemon/`**：一个 Rust 程序（`src/` 共 **4455 行**：`fs.rs`、`exec.rs`、`pty.rs`、
  `process.rs`、`watch.rs`、`list.rs`、`window.rs`、`frame.rs`、`decode.rs`……），跑在远端，
  在 stdin/stdout 上说一个**自描述帧协议**；
- **`RemoteExecutionEnv`**：Durable 的 `ExecutionEnv` 实现，通过 `Connection` 跟守护进程说话，
  语义等价于在本机跑（`packages/env/docs/semantics.md`）。

协议本身只有 173 行（`packages/env/docs/protocol.md`），但装下了所有需要的东西：

```text
u32 length | u8 type | u32 id | u32 jsonLength | json | bytes
```

- 6 种帧：request/result/error/event/cancel/ping（`protocol.md:26-33`）；
- 16 MiB 上限，超过由客户端切分；
- **按 id 取消**，且"daemon registers each request before running it, so a cancel sent right
  after its request is never lost"（`protocol.md:44`）——这是把竞态写进协议，而不是写进调用方；
- 5s ping / 30s 无字节即杀全部进程组（`protocol.md:60-63`）；
- `hello` 返回 `features` 列表做**前向兼容**：老 daemon 缺字段就报 `not_supported`，
  调用方自己降级（`protocol.md:78`）；
- 部署按 SHA-256 命名、每次启动前校验（`README.md:20`）；
- `openTerminal`（PTY）与 `openProcess`（纯管道）是两个原语——后者专门给"说 stdio 协议的子进程，
  比如 MCP server"用（`README.md:41-50`）。

关键取舍：**它不是"4 个 provider，每个一套 API"，而是"1 份语义，N 个宿主"**。
本机也可以用同一个 daemon（`LocalExecutionEnv`），所以本机路径与远端路径是同一份代码，
差异只剩错误文案。测试方式也照此设计：跑同一套 conformance suite，并用**随机操作序列**
对比 `RemoteExecutionEnv` 与 `NodeExecutionEnv` 的结果（`README.md`，Development 节）。

### 3.2 我们的现状

`crates/roostbot-sandbox/src/` 行数：

| 文件 | 行数 | 职责 |
|---|---|---|
| `daytona.rs` | 1956 | 远端 SaaS 容器 |
| `docker.rs` | 1311 | 本机容器 |
| `desktop.rs` | 811 | 桌面/always-on |
| `local.rs` | 537 | 本机子进程 |
| `lib.rs` | 515 | `SandboxProvider` trait + 注册表 |

合计 4615 行，四个 provider 各写一遍 `create / state / stop / archive / remove /
set_auto_stop / metadata / exec_server`（`lib.rs:338-394` 的默认实现体）。

**已经出现语义漂移**，而且我们自己在文档里记了账（`docs/design/sandbox-providers.md:400-412`，
§8.5 已知取舍 + §7 的六个待确认问题）：

1. `trait` 里没有 `start`/`resume`，`stop` 的契约说"可恢复"但**没有恢复动词**——
   各 provider 只好把恢复塞进 `create`（docker 复用同名容器、daytona 先查再 `POST /start`）；
2. `preview` 能力不一致：daytona 显式 501、local 501（同文件 `:400-402`）；
3. local 的 `PATH` 兜底、`inherit_env` 缺失，是"契约没写清楚"导致的特例；
4. 宿主路径 vs 容器路径的映射问题（`build.rs` 时代的 issue #32 仍在，
   `map_path` 在 trait 里是 `Option`，等于承认"有些 provider 映射不了"）；
5. **"进程重启丢等待器"**（`:410`）：交棒行停在 `running`，watcher 只回写一次"仍在运行"。

第 5 条与 §2 的 P0-a 是**同一个病**，只是长在另一条链上。看见两次就该承认它是系统性的。

另外，**我们没有 SSH / 自有机器 provider**。但 ADR 0014 的 UX 目标是
"一个用户 = 一台 computer"，用户自带机器、always-on、`ssh` 自带机都是它的原话。
docker/daytona 都答不了"用户自己的 GPU 机器"这一题，pi-env 恰好只答这一题，
而且答案是一个 **4.4k 行的 Rust 程序**——跟我们是同一门语言。

### 3.3 值不值得学

值得，但**分两步，别一口气上**：

**第一步（便宜、立刻有用）：抄 conformance 的思路，不抄实现。**
给 `SandboxProvider` 写一套"同一组操作序列，四个 provider 结果必须一致"的测试，
把上表 5 条漂移从"文档里的取舍"变成"测试里的红灯"。这一步不需要动任何生产代码，
就能把 `stop` 到底可不可恢复、`preview` 到底支不支持、路径映射的语义定死。

**第二步（贵、但缺口真实）：引入 `ssh` provider，直接采用 pi 的帧协议。**

- 协议只有 173 行、9 字节头 + JSON + 二进制载荷，Rust 侧我们已经有一半（`roostbot-exec`）；
- 它天然解决我们现在的 `stdio` MCP 困境（见 §8）：`openProcess` 让"控制面拨不到的 stdio 进程"
  变成一个可寻址的远端句柄；
- 副作用是 `local` provider 也可以退化成"同一 daemon 的本机连接"，四个 provider 变三个。

代价要写清楚：多一个需要版本管理的远端二进制（升级、校验、回滚）、
一个"协议版本 vs features"矩阵要维护、Windows 路径语义要单独测。
如果我们永远不做"用户自带机器"，这一步不该做。

### 3.4 issue 草案

见 §11 的 `#4`、`#5`。

## 4. codemode：能力上限，以及一段死代码

### 4.1 pi 怎么做

`packages/codemode/README.md:3` 的一句话定义得很准：

> Runs model-written JavaScript in a QuickJS VM (compiled to WebAssembly) where **the only
> capability is calling injected tools**. Nested tool calls never enter the LLM context; only
> the script's output and return value do.

它的"沙箱"不是靠权限配置，是靠**能力不存在**：

- VM 的全部 import 只有 WASI shim 和一个 host-call 入口，脚本**没有任何**路径能碰到宿主
  （`README.md:358-370`，"How it works"）；
- 脚本里没有 timers、`fetch`、`process`、`require`、modules、`WebAssembly`；
  `eval`/`Function` 只能在同一 VM 里造更多代码；
- 三次执行之间唯一的持久状态是 `store(key,value)` / `load(key)`（同步、JSON）；
- 结果形状是三段：`output`（text/image items）、`value`（返回值）、`error`；
- 超时与 abort 由宿主设置共享中断标志 + `worker.terminate()`——因为它踩过
  "Bun 上 `terminate()` 停不下在 wasm 里自旋的线程"这个坑（`README.md:370`）；
- **声明渲染**是整个设计里最巧的一块：`renderDeclarations()` 把所有工具 + globals 渲染成
  **TypeScript 声明文本**，塞进**一个**工具的 description 里
  （`src/declarations.ts:10`，`DEFAULT_INPUT_SCHEMA_MAX_CHARS = 16_000`）。
  于是模型看到的不是 40 个工具定义，而是 1 个 `codemode` 工具 + 一段带类型的 API 说明。
  放不下的约束降级成 `// @integer @minimum 1 @default 20` 这样的 tag，再放不下就 `unknown`。

### 4.2 我们的现状

**曾经有两套，其中一套是死的（已在 issue #75 删除）。**

**死的那套：一个 105 行的 code-mode 骨架 crate。** 它定义：
`CodeRuntime` trait、`ScriptRequest`、`ScriptResult`、`ScriptLanguage{JavaScript,Python}`，
以及一个永远返回 `Unavailable` 的 `UnavailableRuntime`，注释写着
"等确定 V8 还是远端沙箱之后再填"。**全仓没有任何 crate 依赖它**——
它当时只是 `Cargo.toml` 里的 workspace 成员和 `[workspace.dependencies]` 的一行。

**活的那套：`crates/roostbot-tools/src/code_exec.rs`（2727 行）+ `docs/contracts/ptc.md`。**
它是真的（Python 在沙箱里跑、capabilities 前置审批、产物回传）：

- `OUTPUT_LIMIT = 32 KiB`（尾部截断，`:78`）、`RPC_RESULT_LIMIT = 256 KiB`（`:121`）；
- 超 256 KiB 落文件只回 `{truncated, path, bytes}`（`contracts/ptc.md` §4.3）；
- 工具面 = 生成的 Python 模块写进 `.roostbot/sdk/`，显式 import（§4.2）；
- 能力声明 `capabilities: ["fs:write:workspace", "net:market-data"]` 在**运行前一次性审批**，
  因为"脚本不是交互式会话，中途阻塞会挂死整个 run"（§5.2）；
- 明确非目标：没有持久 kernel，状态靠文件（§2）。

**对比结论：两边的威胁模型不一样，所以不该硬抄。** pi 的 codemode 是"胶水"
（快、确定性、不需要审批、不需要沙箱）；我们的 PTC 是"真活儿"
（pandas、matplotlib、pip、沙箱内 MCP client）。我们选了更重的那个，就要承认它的代价
（进程启动、pip 依赖、审批交互），而不是再挂一个用不上的 `CodeRuntime` 抽象去"保持未来可切换"。

**pi 那边真正值得抄的三样：**

1. **跨执行状态（`store`/`load`）**。我们现在的答案是"状态靠文件"——文件既是接口又不是接口：
   模型得记住路径、清理、并发，还要绕过 workspace 的挂载可见性。
   给脚本一个 `store/load`（或约定一个 `.roostbot/runs/<run_id>/state.json` 并暴露两个函数）
   成本极低，能干掉一整类"上一步算的结果这一步要重算"的浪费。
2. **声明渲染的尺寸纪律**。`renderDeclarations` 有明确的降级阶梯
   （类型 → tag → `unknown`，上限 16k 字符）。我们的 SDK 生成是"按 ToolSurface 全量生成"，
   工具一多就会把 system prompt 撑爆，而且**没有任何上限**。
3. **`exit()` 与"确定性执行"**。pi 把结果分成 output/value/error 三段，并且
   `exit()` 可以保留已有输出提前成功退出。我们的契约里结果形状是"尾部输出 + 产物清单"，
   语义更弱。

### 4.3 值不值得学

**部分值得。** 最该做的其实不是"学 pi"，而是**处理我们自己的死代码**：
那套骨架要么删掉，要么让它成为 `code_exec.rs` 的真实 seam；#75 选择了删除。
删除前是最坏的：一个 trait 声明了 `CodeRuntime`，真实现却绕过它直接长在 tools 里，
下一个人会以为"改运行时只要实现这个 trait"——然后发现没有任何人调用它。

### 4.4 issue 草案

见 §11 的 `#6`、`#7`。

## 5. chord：不学运行时，抄两个函数

### 5.1 pi 怎么做

chord 是 pi 的**跨进程对象运行时**（`packages/chord/src` **71308 行**）：
contracts（`remote`/`local`、按 principal 的 variants 做脱敏视图）、objects、
references（活引用、跨 link 同构）、documents（命名 JSON、事务内写、持久化到 store）、
derives、jobs（活过调用方的 owned work）、links（memory/ipc/websocket）、
principals（每次调用都有主体）、reload/rollout（按 host 逐台换插件代码而不断连）、
store（SQLite）。规格在 `packages/chord/docs/design.md`（29 节）。

它解决的问题是"一个应用由多个进程里的对象组成，插件热重载时数据与连接不能丢"。
**我们没有这个问题**：我们是 HTTP API + Postgres + 帧总线，不存在"浏览器标签页里活着的对象"。

### 5.2 但有两个函数值得抄

**(1) `OutputBuffer` / `boundOutput` —— 有界输出流（`packages/chord/src/output.ts`）。**

```ts
export type OutputLimits = {
  readonly maxBytes: number;
  readonly maxLines: number;
  readonly retain: "head" | "tail";
};
export type BoundedOutput = { text, droppedBytes, droppedLines };
export type OutputSlice  = { text, bytes, droppedBytes, droppedLines };
export interface OutputSkip { bytes, newlines, endsWithNewline }  // 生产者自己跳过的内容
```

三个细节我们没做：

- `maxBytes` **和** `maxLines` 同时生效（我们只有字节数）；
- **丢弃量是结构化返回的**（`droppedBytes` / `droppedLines` / `OutputSkip`），
  而不是一个布尔 `truncated`。模型能知道"我少看了多少"——我们只有
  `stdout_truncated: true`（`crates/roostbot-tools/src/code_exec.rs:1303-1318`）；
- `sanitizeOutput()` 单独一个函数剥离 ANSI 转义与控制字符
  （`output.ts:43`，整段 7-bit 转义序列的正则），**与截断解耦**。

我们现在这套逻辑散在 `code_exec.rs`（32 KiB 尾部截断）、`bound_result`（MCP 结果）、
`run_command` 各自的实现里，语义已经不完全一致。

**(2) `delta` 事务化 JSON 追踪（`packages/chord/src/delta/`，`tracker.ts` 2319 行）。**
对我们的用处不是文本（我们的 `item_delta` 已经是字符串增量），而是**结构化 item 的增量**：
`chart_annotations`、桌面/浏览器状态、审批 payload 这些形状是嵌套 JSON，
现在每次 `item_completed` 都推全量快照。

### 5.3 我们反而更成熟的地方

`crates/roostbot-agent/src/prefix_diag.rs` 的**内容无关前缀指纹**（只产 hash/计数/角色/大小/位置，
绝不携带 prompt 正文，可安全进生产日志，并能回答"第一次分叉在第几条、什么角色、两边多大"）
+ `FoldSeam`（压缩那轮存指纹、下轮比对一次，作为"折叠点之前头没动"的证据）——
**pi 的文档里没有等价物**。它只是靠"transcript 拥有 system prompt"来间接保证前缀稳定
（见 §5.1 的 agent 部分），没有可观测性。这一块别改，守住。

### 5.4 结论

🟢 **不建 chord。** 代价（7 万行 + 一套新的"对象/引用/principal"心智模型）与我们
（多租户 HTTP + Postgres）的形态不匹配。只抄 `output.ts` 的两个函数，落到一个
`roostbot-*::output` 公共模块里，让所有工具共用同一套截断与剥离语义。

## 6. agent：transcript 拥有 prompt

### 6.1 pi 怎么做

`packages/agent` 只有 2549 行（`agent-loop.ts` 952、`agent.ts` 623、`types.ts` 551、
`proxy.ts` 398），和 ADR 0002 "循环只有 ~150 行"的审美接近。它有三个我们该看的设计：

**(1) `AgentMessage` vs `Message` 的两段式（`README.md:41-60`）**

```text
AgentMessage[] → transformContext() → AgentMessage[] → convertToLlm() → Message[] → LLM
```

`AgentMessage` 可以包含 UI-only 或应用自定义的类型（靠 declaration merging 扩展），
`convertToLlm` 是**必填**的降级层。好处：应用消息类型不会漏进模型上下文，
而且"自定义类型"不需要改循环。

我们对应的机制是 `roostbot-wire` 的 item 组装器 + `HistoryProjection`（ADR 0013 第 3 条，
投影窗口 20 turn / 100 消息，`reasoning`/`plan`/`approval_request`/`error` 丢弃）——
**语义等价，但它是投影而不是类型转换**，所以在"谁保证 tool_call 与 tool_result 成对"
这类不变量上，我们是靠投影规则手工保证的（ADR 0013 里专门写了"要么都保留、要么整个 turn 不保留"）。

**(2) transcript 拥有 system prompt 与工具声明（`README.md:285-300`）**

> The transcript owns the system prompt and tool declarations: the leading system message is the
> prompt, later system messages patch it. `agent.state.systemPrompt` is read-only and replays the
> transcript. `agent.state.tools` is the executable loadout; **before every request the loop diffs
> it against the tools the transcript declares and, if they differ, announces the change in a
> system message** (merged into a pending system message when one exists).

这一条价值很高，因为它把两个问题一起解决了：**连续性**（历史里能看出"第 7 步时工具面是 A"）
和**缓存**（差异是一次显式的、可定位的 system message 变更，而不是"每轮拼一个可能不一样的 prompt"）。

**(3) `prepareRequest`（`README.md:124-140`）**

> `prepareRequest` runs immediately before every conversational provider request, including the
> first. Use it to install canonical persisted context after pending input has been emitted.

即在**真正发请求前**把"权威上下文"装回去（`context: {...context, messages: await
session.loadModelContext()}`）。这是"持久化历史"与"本轮临时注入"之间的唯一缝，
显式、可测。

另外：`beforeToolCall` 在 `tool_execution_start` 与参数校验之后、
`afterToolCall` 在 `tool_execution_end` 之前；parallel 模式下"completion 事件按完成顺序，
但持久化的 toolResult 消息按 assistant 源顺序"（`README.md:110-120`）——
这条顺序约束我们也要有，见下。

### 6.2 我们的现状

`crates/roostbot-agent/src/engine.rs` 3136 行，+ `middleware.rs` 275、`tool.rs` 461、
`prefix_diag.rs` 504、`subagent.rs` 371、`inbox.rs` 88。
`middleware.rs` 的钩子只有 6 个，`TurnCtx` 里已经装了四样上下文：
`memory_scopes`、`user_id`、`step_tool_calls`、`next_turn`。

**我们的 system prompt 是"每回合重新拼"的**，而不是"transcript 拥有 + patch"。
最典型的例子是 ADR 0017 第 7 条：每回合把技能的 name+description 渲染成一段固定文本
插到系统提示前，理由写得很清楚——"每回合一次、内容稳定，前缀缓存才不会被破坏"。
这个推理是对的，但它**全靠装配方自觉**：没有任何机制能发现"这一轮拼出来的 prompt
与上一轮不同了"。`prefix_diag` 是事后诊断（能发现分叉，但不能阻止），不是事前约束。

**工具面变化完全不可见。** `ToolSurface` 每回合由 `conversation.rs` 装配
（`memory_scopes` 裁剪、`tools_allow`/`tools_deny` 过滤、MCP overlay 注入、
`with_prompt_preapproved` 等），但历史里没有任何痕迹说明"这一轮有哪些工具"。
于是：如果用户在中途改了 bot 的允许工具、或技能从停用改回启用，
**模型看到的工具面变了，而历史上找不到原因**；压缩之后更难解释。

**`prepareRequest` 我们缺。** 引擎里模型请求的上文由调用方（`turn::start_turn`）预先备好，
引擎接受一个 `Vec<Message>`。这比 pi 少一层"最后一刻装载"的权威性：
压缩/投影/注入发生在哪里、是否发生在本轮，取决于装配方的顺序，不是引擎的保证。

**我们比它强的地方**（别改）：`TurnCtx` 已经把"这一轮的身份"（`memory_scopes` 记忆范围、
`user_id` 权限主体）做成了显式上下文，而不是靠 `ctx` 全局；
`step_tool_calls` 让同一个 assistant 响应里的多个待审批调用**合成一个中断**
（`middleware.rs:50-58` 的注释解释了为什么——逐个中断时第一个批准后其余调用就消失了）。
pi 的 `beforeToolCall` 是逐个的，没有这个批处理概念。

### 6.3 值不值得学

**值得两条，都是"约束"而不是"功能"：**

1. **工具声明的 diff 与宣告**：在 `ModelRequest` 前算一次 `ToolSurface` 的内容指纹，
   与上一轮的指纹比，不同就写一条 `system` 类型的 item（或 `item_kind=ToolSurfaceChanged`）
   记进 items。收益：历史自解释、可审计、压缩后仍能解释"为什么模型不知道那个工具"。
   代价：多一种 item 类型（兼容变更，ADR 0008 已允许"加 item 类型是兼容变更"）、
   每回合一次哈希。**这条几乎零风险，收益明确。**
2. **`prepareRequest`-等价的引擎级钩子**：把"最后一刻装载权威上下文"从调用方的顺序约定
   变成引擎的保证。代价：多一个钩子（从 6 个变 7 个），需要定义它与 `before_model`
   的顺序。**建议先只加钩子、不改现有装配，让 `turn_workspace_fs` 这类路径可以迁进去。**

不建议学的：`AgentMessage`/`convertToLlm` 的两段式（我们的 wire + projection 已经覆盖，
再引入一层类型只会重复）、steering 的三种 queue mode（我们的 `inbox.rs` + `next_turn`
已经够）。

### 6.4 issue 草案

见 §11 的 `#8`。

## 7. schema：我们只生成了 schema，没在用它校验

### 7.1 pi 怎么做

`packages/schema` 只有 4852 行，但质量指标很硬（`packages/schema/README.md:3-12`）：

- **无 `eval`**：schema 编译一次成闭包，所以在严格 CSP 下也能跑，且"close to the speed of
  validators that generate code"；
- 通过官方 **JSON-Schema-Test-Suite 的 2222/2223** 条核心用例；
- 错误是 **JSON Pointer 路径**（`{ path: "/offset", keyword: "minimum", message: "expected >= 1" }`）；
- 三个入口分得很清楚：`check()`（布尔快路径，无分配）、`errors()`（首次失败才构建）、
  `validate()`（`{ok:true,value}` / `{ok:false,errors}`）；
- **`coerce` 是独立能力**（`src/coerce.ts:1-20`）：只在 `{coerce:true}` 的验证器上有，
  分多趟（先把 `"1"` 视作 `1`，再做 `type` 层的原语转换，比照 Ajv 的 `coerceTypes`），
  改不了的保持原样交给 `check` 报错。`parse()` = coerce + validate；
- 8.5 KB minified + gzip；格式校验是可选 import。

对我们最要紧的是那条**类型转换**：模型输出 `{"days": "30"}` 比输出 `{"days": 30}` 常见得多。

### 7.2 我们的现状

`crates/roostbot-agent/src/tool.rs` 里，schema 的用途只有一个方向：

```rust
// tool.rs:25-33
pub fn from_schema<T: schemars::JsonSchema>(…) -> ToolSpec {
    let schema = schemars::schema_for!(T);
    …
}
```

**`schemars` 负责"把 Rust 类型写成 JSON Schema 给模型看"，不负责"按这个 schema 校验模型给的参数"。**
真正的校验是 serde（`tool.rs:410`）：

```rust
serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?
```

这带来四个实际后果：

1. **schema 里写的约束不生效。** `minimum`、`minLength`、`pattern`、`oneOf`、默认值——
   模型看到了，代码不检查。schema 与行为之间没有绑定关系；
2. **没有类型转换。** 模型给 `"30"` 而字段是 `u32` → `InvalidArgs`，而不是接受。
   这是工具调用失败里最常见的一类，而且**错误信息是 serde 的**（"invalid type: string,
   expected u32 at line 1 column 12"），模型很难据此自我修正；
3. **MCP 工具的 schema 完全没被用。** MCP server 给的 `input_schema` 原样存
   （`crates/roostbot-store/src/mcp/mod.rs:91-98` 的注释："`input_schema` 原样保存
   server 给的 JSON Schema；5b 注入 `ToolSurface` 时直接使用"）→ 原样交给模型 →
   调用时**只检查"是不是 JSON 对象"**：

   ```rust
   // crates/roostbot-api/src/mcp_presets.rs:984-989
   async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
       if !args.is_object() {
           return Err(ToolError::InvalidArgs("MCP 工具参数必须是 JSON 对象".to_owned()));
       }
   ```

   也就是说 **MCP 工具的必填字段缺失、类型错误、多余字段，全部要到远端 server 才报错**。
   代价是：一次额外往返、错误信息是 server 的、"参数错了"与"server 坏了"在指标上混在一起；
4. **全仓没有 JSON Schema 校验库。** `schemars` 是生成器；`Cargo.toml` 里没有
   `jsonschema` 之类的校验器。

### 7.3 值不值得学

**值得，而且是这份文档里性价比最高的一条。**

我们不需要抄 pi-schema 的实现（Rust 生态有现成的 `jsonschema` crate，支持 draft 2020-12），
需要抄的是**它的分层**：

| 层 | pi | 我们该有的 |
|---|---|---|
| 生成 | builders（`obj/str/num/…`） | ✅ `schemars` 已有，不动 |
| 校验 | `compile(schema).check(value)` | ❌ 缺 → 用 `jsonschema` crate，**对 MCP 工具先把这一层补上** |
| 转换 | `coerce` / `parse` | ❌ 缺 → 先做最小集：字符串↔数字/布尔、单元素数组、null 处理 |
| 报错 | JSON Pointer | ❌ 缺 → `jsonschema` crate 的 `ValidationError` 自带 `instance_path` |

**落点建议（按 ROI 排序）：**

1. **MCP 工具参数在本地校验**（最高 ROI）：schema 现成的、错误信息能立刻变好、
   省一次远端往返，且不影响任何现有内置工具；
2. **内置工具加一层"schema 校验 + 类型转换"，再交给 serde**：serde 继续做类型收窄，
   schema 负责"模型看得到的东西都真的检查"；转换把 `"30"` 救回来；
3. **统一错误形状**：`InvalidArgs` 里放 JSON Pointer + keyword，而不是 serde 的字符串。

代价：多一个依赖（`jsonschema` 会带 `regex`/`url` 等，需要过 `deny.toml`）、
每次工具调用多一次校验开销（可只在参数不是"显然合法"时做，或按工具开关）、
需要为既有工具补一批"参数非法"的契约测试以免行为变化。

有一条要注意：**转换会掩盖模型错误**。pi 用 `coerce` 是显式 opt-in 的（`{coerce:true}`）。
我们如果默认开启转换，某些"模型给错类型但我们悄悄改了"的情况会失去告警信号。
建议：转换成功但类型不同时，在工具结果或 telemetry 里记一条"coerced"计数，
先在指标里看量，再决定要不要只对 MCP 开。

## 8. mcp：拆出来，并让它能寻址

### 8.1 pi 怎么做

`packages/mcp` 5504 行，`README.md:3` 的定义是"small, standalone … does not depend on the
official MCP SDK or other pi packages"。分层干净：

| 文件 | 行数 | 职责 |
|---|---|---|
| `src/client.ts` | 844 | 请求关联、初始化、超时、取消、server→client 请求 |
| `src/transports/streamable-http.ts` | 635 | HTTP 传输 |
| `src/transports/stdio.ts` | 186 | stdio 传输 |
| `src/oauth/flow.ts` + `sign-in.ts` + `discovery.ts` | 530+234+215 | OAuth |
| `src/config.ts` | 253 | 配置 |

两个设计值得记：

1. **协议版本是一张显式的矩阵**（`README.md:32-45`）：MCP `2026-07-28` 是无状态修订
   （没有 `initialize`、每次请求带 `_meta`），更早的修订要 `initialize`。
   客户端的策略是"先发 `initialize`，被拒才 `server/discover`"，并且把
   "只有该修订才会发的错误" 做成 `isStatelessRevisionError()` 谓词。
   **这是把兼容性写成一个有名字的函数，而不是散在 if 里。**
2. **传输可组合**（`README.md:46-60`）：`PipeTransport` 不自己起进程，它接受一个
   `open(handlers)`，于是 `pi-env` 的 `openProcess()` 直接塞进来——
   **stdio MCP server 跑在远端机器上，而控制面能正常跟它说话**。

### 8.2 我们的现状

MCP 逻辑不在独立 crate，而在 `roostbot-api` 里（合计 **9358 行**）：

| 文件 | 行数 |
|---|---|
| `src/mcp_direct.rs` | 2398 |
| `src/mcp_presets.rs` | 1914 |
| `src/routes/mcp.rs` | 1771 |
| `src/routes/mcp_oauth.rs` | 862 |
| `src/mcp_overlay.rs` | 603 |
| `src/mcp_oauth.rs` | 570 |
| `src/mcp_surface.rs` | 458 |
| `src/routes/mcp_vault.rs` | 782 |

`roostbot-api` 全crate **89972 行**，MCP 占 10%。另外 `roostbot-mcp-overlay`（2932 行）
负责沙箱侧 Python SDK 的生成与 reconcile，这一块分层是对的。

问题有三个：

1. **与 ADR 0011 冲突。** ADR 0011 的决策 1 是"控制面不执行 agent 代码"。MCP 客户端
   本质上是"agent 能力的一部分"（工具发现、调用、OAuth），却住在控制面。
   实际后果已经被文档承认：
   → `mcp_direct.rs:5-14` 明确写"沙箱路径（`ptc`）在**沙箱里**起 stdio 进程：
   控制面手里没有那个进程，也不该有"；`:99-100` 直接给 stdio server 回 409
   `"server {server} 是 stdio 传输；direct 只对 remote（http/sse）成立"`。
2. **不可独立测试/复用。** 想给 worker 用同一套 MCP 客户端，得依赖整个 `roostbot-api`
   （含 axum、鉴权、所有 routes）。
3. **`stdio` 是我们的能力空洞。** 只绑 `direct` 的 stdio server 直接不可用；
   只有绑 `ptc` 时才能在沙箱里跑。**这两者之间没有第三种可能**——因为控制面没有
   一个"能拨到的 stdio 进程"的抽象。pi 的 `openProcess` 就是那个抽象。

### 8.3 值不值得学

**值得，但顺序要对：先拆 crate，再谈远端 stdio。**

- 拆 `roostbot-mcp`（client + transports + oauth，无 axum 依赖）的收益是立刻的：
  可单测、worker 可复用、`roostbot-api` 少 9000 行、MCP 的传输/鉴权/表面三层能分开演进。
- 远端 stdio 只有在我们做了 §3 的 daemon 之后才有意义。**在那之前，结论是"承认这条能力不存在"**，
  而不是留在 `direct` 里回一个 409 让前端猜。

一个可以直接抄的小东西：**把 MCP 协议版本兼容做成一个有名字的谓词/枚举**，
而不是散在 `mcp_direct.rs` 的 match 里。我们现在是按 transport（http/sse/stdio）
分派，而协议修订（`initialize` vs 无状态）是**正交的另一个维度**，现在没有表达。

## 9. coding-agent：技能我们更成熟，模板我们缺

### 9.1 pi 怎么做

`packages/coding-agent` 是它最大的包（`src` 79436 行，`docs/` 下 42 篇 md、10880 行）。
四个可比的机制：

- **extensions**（`docs/extensions.md`，3377 行文档）：TypeScript 模块，订阅约十类生命周期事件、
  `registerTool()` / `registerCommand()`、`ctx.ui` 交互、`appendEntry()` 持久化扩展状态、
  `/reload` 热重载。**同进程、同 OS 权限**，文档自己写着"只从你信任的来源加载"。
- **skills**（`docs/skills.md`）：实现 Agent Skills 规范；启动时只把 name+description+path
  放进 system prompt，**不注入正文**；匹配时模型自己读 `SKILL.md`；
  `/skill:name` 强制加载，参数拼成用户请求追加在后面。
- **prompt-templates**（`docs/prompt-templates.md`）：一个 md 文件 = 一个 `/` 命令，
  frontmatter 有 `description` / `argument-hint`，正文支持 `${1:-default}` 占位。
- **packages**（`docs/packages.md`）：把 skills / prompts / extensions 打成一个可安装包。

### 9.2 我们的现状

**技能这块我们更成熟，别退。** ADR 0017 把 pi 没有的问题都解了：

- 一行技能 = 一整棵目录（`files jsonb`，path→text），`content_hash` 是整棵树的内容地址；
- **物化**到 `<workspace>/.agents/skills/<name>/` + `.skills_manifest.json` + `skills-lock.json`；
- **所有权决定生死**：DB 是真相的可替换/可删除，**agent 自装的永不替换、永不删除**
  （判据集中在 `skills_sync::is_agent_installed` 一处）；
- 停用 ≠ 删除（`enabled=false` 留盘、从 manifest 去掉）；
- **prompt 只注清单**，而且明确为前缀缓存服务（第 7 条）。

pi 的 skills 是"单机、可信、文件系统即真相"；我们的是"多租户、DB 是真相、磁盘是物化"。
**这两者不是同一个问题**，我们的更难也更完整。

**我们真正的缺口是两个，都已经被我们自己记在待办里：**

1. **`allowed_tools` 只存不消费**（ADR 0017 第 8 条自认："动态工具加载属于 T7b"）。
   pi 的 `docs/extensions.md` 里有 "Dynamic Tool Loading" 一节，`skills.md` 里有
   `/skill:name` 强制加载——**它们已经解决了"读完 SKILL.md 之后扩工具面"这个形态**，
   可以直接当 T7b 的参考答案。
2. **prompt templates 完全没有。** 我们有插件、有技能，但没有"用户自己写一个 md
   就得到一个带参数的斜杠命令"。这是**成本最低、用户感知最强**的一个功能，
   而且和技能复用同一套存储/物化/权限（一个 `prompts` 表 + 物化到 `.agents/prompts/`）。

**不该学的：extensions。** 理由不是"不好"，是**我们的插件模型不同**：
（a）我们是多租户，同进程加载用户提供的 TS 模块等于把平台交给用户；
（b）我们已有 fan-out 插件模型（ADR 0016-plugin-fan-out）+ MCP + 技能三条扩展路径，
再加一条"任意代码"会把能力边界讲不清楚；
（c）DSH 插件的形态是"配置 + 声明"，不是"代码"。
**可以借的是它的"事件分类学"**——把生命周期事件按 启动/资源/会话/agent/模型/工具/输入
分七类列成清单，当作**检查表**，核对我们的中间件钩子是否漏了某类时机。

### 9.3 issue 草案

见 §11 的 `#9`。

## 10. telemetry / tui：两条不学，一条纪律

**telemetry**：pi 是 spans-first、可插拔后端、显式传 `TelemetryContext`（无全局 current-span）、
传播载体存在 submission/task JSON 里（不需要 schema 迁移）、typed metric schema、无 exporter
（`packages/telemetry/README.md:3-15`）。我们是 Prometheus 指标-first
（`crates/roostbot-telemetry` 2092 行 + `docs/design/observability.md` 的指标目录 + 告警）。
**形态不同，不学。** 但有一条纪律该抄进代码规范/测试：

> Attributes contain IDs and control metadata, never messages, arguments, or results;
> IDs point to the transcript. —— `packages/durable/README.md`，telemetry 一节

我们的指标目录（`observability.md` 第 0 节"三条纪律，否则 Grafana 会被基数拖死"）
其实已经说了同一件事，但**没有一条测试或 lint 在守它**。可以加一个断言：
指标 label 的取值集合不得包含自由文本（长度上限 + 字符集）。

**tui**：pi-tui 是终端差分渲染（`src` 20410 行，`TuiMainScreen`/`TuiAltScreen`、
CSI 2026 同步输出、鼠标/滚轮、Kitty/iTerm2 内联图片）。我们是 Web GUI（React），
**不适用**。唯一可迁移的类比是"只推送变化的那几行"——而我们的 `item_delta`
+ 前端按 id upsert 已经是同一个思路，ADR 0008 决策 1 就是为此。**不学。**

## 11. issue 草案（不直接创建，供拆分）

按优先级。每个都标了"为什么现在做"和"代价"。

---

### #1 `fix(store): runs 崩溃恢复——租约 + 启动清扫`

**问题**：进程在回合中途死亡，`runs.status` 永远停在 `running`；`runs_one_running_per_thread`
让该线程此后永久 409 `turn_in_progress`，无任何代码解开（证据：`repo/runs.rs:129` 是唯一终态入口，
唯一调用点 `store/thread/pg.rs:230` 由进程内 `TurnFinished` 驱动）。

**方案（两步，可分开合）**：

1. **租约**：给 `runs` 加 `heartbeat_at`（或复用 `locked_at` 语义），回合运行期间定期心跳；
   参照 `repo/jobs.rs:78-83` 已有的可抢占写法。
2. **清扫**：启动时 + 后台定时把 `status='running' and heartbeat_at < now()-interval` 的行
   收口为 `failed`（`error='interrupted'`），并写一条 `item` 让历史自解释；
   参照 `repo/automations.rs:775` 的 `settle_abandoned` 与 `api/automations.rs:676`
   的 `abandoned_after()`——**这三处正确模式已经存在，只是没用到主线**。

**为什么不直接抄 pi 的 open-recovery**：pi 是单进程独占一个 storage，开库时翻状态即可；
我们是多进程共享一个 Postgres，必须靠**租约**决定"谁有资格收口"，
否则两个 worker 会互相把对方正在跑的回合收掉。

**验收**：契约测试——插一行 `running` + 过期心跳 → 新回合能成功；未过期心跳 → 仍 409。
另加 `scripts/pg-smoke.sh` 断言。

**代价**：迁移一个 + 一个后台任务；心跳间隔与租约时长要能配（`ROOSTBOT_RUN_LEASE_SECS`）。
**风险**：租约太短会误杀长回合（`code_exec` 上限 300s、审批等待上限 300s，
建议默认 ≥ 15 分钟，并让长任务显式续约）。

---

### #2 `feat(agent): 等待子代理不占进程——父 run 可 park 在子 run 终态上`

**问题**：`wait_agent` 在进程内 `await` 一个 `RunHub` 订阅；进程死掉，等待与子 run 一起消失
（ADR 0016 决策 7 自认"后台子回合没有可恢复语义"）。

**参考**：pi 的 `notify: { taskId, key }`——父任务 park 在 signal 上、子任务终态投递一个值，
"how a tool waits for a subagent without holding a process"（`packages/durable/README.md`，
Signals / Submissions 节）。

**方案**：把"等待"表达成可恢复状态——父 run 记录"我在等 `subagents` 里某几行的终态"，
`wait_agent` 先查一次，未终态就 park（释放执行槽、不占用进程），
子 run 收口时由收口点唤醒。**依赖 #1**（否则子 run 自己也可能永久 `running`）。

**代价**：中。要定义"父 run park"在引擎里的形态（现有 6 钩子够不够，还是需要第 7 个）。
**验收**：两个 worker 上跑，杀掉持有父 run 的进程，另一个 worker 能在子 run 收口后唤醒父 run。

---

### #3 `docs(adr): 回合账本的失败语义（intent / effect / outcome）`

**问题**：`run_command`、`code_exec`、桌面操作这些有外部副作用的一步，
现在没有"重启后我知道副作用做到哪了"的表达。pi 的做法是 effect sandwich
（`spec.md:2429`）：commit intent → 执行 → commit outcome。

**方案**：一个 ADR，只定语义不定实现——哪些工具有外部副作用、重启后各工具的
"重试安全 / 需轮询 handle / 必须记为中断"分别是哪一类。**这是 #1 的上游决策**。

**代价**：低（文档）。**为什么不合并进 #1**：分类是产品决策，不该埋在存储修复里。

---

### #4 `test(sandbox): provider conformance suite`

**问题**：四个 provider（`daytona.rs` 1956 / `docker.rs` 1311 / `desktop.rs` 811 /
`local.rs` 537）各写一遍 trait，语义已漂移；我们自己在 `docs/design/sandbox-providers.md:400-412`
记了 5 条取舍（`start`/`resume` 缺失、`preview` 501 不一致、`PATH` 特例、
路径映射 `Option`、进程重启丢等待器）。

**参考**：pi-env 的做法——同一套 conformance 跑所有宿主，并用**随机操作序列**
对比 `RemoteExecutionEnv` 与 `NodeExecutionEnv` 的结果（`packages/env/README.md`，Development 节）。

**方案**：一个测试模块，对每个 provider 跑同一组操作（create → exec → write → read →
list → stop → resume → exec 失败语义），断言**结果等价**；把 5 条漂移点变成断言或
显式 `#[ignore]` + 原因。**不动生产代码。**

**代价**：低（纯测试 + 可能需要 docker/daytona 的 CI 开关）。

---

### #5 `feat(sandbox): ssh / 自有机器 provider（基于帧协议）`

**问题**：ADR 0014 的 UX 目标是"一个用户 = 一台 computer"、"用户自带机器、always-on、ssh 自带机"，
但 docker/daytona 都答不了"用户自己的 GPU 机器"。另外 stdio MCP 在 `direct` 模式直接 409
（`roostbot-api/src/mcp_direct.rs:99-100`），因为控制面没有"能拨到的 stdio 进程"这个抽象。

**参考**：`packages/env/docs/protocol.md`（173 行帧协议：u32 len + type + id + json + bytes，
16 MiB 上限，按 id 取消且注册先于执行，ping 5s / 静默 30s 杀进程组，`hello.features` 前向兼容）；
`packages/env/daemon/` 是 **4455 行 Rust**——与我们是同一门语言。

**方案（分两阶段）**：
阶段一：把协议搬到 `roostbot-exec`/新 crate，实现 `ssh` provider 的
`exec_server` + 文件读写 + `listFiles`；`local` 退化为"同 daemon 的本机连接"。
阶段二：`openProcess` 等价物 → stdio MCP server 跑在远端并可被控制面寻址。

**为什么不直接 vendor pi-env**：它是 Node 客户端的对应实现，Rust 侧的协议实现要自己写；
而且我们的 `SandboxProvider` trait 与它的 `ExecutionEnv` 不同形。

**代价**：中高（多一个需版本管理的远端二进制、`features` 矩阵、Windows 路径语义）。
**止损**：如果 6 个月内没有"用户自带机器"的需求，不做阶段二；
阶段一如果只为了 stdio MCP，收益不足以单独支撑。

---

### #6 `chore(code-mode): 删除或接线 code-mode 骨架`（已删除，见 #75）

**问题**：一个 105 行的 code-mode 骨架 crate（已删除，见 #75），定义 `CodeRuntime` trait + 永远返回
`Unavailable` 的 `UnavailableRuntime`，**全仓无任何 crate 依赖**（只是 workspace 成员）；
真实现是 `crates/roostbot-tools/src/code_exec.rs` 2727 行，完全绕过这个 trait。

**方案（二选一，倾向 A；已按 A 完成，见 #75）**：
A. **删除** crate，在 `code_exec.rs` 顶部写一段注释说明"为什么没有 trait 抽象"
   （因为 Python-in-sandbox 的重心在 capabilities 与产物回传，不在运行时切换）。
B. 让 `code_exec` 实现 `CodeRuntime`，并让 `ScriptRequest.tools` 真正驱动
   `roostbot-mcp-overlay` 的 SDK 生成——即承认"运行时切换"是真实需求。

**为什么现在做**：一个声明了 trait 却无人调用的模块，会让下一个人误以为
"实现这个 trait 就能换运行时"。这比没有抽象更贵。

**代价**：低。

---

### #7 `feat(code_exec): 跨执行的脚本状态（store/load）与声明尺寸上限`

**问题**：`docs/contracts/ptc.md` §2 明确"非目标：持久 kernel / REPL 会话，状态靠文件"。
文件既是接口又不是接口：模型要自己记路径、清理、处理并发，还要绕过挂载可见性。

**参考**：pi 的 `store(key,value)` / `load(key)`（同步、JSON、三次执行之间唯一持久状态，
`packages/codemode/README.md`）；以及 `renderDeclarations` 的降级阶梯
（类型 → `// @min 1` tag → `unknown`，上限 16k 字符，`src/declarations.ts:10`）。

**方案**：
1. 约定 `.roostbot/runs/<run_id>/state.json`，在生成的 SDK 里暴露 `load(key)` / `store(key,v)`；
   仍然"每次一个新进程"，只是状态有约定的落点。
2. SDK 生成加尺寸上限与降级：工具过多时先丢约束 tag，再丢 description，最后截断工具集，
   并**明确报给模型"工具面被截断"**（而不是静默生成一个巨大的 prompt）。

**代价**：低中。**验收**：两个连续 `execute_code` 能通过 `store/load` 传值；
工具数 > N 时 system prompt 不超预算。

---

### #8 `feat(agent): 工具面变更写进历史 + 引擎级 prepareRequest 钩子`

**问题**：
（a）工具面每回合由 `conversation.rs` 装配，但历史里没有任何痕迹说明"这一轮有哪些工具"；
用户中途改允许工具、技能启用状态变化，模型看到的工具面变了，历史找不到原因，压缩后更难解释。
（b）模型请求的上下文由调用方预先备好，缺"最后一刻装载权威上下文"的引擎级保证。

**参考**：pi 的 `agent.state.tools` diff + "announces the change in a system message"
（`packages/agent/README.md:285-300`）；`prepareRequest`（`README.md:124-140`）。

**方案**：
1. `ModelRequest` 前算 `ToolSurface` 内容指纹；与上一轮不同 → 追加一条 system 类型 item
   记录"工具面变更 + 变更内容"。按 ADR 0008，**加 item 类型是兼容变更**。
2. 中间件从 6 个钩子加到 7 个（`prepare_request`），定义它与 `before_model` 的顺序；
   先只加钩子，不改现有装配。

**注意**：这会**增加** system prompt 的变动频率，与 `prefix_diag` 的缓存目标冲突。
必须同时把这条件为"已知的、有意的缓存失效点"记进 telemetry（可以复用 `FoldSeam` 的思路），
否则缓存命中率会无声下降。**这条是 issue 里最需要谨慎的**。

**代价**：低中。**验收**：改 bot 工具白名单 → 历史出现一条变更 item；
`prefix_diag` 能定位到这一次分叉。

---

### #9 `feat(skills): prompt templates + 动态工具面（T7b）`

**问题**：ADR 0017 第 8 条自认 `allowed_tools` "只存不消费"，动态工具加载属于 T7b；
另外我们完全没有"用户写一个 md 就得到一个带参数的 `/` 命令"。

**参考**：pi 的 `docs/prompt-templates.md`（一个 md = 一个 `/` 命令，frontmatter
`description`/`argument-hint`，正文 `${1:-default}` 占位）与 `docs/extensions.md`
的 "Dynamic Tool Loading" + `docs/skills.md` 的 `/skill:name` 强制加载。

**方案拆两个（可独立做）**：
1. **prompt templates**：`prompts` 表（复用 ADR 0017 的物化/所有权/manifest 机制）→
   物化到 `.agents/prompts/<name>.md` → 每回合把 name+description 注入系统提示 →
   `/name args` 展开成用户消息。**几乎全部基建已存在**。
2. **T7b 动态工具面**：读完 `SKILL.md` 后按 `allowed_tools` 扩 `ToolSurface`，
   并把这次扩张记成一条历史（依赖 #8 的机制）。

**代价**：1 低；2 中（需要工具面的运行时可变 + 与压缩/审批的交互）。

---

### #10 `feat(schema): MCP 与内置工具的参数校验 + 类型转换`

**问题**：schema 只用于"给模型看"，不用于校验。
（a）`ToolSpec::from_schema` 用 `schemars` 生成（`agent/src/tool.rs:25`），
校验用 serde（`tool.rs:410`），schema 里的 `minimum`/`pattern`/`oneOf` 不生效；
（b）无类型转换，模型给 `"30"` 就失败，且错误信息是 serde 的；
（c）MCP 工具**只检查"是不是对象"**（`api/mcp_presets.rs:984-989`），
必填缺失/类型错误要到远端 server 才报；
（d）全仓无 JSON Schema 校验库。

**参考**：pi-schema 的分层（`check` / `errors` / `validate` / `coerce` / `parse`，
JSON Pointer 错误，coerce 显式 opt-in），以及它 2222/2223 的官方用例成绩
（`packages/schema/README.md:3-12`）。

**方案（按 ROI 排序）**：
1. 引入 `jsonschema` crate（先过 `deny.toml`），**MCP 工具在本地按 `input_schema` 校验**；
   错误转成 `InvalidArgs` + JSON Pointer；
2. 内置工具：schema 校验 → 最小集类型转换 → serde 收窄；
3. 转换命中时记一条 "coerced" 计数（telemetry），先观察量再决定是否默认开启。

**代价**：多一个依赖 + 每调用一次校验开销。
**风险**：转换会掩盖模型错误 → 所以第 3 步（计数）不能省，且转换默认只对 MCP 开。

---

### #11 `refactor(mcp): 拆出 roostbot-mcp crate`

**问题**：MCP 逻辑在 `roostbot-api` 里 9358 行（`mcp_direct` 2398 / `mcp_presets` 1914 /
`routes/mcp` 1771 / …），与 ADR 0011"控制面不执行 agent 代码"冲突；无法被 worker 复用；
无法脱离 axum 单测。

**参考**：`packages/mcp` 的分层（client 844 / streamable-http 635 / stdio 186 /
oauth 530+234+215 / config 253），以及它"把协议版本兼容做成有名字的谓词"
（`isStatelessRevisionError`）的做法。

**方案**：新 crate `roostbot-mcp` = client + transports + oauth + config，无 axum 依赖；
`roostbot-api` 只留 routes 与 store 接线；`roostbot-mcp-overlay`（沙箱侧 SDK 生成）不动。
顺带把"传输（http/sse/stdio）"与"协议修订（有状态/无状态）"两个正交维度分开表达。

**代价**：中（一次大范围移动，CI 契约测试要跟着搬）。**不要**在这次重构里改行为。

---

### #12 `docs(model): provider 与 API 实现分离 + 能力位`

（这条改变的是**配置形状**，不是代码正确性，所以优先级低于 #1–#3，但高于它们之外的其它条目。）

pi 的分层是 `provider`（目录 + 鉴权 + 流行为）= 运行时单位，`API 实现`（wire 协议）可被多个
provider 共享（xAI/Groq/Cerebras/OpenRouter 共用 `openai-completions`，
`packages/ai/README.md:243-260`），模型分 `chat`/`image`/`classifier` 三类并带能力位
（`input` 含 image、`reasoning` 等）；`catalog/providers/` 下有 **43 个** provider 目录。

我们现在 `models.json` 里 `providers` 只有 `base_url` + `api_key_env`，等于把
"provider"和"wire 协议"合成一个东西；`ModelEntry` 也只有 `context_window` + `reasoning_efforts`
两个能力位（`docs/contracts/model-catalog.md` §2）。

**方案**：`models.json` v2 加 `api`（wire 协议名）与 `capabilities`（`image_in`、`tools`、
`json_mode`、`reasoning_budgets`）。**现在只接 1 个适配器（`crates/roostbot-providers/src/openai.rs`），
改 schema 的成本几乎为零；等接第 3 个再改就要数据迁移。**

**代价**：低（一条迁移 + 前端 selector 多两列）。
**明确不做**：把 43 个目录搬过来——规模的答案不是抄规模。

---

## 12. 明确不做

| pi 的做法 | 为什么不学 |
|---|---|
| Session 单 mutation line + 全量原子提交 | 我们没有 document 层；单线会把并发写串行化，正是它自己被逼出 group-commit 的原因（26.8 → 250 runs/s） |
| 每次外部效果前后各一个 commit | 我们一次工具调用不该落 12 个 commit；只在有副作用的工具上做 intent/outcome（#3） |
| Chord 跨进程对象运行时（7.1 万行） | 形态不匹配：我们是 HTTP + Postgres 多租户，不是"多进程里活着的对象 + 热重载" |
| coding-agent extensions（用户 TS 代码同进程加载） | 多租户下等于把平台交给用户；我们已有 fan-out 插件 + MCP + 技能三条路径 |
| `AgentMessage` / `convertToLlm` 两段式 | wire + `HistoryProjection` 已覆盖；再加一层类型只重复 |
| pi-tui 差分渲染 | 我们是 Web GUI；等价思路（只推变化）已有 `item_delta` + 按 id upsert（ADR 0008） |
| pi-telemetry 的 spans-first 契约 | 我们是 Prometheus 指标-first（`roostbot-telemetry` + `observability.md`）；只抄"指标里不放正文"的纪律 |
| 43 个 provider 目录 | 规模的答案不是抄规模；但配置形状要改（见 #12） |

## 13. 复现方式

本文件所有结论都可以按下述方式复核（只读，不构建）：

```bash
# pi 侧
cd /path/to/pi-mono
sed -n 1,20p packages/durable/README.md              # 提交先于展示
sed -n 2429,2450p packages/durable/docs/spec.md      # effect sandwich
sed -n 479,515p packages/durable/src/harness/scheduler.ts   # open() 恢复 + restarts
sed -n 1,60p packages/env/docs/protocol.md           # 帧协议
wc -l packages/env/daemon/src/*.rs                   # 4455 行 Rust 守护进程
sed -n 1,60p packages/chord/src/output.ts            # OutputBuffer / boundOutput
sed -n 285,320p packages/agent/README.md             # transcript 拥有 prompt + 工具 diff
sed -n 243,280p packages/ai/README.md                # provider vs API 实现
sed -n 1,20p packages/schema/README.md               # 无 eval + 2222/2223
sed -n 250,300p packages/codemode/README.md          # renderDeclarations
sed -n 32,60p packages/mcp/README.md                 # 协议版本矩阵 + PipeTransport

# roostbot 侧
grep -n "async fn begin_run" crates/roostbot-store/src/thread/pg.rs        # 271
grep -n "pub async fn finalize" crates/roostbot-db/src/repo/runs.rs        # 129
grep -rn "RunRepo::finalize" crates/                                      # 唯一调用点在 pg.rs:230
grep -n "locked_at < now()" crates/roostbot-db/src/repo/jobs.rs            # 已有的租约模式
grep -n "if !args.is_object" crates/roostbot-api/src/mcp_presets.rs        # MCP 只查对象
grep -n "pub struct ExecuteCode" crates/roostbot-tools/src/code_exec.rs    # 唯一入口（#75）
wc -l crates/roostbot-sandbox/src/*.rs                                     # 4615 行 / 4 个 provider
```

## 14. 一句话给评审

**这份文档的结论不是"pi 比我们好"。** 是：pi 把"进程会死"当成设计前提，
我们把它当成异常路径——而这个差异恰好落在我们**唯一一条无法自愈的链**（回合账本）上。
其余九项都是次要的；`#1` 是唯一一个"不做会在线上出事"的条目。

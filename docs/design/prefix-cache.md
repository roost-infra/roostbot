# 前缀缓存优化（目标：命中率 99%）

> DeepSeek 的前缀缓存是**服务端自动**的：请求的前缀（从第一个 token 起逐字节）与上一次相同
> 就命中，返回 `prompt_cache_hit_tokens`。所以"优化"= **让前缀尽量不变**。

## 99% 的含义

```
一个 20 步的回合：
  第 1 步   前缀 = [system][tools][user]         ← 冷
  第 2 步   前缀 = 上面 + [assistant, tool…]      ← 前 1 步全命中
  …
  命中率 ≈ (总输入 token − 第一次的 token) / 总输入 token
```

**只要头不动、消息只追加**，命中率天然接近 99%。掉到 60% 只有一个原因：
**某一步把前面已经发过的内容改了**（或工具表变了）。

## DSH 的做法（`dsh-agent-loop` 的 series 设计）

> It writes a full **header** for the first request, a **changed envelope** (config or tools —
> the prompt is not part of the header), an explicit **message-series start**, a request after a
> surface replacement or image-offload decision, and **resume**; unchanged steps, retries, and
> ordinary later turns in the same series **inherit the latest header**.

拆开看就三条：

1. **head（config/tools）只在变化时重写**，并显式标记"新 series 开始"；
2. **普通步骤、重试、同一 series 的后续回合都复用旧 header**；
3. **prompt 变化走"追加"**（in-history append），而不是重写头部。

## 我们现在的状态

| 机制 | 我们 | 评价 |
|---|---|---|
| 工具表按名字排序 | ✅ `ToolSurface::capture` 排序 | 顺序稳定 |
| 无 system prompt 抖动 | ✅ `request.system` 恒为 `None`；技能清单作为**一条消息**追加 | 稳定 |
| 消息只追加 | ✅ 回合内 `ctx.messages` 只 push | 稳定 |
| 技能清单不含时间戳 | ✅ T7a 明确要求 | 稳定 |
| 每步工具表快照 | ✅ `ToolRegistry::surface()` 缓存 + 代际号校验（注册/注销才失效） | 回合内工具集不变时零成本；并发改动不会把旧表写回缓存 |
| **`run_command` 依赖沙箱"活着"** | ⚠️ 回合开始按 `turn_exec` 可用性决定注册 | 沙箱状态翻转 → 跨回合工具表变化 |
| **工作区级工具面裁剪 / `compact`** | ✅ 回合装配时读一次配置（`tool_surface::apply`，ADR 0032） | 改配置 = 下一回合起新 prefix；回合内不变 |
| **压缩每步都可能跑** | ⚠️ engine 每步 `compression.compress()` | 回合中途压缩 = 头被改写，后续步骤全冷 |
| 命中率观测 | ✅ 每次调用一条 `model step` 日志 + `model_prefix_cache_hit_ratio{model}` 指标 | 能定位"哪一步掉的"，也能进 Grafana 告警 |
| **没有 series 概念** | ❌ | 无法解释"为什么这回合掉到 40%" |

## provider 侧：缓存到底怎么开

前缀稳定性只是**前提**，provider 那边还得有缓存可用。两条路径的机制不同：

| provider | 机制 | 我们的动作 | 开关 |
|---|---|---|---|
| OpenAI 兼容（含 DeepSeek） | 服务端**自动**按前缀命中 | 额外带 `prompt_cache_key`（改善**路由亲和**：同前缀 → 同机器） | `ROOSTBOT_OPENAI_PROMPT_CACHE_KEY`（默认开） |
| Anthropic | **必须显式** `cache_control` 断点，不打点永不命中 | 打 3 个断点：system（块数组）/ 最后一个工具 / 消息尾；合并 `extra` 后裁到 ≤4 | `ROOSTBOT_ANTHROPIC_PROMPT_CACHE`（默认开） |

`prompt_cache_key` 的值是**前缀指纹**而不是会话 id：

```
sha256(model \0 system \0 tools)[..8]   // 16 个 hex
```

理由：缓存命中的是同一段前缀。用 thread_id 会把"同 system+tools 的不同线程"打散到
不同机器上，反而降低命中率；把消息历史算进去则每回合换键，亲和直接失效。

**严格网关兼容**：个别网关拒绝未知字段（400）。适配器在**首次被拒**时去掉该字段重试
一次并永久降级（本进程不再发），日志里会有一条 WARN——不需要人工介入，代价只是那一
次的路由亲和。

## 实测基线（2026-12-06，DeepSeek `deepseek-chat`）

system + 工具表约 18k token：

| 回合 | input | cache_read | 命中率 |
|---|---|---|---|
| 1（新前缀） | 18,099 | 896 | 4.95% |
| 2 | 18,099 | 17,920 | **99.01%** |
| 3 | 18,099 | 17,920 | **99.01%** |

新前缀第一回合就有零星命中：DeepSeek 的缓存是**内容寻址、跨线程**的。

## 要做的五件事（T8）

### A. 每步缓存指标（先做，否则没法验证）

- `ModelRequest`/`Usage` 已带 `cache_read_tokens`；在**每次模型调用**后记一条：
  `tracing::info!(step, input_tokens, cache_read_tokens, hit_ratio, tools_len, messages_len, "model step")`；
- 回合结束汇总：`cache_read / input`，进 SSE `turn_completed` 与 `GET /v1/runs/{id}`；
- 目标阈值：**普通回合 ≥ 0.9，长回合（>5 步）≥ 0.95**，低于则在回合日志 WARN。

### B. series 语义

- 引擎维护 `series_id: u64` + `series_reason`；
- 触发**新 series** 的情况：工具表变化、系统消息（技能清单）变化、压缩发生、`system` 变化；
- 每次开新 series 发一条 `AgentEvent::RequestSeriesStarted { reason, step }` → 落 `ItemKind::SeriesMarker`（或只进日志）；
- 这样"命中率低"能归因到具体原因，而不是猜。

### C. 压缩只在**回合边界**做

- 默认 `mid_turn = false`：回合开始时判断一次（历史 > 预算就压），回合内不再压；
- 例外：某一步的估算**真的会超窗**（>95%），才允许中途压，并显式开新 series + WARN；
- 理由：中途压缩把已发过的前缀全改掉，**本回合后续每一步都按全价重算**，
  比"压完这一轮多花一次"贵得多。

### D. 工具表跨回合稳定

- `run_command` 的注册条件从"沙箱此刻可用"改为"**该部署配置了执行面**"；
  沙箱没起来时工具返回 `503 sandbox_not_ready`，而**不是从工具表里消失**；
- 同理 `execute_code`、direct MCP 工具：注册按**配置/绑定**决定，不按运行时可用性；
- 收益：一次沙箱抖动不再导致整段前缀失效。

### E. 前缀不变量测试（回归防线）

- 用 `ReplayModel`/假模型捕获 `ModelRequest` 序列；
- 断言 1：同一回合内，第 N 步的 `messages` 前 `len(N-1)` 条与第 N-1 步**逐字节相同**（只追加）；
- 断言 2：跨回合，第 2 回合前 `len(第1回合消息)` 条与第 1 回合逐字节相同；
- 断言 3：`tools` 序列跨步骤/跨回合完全相等（除非显式声明变化）；
- 断言 4：技能清单渲染是纯函数（同输入同字节）；
- 反例测试：故意在回合中途注册一个工具 → 断言 engine **推迟**到下一步生效并且发出 `SeriesStarted`。

## 验收

1. 10 步回合的假模型：`cache_read / input ≥ 0.95`（假模型按"前缀相同则记为命中"模拟）；
2. 两轮对话：第二轮第一请求的前缀 100% 命中第一轮末尾；
3. 回合中途装一个新技能（会改清单）→ 只有那一步开新 series，之前的部分仍按旧前缀；
4. 沙箱从"可用"变"不可用"：工具表不变（`run_command` 仍在），调用返回 503；
5. 日志里能按 step 看到 hit_ratio。

## 不做

- 客户端侧缓存/KV 复用（DeepSeek 服务端自动）；
- 自建 tokenizer 精确计数（用 `estimate`，只用于触发线，不用于计费）。

---

# 第二轮（T8b）：头部不变量 —— 按 DSH 的实际实现修正

> 上一版的这一节是**推测**，作废。下面是读 DSH 源码后的结论，逐条给引用。

## DSH 的实际模型（三条，全部有出处）

**① 会话前缀 = `system/message`（surface node 0）+ tools，且从不被压缩**

> An envelope that alone approaches the window is not surface-compaction work — compaction
> **shrinks derived history, never the system prompt, tools, or session prefix**.
> —— `dsh-compaction/README.md:162`

**② system 消息是**会话级事件**（写在 node 0），不是每回合重新注入**

压缩的回放里会提到 "the derived `system/message` at surface node 0"，以及
"a shadowed in-history `system/message` in its surface position"（`dsh-compaction-basic/README.md:120`）——
说明 system 是 surface 上的一条普通事件，**新增提示是"在历史中追加一条 system/message"**，不是改写开头。

**③ 压缩替换的是历史中的一段，头部前缀保持可复用**

> **Replacing rather than append-only.** Each checkpoint **invalidates reuse from the first replaced
> history token**; the unchanged request prefix before that range **remains reusable**.
> —— `dsh-compaction-basic/README.md:181`

**④ 压缩调用本身复用热前缀**

> The replayed system prompt, tools, and shadowed-region messages match the conversation's last
> routed request **byte-for-byte**, so the provider's **warm prefix cache is reused** up to the
> trailing instruction; only that instruction, and the summary output, is uncached.
> —— `dsh-compaction-basic/README.md:234`（另见 `:109`、`:120`）

## 我们的三处偏差

| 偏差 | 现状 | 后果 |
|---|---|---|
| **system 每回合插在头部** | `skills_prompt.rs:131` `ctx.messages.insert(0, …)` | 每次技能清单变化 → 整段历史位移 → 全冷 |
| **压缩调用用的是另一套头** | `model_compactor.rs:96-101`：`system = "你是一个上下文压缩器…"`、`tools = []` | 摘要调用**完全冷启动**（DSH 是热前缀，只付指令+输出） |
| **窗口裁剪每回合移动头部** | `trim_to_window` 锚定末尾（`thread/mod.rs:363-388`），默认 200 回合/400 条 | 超过上限后**每回合从第一个 token 冷** |

## T8b 要做的三件事

1. **回合头部不变量**
   - 系统提示成为**会话级**内容（线程创建时写一次，`ItemKind::SystemMessage` 或线程设置），投影时置于最前；
   - 技能清单**变化时追加**一条 in-history system 消息（内容 = 纯函数渲染，变化才追加）；
   - 断言：同一线程后续回合的 `[system][tools][messages…]` 前缀逐字节不变。
   - **追加而不是改写**也适用于"每回合都会变的事实"：当前时间戳不进头部（写进去
     hash 每回合都变，等于每回合把整条 system 重追加一遍），而是单独追加一条以
     `[System context update]` 开头的 system（issue #188、ADR 0030）。该标记在
     `roostbot_agent::prefix_diag::EPHEMERAL_MARKERS` 里，前缀诊断不会把它算成
     稳定前缀。

2. **压缩复用热前缀**
   - `CompactionRequest` 携带"当前会话的 system 与 tools"；
   - `ModelCompactor` 用**它们**构造请求：`system` 原样、`tools` 原样、`messages` = 被压缩的那段原文，
     最后追加指令消息；
   - 断言：摘要请求的前 N 条与被压缩的对话请求**逐字节一致**。

3. **裁剪改为粘性（最后保险）**
   - 超过上限时不是"恰好保留最近 N 条"，而是**按块量化起点**（例如 25 个 turn 一块），
     头每 25 回合才动一次；
   - 同时把默认上限抬高（200 → 1000 回合），因为**长历史应当由压缩处理，而不是每回合裁剪**。

## 验收

1. 300 回合模拟：头变动次数 ≤ 回合数 / 25（改动前是每回合都变）；
2. 技能清单变化 → 只有一条新 system 追加，前缀不变；
3. 摘要请求的 `system` 与 `tools` 与主对话请求**完全相同**（逐字节）；
4. 现有 7 条前缀不变量测试保持绿。

## 仍属于固有成本（不修）

- **换模型**：缓存按模型/部署隔离；
- **压缩本身**：替换点之后的历史失效——这是压缩的代价，不是 bug，但要能用 `SeriesMarker` 归因。

## T8b 实现落点（本轮）

三件事都落在"事实在 items 里、投影是纯函数"这条既有主线上：

1. **会话级 system** —— 新 item 变体 `ItemKind::SystemMessage { text }`。线程里
   **第一条**是会话级头部：`HistoryProjection::project` 把它置顶，且窗口裁剪 /
   `Summary` 压缩都不碰它；之后追加的 `SystemMessage` 留在历史原位（in-history
   append）。技能清单的**写点**在 `load_history` 之前、本轮 user item 之前
   （`sync_session_system`）——item 顺序就是历史顺序，放后面会让下一轮投影把
   更新挪到 user 之后，前缀立刻断掉。没写进 `POST /threads` 的理由：创建端点没有
   本轮身份（bot）与技能物化结果，写在那里只能冻结一份不完整/空的头；首回合是
   信息齐全的最早时点，而且仍在任何 user item 之前。"写一次"由线程设置里的
   `skills_hash` 保证：hash 没变就不追加。
2. **摘要复用热前缀** —— `CompactionRequest` 携带 `system` / `system_messages` /
   `tools`，`CompressionHook` 从**本步最终请求**原样拷贝；`ModelCompactor` 按
   `[会话 system 消息][会话 tools][被压缩段原文…][压缩指令]` 构造请求，不再自造
   system、不再把历史揉成一段转录。只有最后一条指令是冷 token。
3. **粘性裁剪** —— `ProjectionPolicy { sticky, sticky_block_turns }`：起点按
   25 turn 一块向下贴齐，头每块才动一次；默认上限抬到 1000 turn / 2000 条。
   `sticky = false` 保留旧的精确行为用于回退与对拍。

与 DSH 仍有的差异（诚实记录）：

- DSH 有"新 series 时把 prompt 合并到 head"的规则（incapable route 或新 series
  会把 head 重写/清空）。我们只实现"head 写一次、后续追加"：会话级头部**永不**
  改写，因此没有 prompt 合并/清空 head 的路径。
- 因此，如果技能清单被**全部移除**，我们追加一条"当前没有可用技能"的
  `system_message`（等价于清空提示，但不是改写 head）；被压缩 shadow 掉的历史
  提示不会再回来——模型看到的是会话级头部那份旧清单，直到下一次压缩。
- DSH 的压缩替换点是 surface 事件区间；我们的替换仍是 `Summary` item + 投影
  边界，但摘要请求的**字节前缀**与主请求一致这一条相同。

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
| **每步重新抓工具表** | ⚠️ engine 每步 `self.tools.surface()` | 回合内若注册表变动 → 该步起全部失效 |
| **`run_command` 依赖沙箱"活着"** | ⚠️ 回合开始按 `turn_exec` 可用性决定注册 | 沙箱状态翻转 → 跨回合工具表变化 |
| **压缩每步都可能跑** | ⚠️ engine 每步 `compression.compress()` | 回合中途压缩 = 头被改写，后续步骤全冷 |
| **命中率只有回合级汇总** | ⚠️ 只有 `Usage.cache_read_tokens` 的总和 | 无法定位"哪一步掉了" |
| **没有 series 概念** | ❌ | 无法解释"为什么这回合掉到 40%" |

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

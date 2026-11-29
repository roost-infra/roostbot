# ADR 0030：工具卫生（重复调用守卫 / 大结果逐出 / ask_user）

- 状态：**接受（Accepted，已实施）**
- 日期：2026-11-29
- 关联：issue #189；ADR 0002（自研 loop）、ADR 0010（只有一个 harness）；
  `docs/contracts/harness.md`、`docs/contracts/approvals.md`
- 代码：`crates/roostbot-agent`（`hygiene`、`middleware::Flow`、`engine`）、
  `crates/roostbot-tools/src/ask_user.rs`、`crates/roostbot-api`
  （`tool_results`、`hitl`、`routes::{approvals,threads}`、`conversation`）

## 结论先行

三件事都挂在**已有**接缝上，不新增钩子、不新增 HTTP 路由、不改 wire 契约：

| 能力 | 落点 | 一句话 |
|---|---|---|
| 重复调用守卫 | 中间件 `RepeatCallGuard`（`before_tool`）+ 新 `Flow::Refuse` | 同一（工具，参数）连续第 3 次起拒绝这一次调用，回合继续 |
| 大结果逐出 | 引擎**唯一**工具出口 `execute_tool` + 注入的 `LargeResultEvictor` | > 32 KiB 落 `<ws>/.roostbot/tool-results/`，上下文只留预览 + 路径 + 行数 |
| `ask_user` | 工具（只广告签名）+ 中间件 `AskUserGate` + 既有审批 interrupt/resume | 问题卡复用 `approval_request` item；回答走 `hitl_response` 续跑 |

## 为什么 `Flow` 要加一个变体

`Flow` 原来只有 Continue / Stop / Interrupt / Park，四个都是**回合级**的：
任何一个都会让回合就此结束、等外部把回合重新拉起来。重复调用守卫要的语义是

> 这一次调用不跑，把"为什么拒"当成它的失败结果回给模型，**本步其余调用照常执行**。

没有这个变体时只有两条歪路：`Stop`（把整个回合杀掉，用户看到莫名其妙的中断）、
或让引擎内部藏一个"跳过表"（守卫与引擎隐式耦合，第三方中间件无法复用）。

`Refuse { reason }` 的语义边界写在枚举上：只在 `before_tool` 有意义；
引擎为它发**成对**的 `ToolCallStarted` + `ToolCallFinished(ok=false)`
（所以历史里不会出现没有结果的 `tool_call`），然后继续派发本步剩下的调用。
工具层拿到的失败形状是 `ToolError::Coded{ code: "repeat_call_refused" }`——
稳定 code 让前端与指标能分支，不用去解析中文文案。

代价：`Flow` 的所有穷尽匹配多一个分支。实际只有 5 处（引擎的 5 个钩子调用点），
且 4 处是"按 Continue 处理"的一行；外部 crate 只有 `matches!` 用法。

**判据（阈值）**：同一（工具名，参数规范化 JSON）**连续**出现到第 3 次起拒绝。
"连续"是关键：中间夹了任何别的调用就重新计数，所以
"读文件 → 改文件 → 再读同一个文件"不会被误伤。前 2 次照常执行，因为
"重试一次"是正常行为（抖动、临时失败）；第 3 次原样重呼基本只会拿到同样的结果。

## 为什么逐出在引擎出口，不在 `after_tool`

`after_tool(ctx, call_id, &ToolOutput)` 拿到的是**不可变**输出，而且
`ToolCallFinished` 与 `Message::tool_result` 在调它**之前**就已经进了历史。
想改模型看到的内容，只能在工具出口改。

出口只有一个（`engine::execute_tool`），主循环与续跑两条路径都经过它，
所以口径天然一致。落盘需要**工作区宿主根目录**，只有装配方（`roostbot-api`）知道，
因此以 trait（`LargeResultEvictor`）注入：`roostbot-agent` 依旧不碰文件系统。

落盘形状与 `.roostbot/mcp-results`（既有 256 KiB 那道线）保持一致：
目录 `0700`、文件 `0600`、`create_new`、相对路径、**写失败不失败工具调用**
（`None` = 不逐出，原样留在上下文）。两道线不互相替代：MCP 那道是"别把 SSE
单帧撑爆"，这道是"别把上下文预算烧在一个工具结果上"。

## 为什么 `ask_user` 走审批通道，不新造协议

`ask_user` 需要的语义与审批**逐字相同**：回合停在"等人"，人答完续跑，
答案以 `ResumeCall::completed` 落进历史。差别只在卡片长什么样、答案去哪读。
所以：

1. `AskUserGate` 在 `before_tool` 里落一条 **pending 审批行**
   （`tool = "ask_user"`，`arguments` = 问题信封），发 `ApprovalRequested`，
   返回 `Flow::Interrupt`——CAS、过期、跨实例可见、历史 item 同步全部复用；
2. 卡片由 `payload.type = "ask_user_question"` 决定：
   `apps/web/src/lib/roostbot/events.ts` 先看这个字段是否在前端
   `QUESTION_TYPES` 里，命中就把 payload 原样当 action request（`question` /
   `options` / `allow_multiple` 都在顶层）。**因此不需要新的 `ActionKind`**：
   `kind` 仍是封闭集合里的 `tool_approval`，问题卡靠 `type` 分支。
3. 答案正文进历史是 `User answered: …` / `User skipped`，**这是前端契约**
   （`session/history/resumeSettlement.ts` 只认这两个前缀），
   所以跳过也用 `ok = true`：`ok=false` 会让回放补 `ERROR: ` 前缀，卡片就永远停在待答。

### 作答通道选型：`hitl_response`，不是 `/approvals/{id}/answer`

前端的**问题卡**不走向审批作答接口：`handleAnswerQuestion` → `answerBoard`
→ `sendHitlResponse` → `POST /api/v1/threads/{id}/messages`，body 里带
`hitl_response`（形状 = `apps/web/src/types/api.ts` 的 `HitlResponseBody`）。
这个字段在本次改动之前**被后端静默忽略**（`SendBody` 没有它），
所以问题卡即使能画出来也答不了。

按 AGENTS.md §1（前端是契约）选择适配后端：`SendBody.hitl_response` 可选，
给出时这条请求**不是**一次用户发言——结算每个中断的审批行，再把它们合成
**一个**续跑回合（`prompt = None`，不伪造用户消息）。结算逻辑与
`/approvals/{id}/answer` 共用同一份实现（`decide_and_settle`），
两条通道的 409 语序、CAS、item 同步因此不会漂移。

## 代价与何时重估

- **`Flow` 多一个变体**：将来若出现第二种"调用级、不结束回合"的判定，
  应该抽象成"调用级 Flow"的分类，而不是再加变体。
- **逐出阈值固定 32 KiB**：现在没有按模型上下文窗口缩放。等上下文预算
  真正分级（不同模型不同窗口）时，阈值应该从预算推导，而不是常量。
- **作答已落库、续跑没起来 = 这一批答案丢了**：`hitl_response` 先结算审批
  （CAS 进终态）再起续跑回合，起跑失败（模型不可用 / 线程被别的回合占着）时
  已结算的行不回滚，也不会产生 `ToolResult`。这与既有
  `POST /approvals/{id}/answer` 的语义**完全一致**（同一个「先结算、后起跑」
  顺序，见 `routes/approvals.rs` 中那段注释），不是本 ADR 引入的新问题。
  真要修需要 DB 级"批次续跑"记录（迁移 + worker 重试），属独立改造。
- **`hitl_response` 只实现了问题卡需要的子集**：`decisions` 按位取第一个，
  `order_decisions`（订单 attempt）只做宽容解析、不消费。等订单/建工作区
  这类卡片也迁到 roostbot 时再补。
- **`ask_user` 的 `allow_multiple` 是单选之外的增量语义**：前端卡片支持多选，
  但我们没有把"多选答案"结构化（拼成一句话回给模型）。等出现真实多选用例再定形状。

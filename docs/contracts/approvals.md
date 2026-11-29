# 审批（approvals）：形状、终态中断、续跑与幂等

> 审批是"agent 想动手，人先点头"的那一步。
> 相关但不重复：`harness.md`（`before_tool` 钩子）、`loop-machinery.md` §6（denial→审批）。

---

## 1. 生命周期（终态中断 + 续跑）

```text
agent 调 write_file / run_command …
        │
        ▼ before_tool 命中拦截规则（先查 approval_rules，命中直接放行）
   create_pending + emit approval_request item（SSE 立刻可见）
        │
        ▼ 立刻返回 Flow::Interrupt { reason: "tool_approval", … }
   回合以 Interrupted **终态**结束（不占 run 槽 / 准入 / SSE 订阅）
        │
        ├─ 人答：POST /v1/approvals/{id}/answer（approve / approve_always / deny）
        │        → 结算审批行 → **续跑**：引擎在模型循环前执行/拒绝这次调用，
        │          落 tool_call + tool_result 成对 item，再让模型接着往下说
        │        → 202 + Content-Location: /v1/runs/{run_id}
        │
        └─ 没人答：worker 的 `approval_timeout_sweep` 把行标成 expired/timeout
                  （**不再有"等待超时"的引擎路径**：回合早就结束了）
```

**关键决定 1：审批是 item，不是并行通道。** 前端渲染与历史回放都靠 items。

**关键决定 2：审批不再阻塞回合。** 旧实现是 `before_tool` 里轮询数据库等 300 秒：
回合挂住、占着 run 槽与准入；用户点停止要等满超时才生效（实测 301.6s）；
前端不接作答时工具永远不执行。现在改成"终态中断"：回合**立刻**结束，
作答接口负责把人叫回来（新回合，不伪造用户消息）。

**关键决定 3：超时 = 拒绝，但语义要能被区分**（`decision: "timeout"`，不是 `"deny"`）。
过期由 worker 落库，是数据库事实；引擎不参与。

---

## 2. 数据模型

```sql
create table approvals (
    id          uuid primary key,
    thread_id   uuid not null references threads (id) on delete cascade,
    run_id      uuid not null,              -- 被中断的那个 run
    turn_id     uuid not null,              -- 被中断的那个 turn
    item_id     uuid not null,              -- 对应的 approval_request item（= approval id）
    tool        text not null,
    arguments   jsonb not null,             -- 工具参数（UI 渲染 + 续跑执行都用它）
    risk        text,                       -- 可选：策略层给的风险标签
    status      text not null default 'pending'
                check (status in ('pending','approved','denied','expired')),
    decision    text check (decision in ('approve','deny','approve_always','timeout')),
    decided_by  text,
    decided_at  timestamptz,
    expires_at  timestamptz not null,
    created_at  timestamptz not null default now()
);
-- 一个 item 只能有一条待决审批：重复请求由数据库拒绝，不靠应用层去重。
create unique index approvals_one_pending_per_item on approvals (item_id) where status = 'pending';
create index approvals_pending_by_thread on approvals (thread_id, created_at) where status = 'pending';

-- 线程级"永久放行"规则（approve_always 的落点）
create table approval_rules (
    thread_id   uuid not null references threads (id) on delete cascade,
    tool        text not null,
    created_by  text not null,
    created_at  timestamptz not null default now(),
    primary key (thread_id, tool)
);
```

---

## 3. 端点

```
GET  /v1/threads/{thread_id}/approvals?status=pending   列表（默认只返回 pending）
GET  /v1/approvals/{approval_id}                        单个
POST /v1/approvals/{approval_id}/answer                 作答（= 结算 + 续跑）
```

`POST .../answer` 请求体：

```jsonc
{
  "decision": "approve" | "deny" | "approve_always",
  "reason": "这是我自己要他改的文件"      // 可选；deny 时进工具结果
}
```

响应 **202**（与发消息一致）：

```jsonc
{
  "id": "018f…",
  "status": "approved",                 // approved | denied
  "decision": "approve",
  "decided_by": "user-123",
  "decided_at": "2026-11-26T23:30:00.000+08:00",
  "tool": "write_file",
  "run_id": "018f…",                    // 续跑回合的 run
  "turn_id": "018f…"
}
```

+ `Content-Location: /v1/runs/{run_id}`。前端随后订阅
`GET /v1/threads/{id}/events?run_id=` 继续看（与发消息完全相同的方式）。

**`approve_always` 的语义**：写入 `approval_rules(thread_id, tool)`，
**本线程内该工具之后不再询问**。作用域是线程而不是全局。

---

## 4. 错误（全部用对象 detail）

| 情况 | 码 | 体 |
|---|---|---|
| 审批不存在（含线程已删、级联清掉） | 404 | `{"detail":{"code":"approval_not_found"}}` |
| 不是线程所有者 | 403 | `{"detail":{"code":"approval_forbidden"}}` |
| 已作答过 | 409 | `{"detail":{"code":"approval_already_decided","decision":"approve","decided_at":"…"}}` |
| 已超时（清扫后） | 409 | `{"detail":{"code":"approval_expired","expired_at":"…"}}` |
| `decision` 非法 | 400 | `{"detail":{"code":"invalid_decision"}}` |

**幂等性**：重复作答不报 500，而是 409 + 上一次的结论。前端的第二个请求
不会再起回合（它拿不到 202）。

---

## 5. 续跑：怎么做到"不伪造用户消息"

被中断的那次模型响应里，`assistant.tool_calls` **没有**进 items（中断发生在
任何 `ToolCallStarted` 之前）——不补的话模型永远不知道它发起过这次调用。
续跑回合负责把它物化：

1. `POST /answer` 结算审批行（CAS），`approve_always` 额外写规则；
2. 起一个 **`prompt = None`** 的回合（`StartTurn::resume`）：不写 user item、
   不给模型追加 user 消息；
3. 引擎在**模型循环之前**（`Engine::with_resume_calls`）执行/拒绝这次调用：
   - approve：按本回合工具面执行，落 `ToolCall` + `ToolResult` 成对；
   - deny：**不执行**，`ToolResult.preview = "用户拒绝执行 write_file：<原因>"`；
   - 工具已不在当前工具面（deny 规则 / 装配失败）：落失败结果（不是 500）；
4. 然后照常进模型循环——历史里现在有 `assistant(tool_calls)` + `tool` 成对，
   模型接着往下说。

`call_id` 用**审批 id**：模型原来那个 `call_id` 从未进过 items（终止于中断
payload），所以物化的这一对只要自洽即可；用审批 id 还让前端能把卡片、
`tool_call` 与作答接口对齐。

**硬性不变量**：任何时刻 `HistoryProjection::project()` 出的消息序列里，
每个 `assistant.tool_calls[*].id` 都必须有对应的 `role=tool` 消息。
校验见 `crates/roostbot-agent/tests/approval_resume.rs` 与
`apps/server/tests/approval_resume.rs`。

---

## 6. 批量：一次响应多个需审批的调用

**选择：一个中断带全部 `action_requests`，作答逐个推进。**

- `ApprovalGate` 在**第一个**命中处扫描本步的全部工具调用（`TurnCtx::step_tool_calls`），
  把所有需要审批的调用一起落成 pending、一起发 `approval_request` item，放进
  同一个中断 payload 的 `action_requests` 列表；
- 每个 `/answer` 只结算**那一条**并各自续跑一次（其余仍是 pending）；
- 所以不会出现"批准了第一个、第二个还挂在半空"——等待中的那条一直有行、有卡片、
  可以作答。

代价：一次响应会开 N 个续跑回合（不是 1 个）。收益：不需要"等全部答完"的批处理
状态机（那需要一个 batch 表，且任何一条不答就把线程卡住）。

中断 payload 形状（`AgentEvent::Interrupted.payload`，也进日志与测试）：

```jsonc
{
  "kind": "tool_approval",
  "approval_id": "018f…",             // 第一条（旧前端只读第一条）
  "action": "write_file",
  "payload": { "path": "a.txt" },     // 第一条的参数（兼容旧字段）
  "call_id": "call_abc",              // 模型那次 tool_call 的 id（诊断用）
  "action_requests": [
    { "approval_id": "018f…", "call_id": "call_abc",
      "action": "write_file", "args": { "path": "a.txt" },
      "description": "工具 write_file 需要确认" }
  ]
}
```

---

## 7. 与前端/协议的接法

| 位置 | 行为 |
|---|---|
| `ItemKind::ApprovalRequest { reason, action, payload, decision }` | 一条审批一张卡片；item id **就是**审批 id（`interrupt_id`），`decision` 待决时为 `null` |
| `ApprovalGate` | `before_tool` 落 pending → `ApprovalRequested` → `Flow::Interrupt`（**不再** `broker.request().await`） |
| `roostbot-wire` | `tool_approval` 中断**不再**额外落一条重复的 `approval_request` item（卡片已经在前面的 `ApprovalRequested` 上） |
| 回合终态 | `TurnCompleted{status:"interrupted"}`；`/cancel` 对它回 200 `no_active_run` |
| 续跑 | `POST /answer` → 新 run；`RunSource::Approval`（`runs_started_total{source="approval"}`） |

**不做**（v1）：审批的"一键全批"、"审批委托给其他人"、"审批转聊天消息"。

### 7.1 提问（`ask_user`，issue #189）

`ask_user` **复用**这条通道，不另立协议（ADR 0030）：

| 位置 | 行为 |
|---|---|
| `AskUserGate`（`before_tool`） | 落一条 pending 审批行（`tool = "ask_user"`，`arguments` = 问题信封 `{type, question, options, allow_multiple}`）→ `ApprovalRequested` → `Flow::Interrupt` |
| 卡片 | item 的 `payload.type = "ask_user_question"` 决定前端画**问题卡**（`apps/web/src/lib/roostbot/events.ts` 的 `QUESTION_TYPES` 优先于 `isToolApprovalInterrupt`）；`kind` 仍是 `tool_approval`，**没有**新的 `ActionKind` |
| 作答 | `POST /api/v1/threads/{id}/messages` 带 `hitl_response`（前端问题卡的通道，形状 = `HitlResponseBody`）；也兼容 `POST /approvals/{id}/answer`（`message` 就是答案） |
| 结算 | 与审批同一份实现（CAS / 409 语序 / item 同步）；`approve_always` 对提问不写规则（"以后都别问"没有意义） |
| 续跑 | `ResumeCall::completed`：`User answered: <答案>` 或 `User skipped`。**这两个字面量是前端契约**（`resumeSettlement.ts`），所以跳过也用 `ok = true`——`ok = false` 会让回放补 `ERROR: ` 前缀，卡片永远停在待答 |

不回答会被 60/300 秒的超时（`expires_at`）作废，与其他审批一致；作废后作答回 409 `approval_expired`。

---

## 8. 跨实例

引擎**不再阻塞等审批**，所以"答案 POST 到 B 实例、回合挂在 A 实例"这个
限制自然消失：中断后的回合是数据库里的终态，作答与续跑在同一个请求里完成
（`open` 落行、`/answer` 结算 + 起跑）。多副本时两个实例看到的是同一份
approvals / items。

`DbApprovalBroker::request`（落行 + 短轮询）仍然保留给"同步问一句"的宿主
（命令行 / 脚本 / 测试），产品路径不再调用它。

---

## 9. 待定

1. `approve_always` 要不要给"撤销规则"的端点？（倾向：加 `DELETE /v1/threads/{id}/approval-rules/{tool}`）
2. 高风险工具（下单）是否需要**二次确认**（不同的 decision 值）？
3. 批量作答要不要"一次答完整个 `action_requests`"（当前是逐个）？

# 审批（approvals）：形状、超时、幂等与跨实例限制

> 适用批次 3。审批是"agent 想动手，人先点头"的那一步。
> 相关但不重复：`harness.md`（`before_tool` 钩子）、`loop-machinery.md` §6（denial→审批）。

---

## 1. 生命周期

```text
agent 调 read_file/write_file/run_command …
        │
        ▼ before_tool 命中拦截规则
   emit approval_request item（SSE 立刻可见）
        │
        ├─ 人答：POST /v1/approvals/{id}/answer
        │        → 放行 / 拒绝 / 本线程永久放行
        │
        └─ 超时（默认 300s）→ 视为拒绝，reason = "timeout"
        │
        ▼
   item_updated（同一 item 带 decision）→ 工具执行或返回拒绝结果
```

**关键决定 1：审批是 item，不是并行通道。** 前端渲染与历史回放都靠 items，不需要再学一套事件。

**关键决定 2：超时 = 拒绝，但语义要能被区分**（`decision: "timeout"`，不是 `"deny"`）。
否则复盘时分不清"用户拒绝了"和"用户没在看"。

---

## 2. 数据模型

```sql
create table approvals (
    id          uuid primary key,
    thread_id   uuid not null references threads (id) on delete cascade,
    run_id      uuid not null,
    turn_id     uuid not null,
    item_id     uuid not null,              -- 对应的 approval_request item
    tool        text not null,
    arguments   jsonb not null,
    risk        text,                       -- 可选：策略层给的风险标签
    status      text not null default 'pending'
                check (status in ('pending','approved','denied','expired')),
    decided_by  text,
    decided_at  timestamptz,
    expires_at  timestamptz not null,
    created_at  timestamptz not null default now()
);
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
POST /v1/approvals/{approval_id}/answer                 作答
```

`POST .../answer` 请求体：

```jsonc
{
  "decision": "approve" | "deny" | "approve_always",
  "reason": "这是我自己要他改的文件"      // 可选，deny 时建议填
}
```

响应 200：

```jsonc
{
  "id": "018f…",
  "status": "approved",                 // approved | denied | expired
  "decision": "approve",
  "decided_by": "user-123",
  "decided_at": "2026-11-26T23:30:00.000+08:00",
  "tool": "write_file"
}
```

**`approve_always` 的语义**：写入 `approval_rules(thread_id, tool)`，
**本线程内该工具之后不再询问**。作用域是线程而不是全局——换线程等于换上下文，
"永远允许"不该跟着人走。

---

## 4. 错误（全部用对象 detail）

| 情况 | 码 | 体 |
|---|---|---|
| 审批不存在 | 404 | `{"detail":{"code":"approval_not_found"}}` |
| 不是线程所有者 | 403 | `{"detail":{"code":"approval_forbidden"}}` |
| 已作答过 | 409 | `{"detail":{"code":"approval_already_decided","decision":"approve","decided_at":"…"}}` |
| 已超时 | 409 | `{"detail":{"code":"approval_expired","expired_at":"…"}}` |
| `decision` 非法 | 400 | `{"detail":{"code":"invalid_decision"}}` |

**幂等性**：重复作答不报 500，而是 409 + 上一次的结论。前端据此把 UI 同步到最终状态，
而不是弹一个"操作失败"。

---

## 5. 超时与"没人看着"的情况

| 项 | 决定 |
|---|---|
| 默认超时 | **300 秒**（`ROOSTBOT_APPROVAL_TIMEOUT_SECS` 可覆盖） |
| 超时后状态 | `expired`，`decision = "timeout"` |
| 工具是否执行 | **否**；返回给模型的工具结果是"用户未在时限内确认，已拒绝" |
| 回合是否继续 | 继续（工具失败不终止回合，见 `engine.rs` 的不变量） |
| 谁负责标记过期 | **worker 的 `approval_timeout_sweep` job**（每 30 秒一次）——这是 worker 的第一个真实任务 |

最后一行很重要：超时清理**不能靠进程内定时器**。API 重启就丢，多副本会重复。
放 worker 里用数据库做权威，才是对的。

---

## 6. 跨实例限制（必须写进文档，不能假装没有）

引擎在 A 实例上阻塞等审批，用户把答案 POST 到 B 实例 → A 收不到。

**v1 的处理**：

- 单实例部署是**受支持**的形态，v1 默认按它发布；
- 多副本时，答案写入数据库后由 **A 实例轮询**（1 秒间隔）发现状态变化——
  `ApprovalBroker` 实现里就是"短轮询 DB"，不是纯内存 channel；
- 轮询窗口 = 超时时间，不会无限占用连接（不占 SSE 槽位，只是后台任务）。

也就是说：**v1 的 broker 从设计上就以数据库为真相**，只是延迟比 channel 高 1 秒。
这样多副本时行为仍然正确，只是慢一点——比"多副本静默失效"好得多。

---

## 7. 与协议/引擎的接法

| 位置 | 改动 |
|---|---|
| `ItemKind::ApprovalRequest { reason, payload }` | **加字段** `decision: Option<ApprovalDecision>`（`serde(default)`，兼容旧帧） |
| `roostbot-wire` | 作答后发 `item_updated`（同一个 item id），不改 item 生命周期 |
| `roostbot-agent::builtin::ApprovalGate` | 已经是 `before_tool` 钩子；把 `ApprovalBroker` 换成数据库实现 |
| `approval_rules` | `before_tool` 先查规则表，命中则跳过询问 |

**不做**（v1）：审批的批量操作、审批委托给其他人、审批转聊天消息。

---

## 8. 待定（写进批次 3 的验收问题）

1. `approve_always` 要不要给"撤销规则"的端点？（倾向：批次 4 加 `DELETE /v1/threads/{id}/approval-rules/{tool}`）
2. 高风险工具（下单）是否需要**二次确认**（不同的 decision 值）？
3. 超时后是否给用户发通知？（依赖通知基础设施，v1 只体现在 item 上）

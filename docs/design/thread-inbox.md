# 线程收件箱（steering / queue / interrupt）

> 现在：回合在跑时，用户再发一条消息 → **409 `turn_in_progress`**。
> 目标：像 DSH 的 `ReactLoopInbox` 一样，消息先进收件箱，在**回合边界**被原子取走。

## DSH 的做法（`dsh-agent-loop` 的 inbox）

> Every inbox mutation commits one normalized `agent/inbox/spliced` event … at a turn boundary it
> **atomically claims pending next-step input plus one queued prompt**.

拆开是两件事：

| 概念 | 语义 | 消费时机 |
|---|---|---|
| **steering**（下一步输入） | "再去看看资产负债表"——插进**当前回合**的上下文 | 下一个 step 边界 |
| **queued prompt** | "然后写个备忘录"——当前回合结束后**开新回合** | 回合边界，一次取一条 |

两条都在**同一个原子 claim** 里做，所以"取输入"和"开新回合"不会各读一次而错位。

## 我们要的三种行为

| 用户动作 | 期望 |
|---|---|
| 回合中发消息（默认 `auto`） | 不 409 → **steer**：下一步就带上这条 |
| 回合中发消息并选 `queue` | 不 409 → 存着，当前回合结束后**自动开新回合** |
| 回合中发消息并选 `interrupt` | 先取消当前回合，再立即用这条开新回合 |
| 空闲时发消息 | 与现在一样：直接开回合 |

## 设计

### 存储：一张表 + 状态机

`thread_inbox`（迁移 `0032_thread_inbox.sql`）：

```sql
thread_inbox(
  id uuid primary key,
  thread_id uuid not null references threads(id) on delete cascade,
  user_id text not null,
  run_id uuid,                 -- steer 绑定到它要进入的那个 run
  kind text not null check (kind in ('steer','queue','interrupt')),
  content text not null,
  attachments jsonb not null default '[]',
  status text not null default 'pending'
    check (status in ('pending','claimed','delivered','cancelled')),
  claimed_at timestamptz,
  created_at timestamptz not null default now()
);
-- 同一 run 的 steer 按到达顺序消费
create index thread_inbox_pending on thread_inbox (thread_id, created_at) where status = 'pending';
-- 一个 run 只能 claim 一次同一条
create unique index thread_inbox_claim_once on thread_inbox (id) where status <> 'pending';
```

**原子 claim** 用一条 SQL（`update ... where status='pending' ... returning`），多 worker 抢同一条时只有一个成功。

### 三条路径

1. **`POST /threads/{id}/messages`（改行为）**
   - 有 running run：
     - `mode=auto|steer` → 插一条 `steer` → **202** `{inbox_id, disposition:"steered"}`
     - `mode=queue` → 插 `queue` → 202 `{disposition:"queued"}`
     - `mode=interrupt` → 插 `interrupt` + 取消当前 run → 202
   - 空闲：原路径（开回合）
2. **`GET /threads/{id}/inbox`**：pending 列表（UI 显示"还有 2 条待发送"）
3. **`DELETE /threads/{id}/inbox/{item_id}`**：取消（只能取消 pending）

### 消费

- **steering**：引擎每步组装请求前，`InboxHook::claim_steering(run_id)` 取走全部 pending steer，
  作为 `Message::user` **追加**到 `ctx.messages`（只追加，前缀缓存友好），并落 `ItemKind::UserMessage`
  （items 是历史的真相，收件箱只是暂存）。
- **queued**：回合结束后，API 层 `claim_next_queued(thread_id)`，取一条 → 开新回合；
  SSE `turn_completed` 里带 `next_turn_queued: true`，前端据此拉新回合。
- **interrupt**：先 `cancels` 置位，再按 queued 处理。

## 与已有机制的关系

- `runs_one_running_per_thread` 部分唯一索引**保留**：它保护"一次只有一个 run"，收件箱不是绕过它，是排在它前面；
- `Cancels` 注册表不变，interrupt 复用；
- **崩溃恢复**：进程死在回合中途时，收件箱里的 steer 会永远没人消费。收口这行
  `running` 的租约 / 心跳 / 清扫见 [`run-recovery.md`](run-recovery.md)——清扫之后
  线程重新可起回合，收件箱里的消息才能被"回合边界"取走；
- 事件：新增 `AgentEvent::InboxSpliced { item_id, kind, disposition }`，让 UI 立刻看到"消息已收下"。

## 验收

1. 回合中 `auto` → 202 + 下一个 step 的 request.messages 末尾出现这条用户消息（假模型断言）
2. 回合中 `queue` → 202；回合结束自动开新回合，新回合第一条 user 消息是它
3. 回合中 `interrupt` → 当前运行取消（`turn_completed.status=cancelled`），随后新回合带着这条消息
4. 并发：两个请求同时 steer → 两条都在、顺序 = created_at
5. 幂等：同一 `Idempotency-Key` 重放不产生第二条
6. 取消：DELETE 后该条不再被 claim
7. items 里有对应的 `UserMessage`（历史真相不是收件箱）
8. 前缀缓存：steer 只追加，断言"前缀逐字节不变"

## 不做（v1）

- 附件（先存 `attachments` 字段但只接受空数组；真上传走 artifact 那条链）
- 跨设备同步的"正在输入"状态
- 收件箱的持久事件日志（DSH 用 append-only event log；我们用单表状态机，够 v1）

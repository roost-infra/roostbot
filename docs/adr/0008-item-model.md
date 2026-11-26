# ADR 0008：线上协议采用 thread / turn / item

- 状态：接受（**推翻 ADR 0007 的对外部分**）
- 日期：2026-11-26

## 背景

ADR 0005/0007 的前提是"前端不动、只兼容 dsalpha 的扁平事件"。这个前提已经不成立：
前端也一起重写，并且认可 Codex 的 thread / turn / item 模型。

## 决策

1. **对象模型**：`Thread`（对话）→ `Turn`（一问一答）→ `Item`（最小渲染单元）。
   item 有稳定 id 与生命周期 `started → (delta…) → completed/failed`，
   前端按 id 做 upsert，不再靠"事件顺序 + 自己拼状态"。
2. **通知**：`turn_started` / `item_started` / `item_delta` / `item_completed` / `turn_completed`。
   加 item 类型是兼容变更，改已有类型字段是破坏性变更。
3. **传输**：命令走 HTTP（JSON），通知走 SSE（`Last-Event-ID` 游标 `run:<id>#<seq>`）。
   不引入 JSON-RPC over stdio —— 那是给本地 IDE 的，我们用浏览器。
4. **映射仍独立**：`roostbot-wire` 从"无状态映射"升级为"有状态 item 组装器"
   （要记住当前打开的文本 item），与 Codex 的 `item_builders.rs` 同构。

## 影响

- `roostbot-protocol` 整体重写：`Event`/`Lane` 删除，换成 `item` + `notification`。
- `contract/` 的 342 条清单从**硬性覆盖预算**降级为**行为参考清单**：
  前端会重写，逐条兼容不再是目标；但它是"别漏功能"的检查表，仍然有价值。
- `coverage-budget.json` 加 `"enforced": false`，CI 不再因缺口失败。

## 目标 API 面（下一步实现）

```
POST /v1/threads                       建线程        → Thread
GET  /v1/threads/{id}                  读线程 + 历史  → Thread + Turn[] + Item[]
POST /v1/threads/{id}/turns            发起回合       → Turn（202）
POST /v1/threads/{id}/turns/{tid}/interrupt   打断
POST /v1/threads/{id}/turns/{tid}/answer      回答审批
GET  /v1/threads/{id}/events?after=…   SSE 通知流
```

比 dsalpha 的 413 条少两个数量级，因为大量路由是"前端拼装逻辑"的泄漏
（例如 55 条 workspaces 路由里有 20 多条是同一资源的字段级更新）。

## 代价

- 前端要同步重写，迁移期两套并存会有一段时间的双前端维护成本。
- item 模型更"重"：多一层 id、多一层生命周期，简单的文本场景也多两条事件。

## 何时重估

如果 item 粒度被证明过度设计（前端只想拿纯文本），可以退化成
`turn_stream` 单一通道 + 结构性事件，那时 `roostbot-wire` 是唯一需要改的地方。

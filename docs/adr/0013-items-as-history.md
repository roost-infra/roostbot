# ADR 0013：items 是跨回合历史的唯一真相

- 状态：接受
- 日期：2026-11-26

## 背景

`POST /threads/{id}/messages` 之前每轮都从 `vec![Message::user(prompt)]` 起跑，
第二条消息模型看不到第一条。线上协议已有 `thread / turn / item`（ADR 0008），
但数据库只有 `events`（run 内回放）与 `runs`（回合账本），没有跨回合的历史事实。

## 决策

1. **新增 `items` 表**：一行一个 item 快照（`(thread_id, item_id)` 主键），
   流式增量不落库，`item_completed` 的全文覆盖 `item_started` 的空快照。
   `events` 继续只服务 run 内 SSE 回放；跨回合历史只读 items。
2. **`position` 用全局序列 `items_position_seq`**：首次插入分配，upsert 不改。
   同一线程内 position 单调递增；跨线程连续与否不是契约。
3. **投影窗口默认 20 turn / 100 消息**（取先到者），只在 `user_message` 边界切；
   `reasoning` / `plan` / `approval_request` / `error` 丢弃。tool_call 与 tool_result
   属于同一个 turn，要么都保留、要么整个 turn 不保留。
4. **双存储实现**：`DATABASE_URL` 与连接池同时就绪 → `PgThreadStore`；
   否则 → `MemoryThreadStore`。契约测试因此不依赖数据库。
5. **不新增 turns 表**：当前 turn 只用于 SSE 的 `turn_id` 与 run 账本；
   `GET /threads/{id}` 的 `turns` 在 Postgres 下留空，等有真实需求再迁移。

## 代价

- 内存与 Postgres 两套实现要对齐语义（顺序、upsert、owner）。
- item 生命周期写两次（started / completed），history 表行数约翻倍；
  需要保留策略（`RetentionPolicy` 尚未接线）。
- 没有 turns 表，PG 模式拿不到 turn 级状态与索引，只能读 `runs.status`。

## 何时重估

- 需要按 turn 分页、turn 级 usage / error 查询 → 补 `turns` 表；
- items 写入成为瓶颈 → 改成批写 / 列存，或把增量也持久化后做物化视图；
- 需要分叉 / 重放某一步 → 在 items 之上加物化快照（与 ADR 0003 的"不存图状态"重新权衡）。

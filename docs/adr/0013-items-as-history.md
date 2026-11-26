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

---

## Lead 裁定（2026-11-26）

针对实现过程中提出的五个问题：

### 1. items 与 events 的关系

**维持**：`items` 是跨回合历史的真相（模型上下文与前端历史都从它投影）；
`events` 只承担 run 内的 SSE 精确回放（帧里有增量，无法从 items 反推）。

- 模型上下文 → `items` + `HistoryProjection`
- 客户端重连 → `RunHub` 内存回放（300 秒）→ 超期后 `events` 表
- 两者都不可省：items 语义化，events 逐帧。

### 2. 不加 turns 表

`GET /v1/threads/{id}` 的 `turns` **由 items 按 `turn_id` 分组派生**（顺序＝组内首条 item 的 `seq`），
不建表。理由：items 已是真相，再建 turns 就是双写，必然漂移。

turn 级元数据（耗时、错误、重试次数）等真有需求时，**先作为 turn 边界 item 的属性**；
只有当"按 turn 查询/分页"成为真实查询模式，才补表（见「何时重估」）。

### 3. `position` 改为**每线程 gapless 的 `seq`，并在线上暴露**

- 全局 identity 会跨线程跳号，无法当游标，也泄露其它线程的写入密度；
- 改为每线程单调递增、无空洞：`threads.next_seq` + 同一事务内 `UPDATE … RETURNING`；
- 线上 `Item` 增加 `seq`，`GET` 与 `events` 都用它做游标（`after=<seq>` / `Last-Event-ID`）；
- 并发安全：同一线程同时只有一个 run（见第 4 条），插入天然串行。

### 4. 同线程并发 POST 必须挡

用**已有的** `runs_one_running_per_thread` 部分唯一索引：POST 先插 `runs(status='running')`，
唯一冲突 → **409 `detail.code = "turn_in_progress"`**。Memory 实现用 per-thread 互斥集合。

顺序调整：**先做数据库准入，再占 admission 槽位**——否则会先占槽再失败，白占。

### 5. 协议 `Thread` 对齐 api-v1

`roostbot_protocol::Thread` 需要补 `workspace_id`、`settings`、`updated_at`。
这是既有的不一致（api-v1 已定义、协议未实现），**列入待办而不是本次改**：
它牵动 wire/api/store 三处与所有 `Thread` 字面量，应作为独立提交，配契约测试。

# ADR 0031：对话分叉 / 回溯（fork / rewind）

- 状态：接受
- 日期：2026-11-29
- 相关：issue #195、ADR 0013（items 即历史）、ADR 0023（thread retry）、
  `crates/roostbot-db/migrations/0050_thread_fork_rewind.sql`

## 结论

新增两个后端接口，复用现有 `threads` / `items` 存储：

- `POST /api/v1/threads/{id}/fork?from_item=<item_id>`：把线程元数据与
  `seq <= from_item.seq` 的 items 复制到一条**新线程**，源线程不改；
- `POST /api/v1/threads/{id}/rewind?to_item=<item_id>` + `{"confirm":true}`：
  物理删除 `seq > to_item.seq` 的 items，下一回合从该点继续。

## 关键取舍

### 1. 分叉复制的是事实，不是文件

items 的 `payload` 原样复制，item_id / seq 也保留（PK 是
`(thread_id, item_id)`，跨线程可复用）。图片路径、artifact、transcript 都是
引用，仍指向同一个工作区；fork 不复制任何大文件，新线程按同一 `workspace_id`
读取。已绑定线程的 artifact 行（`artifacts.bound_thread_id`）不改绑：它属于源
线程的元数据，但文件本身在共享工作区里可读。

### 2. 未完成 run 一律 409

fork / rewind 与 `begin_run` 共用 `threads` 行锁（`select … for update`）：

- 有 running run（包括 park 中等待子代理的父回合）→ **409 `thread_busy`**，
  不会复制到半个回合，也不会截断一个正在写的回合；
- fork 不复制 run / run_wait 状态：新线程没有在跑的回合，也没有 park 等待；
- rewind 不删 `runs` 行（fork 出的 items 可能仍引用源线程的 `run_id`），但会把
  "已经没有任何 item 的 turn" 在这些 run 上的 `turn_id` 置空，retry 因此在
  `retry_no_turn` 处拒绝，不会借旧 run 续跑被截掉的历史。

### 3. rewind 是危险的、可审计的截断

- 必须显式 `{"confirm":true}`，缺省 400 `rewind_confirmation_required`；
- `next_seq` 退回收割点，后续写入不跳号；
- 同一事务写一条 `thread_rewinds`（user、`to_item_id`、`to_seq`、
  `removed_items`）；**不保留 item 副本**，旧内容不可回读。

## 代价

- fork 的 items 与源线程共享 `item_id`，跨线程的客户端缓存不能把 item id 当
  全局唯一键；每条线程内仍然唯一。
- rewind 不可撤销：审计只记录边界与数量，不保存被删的 payload。需要"先看一眼
  再决定"的客户端必须在确认前自行缓存历史。
- 本期只做后端 API 与契约测试；前端「从这里分叉」菜单、历史点续跑没有在
  `apps/web` 落地（issue #195 的范围明确为后端）。前端接入时调用点将补在
  `web/src/pages/ChatAgent/utils/api/messages.ts` 一类消息 API 模块。

## 何时重估

- 需要"撤销 rewind"或保留被截断的历史：改成为 items 加 `hidden_at` 列（读路径
  过滤）而不是物理删除，并为 `thread_rewinds` 存被删 item 的快照。
- 需要把 fork 做成全局唯一消息 id（例如跨线程引用同一条消息）：引入稳定的
  `message_uid` 列并让 item_id 每次复制重新生成。
- 出现子代理线程参与分叉的产品需求：需同时定义 `parent_thread_id` 与
  `run_waits` 的复制 / 拒绝规则（当前源线程有 running run 即拒绝）。

# 批次 03：线程、回合与审批

> 状态：**已完成** ｜ 契约内路由 32 条：✅ 17 ／ ☐ 4 ／ ⇄ 11 ／ ⊘ 0 ｜
> 依赖：依赖批次 1 的 `workspaces`（线程挂在 home 工作区）
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

对话闭环：线程 / 回合 / item / SSE，以及"agent 想动手先问人"的审批。
事件即真相：`items` 是跨回合历史，SSE 帧只是它的投影。

## 2. 数据模型

- `threads(id, user_id, title, workspace_id, settings jsonb, next_seq)`
- `items(thread_id, item_id, run_id, turn_id, seq, status, kind, payload)`
- `runs(id, thread_id, status, error, started_at, finished_at)` + `runs_one_running_per_thread`
- `approvals` + `approval_rules`

## 3. 接口清单（32 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
| ✅ | `GET` | `/api/v1/threads` | web/src/pages/ChatAgent/utils/api/threads.ts:157 |
| ✅ | `POST` | `/api/v1/threads` | web/src/pages/ChatAgent/utils/api/threads.ts:68 |
| ✅ | `DELETE` | `/api/v1/threads/{thread_id}` | web/src/pages/ChatAgent/utils/api/threads.ts:180 |
| ✅ | `GET` | `/api/v1/threads/{thread_id}` | web/src/pages/ChatAgent/utils/api/threads.ts:79 |
| ✅ | `PATCH` | `/api/v1/threads/{thread_id}` | web/src/pages/ChatAgent/utils/api/threads.ts:209 |
| ⇄ | `POST` | `/api/v1/threads/{thread_id}/cancel` | web/src/pages/ChatAgent/utils/api/messages.ts:242 |
| ☐ | `GET` | `/api/v1/threads/{thread_id}/commands` | web/src/pages/ChatAgent/utils/api/threads.ts:125 |
| ☐ | `POST` | `/api/v1/threads/{thread_id}/commands/{command_id}/stop` | web/src/pages/ChatAgent/utils/api/threads.ts:133 |
| ✅ | `DELETE` | `/api/v1/threads/{thread_id}/feedback` | web/src/pages/ChatAgent/utils/api/feedback.ts:25 |
| ✅ | `GET` | `/api/v1/threads/{thread_id}/feedback` | web/src/pages/ChatAgent/utils/api/feedback.ts:32 |
| ✅ | `POST` | `/api/v1/threads/{thread_id}/feedback` | web/src/pages/ChatAgent/utils/api/feedback.ts:14 |
| ✅ | `GET` | `/api/v1/threads/{thread_id}/market-watch` | web/src/pages/ChatAgent/utils/api/threads.ts:96 |
| ✅ | `POST` | `/api/v1/threads/{thread_id}/messages` | web/src/pages/ChatAgent/utils/api/messages.ts:172 |
| ⇄ | `GET` | `/api/v1/threads/{thread_id}/messages/stream` | web/src/pages/ChatAgent/utils/api/messages.ts:665 |
| ☐ | `POST` | `/api/v1/threads/{thread_id}/offload` | web/src/pages/ChatAgent/utils/api/threads.ts:294 |
| ⇄ | `POST` | `/api/v1/threads/{thread_id}/retry` | web/src/pages/ChatAgent/utils/api/messages.ts:211 |
| ✅ | `POST` | `/api/v1/threads/{thread_id}/seen` | web/src/lib/threadLifecycle/seen.ts:44 |
| ✅ | `GET` | `/api/v1/threads/{thread_id}/share` | web/src/pages/ChatAgent/utils/api/threads.ts:262 |
| ✅ | `POST` | `/api/v1/threads/{thread_id}/share` | web/src/pages/ChatAgent/utils/api/threads.ts:276 |
| ✅ | `GET` | `/api/v1/threads/{thread_id}/status` | web/src/pages/ChatAgent/utils/api/messages.ts:356 |
| ⇄ | `GET` | `/api/v1/threads/{thread_id}/stream` | web/src/pages/ChatAgent/utils/api/messages.ts:710 |
| ☐ | `POST` | `/api/v1/threads/{thread_id}/summarize` | web/src/pages/ChatAgent/utils/api/threads.ts:288 |
| ⇄ | `POST` | `/api/v1/threads/{thread_id}/tasks/{task_id}/cancel` | web/src/pages/ChatAgent/utils/api/messages.ts:826 |
| ⇄ | `GET` | `/api/v1/threads/{thread_id}/tasks/{task_id}/history` | web/src/pages/ChatAgent/utils/api/messages.ts:815 |
| ⇄ | `POST` | `/api/v1/threads/{thread_id}/tasks/{task_id}/messages` | web/src/pages/ChatAgent/utils/api/messages.ts:767 |
| ⇄ | `GET` | `/api/v1/threads/{thread_id}/tasks/{task_id}/status` | web/src/pages/ChatAgent/utils/api/messages.ts:797 |
| ⇄ | `GET` | `/api/v1/threads/{thread_id}/turns` | web/src/pages/ChatAgent/utils/api/messages.ts:681 |
| ✅ | `GET` | `/api/v1/threads/{thread_id}/wakeups` | web/src/pages/ChatAgent/utils/api/threads.ts:104 |
| ✅ | `POST` | `/api/v1/threads/{thread_id}/wakeups/cancel` | web/src/pages/ChatAgent/utils/api/threads.ts:117 |
| ⇄ | `GET` | `/api/v1/threads/{thread_id}/watch` | web/src/pages/ChatAgent/utils/api/messages.ts:530 |
| ✅ | `GET` | `/api/v1/threads/dispatches/liveness` | web/src/pages/ChatAgent/utils/api/messages.ts:455 |
| ⇄ | `POST` | `/api/v1/threads/messages` | web/src/pages/ChatAgent/utils/api/messages.ts:171 |

图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓

## 4. 开发约束（硬性）

- `seq` **每线程无空洞、从 1 开始**（内存与 PG 必须一致）。upsert 不消耗序号。
- 同线程并发回合靠 `runs_one_running_per_thread` 挡：插入 run 时 `on conflict (id) do nothing`，**不能**裸写（会吞掉唯一冲突）。
- 违反时返回 409 `turn_in_progress`（对象 detail），不是 503。
- 审批超时 = 拒绝但 `decision` 区分 `timeout` 与 `deny`；超时清扫由 worker 的 `approval_timeout_sweep` 做，**不要用进程内定时器**。
- `approve_always` 落 `approval_rules(thread_id, tool)`：作用域是线程，不是全局。

## 5. 验收标准（可执行）

- 两轮对话：第二轮请求里带第一轮 user + assistant；`GET /threads/{id}` 的 seq 从 1 连续
- SSE 帧序 `turn_started → item_* → turn_completed`，游标 `run:<id>#<seq>`
- 同线程第二个 POST → 409 `turn_in_progress`
- guarded 工具在无人作答时超时 → 回合 Stop、工具未执行、item `decision=timeout`

## 6. 风险与已知取舍

- 拒绝后"回合继续、把拒绝当工具结果回模型"目前做不到：`before_tool` 的 Flow 无法注入结果，需要给引擎加钩子（另开批次）。
- 跨实例审批靠 DB 1 秒轮询；单实例是 v1 受支持形态。

## 7. 明确不做

- 线程重命名/归档/列表（`POST /v1/threads` 等，仍缺）
- 审批规则撤销端点

## 8. 通用门禁（每批都必须过）

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh      # 连真库，验证迁移与端到端
node scripts/gen-progress.mjs # 刷新进度看板
```

# 批次 07：自动化

> 状态：**未开始** ｜ 契约内路由 13 条：✅ 0 ／ ☐ 13 ／ ⇄ 0 ／ ⊘ 0 ｜
> 依赖：批次 3（线程/回合） + 批次 6（bot 目标）
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

定时或事件触发的任务：到点自动开一个回合/给 bot 派活。

## 2. 数据模型

- `automations(id, user_id, target_kind, target_id, cron, prompt, enabled, next_run_at)`

## 3. 接口清单（13 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
| ☐ | `GET` | `/api/v1/automations` | web/src/pages/Automations/utils/api.ts:27 |
| ☐ | `POST` | `/api/v1/automations` | web/src/pages/Automations/utils/api.ts:30 |
| ☐ | `DELETE` | `/api/v1/automations/{automation_id}` | web/src/pages/Automations/utils/api.ts:36 |
| ☐ | `PATCH` | `/api/v1/automations/{automation_id}` | web/src/pages/Automations/utils/api.ts:33 |
| ☐ | `GET` | `/api/v1/automations/{automation_id}/executions` | web/src/pages/Automations/utils/api.ts:48 |
| ☐ | `POST` | `/api/v1/automations/{automation_id}/executions/{execution_id}/dismiss` | web/src/pages/Automations/utils/api.ts:62 |
| ☐ | `POST` | `/api/v1/automations/{automation_id}/executions/{execution_id}/skip` | web/src/pages/Automations/utils/api.ts:57 |
| ☐ | `POST` | `/api/v1/automations/{automation_id}/pause` | web/src/pages/Automations/utils/api.ts:39 |
| ☐ | `POST` | `/api/v1/automations/{automation_id}/resume` | web/src/pages/Automations/utils/api.ts:42 |
| ☐ | `POST` | `/api/v1/automations/{automation_id}/trigger` | web/src/pages/Automations/utils/api.ts:45 |
| ☐ | `PUT` | `/api/v1/automations/delivery-default` | web/src/pages/Automations/utils/api.ts:80 |
| ☐ | `GET` | `/api/v1/automations/delivery-options` | web/src/pages/Automations/utils/api.ts:67 |
| ☐ | `GET` | `/api/v1/automations/executions` | web/src/pages/Automations/utils/api.ts:53 |

图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓

## 4. 开发约束（硬性）

- 调度权威在数据库（`next_run_at` + `SKIP LOCKED` 认领），不在进程内存。
- 每次触发要么落一条 `runs`，要么写 `jobs`；不要直接在线程里跑。
- 必须有"连续失败自动停用"的熔断，否则一个坏 cron 会烧穿配额。

## 5. 验收标准（可执行）

- 建自动化 → 下一分钟触发一次 → runs 里有记录
- 停用后不再触发
- 连续失败 3 次自动停用

## 6. 风险与已知取舍

- 依赖批次 3 的回合创建；cron 解析需要引依赖或手写（建议手写最小子集）。

## 7. 明确不做

- 事件触发的复杂编排（v1 只做定时）
- `target_kind = "bot"`（派活给 bot）：依赖批次 6。数据模型保留 `target_kind` 字段与白名单，
  v1 传 `bot` 返回 400 `{"detail":{"code":"unsupported_target","hint":"v1 只支持 thread"}}`。

## 8. 通用门禁（每批都必须过）

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh      # 连真库，验证迁移与端到端
node scripts/gen-progress.mjs # 刷新进度看板
```

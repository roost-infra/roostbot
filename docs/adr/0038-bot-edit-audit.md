# ADR 0038：bot 编辑审计与 system bot 只读

- 状态：接受（issue #240）
- 日期：2026-11-30

## 背景

ADR 0015 把 `bot_versions` 审计列为"何时重估"的触发项：dsalpha 每次改
persona / model / approval 都写一行版本，本仓库的 `PATCH /bots/{id}` 只覆写行，
没有可追溯的历史。同时，Home 的 CoS（`created_by = system`）在 UI 上标只读，
但后端的归属校验只看 `user_id`，直接 PATCH/DELETE 仍能改/删它。

## 决策

1. **system bot 只读**：`created_by = system` 的 bot 读接口照常，PATCH/DELETE
   返回 404 `bot_not_found`（与"别人的 bot"同口径，不泄露可写性）。前端仍靠
   `GET /bots` 画出只读的 CoS；拒绝放在 HTTP 入口而不是存储层，因为旧工具名
   修复（`repair_installed_bots`）需要以 `system` 身份维护所有 bot 的工具名。
2. **`bot_versions` 字段级审计**（迁移 `0057_bot_versions.sql`）：
   `id, bot_id, field, value jsonb, actor, created_at`。`BotStore::update_bot`
   在**同一个事务**里 `select … for update` 当前行 → 对 14 个可编辑身份列逐字段
   diff → 更新行 → 只为真实变化写行（同值 PATCH 不写）。`actor` = 用户 `user_id`
   / 系统修复 `system`。并发 PATCH 因行锁串行，审计不会与行内容不符。
3. **只读接口 `GET /api/v1/bots/{bot_id}/versions?limit=`**（owner-only，新的在前）。
   它是 #240 里的 P2 可选接口；web 当前没有调用点，是纯新增端点。
4. **保留策略**：`bots` 是软删，版本行随 bot 行保留（审计在删除后仍可查库）；
   只有显式物理 delete 才 `on delete cascade`。删除动作本身不写版本行。

## 代价

- 每次 PATCH 多一次 `SELECT … FOR UPDATE` 与最多 14 行 insert；行锁让同一 bot 的
  并发编辑串行（编辑是低频操作，可接受）。
- 内存与 PG 两套存储都要实现同一份 diff 语义；`bot_field_values` 的字段清单是
  "哪些列可审计"的唯一定义。
- 没有回滚接口：这张表只回答"改过什么"，回滚由运维按 field/time 重放。

## 何时重估

- 需要"回滚到某个版本"或"按 actor 审计接口" → 补写接口与更细的权限；
- 版本表增长过快 → 归档 / 保留窗口（当前无上限，因为编辑是低频事件）；
- 需要审计 bot 创建/删除本身 → 另加事件（不要在版本表里混入非字段事件）。

# Bot 编辑审计与 system bot 只读（#240）

> 结论：`bot_versions` 记**字段级**编辑（与 bot 行同一事务，只为真实变化写行）；
> `created_by = system` 的 bot 只读，PATCH/DELETE 返回 404。
> 决策记录见 ADR 0038；实现见 `crates/roostbot-api/src/routes/bots.rs`、
> `crates/roostbot-store/src/bot/`、迁移 `0057_bot_versions.sql`。

## 1. 接口

### `GET /api/v1/bots/{bot_id}/versions?limit=`

- **owner-only**：非 owner / bot 不存在 / 已软删 → `404 {"detail":{"code":"bot_not_found"}}`
  （与 bot 详情同口径，不泄露存在性）。
- `limit`：默认 50，上限 200（与 `GET /bots` 的分页约定一致）。
- 顺序：`created_at desc, id desc`，**新的在前**。
- 响应：

```json
{
  "versions": [
    {
      "version_id": "…",
      "bot_id": "…",
      "field": "persona",
      "value": "…",
      "actor": "user-…",
      "created_at": "2026-11-30T10:00:00.000Z"
    }
  ]
}
```

- `value` 是新值：文本 / 枚举是 JSON 字符串，jsonb 列原样，清空可空列是 JSON null。
- web 当前没有调用点（#240 的 P2 可选读接口）；纯新增，不改既有响应形状。

### system bot 的只读行为

`created_by = system` 的 bot（Home 的 Chief of Staff）：

- 读接口照常：`GET /bots`、`GET /bots/{id}`、versions 列表；
- `PATCH /bots/{id}` / `DELETE /bots/{id}` → `404 bot_not_found`（与"别人的 bot"同口径，
  不泄露可写性）。拒绝在 HTTP 入口做，因为系统维护（旧工具名修复）需要以 `system`
  身份更新所有 bot。

## 2. 数据与写入

- 表 `bot_versions(id, bot_id, field, value jsonb, actor, created_at)`；`bot_id` 物理删除时
  `on delete cascade`。
- `BotStore::update_bot(bot, actor)` 在**同一个事务**里 `select … for update` 当前行 →
  对 14 个可编辑身份列逐字段 diff → 更新行 → 只为真实变化的字段各写一行；同值 PATCH 不写。
- `created_at` 在**取得行锁之后**用 `clock_timestamp()` 取一次、同一批共用；不能用事务
  开始的 `now()`（并发事务的开始顺序不保证等于提交顺序）。
- `actor`：用户手改 = 该用户 `user_id`；系统维护（`repair_installed_bots`）= `system`。
- 保留：`bots` 是软删，版本行随 bot 行保留（删除后仍在库里）；v1 不做配额 / 过期
  （编辑是低频事件，增长过快时再归档）。
- 审计记录的是**已提交的值**，不是调用方意图：PATCH 仍沿用整行覆写语义，并发覆盖时
  被写回的字段也会以该写入者的 actor 记一行。

## 3. 测试

- `apps/server/tests/bots.rs`（内存 store）：system bot 只读；persona/model 变化写行、
  actor 正确；同值不写；多字段各一行；非 owner 读版本 404；软删后审计行保留。
- `scripts/pg-smoke.sh`（真库）：PATCH 真实变化写一行 `bot_versions`，同值不重复写。

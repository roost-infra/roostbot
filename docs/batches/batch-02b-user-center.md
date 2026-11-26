# 批次 02b：用户中心（进阶）

> 状态：**已完成** ｜ 契约内路由 18 条：✅ 18 ／ ☐ 0 ／ ⇄ 0 ／ ⊘ 0 ｜
> 依赖：批次 2（users/preferences）
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

把用户中心补全：头像、持仓、自选股、线程事件流、偏好重置、用户创建与 auth 同步。17 条里 portfolio/watchlists 是交易域的**用户数据**（持仓与关注），不含券商连接。

## 2. 数据模型

- `portfolio_holdings(id, user_id, symbol, shares, cost_basis, currency, created_at, updated_at)`
- `watchlists(id, user_id, name, position, created_at)` + `watchlist_items(id, watchlist_id, symbol, position, note)`
- `thread_events(id, user_id, thread_id, kind, payload jsonb, created_at)`
- users 表补 `avatar_path text`

## 3. 接口清单（18 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
| ✅ | `POST` | `/api/v1/users` | web/src/pages/Dashboard/utils/api.ts:256 |
| ✅ | `POST` | `/api/v1/users/me/avatar` | web/src/pages/Dashboard/utils/api.ts:313 |
| ✅ | `GET` | `/api/v1/users/me/portfolio` | web/src/pages/Dashboard/utils/portfolio.ts:29 |
| ✅ | `POST` | `/api/v1/users/me/portfolio` | web/src/pages/Dashboard/utils/portfolio.ts:35 |
| ✅ | `DELETE` | `/api/v1/users/me/portfolio/{holding_id}` | web/src/pages/Dashboard/utils/portfolio.ts:58 |
| ✅ | `PUT` | `/api/v1/users/me/portfolio/{holding_id}` | web/src/pages/Dashboard/utils/portfolio.ts:51 |
| ✅ | `DELETE` | `/api/v1/users/me/preferences` | web/src/pages/Dashboard/utils/api.ts:305 |
| ✅ | `GET` | `/api/v1/users/me/preferences` | web/src/pages/Dashboard/utils/api.ts:267 |
| ✅ | `PUT` | `/api/v1/users/me/preferences` | web/src/pages/Dashboard/utils/api.ts:294 |
| ✅ | `GET` | `/api/v1/users/me/thread-events` | web/src/lib/threadLifecycle/feedClient.ts:49 |
| ✅ | `GET` | `/api/v1/users/me/watchlists` | web/src/pages/Dashboard/utils/watchlist.ts:21 |
| ✅ | `POST` | `/api/v1/users/me/watchlists` | web/src/pages/Dashboard/utils/watchlist.ts:26 |
| ✅ | `DELETE` | `/api/v1/users/me/watchlists/{watchlist_id}` | web/src/pages/Dashboard/utils/watchlist.ts:39 |
| ✅ | `PUT` | `/api/v1/users/me/watchlists/{watchlist_id}` | web/src/pages/Dashboard/utils/watchlist.ts:32 |
| ✅ | `GET` | `/api/v1/users/me/watchlists/{watchlist_id}/items` | web/src/pages/Dashboard/utils/watchlistItems.ts:28 |
| ✅ | `POST` | `/api/v1/users/me/watchlists/{watchlist_id}/items` | web/src/pages/Dashboard/utils/watchlistItems.ts:37 |
| ✅ | `DELETE` | `/api/v1/users/me/watchlists/{watchlist_id}/items/{item_id}` | web/src/pages/Dashboard/utils/watchlistItems.ts:65 |
| ✅ | `PUT` | `/api/v1/users/me/watchlists/{watchlist_id}/items/{item_id}` | web/src/pages/Dashboard/utils/watchlistItems.ts:56 |

图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓

## 4. 开发约束（硬性）

- **持仓不做行情估值**：没有 mark price 时 `market_value` 与 `unrealized_pnl` 返回 null，不要用成本价冒充市价（批次 8a 的行情有 `as_of` 才可用）。
- 自选股 `unique (watchlist_id, symbol)`：重复添加是**幂等 200**，不是 409。
- `avatar` 是 base64，≤256 KiB、只接受 png/jpeg；落 `<data_dir>/avatars/<user_id>.<ext>`，响应只给 `avatar_url`，不回显文件系统路径。
- `DELETE /users/me/preferences` 是**重置为默认**（等于 PUT 一份默认值），不是删行。
- `POST /auth/sync` 必须幂等：以 auth 提供的 `sub` 为准 upsert，**不让请求体改 plan_tier**。
- `POST /users` 只做 ensure（已存在返回 200），不允许客户端指定 `id` 以外的敏感字段。
- `thread-events` 是用户级变更流（thread 创建/回合结束/归档），分页 `?after=`。

## 5. 验收标准（可执行）

- PUT 持仓 → GET 列表包含它；symbol 重复创建 → 409 `holding_exists`
- GET portfolio 在无行情时 `market_value` 为 null（不是 0）
- 自选股重复添加 → 200 且列表仍只有一条
- 自选股条目重排后 GET 顺序正确
- 头像上传 257 KiB → 413；jpeg/png 均可、其它 415
- DELETE preferences 后 GET 返回默认值
- auth/sync 两次 → 只有一行、plan_tier 没被请求体改动
- thread-events 分页正确、只返回自己的

## 6. 风险与已知取舍

- portfolio 与批次 12 的 connected-apps 有概念重叠：持仓是用户手填/导入，不来自券商 API。
- watchlists 与 market-data 的联动（带价格的自选股）留在批次 8 的行情接口里，本批只存列表。

## 7. 明确不做

- 券商连接与真实持仓同步
- 自选股的实时报价
- 头像裁剪/多尺寸

## 8. 通用门禁（每批都必须过）

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh      # 连真库，验证迁移与端到端
node scripts/gen-progress.mjs # 刷新进度看板
```

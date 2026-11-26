# 批次 02：用户中心

> 状态：**已完成** ｜ 契约内路由 28 条：✅ 10 ／ ☐ 18 ／ ⇄ 0 ／ ⊘ 0 ｜
> 依赖：无
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

用户的资料、偏好、BYOK 密钥、交易权限。其中 BYOK 是"用户自带模型 key"的地基。

## 2. 数据模型

- `users(id, display_name, avatar_url, plan_tier, created_at, updated_at)`
- `user_preferences(user_id, payload jsonb)`
- `user_api_keys(user_id, provider, ciphertext, fingerprint)`
- `user_trading_permission(user_id, level)`

## 3. 接口清单（28 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
| ☐ | `GET` | `/api/auth/models` | web/src/hooks/usePlatformModels.ts:27 |
| ☐ | `POST` | `/api/v1/auth/sync` | web/src/contexts/AuthContext.tsx:132 |
| ✅ | `GET` | `/api/v1/models` | web/src/api/model.ts:28 |
| ☐ | `POST` | `/api/v1/users` | web/src/pages/Dashboard/utils/api.ts:256 |
| ✅ | `GET` | `/api/v1/users/me` | web/src/pages/Dashboard/utils/api.ts:261 |
| ✅ | `PUT` | `/api/v1/users/me` | web/src/pages/Dashboard/utils/api.ts:277 |
| ✅ | `GET` | `/api/v1/users/me/api-keys` | web/src/api/model.ts:248 |
| ✅ | `PUT` | `/api/v1/users/me/api-keys` | web/src/api/model.ts:253 |
| ✅ | `DELETE` | `/api/v1/users/me/api-keys/{provider}` | web/src/api/model.ts:258 |
| ☐ | `POST` | `/api/v1/users/me/avatar` | web/src/pages/Dashboard/utils/api.ts:313 |
| ☐ | `GET` | `/api/v1/users/me/portfolio` | web/src/pages/Dashboard/utils/portfolio.ts:29 |
| ☐ | `POST` | `/api/v1/users/me/portfolio` | web/src/pages/Dashboard/utils/portfolio.ts:35 |
| ☐ | `DELETE` | `/api/v1/users/me/portfolio/{holding_id}` | web/src/pages/Dashboard/utils/portfolio.ts:58 |
| ☐ | `PUT` | `/api/v1/users/me/portfolio/{holding_id}` | web/src/pages/Dashboard/utils/portfolio.ts:51 |
| ☐ | `DELETE` | `/api/v1/users/me/preferences` | web/src/pages/Dashboard/utils/api.ts:305 |
| ✅ | `GET` | `/api/v1/users/me/preferences` | web/src/pages/Dashboard/utils/api.ts:267 |
| ✅ | `PUT` | `/api/v1/users/me/preferences` | web/src/pages/Dashboard/utils/api.ts:294 |
| ☐ | `GET` | `/api/v1/users/me/thread-events` | web/src/lib/threadLifecycle/feedClient.ts:49 |
| ✅ | `GET` | `/api/v1/users/me/trading-permission` | web/src/api/tradingPermission.ts:9 |
| ✅ | `PUT` | `/api/v1/users/me/trading-permission` | web/src/api/tradingPermission.ts:14 |
| ☐ | `GET` | `/api/v1/users/me/watchlists` | web/src/pages/Dashboard/utils/watchlist.ts:21 |
| ☐ | `POST` | `/api/v1/users/me/watchlists` | web/src/pages/Dashboard/utils/watchlist.ts:26 |
| ☐ | `DELETE` | `/api/v1/users/me/watchlists/{watchlist_id}` | web/src/pages/Dashboard/utils/watchlist.ts:39 |
| ☐ | `PUT` | `/api/v1/users/me/watchlists/{watchlist_id}` | web/src/pages/Dashboard/utils/watchlist.ts:32 |
| ☐ | `GET` | `/api/v1/users/me/watchlists/{watchlist_id}/items` | web/src/pages/Dashboard/utils/watchlistItems.ts:28 |
| ☐ | `POST` | `/api/v1/users/me/watchlists/{watchlist_id}/items` | web/src/pages/Dashboard/utils/watchlistItems.ts:37 |
| ☐ | `DELETE` | `/api/v1/users/me/watchlists/{watchlist_id}/items/{item_id}` | web/src/pages/Dashboard/utils/watchlistItems.ts:65 |
| ☐ | `PUT` | `/api/v1/users/me/watchlists/{watchlist_id}/items/{item_id}` | web/src/pages/Dashboard/utils/watchlistItems.ts:56 |

图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓

## 4. 开发约束（硬性）

- **明文 key 只用于加密一次**，任何日志 / Debug / 错误体 / 响应都不得包含明文。响应只回 `{provider, fingerprint, created_at}`。
- `SecretBox` 的 v1 实现必须显式注释「**这不是加密，v1 占位，接 KMS 前不得用于生产**」。
- 指纹格式统一 `sha256:<hex16>`（带算法前缀，将来换 KMS 时自解释）。
- `plan_tier` 从 `users.plan_tier` 读；`GET /v1/models` 的 `locked` 与发消息校验共用同一个取值点。

## 5. 验收标准（可执行）

- 首次 `GET /users/me` 自动建行；`PUT` 更新资料幂等
- preferences 不同用户互不影响
- api-keys 列表不含明文、不含密文；`Debug` 也不含
- `plan_tier=0` 用户看到 tier 3 的模型是 `locked: true`

## 6. 风险与已知取舍

- 密钥加密是占位实现，上线前必须换 KMS；这条写在代码注释里而不是只写在文档里。

## 7. 明确不做

- avatar（对象存储）
- portfolio / watchlists（交易域）

## 8. 通用门禁（每批都必须过）

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh      # 连真库，验证迁移与端到端
node scripts/gen-progress.mjs # 刷新进度看板
```

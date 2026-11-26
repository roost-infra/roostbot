# 批次 09：支线集成（无需外部账号）

> 状态：**已完成** ｜ 契约内路由 20 条：✅ 17 ／ ☐ 3 ／ ⇄ 0 ／ ⊘ 0 ｜
> 依赖：批次 1–5 全部 + 容器（claude-code）
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

外部渠道与生态集成：微信、插件、OAuth 应用、Claude Code 桥接、分享、日历、计费。

## 2. 数据模型

- 按集成各自建表；v1 只有 `share_links` 与 `connected_apps` 需要持久化

## 3. 接口清单（20 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
| ✅ | `GET` | `/api/v1/features` | web/src/api/features.ts:15 |
| ✅ | `PUT` | `/api/v1/features/{key}` | web/src/api/features.ts:20 |
| ☐ | `POST` | `/api/v1/keys/test` | web/src/api/model.ts:281 |
| ✅ | `GET` | `/api/v1/providers/{provider}/available-models` | web/src/api/model.ts:349 |
| ✅ | `GET` | `/api/v1/providers/{provider}/models` | web/src/api/model.ts:358 |
| ✅ | `POST` | `/api/v1/providers/custom/models` | web/src/api/model.ts:389 |
| ✅ | `GET` | `/api/v1/public/shared/{share_token}` | web/src/pages/SharedChat/api.ts:130 |
| ✅ | `GET` | `/api/v1/public/shared/{share_token}/files` | web/src/pages/SharedChat/api.ts:256 |
| ✅ | `GET` | `/api/v1/public/shared/{share_token}/files/download` | web/src/pages/SharedChat/api.ts:302 |
| ✅ | `GET` | `/api/v1/public/shared/{share_token}/files/read` | web/src/pages/SharedChat/api.ts:292 |
| ✅ | `POST` | `/api/v1/public/shared/{share_token}/files/resolve` | web/src/pages/SharedChat/api.ts:272 |
| ✅ | `GET` | `/api/v1/public/shared/{share_token}/files/serve/{path:path}` | web/src/pages/SharedChat/api.ts:168 |
| ✅ | `GET` | `/api/v1/public/shared/{share_token}/replay` | web/src/pages/SharedChat/api.ts:208 |
| ✅ | `GET` | `/api/v1/share-links/{code}` | web/src/pages/ChatAgent/utils/api/shareLinks.ts:23 |
| ✅ | `GET` | `/api/v1/subagents` | web/src/pages/ChatAgent/utils/api/subagents.ts:191 |
| ☐ | `DELETE` | `/api/v1/subagents/{name:path}` | web/src/pages/ChatAgent/utils/api/subagents.ts:209 |
| ☐ | `PUT` | `/api/v1/subagents/{name:path}` | web/src/pages/ChatAgent/utils/api/subagents.ts:197 |
| ✅ | `GET` | `/api/v1/workspaces/{workspace_id}/share-links` | web/src/pages/ChatAgent/utils/api/shareLinks.ts:39 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/share-links` | web/src/pages/ChatAgent/utils/api/shareLinks.ts:17 |
| ✅ | `PATCH` | `/api/v1/workspaces/{workspace_id}/share-links/{code}` | web/src/pages/ChatAgent/utils/api/shareLinks.ts:34 |

图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓

## 4. 开发约束（硬性）

- 所有外部凭据与 `user_api_keys` 同等级处理：密文 + 指纹，永不回显。
- 外部回调必须验签；没有验签的 webhook 一律 401。
- `claude-code` 侧的 CLI 调用在沙箱内执行，不在控制面起进程。
- 计费相关端点归 `roost-console`，这里只做转发，不建计费表。

## 5. 验收标准（可执行）

- 一条真实端到端（例如分享链接匿名可读、撤销后 404）
- 外部凭据不出现在任何响应

## 6. 风险与已知取舍

- 这一批高度依赖三方文档与账号，成本最不可控；建议按需单独开批次。

## 7. 明确不做

- orders/portfolio/trading-permission（券商域，待确认）

## 8. 通用门禁（每批都必须过）

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh      # 连真库，验证迁移与端到端
node scripts/gen-progress.mjs # 刷新进度看板
```

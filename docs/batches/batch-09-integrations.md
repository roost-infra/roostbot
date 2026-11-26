# 批次 09：支线集成

> 状态：**未开始** ｜ 契约内路由 96 条：✅ 17 ／ ☐ 79 ／ ⇄ 0 ／ ⊘ 0 ｜
> 依赖：批次 1–5 全部 + 容器（claude-code）
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

外部渠道与生态集成：微信、插件、OAuth 应用、Claude Code 桥接、分享、日历、计费。

## 2. 数据模型

- 按集成各自建表；v1 只有 `share_links` 与 `connected_apps` 需要持久化

## 3. 接口清单（96 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
| ☐ | `GET` | `/api/v1/billing/roost` | web/src/lib/roostBilling.ts:16 |
| ☐ | `GET` | `/api/v1/calendar/earnings` | web/src/pages/Dashboard/utils/api.ts:504 |
| ☐ | `GET` | `/api/v1/claude-code/computers` | web/src/api/model.ts:99 |
| ☐ | `POST` | `/api/v1/claude-code/computers/{computer_id}/sign-in` | web/src/api/model.ts:117 |
| ☐ | `POST` | `/api/v1/claude-code/computers/{computer_id}/sign-in/code` | web/src/api/model.ts:122 |
| ☐ | `DELETE` | `/api/v1/claude-code/computers/{computer_id}/token` | web/src/api/model.ts:127 |
| ☐ | `PUT` | `/api/v1/claude-code/computers/{computer_id}/token` | web/src/api/model.ts:112 |
| ☐ | `GET` | `/api/v1/claude-code/custody` | web/src/api/model.ts:204 |
| ☐ | `PUT` | `/api/v1/claude-code/custody` | web/src/api/model.ts:217 |
| ☐ | `GET` | `/api/v1/claude-code/setup` | web/src/api/model.ts:161 |
| ☐ | `POST` | `/api/v1/claude-code/sign-in` | web/src/api/model.ts:232 |
| ☐ | `POST` | `/api/v1/claude-code/sign-in/code` | web/src/api/model.ts:239 |
| ☐ | `GET` | `/api/v1/claude-code/status` | web/src/api/model.ts:170 |
| ☐ | `DELETE` | `/api/v1/claude-code/token` | web/src/api/model.ts:244 |
| ☐ | `PUT` | `/api/v1/claude-code/token` | web/src/api/model.ts:225 |
| ☐ | `GET` | `/api/v1/computers` | web/src/pages/ChatAgent/utils/api/computers.ts:42 |
| ☐ | `POST` | `/api/v1/computers` | web/src/pages/ChatAgent/utils/api/computers.ts:65 |
| ☐ | `DELETE` | `/api/v1/computers/{computer_id}` | web/src/pages/ChatAgent/utils/api/computers.ts:223 |
| ☐ | `PATCH` | `/api/v1/computers/{computer_id}` | web/src/pages/ChatAgent/utils/api/computers.ts:150 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/always-on` | web/src/pages/ChatAgent/utils/api/computers.ts:251 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/browser-quality` | web/src/pages/ChatAgent/utils/api/computers.ts:269 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/desktop/screenshot` | web/src/pages/Computers/desktopApi.ts:42 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/desktop/session` | web/src/pages/Computers/desktopApi.ts:31 |
| ☐ | `DELETE` | `/api/v1/computers/{computer_id}/desktop/session/{session_id}` | web/src/pages/Computers/desktopApi.ts:38 |
| ☐ | `GET` | `/api/v1/computers/{computer_id}/desktop/sessions` | web/src/pages/Computers/desktopApi.ts:25 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/desktop/takeover` | web/src/pages/Computers/desktopApi.ts:31 |
| ☐ | `GET` | `/api/v1/computers/{computer_id}/events` | web/src/pages/ChatAgent/utils/api/computers.ts:322 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/files-backup` | web/src/pages/ChatAgent/utils/api/computers.ts:284 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/make-primary` | web/src/pages/ChatAgent/utils/api/computers.ts:241 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/reconnect` | web/src/pages/ChatAgent/utils/api/computers.ts:130 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/reinstall` | web/src/pages/ChatAgent/utils/api/computers.ts:112 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/spec` | web/src/pages/ChatAgent/utils/api/computers.ts:181 |
| ☐ | `GET` | `/api/v1/computers/{computer_id}/ssh` | web/src/pages/Computers/desktopApi.ts:47 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/start` | web/src/pages/ChatAgent/utils/api/computers.ts:93 |
| ☐ | `POST` | `/api/v1/computers/{computer_id}/stop` | web/src/pages/ChatAgent/utils/api/computers.ts:141 |
| ☐ | `GET` | `/api/v1/computers/{computer_id}/storage` | web/src/pages/ChatAgent/utils/api/computers.ts:298 |
| ☐ | `GET` | `/api/v1/computers/providers` | web/src/pages/ChatAgent/utils/api/computers.ts:51 |
| ☐ | `GET` | `/api/v1/computers/ssh/key` | web/src/pages/ChatAgent/utils/api/computers.ts:327 |
| ☐ | `POST` | `/api/v1/computers/ssh/pairings` | web/src/pages/ChatAgent/utils/api/computers.ts:354 |
| ☐ | `GET` | `/api/v1/computers/ssh/pairings/{token}` | web/src/pages/ChatAgent/utils/api/computers.ts:364 |
| ☐ | `POST` | `/api/v1/computers/ssh/pairings/{token}/connect` | web/src/pages/ChatAgent/utils/api/computers.ts:378 |
| ☐ | `POST` | `/api/v1/computers/ssh/probe` | web/src/pages/ChatAgent/utils/api/computers.ts:341 |
| ☐ | `GET` | `/api/v1/connected-apps` | web/src/pages/Apps/api.ts:36 |
| ☐ | `POST` | `/api/v1/connected-apps/{slug}/connect` | web/src/pages/Apps/api.ts:57 |
| ☐ | `DELETE` | `/api/v1/connected-apps/accounts/{account_id}` | web/src/pages/Apps/api.ts:65 |
| ☐ | `DELETE` | `/api/v1/connected-apps/key` | web/src/pages/Apps/api.ts:48 |
| ☐ | `PUT` | `/api/v1/connected-apps/key` | web/src/pages/Apps/api.ts:41 |
| ☐ | `POST` | `/api/v1/content-desk/ops` | web/src/pages/ContentDesk/ContentDesk.tsx:69 |
| ☐ | `GET` | `/api/v1/content-desk/state` | web/src/pages/ContentDesk/ContentDesk.tsx:59 |
| ✅ | `GET` | `/api/v1/features` | web/src/api/features.ts:15 |
| ✅ | `PUT` | `/api/v1/features/{key}` | web/src/api/features.ts:20 |
| ☐ | `POST` | `/api/v1/keys/test` | web/src/api/model.ts:281 |
| ☐ | `GET` | `/api/v1/marketplace` | web/src/pages/ChatAgent/utils/api/marketplace.ts:82 |
| ☐ | `DELETE` | `/api/v1/oauth/{key}` | web/src/api/oauth.ts:108 |
| ☐ | `POST` | `/api/v1/oauth/{key}/device/initiate` | web/src/api/oauth.ts:112 |
| ☐ | `POST` | `/api/v1/oauth/{key}/device/poll` | web/src/api/oauth.ts:124 |
| ☐ | `GET` | `/api/v1/oauth/{key}/status` | web/src/api/oauth.ts:103 |
| ☐ | `POST` | `/api/v1/oauth/claude/callback` | web/src/api/oauth.ts:152 |
| ☐ | `POST` | `/api/v1/oauth/claude/initiate` | web/src/api/oauth.ts:143 |
| ☐ | `GET` | `/api/v1/page-plugins` | web/src/plugins/api.ts:13 |
| ☐ | `PATCH` | `/api/v1/page-plugins/{plugin_id}` | web/src/plugins/api.ts:19 |
| ☐ | `GET` | `/api/v1/plugins` | web/src/pages/ChatAgent/utils/api/plugins.ts:186 |
| ☐ | `POST` | `/api/v1/plugins` | web/src/pages/ChatAgent/utils/api/plugins.ts:210 |
| ☐ | `DELETE` | `/api/v1/plugins/{name}` | web/src/pages/ChatAgent/utils/api/plugins.ts:299 |
| ☐ | `GET` | `/api/v1/plugins/{name}` | web/src/pages/ChatAgent/utils/api/plugins.ts:192 |
| ☐ | `PATCH` | `/api/v1/plugins/{name}/enabled` | web/src/pages/ChatAgent/utils/api/plugins.ts:276 |
| ☐ | `GET` | `/api/v1/plugins/{name}/export` | web/src/pages/ChatAgent/utils/api/plugins.ts:310 |
| ☐ | `POST` | `/api/v1/plugins/{name}/sse-upgrades` | web/src/pages/ChatAgent/utils/api/plugins.ts:288 |
| ☐ | `POST` | `/api/v1/plugins/{name}/update` | web/src/pages/ChatAgent/utils/api/plugins.ts:251 |
| ☐ | `POST` | `/api/v1/plugins/{name}/update/upload` | web/src/pages/ChatAgent/utils/api/plugins.ts:267 |
| ☐ | `POST` | `/api/v1/plugins/upload` | web/src/pages/ChatAgent/utils/api/plugins.ts:229 |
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
| ☐ | `GET` | `/api/v1/wechat/qr-status` | web/src/pages/Settings/panels/WeChatTab.tsx:85 |
| ☐ | `GET` | `/api/v1/wechat/qrcode` | web/src/pages/Settings/panels/WeChatTab.tsx:76 |
| ☐ | `GET` | `/api/v1/wechat/recent` | web/src/pages/Settings/panels/WeChatTab.tsx:55 |
| ☐ | `GET` | `/api/v1/wechat/status` | web/src/pages/Settings/panels/WeChatTab.tsx:43 |
| ☐ | `POST` | `/api/v1/wechat/unbind` | web/src/pages/Settings/panels/WeChatTab.tsx:130 |
| ✅ | `GET` | `/api/v1/workspaces/{workspace_id}/share-links` | web/src/pages/ChatAgent/utils/api/shareLinks.ts:39 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/share-links` | web/src/pages/ChatAgent/utils/api/shareLinks.ts:17 |
| ✅ | `PATCH` | `/api/v1/workspaces/{workspace_id}/share-links/{code}` | web/src/pages/ChatAgent/utils/api/shareLinks.ts:34 |
| ☐ | `GET` | `/ws/v1/computers/{computer_id}/desktop` | web/src/pages/Computers/useDesktopSession.ts:123 |
| ☐ | `GET` | `/ws/v1/market-data/aggregates/{market}` | web/src/pages/MarketView/utils/api.ts:29 |
| ☐ | `GET` | `/ws/v1/market-data/status` | web/src/pages/MarketView/hooks/useMarketDataWS.ts:250 |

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

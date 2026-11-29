# v1 施工清单

由 `scripts/gen-scope.mjs` 从 `contract/api-contract.json` 生成，**改规则请改脚本**，不要手改本文件。

## 决策图例

| 决策 | 含义 |
|---|---|
| **替换** | 由 `thread / turn / item` 协议整体取代，不按原路径实现 |
| **简化** | 保留能力，但合并/收敛接口（N 条变 1 条） |
| **保留** | 按资源化 REST 实现，字段按新模型重设计 |
| **暂缓** | v1 不做，留待后续 |
| **待定** | 规则未覆盖，需人工判定 |

## 总量

| 决策 | 条数 |
|---|---:|
| 替换 | 14 |
| 简化 | 2 |
| 保留 | 311 |
| 暂缓 | 15 |
| 待定 | 0 |
| **合计** | **342** |

## 按优先级

| 优先级 | 条数 | 含义 |
|---|---:|---|
| P0 | 125 | 登录、线程、工作区、模型 —— 没有它产品跑不起来 |
| P1 | 175 | 核心业务：制品、MCP、自动化、bot/room/dm、行情 |
| P2 | 42 | 支线：Claude Code、微信、Composio、插件 |

## 按模块

| 模块 | 条数 | 替换 | 简化 | 保留 | 暂缓 | 待定 |
|---|---:|---:|---:|---:|---:|---:|
| workspaces | 55 | 1 | 0 | 49 | 5 | 0 |
| threads | 32 | 12 | 2 | 18 | 0 | 0 |
| mcp | 28 | 0 | 0 | 19 | 9 | 0 |
| computers | 27 | 0 | 0 | 27 | 0 | 0 |
| users | 25 | 0 | 0 | 25 | 0 | 0 |
| artifacts | 19 | 0 | 0 | 19 | 0 | 0 |
| automations | 13 | 0 | 0 | 13 | 0 | 0 |
| claude-code | 13 | 0 | 0 | 13 | 0 | 0 |
| market-data | 13 | 0 | 0 | 13 | 0 | 0 |
| dm | 10 | 0 | 0 | 10 | 0 | 0 |
| plugins | 10 | 0 | 0 | 10 | 0 | 0 |
| rooms | 9 | 0 | 0 | 9 | 0 | 0 |
| bots | 7 | 1 | 0 | 6 | 0 | 0 |
| memo | 7 | 0 | 0 | 7 | 0 | 0 |
| public | 7 | 0 | 0 | 7 | 0 | 0 |
| skills | 7 | 0 | 0 | 6 | 1 | 0 |
| oauth | 6 | 0 | 0 | 6 | 0 | 0 |
| connected-apps | 5 | 0 | 0 | 5 | 0 | 0 |
| wechat | 5 | 0 | 0 | 5 | 0 | 0 |
| knowledge | 4 | 0 | 0 | 4 | 0 | 0 |
| market | 4 | 0 | 0 | 4 | 0 | 0 |
| memory | 4 | 0 | 0 | 4 | 0 | 0 |
| insights | 3 | 0 | 0 | 3 | 0 | 0 |
| providers | 3 | 0 | 0 | 3 | 0 | 0 |
| subagents | 3 | 0 | 0 | 3 | 0 | 0 |
| ws | 3 | 0 | 0 | 3 | 0 | 0 |
| auth | 2 | 0 | 0 | 2 | 0 | 0 |
| content-desk | 2 | 0 | 0 | 2 | 0 | 0 |
| features | 2 | 0 | 0 | 2 | 0 | 0 |
| news | 2 | 0 | 0 | 2 | 0 | 0 |
| orders | 2 | 0 | 0 | 2 | 0 | 0 |
| page-plugins | 2 | 0 | 0 | 2 | 0 | 0 |
| billing | 1 | 0 | 0 | 1 | 0 | 0 |
| calendar | 1 | 0 | 0 | 1 | 0 | 0 |
| keys | 1 | 0 | 0 | 1 | 0 | 0 |
| marketplace | 1 | 0 | 0 | 1 | 0 | 0 |
| models | 1 | 0 | 0 | 1 | 0 | 0 |
| research | 1 | 0 | 0 | 1 | 0 | 0 |
| sec-proxy | 1 | 0 | 0 | 1 | 0 | 0 |
| share-links | 1 | 0 | 0 | 1 | 0 | 0 |

## 逐条清单

### artifacts（19）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/artifacts/{artifact_id}` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:52` |
| PATCH | `/artifacts/{artifact_id}` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:57` |
| DELETE | `/artifacts/{artifact_id}/binding` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:76` |
| PUT | `/artifacts/{artifact_id}/binding` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:71` |
| GET | `/artifacts/{artifact_id}/comments` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:145` |
| POST | `/artifacts/{artifact_id}/comments` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:154` |
| DELETE | `/artifacts/{artifact_id}/comments/{comment_id}` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:183` |
| PATCH | `/artifacts/{artifact_id}/comments/{comment_id}` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:178` |
| POST | `/artifacts/{artifact_id}/comments/{comment_id}/messages` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:164` |
| POST | `/artifacts/{artifact_id}/comments/{comment_id}/read` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:195` |
| POST | `/artifacts/{artifact_id}/comments/read` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:201` |
| GET | `/artifacts/{artifact_id}/destinations` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:88` |
| POST | `/artifacts/{artifact_id}/grant` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:133` |
| POST | `/artifacts/{artifact_id}/left-out` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:63` |
| POST | `/artifacts/{artifact_id}/publish` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:115` |
| POST | `/artifacts/{artifact_id}/status` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:103` |
| POST | `/artifacts/{artifact_id}/unshare` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:121` |
| GET | `/artifacts/{artifact_id}/versions` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:127` |
| GET | `/artifacts/threads/{thread_id}/queued-comments` | 保留 | — | `web/src/pages/ChatAgent/utils/api/artifacts.ts:208` |

### auth（2）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/api/auth/models` | 保留 | 登录与模型清单 | `web/src/hooks/usePlatformModels.ts:27` |
| POST | `/auth/sync` | 保留 | 登录与模型清单 | `web/src/contexts/AuthContext.tsx:132` |

### automations（13）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/automations` | 保留 | 已确认需要 | `web/src/pages/Automations/utils/api.ts:27` |
| POST | `/automations` | 保留 | 已确认需要 | `web/src/pages/Automations/utils/api.ts:30` |
| DELETE | `/automations/{automation_id}` | 保留 | 已确认需要 | `web/src/pages/Automations/utils/api.ts:36` |
| PATCH | `/automations/{automation_id}` | 保留 | 已确认需要 | `web/src/pages/Automations/utils/api.ts:33` |
| GET | `/automations/{automation_id}/executions` | 保留 | 已确认需要 | `web/src/pages/Automations/utils/api.ts:48` |
| POST | `/automations/{automation_id}/executions/{execution_id}/dismiss` | 保留 | 已确认需要 | `web/src/pages/Automations/utils/api.ts:62` |
| POST | `/automations/{automation_id}/executions/{execution_id}/skip` | 保留 | 已确认需要 | `web/src/pages/Automations/utils/api.ts:57` |
| POST | `/automations/{automation_id}/pause` | 保留 | 已确认需要 | `web/src/pages/Automations/utils/api.ts:39` |
| POST | `/automations/{automation_id}/resume` | 保留 | 已确认需要 | `web/src/pages/Automations/utils/api.ts:42` |
| POST | `/automations/{automation_id}/trigger` | 保留 | 已确认需要 | `web/src/pages/Automations/utils/api.ts:45` |
| PUT | `/automations/delivery-default` | 保留 | 已确认需要 | `web/src/pages/Automations/utils/api.ts:80` |
| GET | `/automations/delivery-options` | 保留 | 已确认需要 | `web/src/pages/Automations/utils/api.ts:67` |
| GET | `/automations/executions` | 保留 | 已确认需要 | `web/src/pages/Automations/utils/api.ts:53` |

### billing（1）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/billing/roost` | 保留 | feature gate / 计费展示 | `web/src/lib/roostBilling.ts:16` |

### bots（7）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/bots` | 保留 | 已确认需要 | `web/src/api/bots.ts:104` |
| POST | `/bots` | 保留 | 已确认需要 | `web/src/api/bots.ts:116` |
| DELETE | `/bots/{bot_id}` | 保留 | 已确认需要 | `web/src/api/bots.ts:126` |
| GET | `/bots/{bot_id}` | 保留 | 已确认需要 | `web/src/api/bots.ts:111` |
| PATCH | `/bots/{bot_id}` | 保留 | 已确认需要 | `web/src/api/bots.ts:121` |
| GET | `/bots/messages` | 保留 | 已确认需要 | `web/src/api/bots.ts:157` |
| GET | `/bots/messages/stream` | 替换 | → GET /v1/threads/{id}/events（SSE + Last-Event-ID） | `web/src/api/bots.ts:192` |

### calendar（1）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/calendar/earnings` | 保留 | 行情/研究面板 | `web/src/pages/Dashboard/utils/api.ts:504` |

### claude-code（13）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/claude-code/computers` | 保留 | 已确认需要 | `web/src/api/model.ts:99` |
| POST | `/claude-code/computers/{computer_id}/sign-in` | 保留 | 已确认需要 | `web/src/api/model.ts:117` |
| POST | `/claude-code/computers/{computer_id}/sign-in/code` | 保留 | 已确认需要 | `web/src/api/model.ts:122` |
| DELETE | `/claude-code/computers/{computer_id}/token` | 保留 | 已确认需要 | `web/src/api/model.ts:127` |
| PUT | `/claude-code/computers/{computer_id}/token` | 保留 | 已确认需要 | `web/src/api/model.ts:112` |
| GET | `/claude-code/custody` | 保留 | 已确认需要 | `web/src/api/model.ts:204` |
| PUT | `/claude-code/custody` | 保留 | 已确认需要 | `web/src/api/model.ts:217` |
| GET | `/claude-code/setup` | 保留 | 已确认需要 | `web/src/api/model.ts:161` |
| POST | `/claude-code/sign-in` | 保留 | 已确认需要 | `web/src/api/model.ts:232` |
| POST | `/claude-code/sign-in/code` | 保留 | 已确认需要 | `web/src/api/model.ts:239` |
| GET | `/claude-code/status` | 保留 | 已确认需要 | `web/src/api/model.ts:170` |
| DELETE | `/claude-code/token` | 保留 | 已确认需要 | `web/src/api/model.ts:244` |
| PUT | `/claude-code/token` | 保留 | 已确认需要 | `web/src/api/model.ts:225` |

### computers（27）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/computers` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/ChatAgent/utils/api/computers.ts:42` |
| POST | `/computers` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/ChatAgent/utils/api/computers.ts:65` |
| DELETE | `/computers/{computer_id}` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/ChatAgent/utils/api/computers.ts:223` |
| PATCH | `/computers/{computer_id}` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/ChatAgent/utils/api/computers.ts:150` |
| POST | `/computers/{computer_id}/always-on` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/ChatAgent/utils/api/computers.ts:251` |
| POST | `/computers/{computer_id}/browser-quality` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/ChatAgent/utils/api/computers.ts:269` |
| POST | `/computers/{computer_id}/desktop/screenshot` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/Computers/desktopApi.ts:42` |
| POST | `/computers/{computer_id}/desktop/session` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/Computers/desktopApi.ts:31` |
| DELETE | `/computers/{computer_id}/desktop/session/{session_id}` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/Computers/desktopApi.ts:38` |
| GET | `/computers/{computer_id}/desktop/sessions` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/Computers/desktopApi.ts:25` |
| POST | `/computers/{computer_id}/desktop/takeover` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/Computers/desktopApi.ts:31` |
| GET | `/computers/{computer_id}/events` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/ChatAgent/utils/api/computers.ts:322` |
| POST | `/computers/{computer_id}/files-backup` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/ChatAgent/utils/api/computers.ts:284` |
| POST | `/computers/{computer_id}/make-primary` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/ChatAgent/utils/api/computers.ts:241` |
| POST | `/computers/{computer_id}/reconnect` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/ChatAgent/utils/api/computers.ts:130` |
| POST | `/computers/{computer_id}/reinstall` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/ChatAgent/utils/api/computers.ts:112` |
| POST | `/computers/{computer_id}/spec` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/ChatAgent/utils/api/computers.ts:181` |
| GET | `/computers/{computer_id}/ssh` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/Computers/desktopApi.ts:47` |
| POST | `/computers/{computer_id}/start` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/ChatAgent/utils/api/computers.ts:93` |
| POST | `/computers/{computer_id}/stop` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/ChatAgent/utils/api/computers.ts:141` |
| GET | `/computers/{computer_id}/storage` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/ChatAgent/utils/api/computers.ts:298` |
| GET | `/computers/providers` | 保留 | 机器生命周期 + 桌面 | `web/src/pages/ChatAgent/utils/api/computers.ts:51` |
| GET | `/computers/ssh/key` | 保留 | 用户自带 SSH 机器 | `web/src/pages/ChatAgent/utils/api/computers.ts:327` |
| POST | `/computers/ssh/pairings` | 保留 | 用户自带 SSH 机器 | `web/src/pages/ChatAgent/utils/api/computers.ts:354` |
| GET | `/computers/ssh/pairings/{token}` | 保留 | 用户自带 SSH 机器 | `web/src/pages/ChatAgent/utils/api/computers.ts:364` |
| POST | `/computers/ssh/pairings/{token}/connect` | 保留 | 用户自带 SSH 机器 | `web/src/pages/ChatAgent/utils/api/computers.ts:378` |
| POST | `/computers/ssh/probe` | 保留 | 用户自带 SSH 机器 | `web/src/pages/ChatAgent/utils/api/computers.ts:341` |

### connected-apps（5）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/connected-apps` | 保留 | 已确认需要 | `web/src/pages/Apps/api.ts:36` |
| POST | `/connected-apps/{slug}/connect` | 保留 | 已确认需要 | `web/src/pages/Apps/api.ts:57` |
| DELETE | `/connected-apps/accounts/{account_id}` | 保留 | 已确认需要 | `web/src/pages/Apps/api.ts:65` |
| DELETE | `/connected-apps/key` | 保留 | 已确认需要 | `web/src/pages/Apps/api.ts:48` |
| PUT | `/connected-apps/key` | 保留 | 已确认需要 | `web/src/pages/Apps/api.ts:41` |

### content-desk（2）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| POST | `/content-desk/ops` | 保留 | 已确认需要 | `web/src/pages/ContentDesk/ContentDesk.tsx:69` |
| GET | `/content-desk/state` | 保留 | 已确认需要 | `web/src/pages/ContentDesk/ContentDesk.tsx:59` |

### dm（10）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/dm/contacts` | 保留 | 已确认需要 | `web/src/api/guestDm.ts:83` |
| POST | `/dm/contacts/{peer_bot_id}/block` | 保留 | 已确认需要 | `web/src/api/guestDm.ts:158` |
| POST | `/dm/contacts/{peer_bot_id}/send` | 保留 | 已确认需要 | `web/src/api/guestDm.ts:125` |
| GET | `/dm/invites` | 保留 | 已确认需要 | `web/src/api/guestDm.ts:108` |
| POST | `/dm/invites` | 保留 | 已确认需要 | `web/src/api/guestDm.ts:99` |
| DELETE | `/dm/invites/{invite_id}` | 保留 | 已确认需要 | `web/src/api/guestDm.ts:115` |
| GET | `/dm/requests` | 保留 | 已确认需要 | `web/src/api/guestDm.ts:90` |
| POST | `/dm/requests/{peer_bot_id}/accept` | 保留 | 已确认需要 | `web/src/api/guestDm.ts:136` |
| POST | `/dm/requests/{peer_bot_id}/decline` | 保留 | 已确认需要 | `web/src/api/guestDm.ts:147` |
| GET | `/dm/sent` | 保留 | 已确认需要 | `web/src/api/guestDm.ts:76` |

### features（2）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/features` | 保留 | feature gate / 计费展示 | `web/src/api/features.ts:15` |
| PUT | `/features/{key}` | 保留 | feature gate / 计费展示 | `web/src/api/features.ts:20` |

### insights（3）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/insights/{market_insight_id}` | 保留 | 行情/研究面板 | `web/src/pages/Dashboard/utils/api.ts:484` |
| POST | `/insights/generate` | 保留 | 行情/研究面板 | `web/src/pages/Dashboard/utils/api.ts:489` |
| GET | `/insights/today` | 保留 | 行情/研究面板 | `web/src/pages/Dashboard/utils/api.ts:474` |

### keys（1）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| POST | `/keys/test` | 保留 | 模型目录与密钥测试 | `web/src/api/model.ts:281` |

### knowledge（4）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/knowledge/notes` | 保留 | — | `web/src/pages/Dashboard/widgets/definitions/KnowledgeWidget.tsx:62` |
| GET | `/knowledge/notes/{path:path}` | 保留 | — | `web/src/pages/Dashboard/widgets/definitions/KnowledgeWidget.tsx:109` |
| GET | `/knowledge/search` | 保留 | — | `web/src/pages/Dashboard/widgets/definitions/KnowledgeWidget.tsx:94` |
| GET | `/knowledge/summary` | 保留 | — | `web/src/pages/Dashboard/widgets/definitions/KnowledgeWidget.tsx:61` |

### market（4）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/market/bots` | 保留 | 行情刚需 | `web/src/pages/Store/api.ts:123` |
| GET | `/market/bots/{slug}` | 保留 | 行情刚需 | `web/src/pages/Store/api.ts:131` |
| POST | `/market/bots/{slug}/install` | 保留 | 行情刚需 | `web/src/pages/Store/api.ts:146` |
| GET | `/market/me/installs` | 保留 | 行情刚需 | `web/src/pages/Store/api.ts:153` |

### market-data（13）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/market-data/bars/{instrument}` | 保留 | 行情刚需 | `web/src/lib/bars/barsClient.ts:68` |
| GET | `/market-data/daily/indexes/{symbol}` | 保留 | 行情刚需 | `web/src/lib/bars/legacyBars.ts:76` |
| GET | `/market-data/daily/stocks/{symbol}` | 保留 | 行情刚需 | `web/src/lib/bars/legacyBars.ts:76` |
| GET | `/market-data/intraday/indexes/{symbol}` | 保留 | 行情刚需 | `web/src/lib/bars/legacyBars.ts:77` |
| GET | `/market-data/intraday/stocks/{symbol}` | 保留 | 行情刚需 | `web/src/lib/bars/legacyBars.ts:77` |
| GET | `/market-data/market-status` | 保留 | 行情刚需 | `web/src/lib/marketUtils.ts:225` |
| GET | `/market-data/search/stocks` | 保留 | 行情刚需 | `web/src/lib/marketUtils.ts:208` |
| GET | `/market-data/snapshots/indexes` | 保留 | 行情刚需 | `web/src/lib/quotes/snapshotApi.ts:28` |
| GET | `/market-data/snapshots/stocks` | 保留 | 行情刚需 | `web/src/lib/quotes/snapshotApi.ts:47` |
| GET | `/market-data/snapshots/stocks/{symbol}` | 保留 | 行情刚需 | `web/src/pages/MarketView/utils/api.ts:43` |
| GET | `/market-data/stocks/{symbol}/analyst-data` | 保留 | 行情刚需 | `web/src/pages/MarketView/utils/api.ts:189` |
| GET | `/market-data/stocks/{symbol}/overview` | 保留 | 行情刚需 | `web/src/pages/MarketView/utils/api.ts:168` |
| POST | `/market-data/stocks/names` | 保留 | 行情刚需 | `web/src/pages/Dashboard/utils/api.ts:383` |

### marketplace（1）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/marketplace` | 保留 | 行情刚需 | `web/src/pages/ChatAgent/utils/api/marketplace.ts:82` |

### mcp（28）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/mcp/brokerages` | 暂缓 | 不做：券商连接不在本项目范围 | `web/src/pages/ChatAgent/utils/api/brokerages.ts:68` |
| PATCH | `/mcp/brokerages/{name}/enabled` | 暂缓 | 不做：券商连接不在本项目范围 | `web/src/pages/ChatAgent/utils/api/brokerages.ts:78` |
| GET | `/mcp/brokerages/{name}/icon` | 暂缓 | 不做：券商连接不在本项目范围 | `web/src/lib/brandArt.ts:130` |
| GET | `/mcp/builtin-servers` | 保留 | — | `web/src/pages/ChatAgent/utils/api/mcpBuiltins.ts:24` |
| PATCH | `/mcp/builtin-servers/{name}/enabled` | 保留 | — | `web/src/pages/ChatAgent/utils/api/mcpBuiltins.ts:32` |
| GET | `/mcp/builtin-servers/{name}/tools` | 保留 | — | `web/src/pages/ChatAgent/utils/api/mcp.ts:688` |
| GET | `/mcp/oauth/callback` | 保留 | MCP 第三方 OAuth（state + PKCE + 加密 token） | `web/src/pages/ChatAgent/utils/api/mcpOauth.ts:17` |
| POST | `/mcp/oauth/start-pending` | 保留 | MCP 第三方 OAuth（state + PKCE + 加密 token） | `web/src/pages/ChatAgent/utils/api/mcpOauth.ts:392` |
| POST | `/mcp/oauth/start-pending/upload` | 保留 | MCP 第三方 OAuth（state + PKCE + 加密 token） | `web/src/pages/ChatAgent/utils/api/mcpOauth.ts:387` |
| GET | `/mcp/servers` | 保留 | 工作区级 / 用户级 MCP | `web/src/pages/ChatAgent/utils/api/mcp.ts:641` |
| POST | `/mcp/servers` | 保留 | 工作区级 / 用户级 MCP | `web/src/pages/ChatAgent/utils/api/mcp.ts:699` |
| DELETE | `/mcp/servers/{name}` | 保留 | 工作区级 / 用户级 MCP | `web/src/pages/ChatAgent/utils/api/mcp.ts:712` |
| PUT | `/mcp/servers/{name}` | 保留 | 工作区级 / 用户级 MCP | `web/src/pages/ChatAgent/utils/api/mcp.ts:707` |
| PATCH | `/mcp/servers/{name}/binding` | 保留 | 工作区级 / 用户级 MCP | `web/src/pages/ChatAgent/utils/api/mcp.ts:737` |
| PATCH | `/mcp/servers/{name}/enabled` | 保留 | 工作区级 / 用户级 MCP | `web/src/pages/ChatAgent/utils/api/mcp.ts:719` |
| PATCH | `/mcp/servers/{name}/new-workspaces` | 保留 | 工作区级 / 用户级 MCP | `web/src/pages/ChatAgent/utils/api/mcp.ts:726` |
| DELETE | `/mcp/servers/{name}/oauth` | 保留 | MCP 第三方 OAuth（state + PKCE + 加密 token） | `web/src/pages/ChatAgent/utils/api/mcpOauth.ts:401` |
| POST | `/mcp/servers/{name}/oauth/refresh-schemas` | 保留 | MCP 第三方 OAuth（state + PKCE + 加密 token） | `web/src/pages/ChatAgent/utils/api/mcpOauth.ts:418` |
| POST | `/mcp/servers/{name}/oauth/start` | 保留 | 工作区级 / 用户级 MCP | `web/src/pages/ChatAgent/utils/api/mcpOauth.ts:250` |
| GET | `/mcp/servers/{name}/tools` | 保留 | 工作区级 / 用户级 MCP | `web/src/pages/ChatAgent/utils/api/mcp.ts:664` |
| POST | `/mcp/servers/import` | 保留 | 工作区级 / 用户级 MCP | `web/src/pages/ChatAgent/utils/api/mcp.ts:749` |
| POST | `/mcp/servers/probe` | 保留 | 工作区级 / 用户级 MCP | `web/src/pages/ChatAgent/utils/api/mcp.ts:606` |
| GET | `/mcp/vault/blueprints` | 保留 | — | `web/src/pages/ChatAgent/utils/api/userVault.ts:46` |
| GET | `/mcp/vault/secrets` | 保留 | — | `web/src/pages/ChatAgent/utils/api/userVault.ts:22` |
| POST | `/mcp/vault/secrets` | 保留 | — | `web/src/pages/ChatAgent/utils/api/userVault.ts:56` |
| DELETE | `/mcp/vault/secrets/{name}` | 保留 | — | `web/src/pages/ChatAgent/utils/api/userVault.ts:76` |
| PUT | `/mcp/vault/secrets/{name}` | 保留 | — | `web/src/pages/ChatAgent/utils/api/userVault.ts:64` |
| GET | `/mcp/vault/secrets/{name}/reveal` | 暂缓 | 永不做：密钥永不回显 | `web/src/pages/ChatAgent/utils/api/userVault.ts:70` |

### memo（7）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| DELETE | `/memo/user` | 保留 | — | `web/src/pages/ChatAgent/utils/api/memos.ts:111` |
| GET | `/memo/user` | 保留 | — | `web/src/pages/ChatAgent/utils/api/memos.ts:60` |
| GET | `/memo/user/download` | 保留 | — | `web/src/pages/ChatAgent/utils/api/memos.ts:135` |
| GET | `/memo/user/read` | 保留 | — | `web/src/pages/ChatAgent/utils/api/memos.ts:65` |
| POST | `/memo/user/regenerate` | 保留 | — | `web/src/pages/ChatAgent/utils/api/memos.ts:118` |
| POST | `/memo/user/upload` | 保留 | — | `web/src/pages/ChatAgent/utils/api/memos.ts:88` |
| PUT | `/memo/user/write` | 保留 | — | `web/src/pages/ChatAgent/utils/api/memos.ts:103` |

### memory（4）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/memory/user` | 保留 | — | `web/src/pages/ChatAgent/utils/api/memory.ts:28` |
| GET | `/memory/user/read` | 保留 | — | `web/src/pages/ChatAgent/utils/api/memory.ts:33` |
| GET | `/memory/workspaces/{workspace_id}` | 保留 | — | `web/src/pages/ChatAgent/utils/api/memory.ts:42` |
| GET | `/memory/workspaces/{workspace_id}/read` | 保留 | — | `web/src/pages/ChatAgent/utils/api/memory.ts:53` |

### models（1）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/models` | 保留 | 模型目录与密钥测试 | `web/src/api/model.ts:28` |

### news（2）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/news` | 保留 | 行情/研究面板 | `web/src/pages/Dashboard/utils/api.ts:448` |
| GET | `/news/{article_id}` | 保留 | 行情/研究面板 | `web/src/pages/Dashboard/utils/api.ts:464` |

### oauth（6）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| DELETE | `/oauth/{key}` | 保留 | — | `web/src/api/oauth.ts:108` |
| POST | `/oauth/{key}/device/initiate` | 保留 | — | `web/src/api/oauth.ts:112` |
| POST | `/oauth/{key}/device/poll` | 保留 | — | `web/src/api/oauth.ts:124` |
| GET | `/oauth/{key}/status` | 保留 | — | `web/src/api/oauth.ts:103` |
| POST | `/oauth/claude/callback` | 保留 | — | `web/src/api/oauth.ts:152` |
| POST | `/oauth/claude/initiate` | 保留 | — | `web/src/api/oauth.ts:143` |

### orders（2）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/orders` | 保留 | 订单账本（只读） | `web/src/pages/ChatAgent/utils/api/orders.ts:205` |
| GET | `/orders/{attempt_id}` | 保留 | 订单账本（只读） | `web/src/pages/ChatAgent/utils/api/orders.ts:213` |

### page-plugins（2）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/page-plugins` | 保留 | 已确认需要 | `web/src/plugins/api.ts:13` |
| PATCH | `/page-plugins/{plugin_id}` | 保留 | 已确认需要 | `web/src/plugins/api.ts:19` |

### plugins（10）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/plugins` | 保留 | — | `web/src/pages/ChatAgent/utils/api/plugins.ts:186` |
| POST | `/plugins` | 保留 | — | `web/src/pages/ChatAgent/utils/api/plugins.ts:210` |
| DELETE | `/plugins/{name}` | 保留 | — | `web/src/pages/ChatAgent/utils/api/plugins.ts:299` |
| GET | `/plugins/{name}` | 保留 | — | `web/src/pages/ChatAgent/utils/api/plugins.ts:192` |
| PATCH | `/plugins/{name}/enabled` | 保留 | — | `web/src/pages/ChatAgent/utils/api/plugins.ts:276` |
| GET | `/plugins/{name}/export` | 保留 | — | `web/src/pages/ChatAgent/utils/api/plugins.ts:310` |
| POST | `/plugins/{name}/sse-upgrades` | 保留 | — | `web/src/pages/ChatAgent/utils/api/plugins.ts:288` |
| POST | `/plugins/{name}/update` | 保留 | — | `web/src/pages/ChatAgent/utils/api/plugins.ts:251` |
| POST | `/plugins/{name}/update/upload` | 保留 | — | `web/src/pages/ChatAgent/utils/api/plugins.ts:267` |
| POST | `/plugins/upload` | 保留 | — | `web/src/pages/ChatAgent/utils/api/plugins.ts:229` |

### providers（3）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/providers/{provider}/available-models` | 保留 | 模型目录与密钥测试 | `web/src/api/model.ts:349` |
| GET | `/providers/{provider}/models` | 保留 | 模型目录与密钥测试 | `web/src/api/model.ts:358` |
| POST | `/providers/custom/models` | 保留 | 模型目录与密钥测试 | `web/src/api/model.ts:389` |

### public（7）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/public/shared/{share_token}` | 保留 | — | `web/src/pages/SharedChat/api.ts:130` |
| GET | `/public/shared/{share_token}/files` | 保留 | — | `web/src/pages/SharedChat/api.ts:256` |
| GET | `/public/shared/{share_token}/files/download` | 保留 | 文件读写与分片上传 | `web/src/pages/SharedChat/api.ts:302` |
| GET | `/public/shared/{share_token}/files/read` | 保留 | 文件读写与分片上传 | `web/src/pages/SharedChat/api.ts:292` |
| POST | `/public/shared/{share_token}/files/resolve` | 保留 | 文件读写与分片上传 | `web/src/pages/SharedChat/api.ts:272` |
| GET | `/public/shared/{share_token}/files/serve/{path:path}` | 保留 | — | `web/src/pages/SharedChat/api.ts:168` |
| GET | `/public/shared/{share_token}/replay` | 保留 | — | `web/src/pages/SharedChat/api.ts:208` |

### research（1）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/research/quarter/{symbol}` | 保留 | 行情/研究面板 | `web/src/pages/Research/quarterData.ts:49` |

### rooms（9）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/rooms` | 保留 | 已确认需要 | `web/src/api/rooms.ts:155` |
| POST | `/rooms` | 保留 | 已确认需要 | `web/src/api/rooms.ts:167` |
| GET | `/rooms/{room_id}` | 保留 | 已确认需要 | `web/src/api/rooms.ts:162` |
| PATCH | `/rooms/{room_id}` | 保留 | 已确认需要 | `web/src/api/rooms.ts:174` |
| GET | `/rooms/{room_id}/log` | 保留 | 已确认需要 | `web/src/api/rooms.ts:215` |
| POST | `/rooms/{room_id}/members` | 保留 | 已确认需要 | `web/src/api/rooms.ts:183` |
| DELETE | `/rooms/{room_id}/members/{bot_id}` | 保留 | 已确认需要 | `web/src/api/rooms.ts:194` |
| POST | `/rooms/{room_id}/messages` | 保留 | 已确认需要 | `web/src/api/rooms.ts:202` |
| GET | `/rooms/{room_id}/stream` | 保留 | 已确认需要 | `web/src/api/rooms.ts:262` |

### sec-proxy（1）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/sec-proxy/document` | 保留 | 行情/研究面板 | `web/src/pages/ChatAgent/components/charts/SecFilingViewer.tsx:13` |

### share-links（1）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/share-links/{code}` | 保留 | 对外分享 | `web/src/pages/ChatAgent/utils/api/shareLinks.ts:23` |

### skills（7）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/skills` | 保留 | 工作区技能开关 | `web/src/pages/ChatAgent/utils/api/skills.ts:58` |
| POST | `/skills` | 保留 | 工作区技能开关 | `web/src/pages/ChatAgent/utils/api/skills.ts:100` |
| DELETE | `/skills/{name}` | 保留 | 工作区技能开关 | `web/src/pages/ChatAgent/utils/api/skills.ts:131` |
| PATCH | `/skills/{name}` | 保留 | 工作区技能开关 | `web/src/pages/ChatAgent/utils/api/skills.ts:111` |
| GET | `/skills/{name}/content` | 保留 | 工作区技能开关 | `web/src/pages/ChatAgent/utils/api/skills.ts:158` |
| POST | `/skills/{name}/move` | 暂缓 | 依赖 computer 迁移，v1 不做 | `web/src/pages/ChatAgent/utils/api/skills.ts:87` |
| GET | `/skills/limits` | 保留 | 工作区技能开关 | `web/src/pages/ChatAgent/utils/api/skills.ts:75` |

### subagents（3）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/subagents` | 保留 | 已确认需要 | `web/src/pages/ChatAgent/utils/api/subagents.ts:191` |
| DELETE | `/subagents/{name:path}` | 保留 | 已确认需要 | `web/src/pages/ChatAgent/utils/api/subagents.ts:209` |
| PUT | `/subagents/{name:path}` | 保留 | 已确认需要 | `web/src/pages/ChatAgent/utils/api/subagents.ts:197` |

### threads（32）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/threads` | 保留 | 线程 CRUD | `web/src/pages/ChatAgent/utils/api/threads.ts:157` |
| POST | `/threads` | 保留 | 线程 CRUD | `web/src/pages/ChatAgent/utils/api/threads.ts:68` |
| DELETE | `/threads/{thread_id}` | 保留 | 线程 CRUD | `web/src/pages/ChatAgent/utils/api/threads.ts:180` |
| GET | `/threads/{thread_id}` | 保留 | 线程 CRUD | `web/src/pages/ChatAgent/utils/api/threads.ts:79` |
| PATCH | `/threads/{thread_id}` | 保留 | 线程 CRUD | `web/src/pages/ChatAgent/utils/api/threads.ts:209` |
| POST | `/threads/{thread_id}/cancel` | 替换 | → POST /v1/threads/{id}/turns/{tid}/interrupt | `web/src/pages/ChatAgent/utils/api/messages.ts:242` |
| GET | `/threads/{thread_id}/commands` | 保留 | 线程 CRUD | `web/src/pages/ChatAgent/utils/api/threads.ts:125` |
| POST | `/threads/{thread_id}/commands/{command_id}/stop` | 保留 | 线程 CRUD | `web/src/pages/ChatAgent/utils/api/threads.ts:133` |
| DELETE | `/threads/{thread_id}/feedback` | 保留 | 产品功能，路径不变 | `web/src/pages/ChatAgent/utils/api/feedback.ts:25` |
| GET | `/threads/{thread_id}/feedback` | 保留 | 产品功能，路径不变 | `web/src/pages/ChatAgent/utils/api/feedback.ts:32` |
| POST | `/threads/{thread_id}/feedback` | 保留 | 产品功能，路径不变 | `web/src/pages/ChatAgent/utils/api/feedback.ts:14` |
| GET | `/threads/{thread_id}/market-watch` | 保留 | 产品功能，路径不变 | `web/src/pages/ChatAgent/utils/api/threads.ts:96` |
| POST | `/threads/{thread_id}/messages` | 替换 | → POST /v1/threads/{id}/turns | `web/src/pages/ChatAgent/utils/api/messages.ts:172` |
| GET | `/threads/{thread_id}/messages/stream` | 替换 | → GET /v1/threads/{id}/events（SSE + Last-Event-ID） | `web/src/pages/ChatAgent/utils/api/messages.ts:665` |
| POST | `/threads/{thread_id}/offload` | 简化 | 合并进 POST /v1/threads/{id}/compact | `web/src/pages/ChatAgent/utils/api/threads.ts:294` |
| POST | `/threads/{thread_id}/retry` | 替换 | → POST /v1/threads/{id}/turns（新 turn，retry_of 字段） | `web/src/pages/ChatAgent/utils/api/messages.ts:211` |
| POST | `/threads/{thread_id}/seen` | 保留 | 产品功能，路径不变 | `web/src/lib/threadLifecycle/seen.ts:44` |
| GET | `/threads/{thread_id}/share` | 保留 | 产品功能，路径不变 | `web/src/pages/ChatAgent/utils/api/threads.ts:262` |
| POST | `/threads/{thread_id}/share` | 保留 | 产品功能，路径不变 | `web/src/pages/ChatAgent/utils/api/threads.ts:276` |
| GET | `/threads/{thread_id}/status` | 保留 | 线程 CRUD | `web/src/pages/ChatAgent/utils/api/messages.ts:356` |
| GET | `/threads/{thread_id}/stream` | 替换 | → 同上，mux 不再需要 | `web/src/pages/ChatAgent/utils/api/messages.ts:710` |
| POST | `/threads/{thread_id}/summarize` | 简化 | 合并进 POST /v1/threads/{id}/compact | `web/src/pages/ChatAgent/utils/api/threads.ts:288` |
| POST | `/threads/{thread_id}/tasks/{task_id}/cancel` | 替换 | → POST /v1/threads/{id}/turns/{tid}/interrupt | `web/src/pages/ChatAgent/utils/api/messages.ts:826` |
| GET | `/threads/{thread_id}/tasks/{task_id}/history` | 替换 | → 子代理 = 独立 thread，走同一事件流 | `web/src/pages/ChatAgent/utils/api/messages.ts:815` |
| POST | `/threads/{thread_id}/tasks/{task_id}/messages` | 替换 | → 子代理 = 独立 thread，走同一事件流 | `web/src/pages/ChatAgent/utils/api/messages.ts:767` |
| GET | `/threads/{thread_id}/tasks/{task_id}/status` | 替换 | → 子代理 = 独立 thread，走同一事件流 | `web/src/pages/ChatAgent/utils/api/messages.ts:797` |
| GET | `/threads/{thread_id}/turns` | 替换 | → GET /v1/threads/{id}（Turn[]） | `web/src/pages/ChatAgent/utils/api/messages.ts:681` |
| GET | `/threads/{thread_id}/wakeups` | 保留 | 定时唤醒是产品功能，不随会话协议改动 | `web/src/pages/ChatAgent/utils/api/threads.ts:104` |
| POST | `/threads/{thread_id}/wakeups/cancel` | 保留 | 定时唤醒是产品功能，不随会话协议改动 | `web/src/pages/ChatAgent/utils/api/threads.ts:117` |
| GET | `/threads/{thread_id}/watch` | 替换 | → 同一事件流 | `web/src/pages/ChatAgent/utils/api/messages.ts:530` |
| GET | `/threads/dispatches/liveness` | 保留 | 线程 CRUD | `web/src/pages/ChatAgent/utils/api/messages.ts:455` |
| POST | `/threads/messages` | 替换 | → POST /v1/threads | `web/src/pages/ChatAgent/utils/api/messages.ts:171` |

### users（25）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| POST | `/users` | 保留 | — | `web/src/pages/Dashboard/utils/api.ts:256` |
| GET | `/users/me` | 保留 | — | `web/src/pages/Dashboard/utils/api.ts:261` |
| PUT | `/users/me` | 保留 | — | `web/src/pages/Dashboard/utils/api.ts:277` |
| GET | `/users/me/api-keys` | 保留 | — | `web/src/api/model.ts:248` |
| PUT | `/users/me/api-keys` | 保留 | — | `web/src/api/model.ts:253` |
| DELETE | `/users/me/api-keys/{provider}` | 保留 | — | `web/src/api/model.ts:258` |
| POST | `/users/me/avatar` | 保留 | — | `web/src/pages/Dashboard/utils/api.ts:313` |
| GET | `/users/me/portfolio` | 保留 | — | `web/src/pages/Dashboard/utils/portfolio.ts:29` |
| POST | `/users/me/portfolio` | 保留 | — | `web/src/pages/Dashboard/utils/portfolio.ts:35` |
| DELETE | `/users/me/portfolio/{holding_id}` | 保留 | — | `web/src/pages/Dashboard/utils/portfolio.ts:58` |
| PUT | `/users/me/portfolio/{holding_id}` | 保留 | — | `web/src/pages/Dashboard/utils/portfolio.ts:51` |
| DELETE | `/users/me/preferences` | 保留 | — | `web/src/pages/Dashboard/utils/api.ts:305` |
| GET | `/users/me/preferences` | 保留 | — | `web/src/pages/Dashboard/utils/api.ts:267` |
| PUT | `/users/me/preferences` | 保留 | — | `web/src/pages/Dashboard/utils/api.ts:294` |
| GET | `/users/me/thread-events` | 保留 | — | `web/src/lib/threadLifecycle/feedClient.ts:49` |
| GET | `/users/me/trading-permission` | 保留 | — | `web/src/api/tradingPermission.ts:9` |
| PUT | `/users/me/trading-permission` | 保留 | — | `web/src/api/tradingPermission.ts:14` |
| GET | `/users/me/watchlists` | 保留 | — | `web/src/pages/Dashboard/utils/watchlist.ts:21` |
| POST | `/users/me/watchlists` | 保留 | — | `web/src/pages/Dashboard/utils/watchlist.ts:26` |
| DELETE | `/users/me/watchlists/{watchlist_id}` | 保留 | — | `web/src/pages/Dashboard/utils/watchlist.ts:39` |
| PUT | `/users/me/watchlists/{watchlist_id}` | 保留 | — | `web/src/pages/Dashboard/utils/watchlist.ts:32` |
| GET | `/users/me/watchlists/{watchlist_id}/items` | 保留 | — | `web/src/pages/Dashboard/utils/watchlistItems.ts:28` |
| POST | `/users/me/watchlists/{watchlist_id}/items` | 保留 | — | `web/src/pages/Dashboard/utils/watchlistItems.ts:37` |
| DELETE | `/users/me/watchlists/{watchlist_id}/items/{item_id}` | 保留 | — | `web/src/pages/Dashboard/utils/watchlistItems.ts:65` |
| PUT | `/users/me/watchlists/{watchlist_id}/items/{item_id}` | 保留 | — | `web/src/pages/Dashboard/utils/watchlistItems.ts:56` |

### wechat（5）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/wechat/qr-status` | 保留 | 已确认需要 | `web/src/pages/Settings/panels/WeChatTab.tsx:85` |
| GET | `/wechat/qrcode` | 保留 | 已确认需要 | `web/src/pages/Settings/panels/WeChatTab.tsx:76` |
| GET | `/wechat/recent` | 保留 | 已确认需要 | `web/src/pages/Settings/panels/WeChatTab.tsx:55` |
| GET | `/wechat/status` | 保留 | 已确认需要 | `web/src/pages/Settings/panels/WeChatTab.tsx:43` |
| POST | `/wechat/unbind` | 保留 | 已确认需要 | `web/src/pages/Settings/panels/WeChatTab.tsx:130` |

### workspaces（55）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/workspaces` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/ChatAgent/utils/api/workspaces.ts:29` |
| POST | `/workspaces` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/ChatAgent/utils/api/workspaces.ts:43` |
| DELETE | `/workspaces/{workspace_id}` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/ChatAgent/utils/api/workspaces.ts:55` |
| GET | `/workspaces/{workspace_id}` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/ChatAgent/utils/api/workspaces.ts:61` |
| PUT | `/workspaces/{workspace_id}` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/ChatAgent/utils/api/workspaces.ts:76` |
| GET | `/workspaces/{workspace_id}/artifacts` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/ChatAgent/utils/api/artifacts.ts:40` |
| POST | `/workspaces/{workspace_id}/artifacts` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/ChatAgent/utils/api/artifacts.ts:46` |
| GET | `/workspaces/{workspace_id}/chart-annotations` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/MarketView/hooks/useChartAnnotationSync.ts:48` |
| POST | `/workspaces/{workspace_id}/duplicate` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/ChatAgent/utils/api/workspaces.ts:103` |
| GET | `/workspaces/{workspace_id}/events` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/ChatAgent/utils/api/workspaces.ts:245` |
| POST | `/workspaces/{workspace_id}/file-grant` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/ChatAgent/utils/api/shareLinks.ts:44` |
| DELETE | `/workspaces/{workspace_id}/files` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/ChatAgent/utils/api/files.ts:297` |
| GET | `/workspaces/{workspace_id}/files` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/ChatAgent/utils/api/messages.ts:841` |
| POST | `/workspaces/{workspace_id}/files/backup` | 暂缓 | 文件备份/恢复，v1 不做；远端 provider 返回 501 `workspace_backup_unsupported`（#174 沙箱权威） | `web/src/pages/ChatAgent/utils/api/files.ts:258` |
| GET | `/workspaces/{workspace_id}/files/backup-status` | 暂缓 | 文件备份/恢复，v1 不做；远端 provider 返回 501 `workspace_backup_unsupported` | `web/src/pages/ChatAgent/utils/api/files.ts:264` |
| GET | `/workspaces/{workspace_id}/files/download` | 保留 | 文件读写与分片上传 | `web/src/pages/ChatAgent/utils/api/files.ts:51` |
| GET | `/workspaces/{workspace_id}/files/download-url` | 保留 | 文件读写与分片上传 | `web/src/pages/ChatAgent/utils/api/files.ts:228` |
| GET | `/workspaces/{workspace_id}/files/read` | 保留 | 文件读写与分片上传 | `web/src/pages/ChatAgent/utils/api/files.ts:34` |
| POST | `/workspaces/{workspace_id}/files/resolve` | 保留 | 文件读写与分片上传 | `web/src/pages/ChatAgent/utils/api/files.ts:21` |
| POST | `/workspaces/{workspace_id}/files/restore-choice` | 暂缓 | 文件备份/恢复，v1 不做；远端 provider 返回 501 `workspace_backup_unsupported` | `web/src/pages/ChatAgent/utils/api/workspaces.ts:182` |
| POST | `/workspaces/{workspace_id}/files/upload` | 保留 | 文件读写与分片上传 | `web/src/pages/ChatAgent/utils/api/files.ts:317` |
| POST | `/workspaces/{workspace_id}/files/uploads` | 保留 | 文件读写与分片上传 | `web/src/pages/ChatAgent/utils/api/files.ts:372` |
| DELETE | `/workspaces/{workspace_id}/files/uploads/{upload_id}` | 保留 | 文件读写与分片上传 | `web/src/pages/ChatAgent/utils/api/files.ts:403` |
| GET | `/workspaces/{workspace_id}/files/uploads/{upload_id}` | 保留 | 文件读写与分片上传 | `web/src/pages/ChatAgent/utils/api/files.ts:396` |
| POST | `/workspaces/{workspace_id}/files/uploads/{upload_id}/complete` | 保留 | 文件读写与分片上传 | `web/src/pages/ChatAgent/utils/api/files.ts:388` |
| POST | `/workspaces/{workspace_id}/files/uploads/{upload_id}/parts` | 保留 | 文件读写与分片上传 | `web/src/pages/ChatAgent/utils/api/files.ts:380` |
| PUT | `/workspaces/{workspace_id}/files/write` | 保留 | 文件读写与分片上传 | `web/src/pages/ChatAgent/utils/api/files.ts:276` |
| GET | `/workspaces/{workspace_id}/mcp/servers` | 保留 | 工作区级 / 用户级 MCP | `web/src/pages/ChatAgent/utils/api/mcp.ts:392` |
| POST | `/workspaces/{workspace_id}/mcp/servers` | 保留 | 工作区级 / 用户级 MCP | `web/src/pages/ChatAgent/utils/api/mcp.ts:415` |
| PUT | `/workspaces/{workspace_id}/mcp/servers/{name}` | 保留 | 工作区级 / 用户级 MCP | `web/src/pages/ChatAgent/utils/api/mcp.ts:429` |
| POST | `/workspaces/{workspace_id}/mcp/servers/{name}/discover` | 保留 | 工作区级 / 用户级 MCP | `web/src/pages/ChatAgent/utils/api/mcp.ts:452` |
| PATCH | `/workspaces/{workspace_id}/mcp/servers/{name}/enabled` | 保留 | 工作区级 / 用户级 MCP | `web/src/pages/ChatAgent/utils/api/mcp.ts:441` |
| POST | `/workspaces/{workspace_id}/mcp/servers/import` | 保留 | 工作区级 / 用户级 MCP | `web/src/pages/ChatAgent/utils/api/mcp.ts:629` |
| GET | `/workspaces/{workspace_id}/move` | 暂缓 | 依赖 computer 迁移，v1 不做 | `web/src/pages/ChatAgent/utils/api/workspaces.ts:138` |
| POST | `/workspaces/{workspace_id}/move` | 暂缓 | 依赖 computer 迁移，v1 不做 | `web/src/pages/ChatAgent/utils/api/workspaces.ts:128` |
| POST | `/workspaces/{workspace_id}/move/cancel` | 替换 | → POST /v1/threads/{id}/turns/{tid}/interrupt | `web/src/pages/ChatAgent/utils/api/workspaces.ts:151` |
| POST | `/workspaces/{workspace_id}/refresh` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/ChatAgent/utils/api/sandbox.ts:19` |
| POST | `/workspaces/{workspace_id}/sandbox/browser-control` | 保留 | 沙箱能力探测与浏览器 | `web/src/pages/ChatAgent/utils/api/sandbox.ts:93` |
| POST | `/workspaces/{workspace_id}/sandbox/browser-navigate` | 保留 | 沙箱能力探测与浏览器 | `web/src/pages/ChatAgent/utils/api/sandbox.ts:121` |
| POST | `/workspaces/{workspace_id}/sandbox/browser-view` | 保留 | 沙箱能力探测与浏览器 | `web/src/pages/ChatAgent/utils/api/sandbox.ts:65` |
| POST | `/workspaces/{workspace_id}/sandbox/packages` | 保留 | 沙箱能力探测与浏览器 | `web/src/pages/ChatAgent/utils/api/sandbox.ts:14` |
| POST | `/workspaces/{workspace_id}/sandbox/preview-health` | 保留 | 沙箱能力探测与浏览器 | `web/src/pages/ChatAgent/utils/api/sandbox.ts:157` |
| POST | `/workspaces/{workspace_id}/sandbox/preview-url` | 保留 | 沙箱能力探测与浏览器 | `web/src/pages/ChatAgent/utils/api/sandbox.ts:24` |
| GET | `/workspaces/{workspace_id}/sandbox/stats` | 保留 | 沙箱能力探测与浏览器 | `web/src/pages/ChatAgent/utils/api/sandbox.ts:9` |
| GET | `/workspaces/{workspace_id}/share-links` | 保留 | 对外分享 | `web/src/pages/ChatAgent/utils/api/shareLinks.ts:39` |
| POST | `/workspaces/{workspace_id}/share-links` | 保留 | 对外分享 | `web/src/pages/ChatAgent/utils/api/shareLinks.ts:17` |
| PATCH | `/workspaces/{workspace_id}/share-links/{code}` | 保留 | 对外分享 | `web/src/pages/ChatAgent/utils/api/shareLinks.ts:34` |
| POST | `/workspaces/{workspace_id}/skills` | 保留 | 工作区技能开关 | `web/src/pages/ChatAgent/utils/api/skills.ts:172` |
| DELETE | `/workspaces/{workspace_id}/skills/{name}` | 保留 | 工作区技能开关 | `web/src/pages/ChatAgent/utils/api/skills.ts:211` |
| PATCH | `/workspaces/{workspace_id}/skills/{name}` | 保留 | 工作区技能开关 | `web/src/pages/ChatAgent/utils/api/skills.ts:187` |
| POST | `/workspaces/{workspace_id}/start` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/ChatAgent/components/SandboxSettingsPanel.tsx:105` |
| POST | `/workspaces/{workspace_id}/stop` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/ChatAgent/components/SandboxSettingsPanel.tsx:105` |
| POST | `/workspaces/home` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/ChatAgent/utils/api/workspaces.ts:70` |
| GET | `/workspaces/quota` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/ChatAgent/utils/api/workspaces.ts:194` |
| POST | `/workspaces/reorder` | 保留 | 工作区 CRUD / 启停 | `web/src/pages/ChatAgent/utils/api/workspaces.ts:82` |

### ws（3）

| 方法 | 路径 | 决策 | 说明 | 调用点 |
|---|---|---|---|---|
| GET | `/ws/v1/computers/{computer_id}/desktop` | 保留 | WebSocket 通道（桌面 / 行情） | `web/src/pages/Computers/useDesktopSession.ts:123` |
| GET | `/ws/v1/market-data/aggregates/{market}` | 保留 | WebSocket 通道（桌面 / 行情） | `web/src/pages/MarketView/utils/api.ts:29` |
| GET | `/ws/v1/market-data/status` | 保留 | WebSocket 通道（桌面 / 行情） | `web/src/pages/MarketView/hooks/useMarketDataWS.ts:250` |

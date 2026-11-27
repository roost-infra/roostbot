# 前端接口缺口（探针实测）

> 由 `apps/web/scripts/api-gap-probe.mjs` 用系统 Chrome 走主要页面采集，
> 覆盖 dashboard / home / chat / automations / plugins / computers / settings / store / research。
> 每次对齐后重跑即可看到变化。

## 失败清单（按出现次数）

| 次数 | 调用 |
|---|---|
| 8 | `GET /api/v1/news -> 503` |
| 6 | `GET /api/v1/users/me/watchlists/default/items -> 404` |
| 3 | `GET /api/v1/oauth/claude/status -> 503` |
| 3 | `GET /api/v1/oauth/codex/status -> 503` |
| 3 | `GET /api/v1/oauth/grok/status -> 503` |
| 2 | `GET /api/v1/market-data/intraday/indexes/000001.SH -> 503` |
| 2 | `GET /api/v1/market-data/intraday/indexes/000300.SH -> 503` |
| 2 | `GET /api/v1/market-data/intraday/indexes/000688.SH -> 503` |
| 2 | `GET /api/v1/market-data/intraday/indexes/399001.SZ -> 503` |
| 2 | `GET /api/v1/market-data/intraday/indexes/399006.SZ -> 503` |
| 2 | `GET /api/v1/market-data/market-status -> 503` |
| 2 | `GET /api/v1/market-data/snapshots/indexes -> 503` |
| 2 | `GET /ws/v1/market-data/status -> 404` |
| 2 | `GET /api/v1/connected-apps -> 503` |
| 2 | `GET /api/v1/threads/01a21dba-3a2c-73c2-affa-e136f329e36e/share -> 404` |
| 2 | `GET /api/v1/mcp/brokerages -> 404` |
| 2 | `GET /api/v1/mcp/vault/secrets -> 400` |
| 2 | `GET /api/v1/market/bots -> 503` |
| 1 | `GET /api/v1/threads/01a21dba-3a2c-73c2-affa-e136f329e36e/commands -> 404` |
| 1 | `GET /api/v1/research/quarter/NVDA -> 404` |

## 分类与处理

### A. 真实缺失（后端补）

- `GET /users/me/watchlists/default/items`（404）：watchlist items 未实现；`default` 是逻辑 id
- `GET /threads/{id}/commands`（404）：斜杠命令列表未实现
- `GET /api/v1/mcp/brokerages`（404）：券商 MCP 列表未实现
- `GET /api/v1/research/quarter/{symbol}`（404）：财报研究未实现
- `GET /api/v1/mcp/vault/secrets`（400）：参数契约不一致
- `GET /threads/{id}/share`（404）：未分享时的语义（应为空而非错误）

### B. 上游未配置（前端不该调用）

- `news` / `market-data/*` / `connected-apps` / `oauth/*/status` / `market/bots`
- 处理：前端必须按 `features` 开关决定是否调用；后端保持 503（诚实）

### C. 传输层

- `/ws/v1/market-data/status`（404）：我们只有行情 WebSocket 未实现，前端应在 `market` 关闭时不连


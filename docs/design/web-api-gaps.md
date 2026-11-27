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

#### A 类处理结果（feat/be-gaps-a）

| 缺口 | 处理 |
|---|---|
| `watchlists/default/items` | **补实现**：`default` 解析成用户第一条自选（读为空数组、写时懒创建 `Default`）；item 补前端认行的 `watchlist_item_id`，`notes` 作 `note` 别名 |
| `threads/{id}/commands` | **诚实空**：探针标签写的是"斜杠命令"，但前端唯一消费者 `fetchCommands` 读的是**后台交棒命令**（`CommandRun`）；斜杠命令一直由 `/skills` 的 `command` 字段供给。本部署没有 stop/日志面，所以 200 + `{thread_id, commands: []}`（不再是 404） |
| `mcp/brokerages` | **诚实空**：`{brokerages: []}`（200）；v1 不做券商连接，前端据此隐藏区块 |
| `research/quarter/{symbol}` | **501** `research_unavailable`：页面读 `quarter.metrics`，给空对象会 TypeError；错误态才是它吃得下的形状。不伪造财报 |
| `mcp/vault/secrets` 400 | **修参数契约**：`?workspace_id=` 改可选；GET 形状对齐 `{secrets, remaining_slots}`（`masked_value` = 指纹） |
| `threads/{id}/share` | **改语义**：未分享/已撤销 → 200 + `is_shared:false`（非 404）；POST 认 `{is_shared}`，`false` = 撤销；`share_url` 是页面路由 `/s/<code>` |
| `features` | `computers` 改 `on`（P2.1/P2.2 已落地）；新增 `market`（默认 `off`）供前端门禁行情调用 |

### B. 上游未配置（前端不该调用）

- `news` / `market-data/*` / `connected-apps` / `oauth/*/status` / `market/bots`
- 处理：前端必须按 `features` 开关决定是否调用；后端保持 503（诚实）

### C. 传输层

- `/ws/v1/market-data/status`（404）：我们只有行情 WebSocket 未实现，前端应在 `market` 关闭时不连


## 第二轮实测（BE 缺口批次合并后）

- 失败种类：**20 → 15**

### 已消失

- `GET /api/v1/mcp/brokerages -> 404`
- `GET /api/v1/mcp/vault/secrets -> 400`
- `GET /api/v1/research/quarter/NVDA -> 404`
- `GET /api/v1/threads/01a21dba-3a2c-73c2-affa-e136f329e36e/commands -> 404`
- `GET /api/v1/threads/01a21dba-3a2c-73c2-affa-e136f329e36e/share -> 404`
- `GET /api/v1/users/me/watchlists/default/items -> 404`

### 仍在（全部是 B/C 类：上游未配置 / 无 WebSocket）

- `GET /api/v1/news -> 503`（8 次）
- `GET /api/v1/oauth/claude/status -> 503`（3 次）
- `GET /api/v1/oauth/codex/status -> 503`（3 次）
- `GET /api/v1/oauth/grok/status -> 503`（3 次）
- `GET /api/v1/market-data/intraday/indexes/000001.SH -> 503`（2 次）
- `GET /api/v1/market-data/intraday/indexes/000300.SH -> 503`（2 次）
- `GET /api/v1/market-data/intraday/indexes/000688.SH -> 503`（2 次）
- `GET /api/v1/market-data/intraday/indexes/399001.SZ -> 503`（2 次）
- `GET /api/v1/market-data/intraday/indexes/399006.SZ -> 503`（2 次）
- `GET /api/v1/market-data/market-status -> 503`（2 次）
- `GET /api/v1/market-data/snapshots/indexes -> 503`（2 次）
- `GET /ws/v1/market-data/status -> 404`（2 次）
- `GET /api/v1/connected-apps -> 503`（2 次）
- `GET /api/v1/market/bots -> 503`（2 次）
- `GET /api/v1/research/quarter/NVDA -> 501`（1 次）

A 类处理结果：watchlists items / commands / brokerages / vault secrets / share 全部 200；
research/quarter 由 404 改为 **501 `research_unavailable`**（页面走错误态，不伪造财报）。

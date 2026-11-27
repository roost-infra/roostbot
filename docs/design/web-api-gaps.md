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
| `threads/{id}/commands` | ~~诚实空~~ → **本轮换成真实现**：读 `command_jobs` 账本，见 `docs/contracts/thread-commands.md` |
| `mcp/brokerages` | ~~诚实空~~ → **本轮 501 `brokerages_unsupported`**（空列表等于说"你没连券商"，是撒谎）；`features.brokerages` 恒 false |
| `research/quarter/{symbol}` | ~~501~~ → **本轮真转发**：与 `/market-data/*` 同一条代理链路（未配置 503、上游 404 透传、原样 JSON） |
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
**本轮（第三轮）已把 commands / brokerages / research 的占位换成真实现或明确的
501，见下一节。**

## 第三轮（feat/real-impls：把占位 / 空返回换成真实现）

上一轮四处"诚实占位"里，三处有了真正的数据源，一处确认是**非目标**：

| 接口 | 上一轮 | 本轮 |
|---|---|---|
| `GET /threads/{id}/commands` | 200 + `commands: []` | **真列表**：读 `command_jobs` 账本（新的在前、`?limit=`），字段按前端 `CommandRun` 映射；新增 `GET …/commands/{command_id}` 回 stdout/stderr 尾部与退出码 |
| `POST …/commands/{command_id}/stop` | 未实现（404） | **501 `command_stop_unsupported`**：`roostbot-exec` 没有 kill API，交棒后的进程不在本进程里；不假装 killed |
| `GET /research/quarter/{symbol}` | 501 `research_unavailable` | **真转发**：`Shape::Raw` 透传上游 JSON（页面读 `quarter.metrics`，不套信封），TTL 5 分钟；未配置 503 `market_unconfigured`、上游 4xx 原状态码 |
| `GET /mcp/brokerages` | 200 + `{brokerages: []}` | **501 `brokerages_unsupported`**：v1 明确不做券商；`features.brokerages` 恒 false，前端隐藏入口 |

`features` 同时改成**能力驱动**：静态 `enabled` 只表示"代码已实现"，最终
`enabled = 静态（或用户覆盖） && capability_ok`。`market` / `news` / `marketplace` /
`research` 都看 `ROOSTBOT_MARKET_BASE_URL`（没配 → false，配了 → true），
`brokerages` 的能力位恒 false。同一份代码在有上游的部署显示入口、没有上游的
部署隐藏入口，不需要改代码。

至此剩下的 503 只来自**未配置的上游**（`news` / `market-data/*` /
`connected-apps` / `oauth/*/status` / `market/bots`），它们是 B 类：前端按
`features` 开关决定不发；后端保持 503 是诚实的。

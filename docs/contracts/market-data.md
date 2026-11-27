# 行情 / 新闻：外部代理 + 缓存（批次 8a）

> 决定（产品口径）：**本服务不自建行情库**。行情、新闻、bot 市场都只是
> 「转发上游 → 缓存最近一次响应 → 上游故障时降级」的代理层；数据事实永远在上游。
>
> **更新（原生数据源）**：`/api/v1/market-data/*` 的读接口在未配置
> `ROOSTBOT_MARKET_BASE_URL` 时会走内置的东方财富数据源（除非
> `ROOSTBOT_MARKET_DISABLED=1`）；`news` / `market` / `research` 与
> `overview` / `analyst-data` 仍只来自上游，未配置时照旧 503。
> 数据源优先级、secid 映射、单位换算、TTL 与降级见
> [`docs/design/market-data.md`](../design/market-data.md)。

---

## 1. 配置

| 环境变量 | 含义 |
|---|---|
| `ROOSTBOT_MARKET_BASE_URL` | 行情 / 新闻 / bot 市场 / 财报研究的上游基地址（`http(s)://` 绝对地址） |
| `ROOSTBOT_MARKET_DISABLED` | `1` = 关闭原生东方财富数据源（未配上游时 `market-data` 回到 503） |
| `ROOSTBOT_MARKET_NO_PROXY` | `1` = 行情请求忽略环境代理，直连东方财富 |

- 未配置上游且原生被禁用时，**所有** `/api/v1/market-data/*`、`/api/v1/market/*`、
  `/api/v1/news*`、`/api/v1/research/quarter/*` 数据接口返回 **503**：

  ```json
  { "detail": { "code": "market_unconfigured", "message": "未配置行情上游（ROOSTBOT_MARKET_BASE_URL）" } }
  ```

  不返回空数组、不返回 `null`、不伪造数据——前端可以据此显示"行情未配置"，
  而不是把空列表误当成"今天没有行情"。
- 上游路径 = `基地址 + 本服务收到的完整路径`。例如本服务
  `GET /api/v1/market-data/snapshots/stocks?symbols=600519.SH` 会转发到
  `{BASE}/api/v1/market-data/snapshots/stocks?symbols=600519.SH`。
  因此上游需要暴露同名路径；基地址可以带自己的路径前缀。
- query string **原样透传**；路径参数在拼接前按 RFC 3986 重新编码。
- 只有 `/api/v1/market/*` 的私有接口（install / me/installs）把客户端的
  `Authorization` 透传给上游；公开行情与新闻不转发用户凭据。

## 2. 响应信封

所有**数据**响应统一为（`/research/quarter/{symbol}` 例外，见 §2.1）：

```json
{
  "data":  { "...上游原始 JSON..." },
  "as_of": "2026-11-27T01:02:03.000Z",
  "stale": false,
  "source": "upstream"
}
```

| 字段 | 语义 |
|---|---|
| `data` | 上游原始 JSON，原样保存、原样返回（不重排字段、不做单位换算） |
| `as_of` | **数据时间**，RFC 3339（UTC、毫秒、`Z`）。上游响应里有 `as_of` 就用它；没有就用收到响应的时间 |
| `stale` | `true` 表示这是过期的缓存数据（降级返回）；`false` 表示新鲜 |
| `source` | `upstream` / `cache` / `stale_cache`，用于观测缓存命中 |

`as_of` 是**有效性的一部分**：没有 `as_of` 的响应不被当作有效数据。
错误响应（4xx / 5xx）不走信封，形状仍是 `{"detail": …}`。


### 2.1 例外：`/research/quarter/{symbol}` 原样透传

财报研究页（`apps/web/src/pages/Research/quarterData.ts`）直接读
`quarter.metrics` / `quarter.selected`，不认 `{data, …}` 信封。所以这一条用
`Shape::Raw`：**上游 JSON 原样返回**，缓存 / 429 退避 / stale 降级照旧；降级只体现
在 `Warning: 110` 响应头，不往上游对象里加字段（那会改形状）。
未配置上游仍是 503 `market_unconfigured`；上游 4xx（例如 404）原状态码透传。
缓存 TTL 5 分钟（`ttl::FUNDAMENTAL`）。

## 3. 缓存与 TTL

缓存表（迁移 `0012_market_data.sql`）：

```sql
create table market_cache (
    key        text primary key,
    payload    jsonb not null,
    as_of      timestamptz not null,
    expires_at timestamptz not null
);
```

- `key` = `METHOD path?sorted-query#sha256(body)`。query 先排序，避免同一筛选
  因参数顺序不同而各缓存一份；`POST /stocks/names` 这类"读语义的 POST"
  把请求体摘要并入 key。
- 同一 key 只保留最新一次响应（`on conflict (key) do update`）。
- **命中且未过期 → 直接返回，不访问上游**。
- TTL（`crates/roostbot-api/src/market/mod.rs` 的 `ttl` 模块）：

  | 接口 | TTL |
  |---|---|
  | 快照 / 实时报价 | 5s |
  | 盘中形态 / 搜索 / K 线 | 30s |
  | 日线 | 60s |
  | 市场状态 | 15s |
  | 概览 / 分析师数据 / 新闻详情 | 300s |
  | 股票名称 | 1h |
  | 新闻列表 | 60s |
  | bot 市场列表 / 详情 | 300s |
  | `market/me/installs`、install | 不缓存（按用户隔离 / 写操作） |

- 缓存是**派生数据**：删掉任何一行只会多一次上游请求，不影响正确性。

## 4. 过期语义：带 `stale` 返回旧数据（而不是 502）

过期条目**不删除**。当下游缓存过期、且上游失败（超时 / 网络错误 / 5xx / 非 JSON）时：

- 有旧数据 → **200** + `stale: true` + 原始 `as_of` + `Warning: 110 - "Response is stale"`；
- 没有旧数据 → 上报错（502 `upstream_unavailable` / `upstream_invalid`）。

这是本批次明确的选择：行情是"时效性数据"，但**带数据时间的旧值**比一个 502
更有用，且不会把旧数据伪装成新数据。`as_of` 永远保留原始数据时间。
`source: "stale_cache"` 让调用方可以区分"刚拿到的新数据"与"降级旧数据"。

已知取舍：降级数据没有硬性年龄上限（`as_of` 本身已经暴露年龄）。如果未来需要
"过期超过 N 分钟就拒绝"，在代理层加一个 `max_stale_age` 检查即可，不需要改表。

## 5. 限流与退避

- 上游返回 **429** 时，读取 `Retry-After`（秒；缺失时默认 10s），写入本实例的
  上游健康度并进入**退避窗口**。
- 窗口内不再请求上游：
  - 有 stale 缓存 → 200 + `stale: true` + `Retry-After` 响应头；
  - 没有缓存 → **429** `upstream_rate_limited` + `Retry-After` 响应头 + `retry_after_secs`。
- 不做自动重试、不做固定间隔轮询：重试是客户端的责任，服务端只负责"别继续打"。
- 连接超时为 5s（`UPSTREAM_TIMEOUT`），避免行情请求把 HTTP 连接吊住。

## 6. `GET /api/v1/market-data/status`

**不代理、不缓存**：只回显本实例最近观察到的上游状态，供前端/运维判断降级原因。

```json
{
  "configured": true,
  "upstream": "ok",                 // ok | degraded | down
  "consecutive_failures": 0,
  "last_status": 200,               // 上游 HTTP 状态；网络错误为 null
  "last_error": null,
  "retry_after_secs": null,
  "cooldown_until": null,           // 退避截止（RFC 3339）；没有退避为 null
  "last_success_at": "2026-11-27T01:00:00.000Z",
  "last_failure_at": null,
  "as_of": "2026-11-27T01:02:03.000Z"
}
```

状态机：

| 情况 | `upstream` |
|---|---|
| 未配置 `ROOSTBOT_MARKET_BASE_URL` | `down`（`configured: false`） |
| 最近一次成功 | `ok`（连续失败清零、退避解除） |
| 连续失败 1–2 次，或上游要求退避 | `degraded` |
| 连续失败 ≥ 3 次 | `down` |

健康度**按实例保存在进程内**（不落库）：多副本时每台机器报告"我自己最近看到的
上游"，不做分布式共识；重启后从 `ok`/0 开始。缓存是跨实例共享的（Postgres）。

## 7. 不做什么

- 不自建行情库、不做 K 线聚合、不补历史数据。
- 不把上游数据落成业务表（只有 `market_cache` 这一个派生缓存）。
- 不解析新闻正文、不做 embedding / 向量检索。
- 不在代理层做重试风暴：429 只退避，不自动重放。

## 8. 相关实现

- 路由：`crates/roostbot-api/src/routes/market_data.rs`、`market.rs`、`news.rs`
- 代理：`crates/roostbot-api/src/market/{mod,proxy}.rs`
- 错误：`crates/roostbot-api/src/error/market.rs`
- 存储：`crates/roostbot-store/src/market/{mod,memory,pg}.rs`
- 仓储 / 迁移：`crates/roostbot-db/src/repo/market.rs`、`migrations/0012_market_data.sql`
- 契约测试：`apps/server/tests/market_data.rs`

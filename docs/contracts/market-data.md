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

### 2.2 例外：`/market-data/ashare/*` 聚合响应是**扁平对象**

A 股看板的聚合端点（`docs/adr/0019-ashare-dashboard-p0.md`、`docs/adr/0030-ashare-limit-pools-p1a.md`）
返回的就是前端 widget 直接读的对象：`{as_of, stale, source, …}`，**不套** `{data, …}`
信封，也没有 `count` 之外的包装层。`as_of` / `stale` / `Warning: 110` 的语义与 §2 / §4
完全一致；`stale: true` 时同样补 `Warning: 110 - "Response is stale"`。

P1-A（ADR 0030，2026-11-29）新增三条，同样扁平：

| 路径 | query | 200 形状（关键字段） |
|---|---|---|
| `GET /api/v1/market-data/ashare/limit-pools` | `kind=up\|down\|broken`（默认 `up`）、`date=YYYY-MM-DD`（缺省 = 实时） | `{as_of, stale, source, kind, date, requested_date, count, items: [池子成员]}` |
| `GET /api/v1/market-data/ashare/unusual` | `type=<逗号分隔 slug>`（默认全部 22 类）、`limit`（默认 50、上限 200） | `{as_of, stale, source, types, count, items: [{time, symbol, name, type, type_code, info}]}` |
| `GET /api/v1/market-data/ashare/sentiment` | 无 | `{as_of, stale, source, date, limit_up_count, limit_down_count, broken_count, touched_count, max_boards, board_distribution, seal_rate, promotion_rate, yesterday_limit_up_premium, losing_effect, yesterday_limit_up_count, trend}` |

`limit-pools` 的 `date` 语义是**两种模式**：

- 缺省 = 实时：走上游（非交易日回退最近交易日），把结果按响应 `date` + `kind`
  **整组替换**写穿本地历史（迁移 `0049_market_limit_pools.sql`）；`requested_date`
  是今天（Asia/Shanghai），`date` 是上游实际数据日。
- 显式给出 = **只读本地历史**（上游不提供历史日期）：未来日期 400；本地没有该
  `(date, kind)` 的行 → **404 `pool_history_unavailable`**，绝不返回空数组冒充
  "那天没有涨停"。历史响应 `source: "history"`、`as_of` = 数据日 15:00+08:00。

池子成员字段是三种 kind 的并集（缺的字段 `null`，不补 0），单位与上游一致：
金额 = 元；`change_pct` / `turnover_rate` / `amplitude` = 百分数；`seal_rate` /
`promotion_rate` / `yesterday_limit_up_premium` / `losing_effect` = 小数；
`first_seal_time` / `last_seal_time` / `time` = `HH:MM:SS`。字段全集与情绪口径
写死在 ADR 0030 §2.1 / §2.3，前端不再二次推导。

错误约定（仍只从 `roostbot-api/src/error.rs` 出口，handler 不拼状态码）：

| 场景 | 状态码 | `code` |
|---|---|---|
| kind / date / type / limit 非法 | 400 | `bad_request` |
| 显式 date 但本地无历史 | 404 | `pool_history_unavailable` |
| provider 不提供该能力（非东财源 / 未实现） | 501 | `ashare_unavailable` |
| 上游 429 / 5xx / 超时 | 429 / 502 | 沿用 §5 的 `MarketError` 出口 |
| 未配置行情源 | 503 | `market_unconfigured` |

`sentiment` 用涨停 / 跌停 / 炸板 / 昨日涨停四个实时池子计算：任一池子失败都**不返回
半套数字**（有 stale → 200 + `Warning: 110`；没有 → 502 / 429）。`trend` 来自本地
`ashare_sentiment_daily` 最近 20 个交易日（按 date 升序）；每次请求先实时算当日并
upsert 再读回，所以新部署首日只有一个点，不伪造历史。**注意 `trend` 是可选增强**：
数据库不可用时按 500 处理，不降级成空数组。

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

- 不自建通用行情库、不做 K 线聚合、不补历史数据。
- 除了 `market_cache`（派生缓存）之外，只有 **A 股池子 / 情绪的每日快照**
  （`ashare_limit_pool` / `ashare_sentiment_daily`，ADR 0030）落成业务表：
  那是上游明确不提供历史的部分（"我们自己的观测"），不是行情库；
  其余上游响应一律不落业务表。
- 不解析新闻正文、不做 embedding / 向量检索。
- 不在代理层做重试风暴：429 只退避，不自动重放。

## 8. 相关实现

- 路由：`crates/roostbot-api/src/routes/market_data.rs`、`market.rs`、`news.rs`；
  A 股聚合（含 P1-A 三条）在 `routes/market_ashare.rs`
- 代理：`crates/roostbot-api/src/market/{mod,proxy}.rs`
- 错误：`crates/roostbot-api/src/error/market.rs`
- 存储：`crates/roostbot-store/src/market/{mod,memory,pg}.rs`
- 仓储 / 迁移：`crates/roostbot-db/src/repo/market.rs`、
  `migrations/0012_market_data.sql`、`migrations/0049_market_limit_pools.sql`
- 契约测试：`apps/server/tests/market_data.rs`、`apps/server/tests/api_ashare_limit_pools.rs`

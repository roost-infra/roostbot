# 行情数据源：原生（东方财富）+ 上游代理

> 决定（本批次）：`/api/v1/market-data/*` **不再依赖 `ROOSTBOT_MARKET_BASE_URL`**。
> 没配上游时走内置的东方财富公开接口；配了上游时行为完全不变。行情仍然是
> "读外部事实"，本地只做转发 / 解析 / 短 TTL 缓存，**不自建行情库**。

---

## 1. 数据源优先级

| 条件 | 走哪里 | 谁负责缓存 / 降级 |
|---|---|---|
| `ROOSTBOT_MARKET_BASE_URL` 已配置 | 代理层 `market::proxy::forward`（行为不变） | `market_cache`（Pg / 内存） |
| 未配置，且未设 `ROOSTBOT_MARKET_DISABLED=1` | `market::native` → `roostbot_market::EastmoneyProvider` | crate 内 TTL 缓存 |
| 未配置，且 `ROOSTBOT_MARKET_DISABLED=1` | 无数据源：`503 market_unconfigured` | — |

`features.market` 的能力位 = `上游已配置 || 原生未禁用`，与上表同一判定
（`routes/features.rs` 的 `Capability::MarketQuotes`）。`news` / `marketplace` /
`research` 仍只认上游（`Capability::MarketData`）：原生没有实现这三块，
不能让前端显示一个点进去就 503 的入口。

## 2. 覆盖的路径

| 路径 | 原生实现 |
|---|---|
| `GET /snapshots/stocks`、`/snapshots/indexes` | ✅ `stock/get` 批量（并发逐 symbol） |
| `GET /snapshots/stocks/{symbol}` | ✅ 单行（契约要求直接回一行，不包 `snapshots`） |
| `GET /intraday/{stocks\|indexes}/{symbol}` | ✅ `trends2/get`（1 分钟，按 `interval` 聚合） |
| `GET /details/{stocks\|indexes}/{symbol}?limit=` | ✅ `details/get`（pushguest，逐笔成交；`limit` 默认 20、上限 100） |
| `GET /daily/{stocks\|indexes}/{symbol}` | ✅ `kline/get`（`klt=101`，按 `from`/`to` 过滤） |
| `GET /bars/{instrument}` | ✅ `kline/get`（schema → `klt`；4h 由 60m 聚合） |
| `GET /search/stocks` | ✅ `suggest/get` |
| `GET /market-status` | ✅ 由交易所时钟推算（美股 + A 股），不访问上游 |
| `GET /status` | ✅ 回显 provider 观察到的健康度 |
| `POST /stocks/names` | ✅ 复用快照（`f58`） |
| `GET /stocks/{symbol}/overview` | ✖ 仍只来自上游（503 `market_unconfigured`） |
| `GET /stocks/{symbol}/analyst-data` | ✖ 同上 |
| `GET /ashare/breadth` | ✅ 全市场 clist 聚合（涨跌/涨跌停/温度/13 桶分布，issue #157） |
| `GET /ashare/rank?field=&order=&limit=` | ✅ clist 排序（change / volume_ratio / turnover / amplitude） |
| `GET /ashare/sectors?kind=industry\|concept` | ✅ 板块 clist（板块涨跌 + 领涨股） |
| `GET /ashare/volume-surge?days=&limit=` | ✅ 快照 + 日线均量（放量倍数 / 连续放量） |
| `GET /ashare/combo-risk?symbols=&days=&weights=&benchmark=` | ✅ 逐只 + 基准日线，本地算组合风险（波动 / 回撤 / Sharpe / Beta / 集中度 / 相关矩阵；#172） |
| `GET /indicators/{symbol}?periods=&days=` | ✅ 本地计算（MA / MACD / RSI / KDJ / BOLL；#121） |

行情工具（`get_quote` / `get_daily_prices` / `get_market_overview`）的注册门禁
同步：上游配了走 `ProxyGateway`，否则原生可用就注册 `NativeGateway`，
两者都没有才不注册（`market_tools.rs` 的 `deps`）。

## 3. 响应形状

与代理层完全一致（前端与工具已按它写）：

```json
{ "data": { "...内层形状..." }, "as_of": "2026-11-27T12:59:59.000-05:00", "stale": false, "source": "upstream" }
```

`source` 取值：`upstream` / `cache` / `stale_cache`。`stale: true` 的响应同时带
`Warning: 110 - "Response is stale"`（与代理层一致）。

内层形状：

- 快照批量：`{as_of, snapshots: [SnapshotData], count}`（`SnapshotData` 里新增
  `bids` / `asks` / `fund_flow` 三个可选块，见 §4.4 / §4.6；旧字段不变）
- 快照单条：`SnapshotData` 本身
- 分时 / 日线：`{symbol, name, currency, timezone, price_treatment, count, data: [Bar], cache?}`
- K 线协议：`{series: {header, records}, page, cache}`
- 搜索：`{query, results, count}`
- 市场状态：`{market, afterHours, earlyHours, serverTime, timezone, exchanges, cn}`
- 名称：`{names: {SYM: 名称}, count}`
- 逐笔：`{symbol, as_of, count, volume_unit, details: [{time, time_iso, price, volume, side}]}`
  （与快照同一套"对象摊平"信封，直接放在顶层）

### 3.1 行情工具的 artifact：形状 = 前端卡片契约

三个行情工具的 `content` 是 `{summary, artifact}`。`artifact` 不是"上游原样"，
而是**前端行情卡片的 reader 读什么就给什么**（`apps/web/src/pages/ChatAgent/components/charts/cardReaders.ts`）：
`type` 必须命中 `INLINE_ARTIFACT_MAP`，否则前端拿到 artifact 也不画卡片。

| 工具 | `artifact.type` | 顶层键（卡片读的） | 前端 reader |
|---|---|---|---|
| `get_quote` | `quote` | `quotes[]`（上游 `SnapshotData` 原样，snake_case）、`symbol`（**仅单标的**）、`as_of`、`as_of_ts`、`all_realtime?`、`stale`、`source`、`market`、`missing` | `readQuotes` / `quoteDisplay` |
| `get_daily_prices` | `stock_prices` | `symbol`、`ohlcv[]`、`price_currency`、`asset_class`、`chart_interval`、`stats`、`timezone`、`price_treatment`、`as_of`、`stale`、`source` | `readStockPrices` |
| `get_market_overview` | `market_overview` | `region`、`date`、`indices`、`sectors`、`status`、`as_of`、`stale`、`source` | `unwrapMarketOverview` / `indexRows` / `sectorRows` |

`get_quote` 的每一行（`quotes[i]`）就是上游 `SnapshotData`，卡片逐键读：

| 卡片读的键 | 来源 | 说明 |
|---|---|---|
| `symbol` / `name` / `name_local` / `name_en` | 快照行原样 | `resolveDualName` 选主名 |
| `price` / `change` / `change_percent` | 快照行原样 | 常规时段的价格与涨跌 |
| `previous_close` / `open` / `high` / `low` / `volume` | 快照行原样 | 日区间与量 |
| `currency` / `asset_class` | 快照行原样 | 指数按点位打印、不带货币 |
| `market_status` / `last_trade_price` / `regular_close` / `regular_trading_change*` / `early|late_trading_change*` | 上游给了就透传 | 盘前/盘后把常规收盘与扩展时段拆开显示 |
| `as_of`（Unix 毫秒）/ `as_of_local` | 上游给了就透传 | `printed` 与 venue 时间戳 |
| `tier` / `freshness` | 上游给了就透传 | 卡片据此画实时/延迟 badge |

artifact 级字段：

- `as_of`：信封的数据时间（RFC 3339，带时区），卡片直接显示；
- `as_of_ts`：同一时刻的 Unix 毫秒，卡片 tooltip 用；解析不了就不给（不编 epoch）；
- `all_realtime`：**只有每一行都带 `tier`/`freshness` 时**才给，值 = 每行都"诚实实时"
  （与前端 `lib/freshness::isLiveRow` 同一判定）；否则不给，前端按行自己判断；
- `stale` / `source`：降级语义（`upstream` / `cache` / `stale_cache`），卡片如实标注。

`stock_prices` 的 `stats` 全部由同一段 `ohlcv` 算出（没有的窗口不给）：
`period_change_pct`、`period_high`、`period_low`、`avg_volume`；bar 数 ≥ 20 / 50
时再给 `ma_20` / `ma_50`。

`market_overview` 的 `indices` / `sectors` 是两个**完整的旧 artifact**
（`market_indices` / `sector_performance`）原样嵌套：

```json
{
  "type": "market_overview", "region": "us", "date": "2026-11-28",
  "indices": {
    "type": "market_indices",
    "indices": {
      "GSPC": {
        "name": "S&P 500",
        "ohlcv": [{ "date": "2026-11-28", "open": 6850.0, "high": 6860.0, "low": 6830.0, "close": 6845.2, "volume": 1000 }],
        "stats": { "period_change_pct": -0.18, "period_high": 6860.0, "period_low": 6830.0 }
      }
    }
  },
  "sectors": { "type": "sector_performance", "sectors": [] },
  "status": { "data": { "market": "open" } }
}
```

- 概览只取批量快照（不取历史序列），所以每个指数是**当天 session 的一根 bar**
  （开高低收 + 量来自快照，日期来自行内 `as_of_iso`，没有就退回信封 `as_of` 的当地日），
  `stats.period_change_pct` 就是快照的当日涨跌幅 —— 不是编出来的历史。
- 行情上游没有板块接口，`sectors` 形状在、行数为 0；前端 `hasSectors=false`，
  只画指数块。
- fixture 在 `contract/fixtures/market_quote_artifact.json` /
  `market_stock_prices_artifact.json` / `market_overview_artifact.json`，
  由 `apps/server/tests/shape_contract.rs::market_tool_artifacts_match_their_fixtures`
  用同一套 `check_shape` 校验。

### 时间字段

- 信封 `as_of`、行内 `*_iso`、`market-status.serverTime`：**RFC 3339 带交易所时区**
  （美股 `America/New_York`、A 股 `Asia/Shanghai`）。
- 图表的 `time`、快照行的 `as_of`：保留 **Unix 毫秒**。这是前端
  `lib/bars/*`（`utcMsToChartSec`、`rowsToChartBars`）与 `dateStrInTz` 定义的
  协议单位，换成字符串会让图表静默算错；因此额外提供 `*_iso` 供人读 / 审计。

### 3.2 对话内行情图链路（#114 / dsalpa 对齐）

一次行情工具调用到右侧图表，链路是固定的：

1. **artifact → 卡片**：`INLINE_ARTIFACT_MAP`
   （`apps/web/src/pages/ChatAgent/components/charts/InlineArtifactCards.tsx`）
   按 `artifact.type` 选卡片；`get_quote` → `quote`、`get_daily_prices` →
   `stock_prices`、`get_market_indices` → `market_indices`、
   `get_sector_performance` → `sector_performance`、`draw_chart_annotation` →
   `chart_annotation`、`get_market_overview` → `market_overview` 都在表里。
   `INLINE_ARTIFACT_TOOLS` 是卡片出现前的工具名门禁；ActivityBlock 与
   MessageList 两张 surface 共用同一个 map。
2. **卡片 → ChartTab**：`openCardTarget()` 只对 `quote` / `stock_prices` 取
   `chartSymbolOf()` 的顶层 `symbol` 调 `onOpenChart`，其余卡片回退到工具详情。
   - 单标的 `quote` 由后端补顶层 `symbol`（规范写法优先取快照行的 symbol）；
     多标的 quote 不补，点击看详情。
   - 前端对**只有一行 `quotes[]`** 的旧 artifact 也回退读该行 symbol，
     因此改动前存下来的历史消息同样能打开图。
3. **ChartTab → 图表**：`useFileTabs.openChart` 打开/复用 ChartTab，
   `ChartTab` 懒加载 `MarketChartSurface`（lightweight-charts）。
4. **历史 bars**：首屏用现有范围接口 `/market-data/daily/*`（1day）与
   `/intraday/*`（分钟线），由 `lib/bars/legacyBars.ts::fetchStockData` 解析。
   CMDP `/market-data/bars/{instrument}` 的响应是
   `{series: {header, records}, page, cache}`，`barsClient.fetchBarsSeries`
   读的就是这个形状；header 的 `watermark` / `market_phase` /
   `price_currency` / `display_decimals` / `price_treatment` 与 records 的
   `time/open/high/low/close/volume` 在原生 provider 里都齐
   （`crates/roostbot-market/tests/provider.rs::bars_returns_the_protocol_series_shape`）。
5. **实时增量**：`useLiveBars` 用 `/bars` 的 `after=<watermark>` 拉取新 bar；
   WS 行情只是加速器 —— WS 健康时跳过轮询，但每 ≤60s 仍 reconcile 一次；
   WS 断开/不可用时照常按 cadence 轮询；`/bars` 404 或网络失败时，
   `fetchBarsDelta` 回退到 legacy 范围接口整段重取。因此断网/无 WS 仍能画历史。
6. **标注**：`draw_chart_annotation` 卡片自己走 `onOpenChart`
   （带 `symbol` / `timeframe` / `workspaceId`），标注存服务端，ChartTab 与
   MarketView 共用同一份。

## 4. 字段与单位换算（东方财富）

### 4.1 secid 映射

`secid = <market>.<code>`：

| 市场 | market | 例 |
|---|---|---|
| 美股 NASDAQ / NYSE / AMEX | 105 / 106 / 107 | `105.AAPL`、`106.JPM` |
| 美股指数 | 100 | `100.SPX` / `100.NDX` / `100.DJIA` / `100.RUT` / `100.VIX` |
| 上交所（A 股 / 指数） | 1 | `1.600519` / `1.000300` |
| 深交所（A 股 / 指数） | 0 | `0.000001` / `0.399001` |
| 港股 | 116 | `116.00700` |

解析顺序（`crates/roostbot-market/src/secid.rs`）：

1. **内置表**：前端常用拼写 → secid
   - 美股指数：`SPX`/`GSPC` → `100.SPX`，`NDX`/`IXIC` → `100.NDX`，
     `DJIA`/`DJI` → `100.DJIA`，`RUT`、`VIX`
   - A 股：`600519`、`000001` 等；`000001` **按接口分开**：
     股票 → `0.000001`（平安银行），指数 → `1.000001`（上证指数）；
     `000300` / `399001` 只作为指数解析。
2. **后缀**：`.SH`/`.SS` → 1，`.SZ`/`.BJ` → 0，`.HK` → 116。
3. **纯数字推断**：6/9/5 开头 → 沪；其余 → 深；指数 399/899 → 深。
4. **搜索反查**：以上都没命中时打 `searchapi.eastmoney.com/api/suggest/get`，
   取 `QuoteID` / `MktNum`。正负结果都缓存（未知 ticker 默认 5 分钟内不再打搜索，
   见 `secid_negative_ttl`）。

### 4.2 快照字段

| 响应字段 | 上游字段 | 换算 |
|---|---|---|
| `price` | `f43` | ÷ `10^f59` |
| `high` / `low` / `open` | `f44` / `f45` / `f46` | ÷ `10^f59` |
| `previous_close` | `f60` | ÷ `10^f59` |
| `change` | `f169` | ÷ `10^f59` |
| `change_percent` | `f170` | ÷ 100（`88` → `0.88%`） |
| `volume` | `f47` | 原值 |
| `pe_ratio` / `pb_ratio` | `f162` / `f167` | ÷ 100；上游 0 表示"不适用" → `null` |
| `market_cap` / `amount` | `f116` / `f48` | 原值；0（指数）→ `null` |
| `as_of` | `f86` | × 1000（秒 → 毫秒） |
| `currency` | `f107` | 0/1 → CNY，100/105/106/107 → USD，116 → HKD |
| `asset_class` | 接口 kind | `equity` / `index` |
| `bids` / `asks` | `f11`-`f20` / `f31`-`f40`（需 `f531` 组选择子） | 见 §4.4 |
| `fund_flow` | `fflow/daykline/get` 的 `klines`（另一个端点） | 见 §4.6 |

例：AAPL `f43=358700, f59=3` → `358.700`；沪深 300 `f43=406306, f59=2` → `4063.06`。

### 4.4 盘口五档（`f531` + `f11`-`f40`）

快照请求（`SNAPSHOT_FIELDS`）末尾带**组选择子 `f531`**：2026-11 本机 curl 实测，
只请求 `f11`-`f40` 时 push2 返回空的 `data: {}`；带上 `f531` 才会把盘口一并
返回（`f531` 本身没有值）。字段编号（同样本机实测，见
`crates/roostbot-market/tests/fixtures/snapshot_600519_depth.json`）：

| 档位 | 价格 | 量 | 档位 | 价格 | 量 |
|---|---|---|---|---|---|
| 买一 | `f19` | `f20` | 卖一 | `f39` | `f40` |
| 买二 | `f17` | `f18` | 卖二 | `f37` | `f38` |
| 买三 | `f15` | `f16` | 卖三 | `f35` | `f36` |
| 买四 | `f13` | `f14` | 卖四 | `f33` | `f34` |
| 买五 | `f11` | `f12` | 卖五 | `f31` | `f32` |

- 响应字段：`bids: [{price, volume}]`、`asks: [{price, volume}]`，**数组下标 0 是
  最近一档**（买一 / 卖一），各 5 档。
- 单位：**价格 ÷ `10^f59`**（与现价同一套换算）；**量对 A 股是手、对港股是股**，
  美股 / 指数没有盘口。
  - 例：`1.600519` 买一 `f19=147232, f59=2` → `1472.32`，`f20=1` → 1 手。
  - 例：`0.300663` 涨停：卖档全 0 → 只有 `bids`。
- **整侧缺失就整块省略**：美股 / 指数（`f11`-`f40` 全 0 或 `"-"`）不返回
  `bids` / `asks`，不填空数组（空数组会被读成"五档都是空的"）。
- **单档缺失保留槽位**：某一档没有挂单（上游给 0）时该档是
  `{price: null, volume: null}`，数组长度始终是 5，前端按下标对齐不会错位。


### 4.3 K 线 / 分时

- `klines` 每行是 `时间,开,收,高,低,量`（**开、收、高、低**，不是 OHLC）。
  日线价格已经是最终值，不再除 decimal。
- `trends` 每行是 `时间,开,收,高,低,量`；**时间戳永远是北京时间**
  （美股 `22:30` = 美东 `09:30`），按 `Asia/Shanghai` 解析后再转 epoch。
  分钟 K 线（`klt=1/5/15/30/60`）的第一列同样带北京时间。
- 按 `interval` 聚合：每个交易日从开盘起每 N 根合并（5m/15m/30m/1h/4h）。
  按交易日计数而不是按整点对齐，避免美股 09:30 开盘时第一根只剩半小时。

### 4.5 逐笔成交（`details/get`）

`GET https://pushguest.eastmoney.com/api/qt/stock/details/get?timil=1&fields1=f1,f2,f3,f4&fields2=f51,f52,f53,f54,f55&fltt=2&ut=<公开 token>&pn=1&pz=<limit>&po=1&secid=<secid>`

- `timil=1` 必传：不带它（或改用 `push2his`）时收盘后 `details` 是空数组。
- `po=1` 是**最新在前**；本服务解析后按 `time` **升序**返回（图表 / 表格按正序读）。
- `pz` 实测上限 100（150 起返回 0 条），所以 `limit` 夹在 `1..=100`，默认 20。
- 每行是 `时间,价格,成交量,笔数,方向`：
  - `时间` 只有 `HH:MM:SS`，**永远是北京时间**（美股 `22:30` = 美东开盘）；
  - `价格` 已经按 `decimal` 格式化（`fltt=2`），**不再除 `10^f59`**；
  - `成交量`：A 股是**手**，美股 / 港股是**股** → 响应里的 `volume_unit` 是
    `lot` / `share`；
  - `方向`：`1` 卖盘（`side: "sell"`）、`2` 买盘（`"buy"`）、`4` 中性（集合竞价，
    `"neutral"`），其它值省略 `side`。
- `time` 是 Unix 毫秒；**日期锚点**是同一标的快照的 `f86`（行情时间）：
  在"锚点当天 ±1 天"里取不晚于锚点（+2 分钟容差）的那一天。这样周末（锚点仍是
  上一个交易日）与美股跨零点（北京 22:30 → 次日 05:00）都能落到正确的交易日。
- 当日没有成交（停牌 / 非交易日）返回 `count: 0` 的空数组，不是 404。

### 4.6 资金流（`fflow/daykline/get`）

`GET https://push2his.eastmoney.com/api/qt/stock/fflow/daykline/get?lmt=1&klt=101&fields1=f1,f2,f3,f7&fields2=f51,...,f61&ut=<公开 token>&secid=<secid>`

这是**快照之外的第二条请求**（`snapshots` 与单标的快照才会取；`/stocks/names`
不取）。取最近一个交易日的一行：

| 响应字段 | 上游列 | 含义 / 单位 |
|---|---|---|
| `main_net` | `f52` | 主力净流入净额，**元**（可为负） |
| `small` | `f53` | 小单净流入净额，元 |
| `medium` | `f54` | 中单净流入净额，元 |
| `large` | `f55` | 大单净流入净额，元 |
| `super_large` | `f56` | 超大单净流入净额，元 |
| `main_net_percent` | `f57` | 主力净流入净占比，**百分数**（`-1.70` = -1.70%） |

- 口径自洽：A 股 `main_net == large + super_large`，四类净额（小 / 中 / 大 / 超大）
  闭合到 0（本机实测 `600519` / `000001.SZ` 均成立）。
- **只对 A 股取**：东财对美股 / 港股也返回数字，但四类净额**不闭合**、占比与成交额
  也对不上（口径未核实），指数则是成分股聚合——这些情况一律整块省略，不拿可疑
  数字冒充资金流，也不填 0。
- 六个值全 0（例如 `100.SPX`）按"没有数据"处理 → 省略 `fund_flow`。
- 证据：`tests/fixtures/fundflow_600519.json`（A 股）与 `fundflow_aapl.json`
  （美股）对比——A 股 `f53 + f54 == -f52`（四类净额闭合），美股 / 港股的
  `f53` / `f54` 是**毛额**（与净额口径不同），所以不取。
- 资金流请求失败（404 / 500 / 非 JSON）**不影响快照**：整块省略，且不记入上游
  健康度（可选块不该把数据源判成 down）。

## 5. 缓存 / TTL / 降级

选**crate 内 TTL 缓存**（`roostbot_market::cache`），不复用 `roostbot-store`
的 `market_cache`，理由：

- 原生数据源必须能在"没有数据库 / 没有上游配置"的部署里独立工作；
- 缓存与 provider 同生命周期，行情工具与路由共享同一份；
- 离线测试可以把 TTL 调成 0 直接验证 stale，不需要 DB 或 sleep。

| 接口 | TTL |
|---|---|
| 快照 / 实时报价 | 5s |
| 市场状态 | 15s |
| 分时 / 盘中 K 线 | 30s |
| 逐笔成交 | 10s |
| 日线 / 日线 K 线 | 60s |
| 搜索 | 30s |
| 名称 | 1h |
| secid 解析 | 1h（负缓存 5min） |
| A 股聚合（breadth/rank/sectors/volume-surge） | 45s |
| A 股池子 / 盘口异动（limit-pools/unusual，push2ex） | 30s（盘中）/ 300s（非交易时段，provider 内） |
| 组合风险（combo-risk） | 5min |

语义与代理层一致：

- 未过期命中 → `source: "cache"`，**不访问上游**；
- 上游失败（网络 / 5xx / 429 / 非 JSON）且有过期条目 → `200` +
  `stale: true` + `source: "stale_cache"` + 原始 `as_of`；
- 没有过期条目 → 按错误分类返回 502 / 429 / 404。

### 5.1 A 股聚合端点（#157）

全部前缀 `/api/v1/market-data/ashare`，响应是**扁平对象**（不套 `{data, …}` 信封，
与 `docs/contracts/market-data.md` §2.2 一致）；`stale: true` 带 `Warning: 110`：

- `breadth`：`{total, up, down, flat, limit_up, limit_down, temperature,
  distribution: [{bucket, count}], as_of, stale, source}`；13 个涨跌幅桶
  （半开区间），停牌不计入，桶和 = `total`。
- `rank`：`{field, order, items: [{symbol, name, price, change_pct,
  volume_ratio, turnover, turnover_rate, amplitude, amount}], as_of, stale, source}`；
  `field=change|volume_ratio|turnover|amplitude`，`order=desc|asc`，
  `limit` 默认 20、上限 100。
- `sectors`：`{kind, items: [{code, name, change_pct, turnover_rate, amount,
  up, down, leading, lead_name, lead_symbol}], as_of, stale, source}`；
  `kind=industry|concept`。
- `volume-surge`：`{days, items: [{symbol, name, price, change_pct, ratio,
  volume_ratio, amount, days, surge_days, amount_ratio}], as_of, stale, source}`；
  `days` 默认 5、上限 30。
- `combo-risk`：`{window, benchmark, aligned_days, weights, items: [{symbol,
  name, weight, volatility, max_drawdown, sharpe, beta}], portfolio: {volatility,
  max_drawdown, sharpe, beta}, concentration: {top1, top3, hhi}, matrix:
  {symbols, corr}, as_of, stale, source}`；`symbols` 必填（最多 10 只），
  `days` 默认 120、范围 60–250（别名 `window`），`weights` 可选（数量与
  `symbols` 一致、非负、总和必须有限、自动归一化），`symbols` / `benchmark`
  只接受字母、数字与 `. _ - ^`（会拼进转发给上游的 query），`benchmark` 默认
  `000300.SH`。基准是**单独追加**的一次日线请求，组合里恰好也有同代码的标的
  时仍按 `symbols` 顺序计入组合；`as_of` 取对齐后的最后一个交易日（停牌导致
  个别序列提前结束时不会提前或滞后）。收益为简单日收益，年化波动 / Sharpe 用
  √252，最大回撤是负数；对齐后不足 60 个交易日 → 422 `insufficient_history`
  （参数非法仍是 400）。缓存 5 分钟。

兼容说明：`rank` 同时给 `turnover` 与 `turnover_rate`、`sectors` 同时给
`leading` 与 `lead_name` / `lead_symbol`，旧前端字段暂不删除（下一版再议）。
上游失败：有 45s 过期缓存 → `200 + stale`；没有缓存 → 502（未配置 503）。

### 5.2 A 股 P1-A：push2ex 池子 / 盘口异动 / 情绪（#173）

契约与实测事实全部钉在 `docs/adr/0030-ashare-limit-pools-p1a.md`，这里只记实现取舍。

**数据源**：东财 `push2ex`（未文档化私有接口），客户端在
`crates/roostbot-market/src/push2ex.rs`（`Push2exClient`），复用既有
`HttpTransport` / `CircuitBreaker` / `TtlCache`：

| 上游接口 | 用途 | 备注 |
|---|---|---|
| `getTopicZTPool` / `getTopicDTPool` / `getTopicZBPool` | 涨停 / 跌停 / 炸板池 | `date=YYYYMMDD` 必填；`pagesize=1000` 按 `tc` 翻页（≤20 页） |
| `getYesterdayZTPool` | 昨日涨停池（含今日表现） | 只给情绪指标用，**不是**对外端点 |
| `getAllStockChanges` | 盘口异动 | `type=` 逗号分隔类型码；按 `tm` 倒序取一页 |

**三个硬事实**（决定实现形状）：

1. **上游只给当天**。显式请求过去日期时 `tc>0` 但 `pool=[]`（或错乱数据），
   所以历史池子只能来自我们自己的 PG（迁移 `0049_market_limit_pools.sql`）。
   `limit-pools?date=` 因此是"只读本地"模式，无行 → 404 `pool_history_unavailable`。
2. **`qdate` 是实际数据日**。非交易日 / 盘前请求"当天"时上游回退最近交易日
   （2026-11-29 周日 → `qdate=20261127`）；响应 `date` 取 `qdate`，
   `requested_date` 取我们请求的那天，两者可能不同。
3. **盘中池子成员会跨池迁移**。10:00 在炸板池、14:00 回封进涨停池的股票，
   若只 upsert 会同时留在两个池子，封板率自相矛盾；所以同 `(pool_date, kind)`
   **整组替换**（单事务先删后写，`MarketStore::replace_limit_pool_rows`）。
   情绪行按 `pool_date` upsert（当日盘中可刷新，历史行不再改）。

**端点**（`crates/roostbot-api/src/routes/market_ashare.rs`）：

- `limit-pools`：实时模式 = provider 取数 → 按响应 `date`+`kind` 写穿 PG → 返回
  上游形状；history 模式 `source: "history"`、`as_of` = 数据日 15:00+08:00。
  写穿失败只 `warn` 不影响读（历史是增量资产，读可用性优先）。
- `unusual`：直接透传，`type` 空 = 全部 22 类；`limit` 默认 50 / 上限 200。
  `info` 原样透传（格式按类型而异，不猜语义）。
- `sentiment`：`tokio::join!` 取四个池子，按 ADR 口径折成一天：
  `touched = up + broken`、`seal_rate = up / touched`、
  `promotion_rate = 今日 boards>=2 家数 / 昨日池家数`、
  `premium = 昨日池今日 zdp 均值 / 100`、`losing_effect = 昨日池今日 zdp<0 占比`。
  任一池子失败不返回半套数字；`as_of` 取四份里**最早**的，`stale` 取并集，
  `source` 不一致标 `mixed`。先 upsert 当日行，再读回最近 20 个交易日作为 `trend`。

存储：`roostbot-store::MarketStore` 新增四个方法 + `LimitPoolRow` / `SentimentRow`
（`MemoryMarketStore` / `PgMarketStore` 两实现，测试用内存实现，不新增 `Stores`
字段）；SQL 在 `roostbot-db/src/repo/market.rs`（numeric 读写显式 `::numeric` /
`::float8` cast）。金额单位 = 元；`change_pct` 等 = 百分数；比率字段 = 小数。

## 6. 错误分类

| 上游情况 | 原生错误 | HTTP |
|---|---|---|
| 未知 symbol（内置 + 搜索都找不到） | `NotFound` | 404 |
| 网络 / 超时 / 5xx | `Upstream` | 502 `upstream_unavailable` |
| 429 | `RateLimited` | 429 + `Retry-After` |
| 4xx | `Rejected` | 原状态码 |
| 非 JSON / 缺字段 | `Invalid` | 502 `upstream_invalid` |

任何路径都不 panic：上游 `data: null`（例如东方财富对 `100.RUT` / `100.VIX`
当前返回 `rc=100`）按 `NotFound` 处理，批量快照里跳过该行。

## 7. 开关

| 环境变量 | 默认 | 含义 |
|---|---|---|
| `ROOSTBOT_MARKET_BASE_URL` | 空 | 配了就走上游代理，优先于原生 |
| `ROOSTBOT_MARKET_DISABLED` | 空 | `1`/`true`/`yes` = 关掉原生数据源（"完全不联网"的部署 / 离线契约测试） |
| `ROOSTBOT_MARKET_NO_PROXY` | 空 | `1` = 让 reqwest `.no_proxy()`，直连东方财富；默认跟随环境代理 |

`ROOSTBOT_MARKET_NO_PROXY` 与 `ROOSTBOT_PROVIDER_NO_PROXY` 语义相同但**独立**：
行情直连不该被 provider 的代理策略牵连。

## 8. 测试

全部离网：`crates/roostbot-market/tests/fixtures/` 是录制下来的真实响应，
测试注入的 `FakeTransport` 按 URL 片段回放并计数。

```bash
cargo test -p roostbot-market -p roostbot-api
```

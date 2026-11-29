# ADR 0019：A 股看盘 P0 的跨端契约（#104）

- 状态：**已定（Accepted，P0 实施中）**
- 日期：2026-11-29
- 关联：#104、`crates/roostbot-market/src/indicators.rs`（待建）、
  `crates/roostbot-api/src/routes/market_data.rs`、
  `apps/web/src/pages/Dashboard/widgets/framework/WidgetRegistry.ts`、
  `apps/web/src/pages/Dashboard/widgets/presets.ts`

## 结论

P0 只加 **6 个后端端点**、**10 个 widget**、**1 个预设**。端点形状在此一次性钉死，
前后端并行开发时以本文为准，不各自猜。

1. 聚合端点统一前缀 `/api/v1/market-data/ashare/`；指标端点不放 ashare 下，
   因为它对美股/港股同样成立：`GET /api/v1/market-data/indicators/{symbol}`。
2. 所有响应统一外壳：`as_of`（数据时间，RFC 3339）、`stale`（bool，上游失败回填旧值时 true）、
   `source`（`eastmoney|tencent|sina|cache`）。
3. widget 注册名与插件 id 固定（见下），`setWidgetPlugin(types, 'ashare-dashboard')`。
4. `comboRisk` 放后端算，不放前端拉 N 次日线：新增 `GET /ashare/combo-risk`。
   这是对 #104 草案的一处偏离，理由见「为什么」。

## 契约

### 外壳（除 indicators 外全部端点）

```json
{ "as_of": "2026-11-29T09:31:02Z", "stale": false, "source": "eastmoney" }
```

`stale=true` 时前端必须显示 `as_of`，不得白屏。

### 1. `GET /ashare/breadth`

```json
{
  "as_of": "…", "stale": false, "source": "eastmoney",
  "total": 5432, "up": 3100, "down": 2100, "flat": 232,
  "limit_up": 48, "limit_down": 6,
  "distribution": { "up_gt_7": 40, "up_3_7": 210, "up_0_3": 2850,
                    "flat": 232, "down_0_3": 1900, "down_3_7": 160, "down_gt_7": 40 },
  "temperature": 0.57
}
```

`temperature` = 涨家数占比，0..1，保留 3 位小数。`distribution` 各桶之和等于 `total`。

### 2. `GET /ashare/rank?field=change|volume_ratio|turnover|amplitude&order=desc|asc&limit=20`

```json
{
  "as_of": "…", "stale": false, "source": "eastmoney",
  "field": "change", "order": "desc",
  "items": [{
    "symbol": "600519.SH", "name": "贵州茅台", "price": 1680.0,
    "change_pct": 2.31, "volume_ratio": 1.2, "turnover_rate": 0.83,
    "amplitude": 3.1, "amount": 1234567890.0
  }]
}
```

`limit` 默认 20、上限 100；未知 `field` → 400 `bad_request`，不静默回落。

### 3. `GET /ashare/sectors?kind=industry|concept&limit=50`

```json
{
  "as_of": "…", "stale": false, "source": "eastmoney", "kind": "industry",
  "items": [{
    "code": "BK0477", "name": "白酒", "change_pct": 1.24,
    "turnover_rate": 0.91, "amount": 9876543210.0,
    "up": 12, "down": 3, "lead_symbol": "600519.SH", "lead_name": "贵州茅台"
  }]
}
```

### 4. `GET /ashare/volume-surge?days=5&limit=20`

```json
{
  "as_of": "…", "stale": false, "source": "eastmoney",
  "items": [{
    "symbol": "300750.SZ", "name": "宁德时代", "price": 210.0,
    "change_pct": 3.4, "volume_ratio": 2.8, "surge_days": 3, "amount_ratio": 2.4
  }]
}
```

`surge_days` = 今日量能高于前 N 日均量的连续天数；`amount_ratio` = 今日成交额 / 前 N 日均额。

### 5. `GET /ashare/combo-risk?symbols=600519.SH,000001.SZ&window=120&benchmark=000300.SH`

```json
{
  "as_of": "…", "stale": false, "source": "eastmoney",
  "window": 120, "benchmark": "000300.SH",
  "items": [{
    "symbol": "600519.SH", "name": "贵州茅台",
    "volatility": 0.21, "max_drawdown": -0.18, "sharpe": 0.9, "beta": 1.05
  }],
  "concentration": { "top1": 0.35, "top3": 0.82, "hhi": 0.21 },
  "matrix": { "symbols": ["600519.SH", "000001.SZ"], "corr": [[1.0, 0.31], [0.31, 1.0]] }
}
```

`symbols` 最多 10 个；等权重；`window` 默认 120、上限 250；数据不足 → 该 `item` 字段为 `null`，
不整单报错。

> **修订（#172，2026-11-29）**：实施时把两处细化了——(1) 增加可选的
> `weights`（逗号分隔、与 `symbols` 等长、非负、服务端归一化），缺省等权；
> (2) 对齐后不足 60 个交易日时**整单 422 `insufficient_history`**（带
> `minimum_days` / `available_days`），不再逐 item 置 `null`：相关矩阵与组合
> 指标都依赖同一段对齐历史，"两只里有一只缺数据"没法给出诚实的组合答案，
> 前端据此提示缩短窗口/换标的。响应另加 `portfolio`（组合整体的
> 波动/回撤/Sharpe/Beta）与 `aligned_days`，`items` 保持逐标的口径。
> 缓存 5 分钟（日线一天最多变一次）。

### 6. `GET /api/v1/market-data/indicators/{symbol}?periods=MA,MACD,KDJ,RSI,BOLL,ATR&days=120&period=1day`

```json
{
  "symbol": "600519.SH", "period": "1day", "as_of": "…",
  "bars": [{ "t": "2026-11-28", "o": 1.0, "h": 1.0, "l": 1.0, "c": 1.0, "v": 1000 }],
  "indicators": {
    "MA":   { "ma5": [], "ma10": [], "ma20": [], "ma60": [] },
    "EMA":  { "ema12": [], "ema26": [] },
    "MACD": { "dif": [], "dea": [], "hist": [] },
    "KDJ":  { "k": [], "d": [], "j": [] },
    "RSI":  { "rsi6": [], "rsi12": [], "rsi24": [] },
    "BOLL": { "upper": [], "mid": [], "lower": [] },
    "ATR":  { "atr14": [] }
  }
}
```

- 所有数组与 `bars` **等长、下标对齐**；前导不足窗口的值是 `null`（不是 0，不截断数组）。
- `periods` 未传 = 全部；`MA`/`EMA` 可由 `MA,EMA` 显式请求；指标参数固定为上方括号里的值，
  P0 不做可调参数。
- `period=1day|1week|1month`：周/月线由日线重采样（`crates/roostbot-market/src/indicators.rs`）。

### Widget 注册名（固定）

| 类型 | 内容 | 依赖 |
|---|---|---|
| `ashare.breadth` | 涨跌分布 + 温度 | `/ashare/breadth` |
| `ashare.moversBoard` | 涨跌幅/量比/换手/振幅榜 | `/ashare/rank` |
| `ashare.sectorHeat` | 行业/概念热力 | `/ashare/sectors` |
| `ashare.volumeSurge` | 放量榜 | `/ashare/volume-surge` |
| `ashare.watchlistBoard` | 自选盘口卡片 | 现有 `/snapshots/stocks` + 行情 WS |
| `ashare.technicals` | 选中标的指标 | `/market-data/indicators/{symbol}` |
| `ashare.indices` | 指数条 | 现有 `/snapshots/indexes` |
| `ashare.comboRisk` | 组合风险 | `/ashare/combo-risk` |
| `ashare.agentDesk` | 任务/审批/自动化 | 现有 threads / automations |
| `ashare.health` | 上游延迟/熔断/WS | 现有 `/market-data/status` |

- 插件 id：`ashare-dashboard`（widget 启停跟随插件，和 `market-center` 同机制）。
- 预设 id：`ashare`，名称「A 股看盘」，`PresetMeta` 里加一项。
- 每个 widget 必须实现 loading / 空态 / 错误态 / `stale` 四态（#104 §6 验收）。
- 单位与格式统一：涨跌幅 `+2.31%`；成交额自动缩写（`12.3亿`）；时间用 `as_of` 的本地时区。

## 上游事实核对（2026-11-29，必须按这个来）

#104 §2 说 P0「现有数据即可（无新上游）」，这句话**只在"上游域"层面成立，在"调用形态"层面不成立**：

- `crates/roostbot-market/src/eastmoney.rs` 现在只有逐标的接口：
  `push2 /api/qt/stock/get`（报价/快照）、`push2his …/kline/get`（日线）、`trends2`、`fflow`、`details`。
- 全仓库 grep `clist` 为 **0**。没有任何「一次拿全市场」的调用。
- 因此 `breadth` / `rank` / `sectors` / `volume-surge` 都**必须新增 clist 客户端**：
  `https://push2.eastmoney.com/api/qt/clist/get`，`fields=f2,f3,f5,f6,f7,f8,f10,f12,f13,f14,f20,f62`，
  `fltt=2&invt=2&np=1`。
  - 全市场股票：`fs=m:0+t:6,m:0+t:80,m:1+t:2,m:1+t:23`（深主板/创业板/沪主板/科创板），
    `pn=1&pz=6000`（一次拿完；拿不全再按 pn 分页补齐，单次不超过 2 页）。
  - 板块：`fs=m:90+t:2`（行业）、`m:90+t:3`（概念），`pz=500`。
- 这仍然是**同一个上游域**（push2.eastmoney.com）、同一套熔断与缓存，所以 #104「不接 P1 新上游
  datacenter/push2ex」的前提不变。但工时上它是新增调用，不是"复用现成快照"。

结论：Vale 的 P0 第一步在 `roostbot-market` 里补一个 `clist` 解析 + 取数（纯解析放
`parse.rs`/新 `clist.rs`，请求放 `eastmoney.rs`），并把「一次 clist 拿全市场」当成端点聚合的唯一数据源。
**不要为 breadth 逐个标的发 5000 次 `stock/get`** —— 那会立刻被限流。

其余端点不新增上游：`combo-risk` 用现有 kline；`indicators` 用现有 kline；`watchlistBoard`/`indices`/
`health` 全用现有接口。

## 为什么

- **`comboRisk` 放后端**：前端要算相关系数就得为 N 个标的分发 N 次日线请求，既是 N+1，
  又把口径散落到前端。指标库是后端「统一算」，风险统计同理。
- **`stale` 进每个响应**：上游失败时缓存回填是必需的，但不告知用户就成了静默错误。
- **`indicators` 不挂 `ashare/`**：它对任何市场都成立，挂进 A 股路径等于把通用能力锁死在一个市场下。
- **P0 不引入新的上游域**：仍是 push2.eastmoney.com + 现有熔断/缓存，P1 的 datacenter/push2ex
  一律不碰；但调用形态要从「逐标的 `stock/get`」扩到「一次 `clist` 拿全市场」——这是新增工作量，
  不是复用现成快照（#104 §2 的措辞在这点上不准，以本文「上游事实核对」为准）。

## 分工（P0）

- **后端**（Vale）：`indicators.rs` 纯函数 + golden 单测 → 6 个端点 → 契约测试
  `apps/server/tests/api_ashare.rs` → `just contract` 刷新 `contract/implemented-routes.json`。
- **前端**（Fern）：批 1 = 框架（注册 + 插件 + 预设 + 四态骨架）+ `indices`/`watchlistBoard`/
  `agentDesk`/`health`（只依赖现有端点，不等后端）；批 2 = 其余 6 个，等端点合并后再接。

## 代价

- 新增 clist 客户端与解析（含分页、字段缺失、部分失败），且冷缓存时是重请求：必须 Redis 30–60s + 单飞，否则东财限流。
- 多一个 `combo-risk` 端点，Vale 的 P0 从 5 个变 6 个。
- `stale` 要求缓存层保留上一份值和时间戳，缓存实现比纯 TTL 复杂一点。
- 前端必须先按契约搭 mock，真端点形状若变，改动集中在 adapter 一处。

## 何时重估

- 全市场快照聚合稳定 > 2s → 改为后台定时落 PG 快照表，端点读表（形状不变）。
- P1 接入 datacenter/push2ex → 只换数据源，端点与 widget 不动。
- 指标要支持可调参数（跨市场口径差异）→ 加 query 参数，不改数组对齐约定。
- 若 `combo-risk` 被证明只有 `technicals` 用得上 → 退回前端计算，删除端点。

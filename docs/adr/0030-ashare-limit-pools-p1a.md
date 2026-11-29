# ADR 0030：A 股 P1-A —— push2ex 池子 / 盘口异动 / 情绪指标（#173）

- 状态：**已定（Accepted，P1-A 实施中）**
- 日期：2026-11-29
- 关联：#104、#173、ADR 0019（P0 契约）、`crates/roostbot-market/src/push2ex.rs`、
  `crates/roostbot-api/src/routes/market_ashare.rs`

## 背景

P0（ADR 0019 / #157）只接了 push2 的 clist 聚合。P1 第一批要接东财 **push2ex**
的四类池子与盘口异动，并在其上加"情绪"指标。push2ex 是**未文档化的私有接口**，
所以本 ADR 把 2026-11-29 实测到的事实与据此定下的端点形状一并钉死：接口再变，
只改客户端的适配层，不动端点契约。

## 已核实的上游（2026-11-29 实测，非推测）

Base `https://push2ex.eastmoney.com`，全部 GET、JSON；固定参数
`ut=7eea3edcaed734bea9cbfc24409ed989`（无 key，公开值）。

### 池子

| 端点 | 数据 | `dpt` | `sort` | 关键字段 |
|---|---|---|---|---|
| `getTopicZTPool` | 涨停池 | `wz.ztzt` | `fbt:asc` | `c,m,n,p,zdp,amount,ltsz,tshare,hs,lbc,fbt,lbt,fund,zbc,hybk,zttj` |
| `getTopicDTPool` | 跌停池 | `wz.ztzt` | `fund:asc` | `c,m,n,p,zdp,amount,ltsz,tshare,pe,hs,fund,lbt,zs,lbc,zbc,hybk` |
| `getTopicZBPool` | 炸板池 | `wz.ztzt` | `fbt:asc` | `c,m,n,p,ztp,zdp,amount,ltsz,tshare,hs,fbt,zbc,zf,zs,zttj,hybk` |
| `getYesterdayZTPool` | 昨日涨停池（含**今日**表现） | `wz.ztzt` | `zs:desc` | `c,m,n,p,ztp,zdp,amount,ltsz,tshare,hs,zf,zs,yfbt,ylbc,hybk,zttj` |

- 分页：`Pageindex` 从 0 起、`pagesize`、`data.tc` 为总数；客户端按 `tc` 翻页收齐
  （页大小 1000，最多 20 页防御）。
- `date=YYYYMMDD` **必填**：不传 → `{"rc":102,"data":null}`。`data.qdate` 是**实际
  数据日**：非交易日 / 盘前请求"当天"时，上游回退到最近交易日（实测 2026-11-29
  周日 → `qdate=20261127`）。
- **历史日期不可取**：显式请求过去日期时上游返回 `tc>0` 但 `pool=[]`（或明显错乱
  的数据），不能当历史用。因此历史池子只能来自我们自己的 PG（见决策 3）。
- 单位：价格 /1000；`fbt/lbt/yfbt` 是 HHMMSS（如 `92500` → `09:25:00`）；
  `amount/fund/ltsz/tshare` 为元；`hs/zf/zdp` 为百分数；`lbc` = 连板数（跌停池是
  连续跌停数）；`zbc` = 炸板次数（跌停池是开板次数）；`zttj = {days,ct}` 涨停统计；
  `-` 前缀字段缺失时按 `null` 处理，不补 0。

### 盘口异动

`getAllStockChanges?type=<逗号分隔类型码>&pageindex=&pagesize=&dpt=wzchanges`
→ `data.tc` + `data.allstock[] = {tm(HHMMSS), c, m, n, t(类型码), i(类型相关的原始串)}`。
多类型用逗号合并，上游按 `tm` 倒序。类型码与中文名（实测有效）：

| code | 名称 | code | 名称 |
|---|---|---|---|
| 8201 | 火箭发射 | 8194 | 大笔卖出 |
| 8202 | 快速反弹 | 8 | 封跌停板 |
| 8193 | 大笔买入 | 16 | 打开涨停板 |
| 4 | 封涨停板 | 128 | 有大卖盘 |
| 32 | 打开跌停板 | 8208 | 竞价下跌 |
| 64 | 有大买盘 | 8210 | 低开5日线 |
| 8207 | 竞价上涨 | 8212 | 向下缺口 |
| 8209 | 高开5日线 | 8214 | 60日新低 |
| 8211 | 向上缺口 | 8216 | 60日大幅下跌 |
| 8213 | 60日新高 | 8204 | 加速下跌 |
| 8215 | 60日大幅上涨 | 8203 | 高台跳水 |

`i` 的格式**按类型而异**（实测 `8193` 是 `量,价,涨跌幅,成交额`；`4/8` 是
`价,量,价,涨跌幅`；`16` 是 `价,涨跌幅`；`8201/8203/8204/8215` 是三元组）。
因此契约只透传原始 `info` 字符串，**不猜语义**（与 akshare 的"相关信息"列一致）。

## 决策 1：客户端

`crates/roostbot-market/src/push2ex.rs` 新增 `Push2exClient`：

- 注入既有 `HttpTransport`（`ReqwestTransport` 默认 8s 超时、跟随/禁用环境代理的
  开关都沿用），测试注入假传输，**一次网络都不打**。
- **单源熔断**：直接复用 `multisource::CircuitBreaker`（429/403 立即打开、连续 3 次
  失败打开、冷却 30s、半开只放一个探测、探测失败冷却翻倍封顶 300s）。仅把
  `admit/record_success/record_failure` 提升为 `pub(crate)`，不复制状态机。
- **缓存与降级**：复用 `cache::TtlCache`，键含接口、kind、date、参数。
  交易时段（Asia/Shanghai 工作日 09:15–11:30 / 13:00–15:00）TTL 30s，其余时段
  300s；上游失败且有过期条目 → `stale:true` + `source:"stale_cache"` + 原 `as_of`
  （不伪造），无过期条目则按错误分类返回 429/502/501。
- **日期回退**：每次请求都带 `date=今天（Asia/Shanghai）`，以响应 `qdate` 为准；
  `rc!=0` / `data=null` 时按自然日向前回退（最多 7 天），仍无数据 → `Upstream`。
- **`as_of`**：`qdate` 当日 15:00+08:00；若 `qdate` 是今天且未到 15:00，用抓取
  时刻（进程时钟）。缓存命中时保留首次计算的值。
- 历史日期**不请求上游**（见上：上游不提供）。

对外只在 `MarketProvider` 上新增三个方法（默认实现 = 501 `ashare_unavailable`，
测试注入的假 provider 不需要实现）：

```rust
/// 涨停 / 跌停 / 炸板池。`kind` 只接受 Up/Down/Broken。
async fn ashare_limit_pools(&self, kind: LimitPoolKind) -> Result<LimitPoolSnapshot, MarketError>;

/// 昨日涨停池（含今日表现）：情绪指标用，不是对外端点。
async fn ashare_yesterday_limit_up_pool(&self) -> Result<LimitPoolSnapshot, MarketError>;

/// 盘口异动；`kinds` 为空 = 全部类型。
async fn ashare_unusual(&self, kinds: &[UnusualKind], limit: usize)
    -> Result<UnusualSnapshot, MarketError>;
```

类型（`push2ex.rs` 公开，`Serialize + Deserialize`）：`LimitPoolKind`
（`up/down/broken` 三个外部值 + `Previous` 内部值）、`LimitPoolSnapshot`、
`LimitPoolItem`、`LimitStat`、`UnusualKind`（22 个 slug）、`UnusualSnapshot`、
`UnusualItem`。`symbol` 用现有 `clist::symbol_for(market, code)` 生成
（`600519.SH` / `000158.SZ` / `920001.BJ`）。客户端内部把快照序列化进 TtlCache，
命中时反序列化，语义与 P0 的 `cached()` 一致。

## 决策 2：端点

三条端点都挂在 `/api/v1/market-data/ashare/` 下，**扁平对象**（与 P0 相同，不套
`{data,…}` 信封），`stale:true` 时补 `Warning: 110`。配了
`ROOSTBOT_MARKET_BASE_URL` 的部署沿用 P0 的 `forwarded()` 转发路径（上游实现同名
路径），没配走原生 provider。

### 2.1 `GET /ashare/limit-pools?kind=up|down|broken&date=YYYY-MM-DD`

```json
{
  "as_of": "2026-11-27T15:00:00+08:00",
  "stale": false,
  "source": "eastmoney",
  "kind": "up",
  "date": "2026-11-27",
  "requested_date": "2026-11-29",
  "count": 417,
  "items": [{
    "symbol": "000158.SZ", "name": "常山北明", "market": 0,
    "price": 15.27, "change_pct": 10.0144,
    "amount": 367498032.0, "turnover_rate": 1.513,
    "float_market_cap": 24289128459.15, "total_market_cap": 24410877314.4,
    "boards": 2, "first_seal_time": "09:25:00", "last_seal_time": "09:25:00",
    "seal_amount": 424882115.0, "broken_times": 0,
    "limit_price": null, "amplitude": null, "pe_ratio": null,
    "industry": "IT服务Ⅱ", "limit_stat": {"days": 2, "times": 2}
  }]
}
```

- `kind` 缺省 `up`；未知值 → 400 `bad_request`。
- `date` 语义：
  - **缺省** = 实时：走 provider（含非交易日回退最近交易日），并把结果写穿 PG
    （按响应 `date` + kind **整组替换**，见决策 3）。`requested_date` = 今天
    （Asia/Shanghai），`date` = 实际数据日（上游 `qdate`）。
  - **显式给出** = 只读本地历史（不再打上游）：`date` 必须是合法过去/今天日期，
    未来日期 → 400；本地无该 (date, kind) 行 → **404 `pool_history_unavailable`**，
    不返回空数组冒充"那天没有涨停"。
- 三种 kind 的字段并集（缺的字段是 `null`，不补 0）：
  - `up`：`boards/first_seal_time/last_seal_time/seal_amount/broken_times/limit_stat`；
  - `broken`：`limit_price/amplitude/first_seal_time/broken_times/limit_stat`；
  - `down`：`seal_amount(last_seal_time 可空)/boards(连续跌停)/broken_times(开板次数)/pe_ratio`。

### 2.2 `GET /ashare/unusual?type=&limit=`

```json
{
  "as_of": "2026-11-29T10:12:31+08:00",
  "stale": false,
  "source": "eastmoney",
  "types": ["big_buy"],
  "count": 50,
  "items": [{
    "time": "14:55:30", "symbol": "002548.SZ", "name": "金新农",
    "type": "big_buy", "type_code": 8193,
    "info": "988400,4.87000,-0.086304,4813508.00"
  }]
}
```

- `type`：逗号分隔的小写 slug；缺省 = 全部类型。slug 与 code 的映射即上表
  （`rocket/rebound/big_buy/seal_up/open_down/big_bid/auction_up/gap_up_5d/gap_up/
  high_60d/surge_60d/accelerate_down/plunge/big_sell/seal_down/open_up/big_ask/
  auction_down/gap_down_5d/gap_down/low_60d/slump_60d`）。未知 slug → 400。
- `limit`：默认 50、上限 200；非数字 / 0 / 超限 → 400。
- 上游按 `tm` 倒序，取一页即"最新 N 条"。`info` 原样透传（见上：格式按类型而异）。
- **接口真实可用，因此这条不做 501**；issue 里"接口不成立就文档标注 501"的兜底
  分支不触发。

### 2.3 `GET /ashare/sentiment`

```json
{
  "as_of": "2026-11-27T15:00:00+08:00",
  "stale": false,
  "source": "eastmoney",
  "date": "2026-11-27",
  "limit_up_count": 417,
  "limit_down_count": 0,
  "broken_count": 42,
  "touched_count": 459,
  "max_boards": 5,
  "board_distribution": [{"boards": 1, "count": 380}, {"boards": 2, "count": 30}],
  "seal_rate": 0.9085,
  "promotion_rate": 0.0923,
  "yesterday_limit_up_premium": 0.0123,
  "losing_effect": 0.35,
  "yesterday_limit_up_count": 65,
  "trend": [{
    "date": "2026-11-27",
    "limit_up_count": 417,
    "limit_down_count": 0,
    "broken_count": 42,
    "max_boards": 5,
    "seal_rate": 0.9085,
    "promotion_rate": 0.0923,
    "yesterday_limit_up_premium": 0.0123,
    "losing_effect": 0.35
  }]
}
```

口径（写死在契约里，前端不再二次推导）：

- `touched_count = limit_up_count + broken_count`（两个池子对同一交易日互斥）。
- `seal_rate = limit_up_count / touched_count`，4 位小数；`touched_count=0` → `null`。
  **封板率 = 封住 / 触板，与当日池子自洽。**
- `max_boards` = 涨停池 `boards` 最大值；池空 → `0`。
- `board_distribution` = 按 `boards` 升序的 `[{boards, count}]`，只含 `count>0` 的梯队。
- `promotion_rate` = 今日涨停池中 `boards>=2` 的家数 / 昨日涨停池家数，4 位小数；
  无昨日池（上游 `data=null` 或空池）→ `null`。**不拿别的东西近似。**
- `yesterday_limit_up_premium` = 昨日涨停池今日 `zdp` 的均值 / 100（小数，
  `0.0123` = +1.23%）；无昨日池 → `null`。
- `losing_effect` = 昨日涨停池中今日 `zdp<0` 的家数占比（0..1）；无昨日池 → `null`。
  这是本 ADR 先钉的产品口径（"追昨日涨停的亏钱面"）；产品要换口径时**加新字段**，
  不默默改旧字段的含义。
- `trend` = 本地 `ashare_sentiment_daily` 最近 20 个交易日（按 date 升序）。每次请求
  先实时算当日并 upsert，再读回；**新部署首日只有当日一个点**（不伪造历史）。
- 四个池子（up/down/broken/昨日）任一是"无昨日数据"之外的错误：有 stale 用 stale
  （200 + `Warning: 110`）/ 无 stale → 502，不返回半套数字。

### 2.4 错误约定

| 场景 | 状态码 | `code` |
|---|---|---|
| kind/date/type/limit 非法 | 400 | `bad_request` |
| 显式 date 但本地无历史 | 404 | `pool_history_unavailable` |
| provider 不提供该能力（非东财源 / 未实现） | 501 | `ashare_unavailable` |
| 上游 429 / 5xx / 超时 | 429 / 502 | 沿用 `MarketError` 出口 |
| 未配置行情源 | 503 | `market_unconfigured` |

错误仍只从 `roostbot-api/src/error.rs` 出口，handler 不拼状态码。

## 决策 3：历史落 PG（迁移归 api）

迁移 `crates/roostbot-db/migrations/0049_market_limit_pools.sql`：

```sql
create table ashare_limit_pool (
    pool_date        date        not null,
    kind             text        not null check (kind in ('up', 'down', 'broken')),
    symbol           text        not null,
    name             text        not null,
    market           smallint,
    price            numeric,
    change_pct       numeric,
    amount           numeric,
    turnover_rate    numeric,
    float_market_cap numeric,
    total_market_cap numeric,
    boards           integer,
    first_seal_time  text,
    last_seal_time   text,
    seal_amount      numeric,
    broken_times     integer,
    limit_price      numeric,
    amplitude        numeric,
    pe_ratio         numeric,
    industry         text,
    limit_stat       jsonb,
    captured_at      timestamptz not null default now(),
    primary key (pool_date, kind, symbol)
);
create index ashare_limit_pool_kind_date on ashare_limit_pool (kind, pool_date desc);

create table ashare_sentiment_daily (
    pool_date                  date primary key,
    limit_up_count             integer not null,
    limit_down_count           integer not null,
    broken_count               integer not null,
    touched_count              integer not null,
    max_boards                 integer not null,
    board_distribution         jsonb   not null,
    seal_rate                  double precision,
    promotion_rate             double precision,
    yesterday_limit_up_premium double precision,
    losing_effect              double precision,
    yesterday_limit_up_count   integer,
    as_of                      timestamptz not null,
    stale                      boolean     not null default false,
    source                     text        not null,
    computed_at                timestamptz not null default now()
);
```

**写入必须整组替换**：同一 `(pool_date, kind)` 的旧行先删后写（单事务）。原因是
盘中池子会成员变动——10:00 在炸板池、14:00 回封进涨停池的股票，如果只 upsert，
会同时留在两个池子里，封板率就自相矛盾。`ashare_sentiment_daily` 按
`pool_date` upsert（当日行随盘中更新；历史行不再改）。

存储挂在 `roostbot-store` 既有 `MarketStore` trait 上（`MemoryMarketStore` /
`PgMarketStore` 两个实现，测试用内存实现；不新增 `Stores` 字段，避免合并冲突面）。
新增方法：

```rust
async fn replace_limit_pool_rows(&self, rows: &[LimitPoolRow]) -> Result<(), MarketStoreError>;
async fn limit_pool_rows(&self, kind: &str, date: NaiveDate) -> Result<Vec<LimitPoolRow>, MarketStoreError>;
async fn upsert_sentiment_row(&self, row: &SentimentRow) -> Result<(), MarketStoreError>;
async fn sentiment_row_history(&self, limit: usize) -> Result<Vec<SentimentRow>, MarketStoreError>;
```

`LimitPoolRow` / `SentimentRow` 定义在 `roostbot-store`，由 api 层从客户端快照转换；
金额单位与上游一致（元），比率为小数/百分数按字段名区分（`change_pct` 百分数、
`seal_rate` 小数），在类型文档里写清。

## 决策 4：前端 widget

三个 widget 注册名固定（ADR 0019 §3 的规律）：`ashare.limitPools`、
`ashare.sentiment`、`ashare.unusual`，由 `ashare-dashboard` page plugin 注册。

- `ashare.limitPools`：涨停/跌停/炸板三个 tab（默认涨停），表格列 = 名称、价格、
  涨跌幅、封单额、连板、首封时间（跌停：连续跌停/开板次数；炸板：涨停价/振幅）。
  顶部显示实际数据日 `date` 与 stale 的 `as_of`。
- `ashare.sentiment`：五张指标卡（连板高度、封板率、晋级率、昨涨停溢价、亏钱效应）
  + 近 20 日趋势迷你图；`null` 指标显示 `—` 并带"本地无昨日历史"提示，不显示 0。
- `ashare.unusual`：类型过滤（默认全部）+ 流式列表（时间、名称、类型、相关信息）。
- 四态（loading / empty / error / ready）+ i18n（en-US、zh-CN 都要有键）+
  stale 时间戳 + 30s 轮询（后端 30s 缓存）。可选加入 `ashare` 预设：**加入**。
- 复用 `_asharePrimitives`（`AshareStatePanel` / `ashareViewState` / `AshareAsOf`）、
  `useAshareDashboard`、`queryKeys.ashare`；不在组件里直接 fetch。

## 代价与何时重估

- **私有上游无 SLA**：用录制 fixture 回放锁字段与分页；上游改动只影响
  `push2ex.rs` 与 `MarketProvider` 适配层，端点形状不动。
- **历史依赖自身落库**：新部署首日 `limit-pools?date=` 会 404、`sentiment.trend`
  只有一个点、昨日三指标为 `null`。这是诚实的空，不用假数据填；要补历史只能等
  采集或另做回填任务（另开 ticket）。
- **情绪口径是产品决定**：本 ADR 先钉死"封板率 = 封住/触板""亏钱效应 = 昨涨停今日
  下跌占比"等；产品改口径时加字段并更新文档。
- **何时重估**：上游连续 429/封禁、字段/分页变化、或需要盘中历史逐笔（需采集任务）。

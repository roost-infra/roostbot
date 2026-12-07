# 行情实时推送：兴趣集合 + 分片 poller + WebSocket

> 决定（issue #16 / #17）：行情继续「读外部事实」，但**把读到的值推给正在看的人**。
> 推送是 HTTP 轮询的**加速层**，不是新的数据源，也不是新的真相：`/api/v1/market-data/*`
> 的行为、缓存与降级完全不变。Redis 不可用 = **推送不可用**，不是行情不可用。

---

## 1. 三档边界

行情有三种消费方式，按"要多新 / 谁在等 / 值不值得推送"分开，**不要用一种口径
覆盖全部**：

| 档 | 谁用 | 传输 | 新鲜度 | 成本 / 口径 |
|---|---|---|---|---|
| **历史 / 低频** | 图表日线、分时回补、财报、搜索 | HTTP（按需拉，短 TTL 缓存） | 分钟～天 | 不推送。数据是"历史事实"，推它没有意义；缓存键与代理层不变 |
| **准实时（轮询）** | 首屏、列表 / 自选股、WS 不可用时的降级、非盯盘页面 | HTTP `snapshots` 轮询（前端 `useQuotes`：`staleTime` 30s / `refetchInterval` 60s） | 30–60s | 上游调用 ∝ 轮询的客户端数；口径是"**可滞后**"，前端不承诺 Live |
| **实时（WS）** | MarketView 盯盘、当前选中 symbol | `GET /ws/v1/market-data/{market}?symbols=a,b` | poll 间隔（默认 1s） | 上游调用 ∝ **不同 symbol 数**（不是连接数）；口径是"**最新值播报**" |

实现落点：

- 历史 / 低频：`crates/roostbot-market`（数据源）+ `routes/market_data.rs`（HTTP 面）。
- 准实时：前端 `apps/web/src/lib/quotes/`（React Query + 合批器）；后端不参与。
- 实时：`crates/roostbot-market-stream`（兴趣集合 / 分片 poller / WS 会话逻辑）+
  `crates/roostbot-api/src/routes/market_ws.rs`（握手 / 帧 / 释放）。

**为什么不是"把所有报价都推进 WS"**：全市场几千个 symbol 每秒拉一遍既打上游
又没人看。推送集合由**看的人**决定（兴趣集合），没人看的 symbol 不花任何上游
调用。

## 2. 兴趣集合：watcher 计数，不是连接列表

```
md:interest:{shard}   Hash    symbol → watcher 数（0 = 宽限期，见下）
md:released:{shard}   ZSet    symbol → 宽限期截止（Unix ms）
```

- 一条 WS 连接订阅 N 个 symbol → 每个 `HINCRBY +1`；断开 / `unsubscribe` → `-1`。
  计数降到 0 **不立刻删**，登记一个宽限期（默认 30s）：用户切走再切回来不闪空，
  也避免短命连接把上游打成脉冲。
- **去重发生在 symbol 层**：同一条连接重复订阅、URL 与 `subscribe` 消息重复、
  多个前端组件订阅同一个 symbol，都只算一个 watcher 计数增量（连接自己维护
  已订阅集合，重复的 `subscribe` 直接忽略）。poller 每轮按 symbol 列表拉一次
  上游，所以"100 人看 AAPL"和"1 人看 AAPL"的上游成本相同。
- symbol 在**三处**必须同一套写法：兴趣集合的键、快照 / tick 的 `symbol` 字段、
  分片哈希的输入。统一由 `normalize_symbol`（去空白、去 `^`、大写）处理，
  否则 `aapl` 与 `AAPL` 会各算一个 watcher、各拉一次上游。
- 宽限期清理放在 poller 的一轮里（`sweep_released`），不额外起定时器：
  **只有租约持有者**负责清理，多实例不会同时删。
- 计数是**全局**的（Redis），不区分实例：A 节点断线释放、B 节点仍在看，计数
  仍 > 0，poller 不停。

## 3. 分片 + 单写者租约

```
md:poller:lease:{shard}   String  owner（PX = 3 × poll 间隔），值 = api-{uuid}
md:seq:{shard}            String  tick 序号（INCRBY）
```

- symbol → shard：FNV-1a 64 位哈希对 `shards`（默认 4）取模。**必须稳定**：
  同一 symbol 在 API 节点、poller、WS 连接三处一定落到同一个 shard。用进程内
  随机盐会让多实例的 `md:interest:{shard}` 各写一份，上游负载按实例数放大。
- 每个 shard 一个 poller 任务。每轮先 `refresh_lease`（Lua：持有者 → PEXPIRE；
  否则 `SET NX PX`），**只有拿到租约的实例**才拉上游。租约 TTL 必须大于
  poll 间隔（配置保证 `lease_ttl = max(poll × 3, ...)`），否则两个实例会交替
  持有，等于没有单写者。
- 一个 shard 每轮：
  1. 续租（失败 → 本轮不拉）；
  2. `sweep_released` 清过期兴趣；
  3. `HGETALL md:interest:{shard}` 取 symbol；
  4. 按 `batch_size`（默认 100）分块调 `MarketProvider::snapshots`；
  5. 每行写 `md:snap:{symbol}`（PX 15s）并 `PUBLISH md:tick:{shard}`，序号来自
     `INCRBY md:seq:{shard}`。
- 单写者的收益：**上游负载 ∝ shard 数 × 轮询频率**，与 API 实例数无关。进程
  挂掉最多丢一个租约 TTL，新实例下一轮接手。`release_lease` 只释放自己的租约
  （Lua 比对 owner），停机不会误删别人的。

> 为什么是"租约"而不是 Redis Streams 的 consumer group：poller 要的是"同一时刻
> 只有一个写入者"的**互斥**，不是消息回放与 ACK。租约是几行 Lua，Streams 要
> 维护保留期、pending 与清理，收益为 0。

## 4. 首帧

建连（或重连）时，客户端**先要"现在是什么"，再要"变了什么"**：

1. 服务端登记兴趣（poller 下一轮开始拉这些 symbol）；
2. 读 `md:snap:{symbol}`（每行一个 key，TTL 15s）；
3. 缺的 symbol 等 poller 最多 `first_snapshot_wait`（默认 800ms，每 100ms 重试），
   仍缺就补**占位行**（只有 `symbol` / `market`，价格字段 `null`）；
4. 发第一帧 `{"type":"snapshot","market":"stock","as_of":…,"symbols":[…]}`；
5. 之后接 `broadcast` 增量，按连接过滤 + 合并，发 `tick`。

要点：

- **首帧是"当前值"，不是"某条 tick 的结果"**：快照帧没有 `seq`；客户端把后续
  tick 的 `seq` 当成"比首帧新"的凭据即可。
- 占位行让前端先画出横线 / 骨架，随后的 tick 填上；比"等 1s 什么都没有"可解释。
- 快照 TTL（15s）不是"数据过期就不用了"：它是**首帧保鲜期**，也是 Redis 里
  自然上限（没人看、poller 停了，key 自己消失）。真正的"新鲜度"由 tick 与
  前端的 5 分钟打印年龄清扫负责。
- 连上后再 `subscribe` 新 symbol：服务端登记兴趣并**立刻回一帧只含新 symbol 的
  `snapshot`**，不必等下一轮 poll。

## 5. latest-wins 与背压

行情 tick 是**可丢的最新值**：没人需要"漏掉的那 3 秒"，需要"现在是多少"。
整条链路上每一段都按这个口径实现：

| 环节 | 策略 |
|---|---|
| Redis Pub/Sub | at-most-once；发布失败**不重试**（下一轮 poll 会重新发更新的值） |
| 节点内 `broadcast` | 容量 2048；慢订阅者收到 `Lagged`，**丢掉积压**继续读最新 |
| 单连接待发队列 | `PendingTicks`：symbol → 最新一条（`seq` 更大才覆盖），每 `flush_interval`（100ms）刷一次 |
| 写 socket | 每帧有写预算（1s）；写缓冲满 → **丢这一帧**并记 `dropped_frames`，下一轮刷出更新值。写失败 / 连接断开 → 结束会话并释放兴趣，不积压到内存里 |
| 客户端 | 心跳 20s `ping`，`client_timeout`（60s）内没回 `pong` / 没任何上行消息 → `error idle_timeout` 后关闭 |
| 前端 | 同一 symbol 只保留最新 `PriceUpdate`；按 `seq` 丢弃重复 / 倒退的 tick；5 分钟没新打印就从 `prices` 清掉（回退到轮询值）；WS 写入 `['quote', SYMBOL]` 缓存时只合并价格字段，不 seed 新行 |

**不用有界队列 + 阻塞发送**：一个慢客户端会拖住整个节点的广播任务，最终所有
连接一起卡住。丢旧值、保最新值，才是行情该有的背压语义。写预算把"慢"限制在
**这一条连接**上：写不进去就丢帧，心跳与上行消息照常处理；一直不读的客户端由
`client_timeout` 收口。丢掉的帧数在本节点 `/ws/v1/market-data/status` 的
`dropped_frames` 里可观测（压测时用它区分"服务端发不动"与"客户端读不赢"）。

**at-most-once 是明确接受的语义，不是缺陷**：断线 / 丢帧期间漏掉的 tick
**不补发**，重连用首帧补；需要"不漏"的场景（审计、回放）读历史 HTTP。客户端
仍保留一道很便宜的防线：同一连接上，同一 symbol 的 `seq` 不增就不应用（重复帧
与乱序帧都不会把价格改回去）。`seq` 在 shard 内全局递增，按 symbol 看就是单调的；
重连时清空这份状态（Redis 重启会让计数器从头开始，新首帧才是权威）。

## 6. 多实例

```
浏览器 ──WS──> API 节点 A ─┐
浏览器 ──WS──> API 节点 B ─┼─ Redis Pub/Sub md:tick:{shard} ──> 每个节点再扇出
浏览器 ──WS──> API 节点 C ─┘
              poller：每个 shard 只有一个租约持有者在拉上游
```

- **兴趣计数全局**：谁在看都算数；节点断线只减自己那部分。
- **poller 单写者**：每个 shard 全集群只有一个实例打上游；API 扩缩容不改变上游
  负载。
- **tick 广播**：Pub/Sub 一次投递到所有节点，节点再按连接的订阅集合过滤。节点
  只收到"全集群的 tick"，但只发给自己的连接，所以单连接成本 ∝ 自己订阅的
  symbol 数。
- **序号**：`md:seq:{shard}` 全局递增，同一 shard 内单调；客户端只用它判断
  "比首帧新 / 比上一条新"，不要求跨 shard 连续。
- **重连**：客户端把当前订阅集合放进 `?symbols=`，新节点立刻按兴趣集合准备
  首帧；旧节点断开时释放计数（宽限期 30s 兜底）。
- 节点标识 `api-{uuid}` 只用于租约归属；同一进程重启换 uuid，旧租约靠 TTL 过期。

## 7. 与 Centrifugo 的对比

Centrifugo 是成熟的通用实时消息服务器（WebSocket / SSE / HTTP-stream，频道、
presence、history、集群、JWT）。**这一批没有选它**，理由是"用不上的能力不值得
多一个进程和一个协议"：

| 维度 | 本实现（Redis + axum WS） | Centrifugo |
|---|---|---|
| 进程 / 运维 | 复用已有 Redis；API 进程内 | 多一个服务（+ 配置 / 部署 / 监控 / 版本） |
| 协议 | 自家 JSON 帧（`snapshot` / `tick` / `ping`） | 通用协议 + 频道概念；前端要接它的 SDK |
| 鉴权 | 与 HTTP 面同一套部署边界 | JWT / connect proxy 需单独配 |
| 频道 / presence | 不需要（兴趣集合 = 订阅集合） | 有，但我们不需要"谁在线" |
| 消息历史 / 可靠投递 | **故意没有**（latest-wins） | 有（history / recovery），我们不需要 |
| 扇出模型 | Redis Pub/Sub + 进程内 broadcast | 自身集群（Redis / NATS / 内存引擎） |
| 规模 | 单部署数百～数千连接足够 | 大规模 / 多协议 / 移动端更合适 |

什么时候该换成 Centrifugo（或同类）：需要多协议（SSE / HTTP-stream / gRPC）、
需要消息恢复 / 历史、需要 presence 与在线统计、需要独立扩缩实时层、或前端已经
在用它。届时的替换点是**传输层**：兴趣集合、分片租约、首帧与降级语义都在
`roostbot-market-stream`，与"谁把帧送到浏览器"解耦。

## 8. 降级开关

| 条件 | 行为 | 前端 |
|---|---|---|
| `ROOSTBOT_MARKET_WS` 未设 / `0` | 不构造推送层（`AppState::market_stream = None`） | `features.market_ws = false`，不连 WS，继续轮询 |
| 开关开着，但启动时 Redis 连不上 | `from_env` 记 WARN 并返回 `None`（**不是启动失败**） | 同上；HTTP 行情不受影响 |
| 开关开着，但没有行情 provider | WARN + `None`（没东西可推） | 同上 |
| `ROOSTBOT_MARKET_WS_*` 取值非法 | **启动失败**（`Context("初始化行情实时推送失败…")`） | 部署纠正配置 |
| 运行中 Redis 断 | 会话发 `error` / 直接断开；poller 下一轮重试；租约靠 TTL 自愈 | hook 进入 `reconnecting`（指数退避，最多 30s）；轮询值继续显示 |
| 端点被调用但能力关闭 | `503 market_ws_unavailable`（**不是 404**：路由存在，部署没有推送） | 收到 503 = 握手失败 → 重连退避；能力位正常时不会走到这里 |
| 服务端发 `error` 帧 | 发完关闭 | hook 置 `disabled`，**不再重连**，等 `features` 刷新 |

配置（全部环境变量，非法值启动期报错）：

| 变量 | 默认 | 含义 |
|---|---|---|
| `ROOSTBOT_MARKET_WS` | 关 | 总开关（`1` / `true` / `yes`） |
| `ROOSTBOT_MARKET_WS_REDIS_URL` | `redis://127.0.0.1:6379` | 推送层 Redis（可与帧总线共用） |
| `ROOSTBOT_MARKET_WS_SHARDS` | `4` | 分片数（`md:interest:{shard}` 等） |
| `ROOSTBOT_MARKET_WS_POLL_MS` | `1000` | poller 间隔；租约 TTL = 3 × 它 |
| `ROOSTBOT_MARKET_WS_SNAPSHOT_TTL_SECS` | `15` | `md:snap` 保鲜期 |
| `ROOSTBOT_MARKET_WS_RELEASE_GRACE_SECS` | `30` | 最后一个 watcher 退订后的宽限期 |
| `ROOSTBOT_MARKET_WS_BATCH_SIZE` | `100` | 单次上游批量请求的 symbol 数 |
| `ROOSTBOT_MARKET_WS_MAX_SYMBOLS` | `200` | 单条 WS 连接最多订阅数（超了 400 / `too_many_symbols`） |

进程内固定参数（不走环境变量）：节点内广播容量 2048、首帧等待 800ms、合并刷出
100ms、单帧写预算 1s、心跳 20s、客户端超时 60s。改它们属于改语义，不是调部署。

## 9. 协议

`GET /ws/v1/market-data/{market}?symbols=a,b`（`market` v1 只接受 `stock`；
非法值 400 `unsupported_market`）。

服务端 → 客户端：

| `type` | 何时 | 字段 |
|---|---|---|
| `snapshot` | 第一帧；追订新 symbol 时补一帧 | `{market, as_of, symbols: [{symbol, market, name, price, change, change_pct, previous_close, open, high, low, volume, amount, source, as_of, bids, asks}]}` |
| `tick` | 增量（每个 symbol 每次刷出一条） | `{symbol, market, price, change, change_pct, previous_close, open, high, low, volume, amount, vwap, bids, asks, ts, seq}` |
| `ping` | 心跳 | `{ts}` |
| `error` | 致命错误，发完即关 | `{code, message}` |

客户端 → 服务端（可选）：`{"action":"subscribe","symbols":[…]}`、
`{"action":"unsubscribe","symbols":[…]}`、`{"type":"pong"}`。未知字段与未知
消息忽略（向前兼容）。

另外 `GET /ws/v1/market-data/status` 回 `{enabled, connections, shards, max_symbols,
dropped_frames}`：给运维与测试用，**不是**行情读接口，不做握手前预检（新前端直接
连，失败按重连退避）。`dropped_frames` 是**本节点累计**因写缓冲满而丢掉的帧数
（latest-wins 的正常代价，不是错误；压测时配合连接数看）。

tick 的当日字段与首帧 `snapshot` 同源、同一时刻：`open` / `high` / `low` /
`volume` / `amount` 源没有就是 `null`（不补 0）。其中 `volume` 与 HTTP 面口径
一致（A 股手 / 美股 / 港股股）；`vwap` 只在单位对得上时给（`amount / volume`，
美股 / 港股），A 股按手计的成交量会让均价放大 100 倍，因此**给 null 而不是给一个
口径不对的数**。tick 是"当前快照的播报"，这些是**当日累计值**，不是逐笔成交量。

## 10. 测试

| 层 | 用例 |
|---|---|
| `roostbot-market-stream`（unit） | 兴趣 +1/−1、宽限期清理、重新订阅撤销释放、快照 TTL、租约互斥与续租、序号单调、分片稳定、`market_of` 形状判断、帧编码、tick 带 OHLC/量额/VWAP、旧 payload 兼容、symbol 归一化 / 上限、`PendingTicks` latest-wins + seq 防倒退 |
| `roostbot-market-stream/tests/poller.rs` | 同 symbol 多 watcher 只打一次上游（provider 计数）、空兴趣不联网、宽限期内继续推最后一轮、首帧缺行补占位、Redis 不可达快速失败（< 3s） |
| `roostbot-api::routes::market_ws`（unit） | 首帧 `snapshot` + 增量 `tick`（含当日字段）、`subscribe` / `unsubscribe` 改兴趣计数、退订后不再转发、重连拿新快照、断开释放兴趣、**慢客户端丢帧且不拖住其它会话**（`StallingSink` + 写预算）、`status` 的 `dropped_frames`、503 `market_ws_unavailable`、非法 market / 缺 symbols / 超上限的 400 |
| 前端（vitest） | 特性门禁（两个开关任一关都不连）、首帧快照映射 + 写穿、tick 合并 + 用 tick 的当日字段补报头、`seq` 去重 / 防倒退 / 重连后接受新序号、缺失时用 `previous_close` 推涨跌、class share 双拼写、subscribe/unsubscribe 上行、ping→pong、断线清空 + 重连带 `?symbols=`、`error` 后不再重连、5 分钟打印清扫 |
| 压测（`scripts/load-market-ws.mjs`） | N 连接 × M symbol × T 秒的帧率 / 延迟分位 / seq 异常 / 错误；单实例与双实例各跑一组，数字见 §12 |

不依赖真 Redis / 真上游：全部用内存后端 + 假 provider；Redis 路径只用"连不上
必须快速失败"的用例覆盖。

## 11. 已知限制

- **只有股票快照**：poller 拉 `SnapshotKind::Stocks`；指数（`^GSPC`）等走
  `SnapshotKind::Indexes` 的 symbol 不推，前端会显示轮询值。v1 用 400
  `unsupported_market` 明确拒绝 `index`，而不是给一份空数据。
- **tick 的当日字段是累计值，不是逐笔**：`volume` / `amount` 是"当日已成交"，
  不能当某一次打印的量用（前端 `barData.volume` 仍填 0，避免分时图把日累计
  当成单笔累加）。`vwap` 只有 `us` / `hk` 有（A 股成交量按手计，口径对不上就
  是 null）；源没有五档 / 量额时同样是 null，**不补 0、不造数**。
- **1 秒级是 poll 粒度，不是逐笔**：源本身给的是快照，poller 间隔决定"多快"。
  调小 `POLL_MS` 会线性增加上游压力，调大则更省。
- **at-most-once**：断开 / 写缓冲满期间的 tick 不补发（重连用首帧补）。客户端
  用 `seq` 丢掉重复 / 倒退的帧，但**不能**用它要求"每条都到"；需要"不漏"的场景
  （审计、回放）应读历史 HTTP，而不是扩 WS 语义。
- **兴趣集合没有按用户计费 / 配额**：`MAX_SYMBOLS` 限制单连接，但多个连接
  仍可放大上游负载（每个不同 symbol 一次/秒）。部署层面应先有连接 / 用户限流；
  按用户配额留给后续批次，不假装已经有了。
- **压测是本地基线，不是容量承诺**：§12 的数字来自一台开发机 + 本地 Redis +
  真实上游，用来说明"连接数 / 实例数增长时帧率与延迟怎么走"，不能直接当生产
  容量；上游 QPS 与 Redis 规格变了要重跑。
- **前端 `ginlixDataEnabled` / `dataLevel` 是历史字段名**：形状保留给现有组件，
  语义已是"推送是否可用 / 粒度"；改名会波及 StockHeader / LegendStrip，
  不在本批。
- **#110 的盘口 / 逐笔 / 订单流不扩协议**：盘口直接读 v1 帧已有的 `bids` /
  `asks`（首帧与每个 tick 覆盖，源没有就是 null，回退到轮询快照）；逐笔与
  订单流**不用** `tick` 的当日累计 `volume` / `amount`，而是轮询已有
  `details/{stocks|indexes}/{symbol}`（1s，只在该面板打开时、只读当前 symbol）；
  指标读 #104 已合入的 `/market-data/indicators/{symbol}`（日 / 周 / 月），
  分时指标仍走图表自身的叠加。TradingView 条款未确认，不接入。

## 12. 压测（本地基线）

脚本只当客户端：`N` 条连接、每条订阅同一组 `M` 个 symbol、测 `T` 秒；`--urls`
给一个实例就是单实例，给两个（共用同一个 Redis）就是多实例。连接按轮转分配，
所以单/双实例的**总连接数**可以一样，方便对比。

```bash
# 单实例：100 连接 × 8 symbol × 20s
node scripts/load-market-ws.mjs \
  --urls ws://127.0.0.1:8111 --label single \
  --connections 100 --symbols AAPL,MSFT,NVDA,TSLA,AMZN,GOOGL,META,AMD --duration 20

# 双实例：200 连接（A/B 各 100）× 8 symbol × 20s
node scripts/load-market-ws.mjs \
  --urls ws://127.0.0.1:8111,ws://127.0.0.1:8112 --label dual \
  --connections 200 --symbols AAPL,MSFT,NVDA,TSLA,AMZN,GOOGL,META,AMD --duration 20
```

服务端起法（两个实例**必须共用同一个 Redis**，poller 才按 shard 单写者；这里用
DB 5 与本地 demo 的 `md:*` 隔离）：

```bash
export ROOSTBOT_MARKET_WS=1 \
       ROOSTBOT_MARKET_WS_REDIS_URL=redis://127.0.0.1:6379/5 \
       ROOSTBOT_DEV_NO_AUTH=1
ROOSTBOT_ADDR=127.0.0.1:8111 ROOSTBOT_DATA_DIR=/tmp/rb-load-a \
  target/debug/roostbot-server &
ROOSTBOT_ADDR=127.0.0.1:8112 ROOSTBOT_DATA_DIR=/tmp/rb-load-b \
  target/debug/roostbot-server &
```

**本地结果（2026-11-29，开发机；8 个美股 symbol，真实上游，tick 延迟 = 服务端
`ts` → 客户端收到）：**

| 场景 | 实例 | 连接 | symbol/连接 | 时长 | 帧数 | 帧率（总 / 每连接） | tick 延迟 p50 / p90 / p99 | 首帧 p50 / p99 | 错误 |
|---|---|---|---|---|---|---|---|---|---|
| 单实例 | 1 | 100 | 8 | 20s | _待填_ | _待填_ | _待填_ | _待填_ | _待填_ |
| 双实例 | 2 | 200 | 8 | 20s | _待填_ | _待填_ | _待填_ | _待填_ | _待填_ |

解读要点：

- **帧率 ∝ 连接数 × symbol 数**，不 ∝ 实例数：两个实例各扇出自己那部分连接，
  总帧率与同连接数的单实例基本一致；上游调用量只由**不同 symbol 数**决定
  （8 symbol/s），与连接数、实例数无关。
- tick 延迟的 p99 会贴近 `flush_interval`（100ms）：一条连接上同 symbol 的多次
  更新按 symbol 合并，最坏要等一个刷出周期。
- `seq: 重复 0 / 倒退 0` 说明合并与投递没有产生重复帧；`dropped_frames` 明显
  大于 0 时先看是不是客户端读得慢（压测机 CPU / 单进程事件循环），而不是先怀疑
  服务端。

## 13. 相关

- `docs/design/market-data.md`：HTTP 数据源 / 代理 / 缓存 / 降级（本批不改）。
- `crates/roostbot-market-stream/src/lib.rs`：crate 边界（为什么不是塞进
  `roostbot-market`）。
- `crates/roostbot-api/src/routes/features.rs`：`market_ws` 能力位。
- `apps/web/src/pages/MarketView/hooks/useMarketDataWS.ts`：前端 overlay + 降级。

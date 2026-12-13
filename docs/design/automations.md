# 自动化：触发类型与价格触发监控（B 批）

> 结论：自动化有两种"何时跑"：**时间**（cron / once，由数据库 `next_run_at` 调度）
> 和**行情**（price，由 worker 的常驻评估器 `price_monitor_tick` 每 30 秒评估）。
> 两者最终都走同一个执行入口 `automations::execute_fire`，起回合的校验 / 准入 /
> 落库只有一份。
>
> 代价：价格触发多了一个常驻轮询进程级组件（30 秒一次上游快照），并且去重状态
> 落在 `automations.metadata`（不是独立的 claim 表）。重估时机：如果后续接
> connector 触发（第三种来源）或需要跨副本强一致的 claim，再把"触发认领"收口成
> 一张 `automation_claims` 表。

---

## 1. 触发类型

`automations.trigger_type` 三选一：

| `trigger_type` | 何时触发 | 调度权威 | 配置 |
|---|---|---|---|
| `cron` | 按 cron 表达式反复触发 | `next_run_at`（数据库） | `cron_expression` + `timezone` |
| `once` | 只在 `next_run_at` 那一刻触发一次 | `next_run_at`（数据库） | `next_run_at` |
| `price` | 行情满足条件时触发 | 常驻评估器（无 `next_run_at`） | `trigger_config`（见 §2） |

- `cron` / `once` 由 worker 的 `automation_sweep`（5 秒一轮）用
  `for update skip locked` 认领到期行，推进 `next_run_at`、插执行记录、排
  `kind = automation_fire` 的 job——**触发与执行分离**的既有语义不变。
- `price` 没有"下一次到期时间"：它取决于行情，不能预先算。因此 `price` 自动化
  `next_run_at` 恒为 `NULL`，`automation_sweep` 不会认领它；评估由
  `price_monitor_tick` 负责。
- 价格触发命中后只做两件事：写去重记录（§4），调
  `crate::automations::execute_fire(state, id, None, false)` 起回合。
  `execution_id = None`、`manual = false`。`execute_fire` 看到 price 且没有
  执行记录时，先补一条 `trigger_kind = scheduled` 的 pending 记录再起回合
  （成功 / 失败 / 等待都要有行可结算）。去重不读这行。目标线程忙时，
  `price_monitor::ExecuteFire` 按 5 秒补排一条 `automation_fire`，与 cron 的
  等待轮询相同；起回合失败不另加重试，下一轮只看冷却。手动点「运行」走
  既有的执行记录 + job，同样起回合，不再结算成 `price_monitor_not_ready`。

### 1.1 worker 注册

```text
job kind:  price_monitor_tick
间隔:      30s（自排：本轮结束后把下一轮 enqueue 到 jobs）
```

- 与 `command_job_watch` / `approval_timeout_sweep` 同一套**"失败不双排"**约定：
  成功才自排下一轮；失败返回 `Err`，让 `JobRepo::fail` 按退避重排当前任务，
  避免一次数据库抖动留下"重试的旧链 + 新排的链"两条。
- 评估本身的失败（上游不可用、存储缺列）在 `tick` 内部消化成"本轮跳过"，
  **不**让 job 退避——价格监控是常驻评估器，行情抖动不该打断节奏。
- 30 秒是对齐 dsalpha `PriceMonitorService._POLL_INTERVAL` 的选择：比快照缓存
  TTL（5 秒）长，一轮拿到的是新行情；又比分钟级行情粒度短，价格穿越不会等太久。

---

## 2. `trigger_config`（price）

形状（与前端 `PriceTriggerConfig` 一致）：

```json
{
  "symbol": "NVDA",
  "market": "stock",
  "conditions": [
    { "type": "price_above", "value": 120.0 },
    { "type": "pct_change_above", "value": 5.0, "reference": "previous_close" }
  ],
  "retrigger": { "mode": "recurring", "cooldown_seconds": 3600 }
}
```

| 字段 | 语义 |
|---|---|
| `symbol` | 标的。`stock` 原样大写；`index` 去前导 `^` 再大写（与前端 `normalizeIndexKey` 一致） |
| `market` | `stock` → `/snapshots/stocks`；`index` → `/snapshots/indexes`。缺省 `stock` |
| `conditions` | 至少一条。**AND 语义**：全部满足才触发（与 dsalpha 一致，不支持 OR） |
| `retrigger.mode` | `one_shot`（缺省，最保守）/ `recurring` |
| `retrigger.cooldown_seconds` | 仅 `recurring` 有意义；缺省 3600 |

校验失败（缺 `symbol`、`conditions` 为空 / 非数组、阈值不是正数、冷却为负）
只跳过这一条自动化并记 `warn`，**不影响同一 tick 的其他自动化**。

---

## 3. 价格条件语义

`quote` 取一行批量快照里的 `price` / `previous_close` / `open`。

| `type` | 判定 |
|---|---|
| `price_above` | `price > value`（严格大于） |
| `price_below` | `price < value`（严格小于） |
| `pct_change_above` | `(price - reference) / reference * 100 > value` |
| `pct_change_below` | `(price - reference) / reference * 100 < -value`（`value` 是**正的跌幅幅度**） |

- `pct_change_*` 的 `reference`：`previous_close`（昨收，缺省）或 `day_open`（今开）。
  与 dsalpha 的 `ConditionEvaluator` 一致：跌幅条件写成正数阈值，`5` 表示"跌超 5%"。
- 参考价缺失 / 非正数 → 该条**不判定为命中**，计入 `missing_reference` 并记 `warn`，
  等下一轮行情（不能拿 0 当分母，也不能把"没有参考价"当成"跌幅 100%"）。
- 多条件 AND：遇到第一条不满足就短路，不会因为后面的条件再"命中一次"。

### 3.1 行情读取：一次 tick 一份批量响应

- 与 `/api/v1/market-data/*` 走**同一个代理层**（`market::proxy::forward`）：
  同一份上游（`ROOSTBOT_MARKET_BASE_URL`）、同一份缓存表、同一套 429 退避 / stale 降级。
- 路径与前端一致：

  ```text
  GET /api/v1/market-data/snapshots/stocks?symbols=NVDA,AMD,...
  GET /api/v1/market-data/snapshots/indexes?symbols=GSPC,...
  ```

- **每个 tick 每个 market 只发一次请求**（`symbols` 逗号拼接，`encode_segment`
  逐个转义）：N 条自动化共享一份行情，不按自动化逐条打上游。最多 2 次
  （股票 + 指数）。
- 一行快照同时带 `price` / `previous_close` / `open`，所以"每个 symbol 需要哪些
  参考价"不需要拆成多次请求：收集 symbol 后一次拿齐，评估时按条件取对应字段。
- 缓存 TTL 用 `ttl::SNAPSHOT`（5 秒）：一个 tick 内命中同一份缓存；跨 tick
  （30 秒）基本都打上游拿新价。行情是派生数据，缓存丢一次只是多打一次上游。

---

## 4. 触发去重与冷却

### 4.1 状态存在哪

`automations.metadata` 的 `price_monitor` 键（本模块独占这一格，不覆盖 `metadata`
的其他键）：

```json
{ "price_monitor": { "last_trigger_at": "2026-11-28T01:02:03.000Z", "last_price": 123.4 } }
```

为什么不是 `automation_executions`：认领发生在起回合之前，那时还没有行。
`execute_fire` 随后会补一条执行记录用来结算回合，但冷却 / `one_shot` 仍只读
`last_trigger_at`——执行记录是结果，不是去重依据。

### 4.2 规则

1. **从未触发过** → 触发。
2. `one_shot` → 触发过一次后不再触发（`last_trigger_at` 存在即短路）。
3. `recurring` → `now - last_trigger_at >= cooldown_seconds` 才触发；
   窗口内静默跳过。
4. **一个 tick 内同一自动化只评估 / 触发一次**：即使多条条件同时命中、即使存储层
   返回重复行，也只触发一次。
5. **多副本**：先按读到的 `last_trigger_at` 做纯判定，再用 CAS 认领
   （`update ... where coalesce(metadata->...->>'last_trigger_at','') = $读到的值`）。
   两个副本同时命中时只有一个 `rows_affected = 1`，另一个静默跳过。
6. **认领成功后才起回合**。起回合失败不重试（下一轮再看冷却），避免线程忙时
   每 30 秒烧一次；失败只记日志与摘要里的 `fire_failed`。认领本身失败
   （数据库错误）同样不触发——宁可晚一轮，也不在没有去重记录的情况下触发。

写回时间用 RFC 3339（UTC、毫秒、`Z`），与项目其它时间戳一致。

---

## 5. 与 A 批（自动化 API / 存储）的分工

| 谁 | 负责 |
|---|---|
| A 批（`routes/automations.rs`、`store/automation/**`、迁移） | `trigger_type` / `trigger_config` / `metadata` 的 schema 与 CRUD 校验；执行记录模型；`execute_fire` 入口 |
| B 批（`price_monitor.rs`） | 读候选、批量取行情、评估条件、去重 / 冷却、调 `execute_fire` |

约定的读取列（B 批只读这些，不自己加列）：

```sql
select id, name, trigger_config,
       metadata -> 'price_monitor' ->> 'last_trigger_at'
from automations
where trigger_type = 'price' and enabled
order by created_at
limit 500;
```

- 去重写回同样只碰 `metadata.price_monitor`（`jsonb_set` 合并，不清空其他键）。
- 候选读取失败（没有数据库 / 迁移还没到 / 列名不一致）→ 记 `warn`，本轮当
  "没有候选"处理，**不 panic、不反复重试**。
- `execute_fire` 的签名由 A 批拥有：B 批只在 `price_monitor::ExecuteFire` 一个
  适配器里调它（`(state, id, None, false)`）。执行记录由 `execute_fire` 在
  `execution_id` 为空且触发类型是 price 时补上；适配器只在线程忙时补排等待
  job。去重仍在 `metadata`，不依赖执行记录。

---

## 6. 未做的（已知边界）

- **connector 触发**：只有时间与价格两类。外部事件（邮件 / webhook / 消息）触发的
  自动化不在本批。
- **外部投递**：命中后仍是"往线程发 prompt → 起回合"，没有 webhook / 邮件 / 聊天
  推送。投递方式由执行层决定，price 触发不额外扩展。
- **交易日历 / 盘中边界**：没有开盘 / 收盘 / 午休 / 停牌判定。停牌时快照价不动，
  条件自然不命中；收盘后最后一份快照可能让"价格穿越"在盘后补触发一次。
  `recurring` 的默认冷却也因此退化成固定 1 小时，而不是 dsalpha 的"到下个交易日"。
- **盘前盘后价**：只用快照的 `price`，不读 `early_trading_*` / `late_trading_*`。
- **多条件 OR / 嵌套条件**：只有 AND。
- **强一致 claim 表**：去重靠 `metadata` + CAS，够用但不是独立的 claim 表；
  若未来需要审计"每次价格命中"或跨副本更强的一致性，再收口成 `automation_claims`。
- **精度 / 币种**：直接用上游 `f64`，不做货币换算、不按最小价位取整。

---

## 7. 实现索引

- 服务：`crates/roostbot-api/src/price_monitor.rs`
- worker 注册：`apps/worker/src/main.rs`（`price_monitor_tick`，30s 自排）
- 测试：`apps/server/tests/price_monitor.rs`（全部离网：假上游 + 内存候选 / 触发）
- 代理与缓存：`crates/roostbot-api/src/market/{mod,proxy}.rs`
- 行情契约：`docs/contracts/market-data.md`

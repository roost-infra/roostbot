# ADR 0031：每日市场洞察按用户缓存 + 数据库幂等键（#202）

- 状态：**已定（Accepted，P2 实施中）**
- 日期：2026-11-29
- 关联：#199、#202、#188（runtime context）、迁移 `0050_market_insights.sql`、
  `crates/roostbot-api/src/routes/insights.rs`

## 结论

`GET /api/v1/insights/today`、`POST /api/v1/insights/generate`、
`GET /api/v1/insights/{market_insight_id}` 三条接口由**后端自己拥有**洞察事实：

- 生成前先 `insert ... on conflict do nothing` 抢
  `unique (user_id, generation_key)` 的行，`generation_key = personalized:<UTC 日期>`；
- 当天已完成的直接复用（不调模型）；正在生成返回 409；失败 / 超时可重试；
- 内容由模型基于 `<runtime_context>`（用户持仓、自选、行情快照）生成，
  落库后 today / detail 读同一行。

## 代价

- 多一张表和一套 memory / PG 双实现；「今日」按 UTC 日切，暂不支持用户时区。
- 进程崩溃留下的 `generating` 行最多阻塞 5 分钟（stale 窗口），没有后台回收器。
- 生成是同步调用：模型慢时 POST 会等；前端已有"按 id 轮询"逻辑，后续可改异步。

## 何时重估

- 需要按用户时区 / 多类型（盘前、盘后）分别缓存时，把 `generation_key` 扩成
  `(kind, 本地日期)` 并补时区来源；
- 生成耗时成为体验瓶颈时，改为 worker 异步执行 + 前端轮询（接口形状不变）；
- 模型成本需要按时段限额时，在 claim 之前加计费 / 配额闸门。

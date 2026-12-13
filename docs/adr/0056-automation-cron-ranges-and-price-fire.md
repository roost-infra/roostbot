# ADR 0056：cron 接受范围与月末 `L`，价格命中补执行记录后起回合

- 状态：接受
- 日期：2026-12-13

## 结论

手写 cron 子集增加闭区间 `a-b`（含端点，可写进逗号列表）和**仅日字段**的 `L`
（当月最后一天，28/29/30/31 都算）。前端排班实际发出工作日 `1-5` 与月末 `L`
（`apps/web/src/pages/Automations/utils/cron.ts` 的 `buildCron`）。不引 cron crate。
不接受步进范围 `a-b/n`、英文星期名、以及 `L` 出现在日以外的字段。

价格自动化不再以 `price_monitor_not_ready` 跳过。手动触发沿用已有的执行记录 +
`automation_fire` job，worker 消费时起回合。行情命中仍调用
`execute_fire(id, None, false)`；执行器发现没有执行记录且类型是 price 时，补一条
`trigger_kind = scheduled` 的 pending 记录再走同一套起回合。去重仍只看
`metadata.price_monitor`。目标线程忙时，`price_monitor::ExecuteFire` 按 5 秒补排
一条 `automation_fire`，与 cron 的等待轮询相同。

## 代价

- `1-5 * * * *` 这类范围从 400 变成合法（这里是分钟 1–5）。以前的契约测试把它
  当成非法表达式。
- 价格命中在 `price_monitor_tick` 里同步起回合。一轮里多条命中会串行占用这条
  tick；只有线程忙才另排 job。
- 响应里的 `price_monitor_ready` 变为 `true`。前端 `Automation` 类型不读这个字段。
- 没有数据库的内存模式里，价格命中碰到忙线程没有 `jobs` 表可重排，执行记录留在
  `waiting`，由 abandoned 清扫收口。生产 worker 有库。

## 何时重估

- 需要 `a-b/n`、英文星期或 Quartz 的 `LW` 时再扩子集，或改引 cron crate。
- 价格命中多到 tick 租约（60 秒）不够时，改为只入队、不在 tick 里起回合。
- 需要跨副本审计每一次价格命中时，再把去重从 `metadata` 收口成 claim 表
  （`docs/design/automations.md` §6 已有这条）。

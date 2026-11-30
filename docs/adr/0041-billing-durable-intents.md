# ADR 0041：计费的持久化意图（关闭事实 + 回合结算）

- 状态：**已采纳（#294，#231 follow-up）**
- 日期：2026-11-30
- 关联：#231、#287、#294、ADR 0003

## 结论

账单要么由 Console 的幂等键去重，要么由本地一条**可重试的意图行**兜底：

1. **沙箱关闭**：新增 `sandbox_close_intents`（一段区间一行）。stop / reinstall
   在 provider 动作成功后先写意图、再写 `sandbox_runs` 事实行；delete 的软删与
   意图在同一事务提交，提交后才写事实行。事实行写失败（或进程在两步之间退出）
   时 worker 每轮把意图补写成事实行。
2. **回合结算**：`release_run_usage` / `charge_subagent_usage` 先把请求写进
   `run_settlements`（pending），再调 Console；成功后标 settled 并记
   `charged_credits`（409 先结算的行允许补写金额），失败按 `RetryClass` 更新同一行。
3. **任务链**：沙箱上报 / settle_pending 的认领失败仍自排下一轮，只有后继入队
   失败才让当前 job 重试；避免 jobs 重试耗尽后链条 dead。

资源侧：`tier_resources` 是创建规格与计费上报的唯一来源；运行开始时冻结档位/资源
快照，关闭按快照结算（运行中改档位只影响下一次启动）。

## 代价

- 每次成功 release / charge 会多一行 settled 记录（成功后多一次 DB 写入），
  `run_settlements` 随回合数增长；需要时再加保留期清扫。
- 关闭路径多一次意图写入 / 删除；delete 需要 store 层提供「软删 + 意图」原子方法，
  内存实现退化为只软删。
- 数据库持续不可用时意图也写不进去，本地只剩 error 日志；Console 仍是账本、
  幂等键防重复扣，但要做零窗口需要磁盘 spool 或上游按 run_id 重放。

## 何时重估

- Console 只接受 issue #231 的三段幂等键（不含 `started_at`）时，键格式与
  resume 区间去重需要重新设计。
- Console 套餐表给出正式档位资源后，从 `tier_resources` 一处替换（创建与上报共用）。
- `run_settlements` / `sandbox_close_intents` 增长需要保留期清扫，或数据库不可用
  窗口需要做到零丢失时。

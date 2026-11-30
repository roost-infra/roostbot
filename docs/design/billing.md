# 计费：沙箱区间、资源快照与结算意图

- 相关：issue #231、`crates/roostbot-api/src/computers.rs`、
  `crates/roostbot-api/src/billing.rs`、
  `crates/roostbot-db/migrations/0061_billing_usage.sql`、
  `0062_sandbox_close_intents.sql`
- 接口形状见 `contract/billing-sandbox-usage.md`。Console 仍是钱包 / 价格 / 订单的
  唯一真相；本仓只保存**待上报的用量事实**与**待重试的结算意图**，不建账本、不算钱。

## 一段沙箱运行 = 一个区间

区间身份：`(provider, sandbox_id, started_at)`，落在 `sandbox_runs` 主键上。

- 开始：`provider.create` 成功后把 `sandbox_started_at`、`sandbox_tier`、
  `sandbox_resources` 写进 `computers.provider_config`（内部列，不出现在响应里）。
- 资源快照：`sandbox_resources` 冻结**开始那一刻**的档位解析结果，关闭结算只用
  快照。运行中 `PATCH spec` 改 `resource_tier` 只对下一次启动生效，不会把旧区间
  按新档位计价。
- reconnect：只有此前确实 stop 过（`stopped_at` 非空）才开新区间、重写起跑时刻；
  探活到仍在运行的实例（Docker 对运行中的容器也回 `Ready`）保留原起点，避免截掉
  已产生的用量。
- 关闭：stop / reinstall 在 provider 动作成功后先写 `sandbox_close_intents`，再写
  `sandbox_runs`；delete 的软删与关闭意图在同一事务提交，提交后再写事实行。事实行
  写失败（或进程在两步之间退出）时 worker 每轮补写，日志不是重试机制；软删回滚时
  意图不存在，worker 不会把仍在运行的区间当成关闭事实。

## 上报与结算

- 沙箱用量：worker 认领 `sandbox_runs` 的未上报行（`report_lease_until` + CAS），
  用 `roostbot:<provider>:<sandbox_id>:<started_at_millis>` 幂等键上报；分类见契约文档。
- 回合 release / 子代理 charge：**先写 `run_settlements` 意图，再调 Console**
  （`crates/roostbot-api/src/billing.rs::settle_durably`）。成功标 settled 并记
  `charged_credits`；可重试失败保持 pending 由 worker 重试；409 按已结算留痕，
  成功回执可以补写 409 行缺失的金额。
- worker 的周期任务在认领失败时仍要自排下一轮：链条不能因为一次数据库错误
  在 5 次重试后 dead，计费恢复后却不再运行。

## 重估条件

- Console 若只接受 issue #231 的三段幂等键（不含 `started_at` 后缀），幂等键口径
  需要在 Console 侧确认后重估；如果必须去掉后缀，需要先解决「同一沙箱 resume 后
  新区间被上一段吞掉」的去重问题。
- `tier_resources` 目前沿用 `roostbot_sandbox::SandboxTier::resources()` 的文档值；
  Console 套餐表给出正式数值后，从同一函数替换即可（创建规格与上报共用）。
- 结算意图现在会为**每次成功** release / charge 留一行 settled 记录。若
  `run_settlements` 增长需要控制，可在确认审计口径后加保留期清扫（不影响重试）。
- 结算意图与成功回执的本地落库都要求数据库可用。若调用前写意图失败、且 Console
  成功时数据库仍不可写，本地只剩 error 日志（Console 是账本，同一幂等键保证不重复
  扣）。需要零窗口时，应引入跨进程磁盘 spool 或由上游按 run_id 重放结算，而不是
  在进程内继续加兜底。

# runs 崩溃恢复：租约 + 心跳 + 清扫（issue #55）

> 状态：已实现（迁移 `0046_run_heartbeat.sql`）
> 相关：issue #55、`docs/reference/pi-agent-lessons.md` §2、ADR 0013、`docs/design/thread-inbox.md`

## 0. 一句话

回合是**有租约的**：运行期间定期写心跳；心跳过期（默认 15 分钟）的 `running` 行
由清扫**条件 UPDATE** 收口成 `failed(error='interrupted')`，同时在历史里补一条
`error` item。线程因此**永远可以被重新起回合**，不需要人工改库。

## 1. 事故形状（为什么要做）

进程在回合中途死掉（OOM / 部署 / panic / 机器重启）后：

1. `runs` 行停在 `running`，没有任何代码会去改它——唯一终态入口是
   `TurnFinished`，一个**进程内事件**，进程死了就不会发生；
2. 部分唯一索引 `runs_one_running_per_thread` 让该线程无法插入第二个 `running`：
   - T9 之前：`POST …/messages` 永久 `409 turn_in_progress`；
   - T9 之后：消息被 steer 进 `thread_inbox`，但**没有人消费**它——形状变了，出口一样；
3. 附带伤害：`workspace_has_running_run` 恒真，拖住该工作区的搬家 / 改名。

`ROOSTBOT_TURN_LEASE_SECS` 治不了这个病：那是**进程内**tokio 看门狗，回收的是
`Semaphore` permit（内存背压槽位），**不碰数据库里的 `runs` 行**。

## 2. 为什么不抄 pi 的"开库翻状态"

pi 的 durable 是单进程 JSONL：`open()` 时把 `running` 翻回 `pending` 并计重启次数
（`scheduler.ts:483`）是安全的——只有它一个写手。

我们多进程共享 PG，同一行可能属于**另一个还活着的进程**。一启动就把所有 `running`
翻掉，等于把正在进行的回合杀掉。所以判定标准不是"谁先启动"，而是**租约**：

> 只有"最后一次证明自己还活着"已经早于 `now - lease` 的 `running` 行才允许收口。

这和仓库里已经存在的三处正确模式同源：

- `jobs.locked_at` 的可抢占租约（`repo/jobs.rs:78-83`）；
- `automation_executions.heartbeat_at` + `settle_abandoned`（`repo/automations.rs`）；
- `thread_inbox` 的 `update … where status='pending' … returning` 条件收口。

## 3. 数据模型（迁移 0046）

```sql
alter table runs add column heartbeat_at timestamptz;

create index runs_stale_running
    on runs (coalesce(heartbeat_at, started_at))
    where status = 'running';
```

三条约定：

1. **NULL 合法**。`heartbeat_at is null` 时用 `started_at` 兜底（`coalesce`）。
   刚准入、还没有第一拍心跳的 run 因此有完整的一个租约窗口；
2. **不回填旧行**。迁移时已经是 `running` 的行很可能就是崩溃孤儿；回填成 `now()`
   会让它们再骗一个完整租约。留 NULL → 首次清扫按 `started_at` 判定；
3. 部分索引只覆盖 `running` 行（数量 = 在飞回合数），表达式与清扫 SQL **逐字一致**
   （`coalesce(heartbeat_at, started_at)`），否则 PG 不会用它。

## 4. 心跳（写点：`conversation::spawn_run`）

```text
spawn_run
  ├─ RunHeartbeat::spawn(store, run_id, every=ROOSTBOT_RUN_HEARTBEAT_SECS, fencing=cancel_flag)
  ├─ engine.run()            ← 回合本体（可能几十分钟：长工具 / 审批等待）
  ├─ heartbeat.finish()      ← 引擎结束，开始收尾
  ├─ TurnFinished → RunRepo::finalize
  └─ heartbeat.stop()        ← 终态已落库，租约不再需要
```

- 心跳任务与引擎**并发**跑，所以 `code_exec`（上限 300s）、审批等待（默认 300s）、
  长命令交棒不会把租约耗光；
- 心跳 SQL 是 `update runs set heartbeat_at = now() where id = $1 and status = 'running'`。
  返回 `false` = 这行已经不是 `running`（清扫抢先收口）→ **取消在飞引擎**（fencing）。
  否则会出现"行已 failed、引擎还在写同一个回合"的两个写手；
- `finish()` 是 fencing 的例外：引擎自己刚写完终态时心跳也可能拿到 `false`，
  那不是被杀，不能反过来取消（否则每个成功回合末尾都有一条假告警）；
- 心跳失败只记 `WARN`、不重试：写不进去说明租约已经不属于自己。

## 5. 清扫（reaper）

```sql
update runs
   set status = 'failed', error = 'interrupted', finished_at = $now
 where status = 'running'
   and coalesce(heartbeat_at, started_at) < $now - $lease
returning id, thread_id, turn_id
```

同**一个事务**里给每条 `turn_id` 非空的 run 写一条历史 item
（`ItemKind::Error`、`status=failed`、正文见 `INTERRUPTED_ITEM_MESSAGE`）：

- 用户能看到它 → 历史自解释"这个回合为什么没有结尾"；
- **模型看不到它** → `HistoryProjection` 丢弃 `error` item，下一回合 prompt 不变；
- `turn_id is null`（进程死在 `TurnStarted` 落库之前）的 run 只收口账本，
  没有历史可补（`items.turn_id` 非空）。

**幂等 / 多进程安全**：条件 UPDATE 是 CAS。两个 worker 同时扫时，先提交的把行改走，
后一个在 READ COMMITTED 下重判条件命中 0 行——同一条 run 只会被收口一次，
不会写两条历史，也不会与 `finalize` 打架（那个也是 `where status='running'` 的 CAS）。

**调度**：

| 位置 | 时机 | 说明 |
|---|---|---|
| `roostbot-server` 启动 | 迁移之后、开始监听之前 | 重启后线程立刻能起回合 |
| `roostbot-worker` 启动 | 播种 `run_reaper` job 前 | 与上面同一份实现 |
| worker 的 `run_reaper` job | 每 60 秒自排下一次 | 数据库是唯一调度器。清扫失败也自排（只 `error!`），不让这条单链五次后进 dead |

`GET /health/ready` 能应答时，启动清扫已经跑完。

## 6. 配置

| 环境变量 | 默认 | 下限 | 上限 | 语义 |
|---|---|---|---|---|
| `ROOSTBOT_RUN_LEASE_SECS` | `900`（15 分钟） | `60` | `604800`（7 天） | 多久没有心跳算死了 |
| `ROOSTBOT_RUN_HEARTBEAT_SECS` | `30` | `5` | 租约的 1/3 | 心跳间隔 |
| `ROOSTBOT_SSE_HEARTBEAT_SECS` | `10` | `1` | — | 模型/工具静默多久发一帧 SSE `heartbeat`；`0`/`off` 关闭 |

非法值（非数字 / 负数 / 空白）→ 退回默认；比下限小 → 抬到下限；超过 7 天 → 夹到上限。
**不让进程起不来**：`u64::MAX` 若不夹，`chrono::TimeDelta::seconds` 会在启动期 panic
（chrono 0.4 接受的上限是 `i64::MAX / 1000` 秒）。
这是"防误杀"的配置，不是启动不变量。

`ROOSTBOT_SSE_HEARTBEAT_SECS`（issue #196）不是租约的一部分：它只决定**没有帧**
时向 SSE 广播 `heartbeat` 的间隔。内存后端的心跳是**瞬时帧**（只进实时通道，不进
回放缓冲 / 保留区，复用当前 seq）；Redis / NATS 暂回落到普通帧，见 ADR 0031。
两个心跳共用同一条 ticker（间隔取更短者），
数据库续租仍按 `ROOSTBOT_RUN_HEARTBEAT_SECS` 节流；关闭内容心跳时 ticker 回到
租约心跳间隔，行为与加它之前一致。反代建议见
`docs/design/web-chat-protocol.md` §4。

## 7. 误杀风险与边界

| 风险 | 缓解 |
|---|---|
| 长回合被误杀 | 心跳与引擎并发；租约默认 15 分钟 = 30 个心跳拍 |
| 数据库抖动导致心跳连续失败 | 允许连续丢 2 拍（1/3 规则），单拍失败只 `WARN` |
| 连接池耗尽导致心跳拿不到连接 | 15 分钟窗口；真耗尽了回合本身也写不进历史（先解决连接池） |
| 租约配成 1s | 抬到下限 60s |
| 租约配成 `u64::MAX` | 夹到 7 天；启动期不再在 `TimeDelta::seconds` 里 panic |
| 长 GC / 宿主机挂起 > 租约 | 无法完全避免；清扫后引擎下一次心跳拿到 `false` → fencing 自停，不会双写 |
| 多进程同时扫 | 条件 UPDATE 只让一个赢家写历史 |
| 收口后旧进程继续写 item | fencing 取消在飞引擎；即便晚几拍，item 写在已 failed 的 run 上并不破坏不变量（终态 CAS 会拒绝二次终结） |

明确**不做**的事：

- 不做"从断点继续跑这个回合"：回合的中间状态没有 checkpoint（ADR 0013 的边界），
  收口是**终止**而不是恢复；用户重发消息即可；
- 不动 `ROOSTBOT_TURN_LEASE_SECS`（内存 permit 租约）：它解决的是另一件事；
- 不在优雅关停时立刻收口本进程的 run：多副本下无法区分"我要退了"与"别人还活着"，
  统一交给租约；代价是关停后最多等一个租约才解开线程（可以 `SIGTERM` 后手工把
  这些行标 failed，属于运维操作，不在代码里做）；
- 不在清扫事务里改 inbox 语义（`claim_steering` 仍只认还活着的 `run_id`）。
  绑定到已收口 run 的 steer 会以 pending 留下；下一次回合边界，
  `claim_next_queued` 不看 kind、也不看 `run_id`，会把它当成 queued prompt
  再开一个回合（可能晚一拍；用户重发同一句会重复）。清扫不删除这些行。

## 8. 观测

- 日志：清扫成功一条 `WARN`（`run_id / thread_id / turn_id`），
  fencing 一条 `WARN`（`run_id`），心跳写失败一条 `WARN`；
- 排查"线程为什么 409 / 消息为什么没动"：
  ```sql
  select id, status, error, started_at, heartbeat_at, finished_at
    from runs where thread_id = $1 order by started_at desc limit 5;
  ```
  `status='failed' and error='interrupted'` + 历史里一条 `type=error` 的 item
  = 被清扫过，线程可以重发。

## 9. 测试

| 层 | 位置 | 断言 |
|---|---|---|
| 单元（DB SQL） | `crates/roostbot-db/src/repo/runs.rs` | 心跳只续 running；租约边界；条件 UPDATE 幂等；`heartbeat_at is null` 退回 `started_at`；无 turn 不写 item；收口释放唯一索引槽位 |
| 存储契约（内存 + PG） | `crates/roostbot-store/src/thread/mod.rs` | 未过期 → 不清扫且 `begin_run` 仍 `Conflict`；过期 → 收口一次 + 写 `error` item + 能再起回合；清扫后续租拿到 `false` |
| API 单元 | `crates/roostbot-api/src/run_lease.rs` | 默认 900s / 心跳夹取 / 非法配置；`u64::MAX` 夹到 7 天且 `lease()` / `cutoff_at` 不 panic；心跳推进时间；fencing 取消；正常收尾不 cancel |
| worker | `apps/worker/src/main.rs` | 清扫失败仍自排一次且返回 `Ok`；成功只一条后继；自排失败才返回 `Err` |
| 真库冒烟 | `scripts/pg-smoke.sh` §4b/§5b | 造过期 running 行 → 重启服务（启动清扫）→ 行变 failed + 历史多一条 error item + `POST …/messages` 回 202 `run_id`（真的开回合）；未过期的行**不被**误杀 |

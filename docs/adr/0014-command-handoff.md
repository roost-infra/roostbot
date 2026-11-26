# ADR 0014：长命令交棒（不杀命令，watcher 回写 item）

- 状态：接受
- 日期：2026-11-27

## 背景

`run_command` 是一条同步工具调用：命令跑多久，工具就等多久。但 `npm install` /
`cargo build` / `pytest` 动辄十几分钟，而回合有工具超时、用户还要能关掉页面。
两条退路都不行：等下去＝回合卡死；超时就杀＝用户丢了正在跑的构建（dsalpha 也不会停，
见 `tools/bash.py` 与 `command_handoff.py`）。

## 决策

1. **等待上限与命令上限分开**：
   - `timeout_ms`（默认 120s，上限 600s）进 `ExecRequest`，由 provider 执行；
     到点由 provider 终止（docker：kill 容器，见 `docs/design/sandbox-providers.md` §2）。
   - `wait`（`ROOSTBOT_COMMAND_WAIT_SECS`，默认 300s）只是**工具等多久**。
2. **到点交棒，不 abort**：写一行 `command_jobs`（`status=running`），工具立刻返回
   `{status:"running", job_id}`。执行 future 被移交给一个独立任务继续等，
   命令不受影响。
3. **回写在 worker，不在 API**：`command_job_watch`（每 5s 自排）认领
   `notified_at is null` 的已结束行，把结果 upsert 成 `ItemKind::CommandOutput`
   （item id = job id 派生）。API 进程重启只丢等待器，不丢账本。
4. **取消回合不杀 job**：回合取消只 abort 工具任务，执行任务是独立 tokio task。
   但也不假装"什么都没发生"：watcher 对"仍 running 且超过 `wait + grace`（120s）"
   的行写一条 `still_running: true` 的 item。
5. **不猜终态**：`SandboxProvider` 只描述机器生死，没有"某条命令跑到哪"的接口。
   进程重启后没人收口的行会停在 `running`；watcher 只提醒，不写 `failed`。

## 代价

- `command_jobs` 是一张新表 + 一个新 job kind（5s 一轮的空扫）。
- 交棒语义要写进工具文档（模型要能理解"job 还在跑"）。
- 进程重启后交棒行可能永远 `running`（见决策 5）。真需要收口时，
  加"启动时把超过 N 小时的行标 `killed`"的兜底扫描。

## 何时重估

- 需要"命令进度 / 增量输出"时：provider 得提供执行状态或日志端点，
  那时 watcher 才能从"只回写终态"升级成"边跑边流"。
- 交棒行长期 `running` 的比例不可忽略时：加启动兜底扫描，或把等待器放进容器内
  （runner 拥有命令生命周期，进程重启由容器状态回答）。

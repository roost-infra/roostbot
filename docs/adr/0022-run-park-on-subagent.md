# ADR 0022：父 run park 在子 run 终态（wait_agent 不占进程）

- 状态：接受
- 日期：2026-11-29
- 相关：issue #81、ADR 0016（子代理运行层）、`docs/design/run-recovery.md`（租约）

## 结论

`wait_agent` 不再在进程内 `await` 子 run：等待关系写进 `run_waits` 行，父回合以
`Flow::Park` 收尾（终态沿用 `interrupted`，释放准入槽 / 心跳 / 进程）；子 run
收口（watcher 正常结束，或崩溃后 `run_reaper` 收口）把行置 `ready`，任意进程的
waker 用条件 UPDATE 认领并起一个**续跑回合**，结果由 `ResumeCall::completed`
注入历史。

## 形态（在 issue 里先定下来的部分）

- **不加第 7 个钩子**：`Flow` 增加 `Park { reason, payload }`，只在 `before_tool`
  上有意义。位置必须在这里——`ToolCallStarted` 在派发之后才发，park 掉的调用
  不会在历史里留下一条没有结果的 tool_call；续跑回合物化
  `tool_call + tool_result` 时不会重复（与审批续跑同形）。
- **engine 扩展**：`EngineOutcome::Parked` + `ResumeCall::completed(call, output)`。
  `park` 的终态事件仍是 `RunFinished { status: Interrupted }`，不发
  `Interrupted` 事件（那会渲染成一张没人能答的审批卡）。
- **依赖行**（迁移 `0047_run_waits.sql`）：`parent_run_id` 唯一；状态机
  `waiting → ready → claimed → done`；认领带 `deadline_at`（等待超时）与
  `claimed_at` 租约（认领进程死了可被重新认领）。
- **唤醒**：数据是唯一调度器。`before_tool` 落行 + 同进程 park 定时器（加速）、
  watcher 收口后 `child_finished`（加速）、worker 的 `run_waker` job 每 5 秒一拍
  （跨进程兜底）。`start_turn` 的 `runs_one_running_per_thread` 是起跑 CAS，
  线程忙就 `release` 退避，不丢等待。

## 代价

- 一次 `wait_agent` 至少多一次 DB 往返、一条续跑回合（新的 `turn_id`）：
  历史里等待前后的内容分属两个 turn，前端会看到一个 `interrupted` 的回合边界。
- 续跑复用了审批续跑的"无 user 消息"形状；如果模型在同一次响应里还发了别的
  工具调用，它们没有进入历史（park 在派发前），模型需要重新发起。
- **嵌套等待不 park**：子代理自己再调 `wait_agent` 时退回旧的进程内阻塞。
  原因是子代理 run 的 watcher 只认第一次 run 的终态，park 产生的
  `interrupted` 会被它当成"子代理失败"，追不到 waker 起的续跑 run。深度上限
  只有 2，这个保守回退的代价有界。
- 需要 worker（或同进程 watcher / 定时器）才能推进；API-only 且进程在
  `child_finished` 的唤醒失败后死掉时，等待要等重启后的启动清扫才会被唤醒。
- `runs.status` 分不出"park"与"审批中断"；诊断要查 `run_waits`。

## 何时重估

- 需要"父回合不结束、保留完整工具批"时：改为引擎 checkpoint（ADR 0013 明确
  不做），届时 `Park` 可以只释放执行槽而不收回合。
- 需要 `wait_agent` 同时等多个子代理时：`ResumeCall::completed` 一次注入多个
  结果，`run_waits` 增加一行多目标（或一行一目标 + 批次 id）。
- 出现 API-only 部署（不跑 worker）且唤醒延迟不可接受时：把 waker 挂到 API 的
  常驻 ticker，或改用 LISTEN/NOTIFY。

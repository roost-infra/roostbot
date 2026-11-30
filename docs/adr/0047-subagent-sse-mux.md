# 0047 子代理实时卡片：父回合转发 `subagent_*` 帧

- **结论**：子代理仍是独立 thread/run（ADR 0006），但它的 RunHub 帧由
  `subagent_spawner::watch` 投影成父 run 的 `subagent_started` / `subagent_tool_call` /
  `subagent_tool_result` / `subagent_message` / `subagent_status` / `subagent_done`，
  帧上带 `agent: "task:<agent_id>"` 与 `parent_run_id`；前端 `projectFrame` 把它们
  映射到已有的 task 卡片通道。子代理执行语义、终态判定与落库路径不变。
- **代价**：父 run 的 SSE 帧量随子代理活动线性增长；父回合结束后转发即停，刷新恢复
  依赖 `GET /api/v1/threads/{id}/subagents`（列表 + 登记表最近状态）与线程历史里的
  `spawn_agent` artifact / `sub_agent_result`。多 worker 时 RunHub 跨进程订阅仍受
  `FrameBus` 后端（NATS/Redis）能力约束。
- **何时重估**：子代理并发上限显著提高、或在同一父回合里同时转发多层子代理导致
  父流带宽/回放缓冲（`MAX_RETAINED_FRAMES`）成为瓶颈时，改为独立的子代理 mux
  （v2 `stream` 的 task lane）或只转发增量摘要。

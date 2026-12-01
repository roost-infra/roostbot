# 0047：子代理实时卡片走「父 run SSE 转发」，不实现多路复用客户端

> 结论：`spawn_agent` 之后子代理的实时内容由服务端在 `subagent_spawner::watch`
> 里订阅子 run 的 `RunHub`，包装成 `subagent_*` 通知，用父 run 的
> `emit_live` 转发到父回合的既有 SSE；帧上带 `agent: "task:sa-xxx"` 与
> `parent_run_id`，前端 `projectFrame` 映射进既有任务卡片/handler。刷新恢复复用
> `GET /api/v1/subagents?parent_thread_id=` 与子线程 history，不新增 HTTP 接口。
>
> 代价：这些帧是**传输层**事件、不落 items（子代理的真相在子线程历史里），
> 所以父 run 结束后无法再推进卡片，刷新前的最后状态要等下一次列表读纠正；
> 每个在跑子代理多两个 `RunHub` 订阅端（转发 + 等待终态），按现有并发上限
> （默认 3）可忽略；`subagent_done.usage` 是回合累计值，做不到每次模型调用的
> 实时 token tick（引擎没有这一步的帧）。
>
> 何时重估：前端要接 dsalpa 的 `/stream?contract=v2` 多路复用（一个 socket
> 承载多 run 的 `chan_open/caught_up/close`）时，应把转发层换成真正的服务端
> mux；需要「子代理逐次调用 token」或「父回合结束后仍实时」时，要先让引擎产出
> 相应帧或改为可恢复的历史/事件源，而不是在传输层伪造。

## 背景

issue #306：`spawn_agent` 成功后父回合只发 `tool_call` / `tool_result` 和终态
`sub_agent_result` item，子代理运行中的消息、工具、状态没有进入父 SSE；前端
`useSubagentTabs` / `SubagentRun` 已存在，但 `projectFrame` 收不到 `subagent_*`
事件。要求是 spawn 后立即出现卡片并逐步更新，刷新后仍在。

仓库现状（评估过的事实）：

- `GET /threads/{id}/stream?contract=v2` 目前只是 `/events` 的单 run 适配
  （见 ADR 0031），**没有** dsalpha mux 的 `chan_open` / 每 run 游标协议；
- 子代理是另一条 thread（ADR 0006），子 run 的帧本来就在 `RunHub` 上，
  `watch` 已经在订阅它等 `turn_completed`（ADR 0022）；
- 前端 `processStreamEvent` 的任务车道已经能消费 `agent: "task:<id>"` 的事件
  （消息/工具/token/终态），缺的只是父 SSE 上没有这些事件。

## 选择

- **转发而不是新开客户端通道**：复用 ADR 0022 的 `watch` 订阅，把 child 的
  item/`item_delta` 映射成 `subagent_tool_call` / `subagent_tool_result` /
  `subagent_message`，`turn_completed` 在落库后统一收口成
  `subagent_status` + `subagent_done`。父 run 退役/子 hub 不可用时 no-op，
  不影响子代理执行与等待。
- **帧形状沿用 `Frame` flatten**：`agent` / `parent_run_id` 与 `type` 同级，
  前端按 `frame.agent` 路由，不需要在客户端维护第二套 run 游标。
- **卡片关联用持久化字段**：`spawn_agent` 的 `ToolResult.artifact` 带
  `{"task_id": "sa-…", "action": "spawned"}`，list 视图加 `task_id`；
  刷新后 toolCallId ↔ `task:sa-xxx` 由这两条结构化事实重建，不解析 preview 文本。
- **刷新恢复复用既有读接口**：父线程列表（`/subagents?parent_thread_id=`）建
  inactive 卡片，点击仍走 `/threads/{id}/tasks/{task_id}/history` 懒加载。

## 代价与边界

- 转发帧不落库：断线重连的父 run 回放里仍有它们（`RunHub` 保留期内），
  但父 run 退役之后不再产生；卡片停在 Running 是可能的，刷新由列表纠正。
- `subagent_done.usage` 只有回合累计值；引擎没有「每次模型调用」的
  `context_window` 帧，因此 token 在终态出现，不是逐步上涨。
- `interrupted` 按既有 `normalizeWireStatus` 归入 `error`（与 dsalpa 任务线一致）。
- 子代理批次默认并发 3（ADR 0006/0022），每个多一个订阅端，成本可忽略。
- **房间 SSE 有意不含 `subagent_*`**：`GET /api/v1/rooms/{id}/stream` 把房间线程
  这一 run 的帧广播给所有房间成员，而子线程历史是 owner-only（`owned_child`）。
  `subagent_*` 携带子代理的工具参数/结果、正文与推理，转发进房间会扩大读取面，
  所以房间流在回放段与实时段都过滤掉这些帧（父 run 自己的帧照常发）。受众可见性
  取更窄的一侧：房间成员看不到子代理的内部内容，要看就走 owner 的子线程历史。
- **展示转发与登记解耦**：转发任务是独立 task，登记终态/唤醒父回合最多只给它
  一个很小的有界宽限（2s）；转发丢帧或卡住不影响子代理收口。收口时读回合终态词
  也限时 1s（超时退回登记表词表），慢读同样不拖住登记与唤醒（PR #308 review（issue #306））。
- **转发帧与父 run 共用广播/回放窗口**：`subagent_*` 走父 run 的同一条 `RunHub`
  （实时 256 帧、回放 10k）。子代理大量增量会挤占父帧的回放窗口；客户端重连时
  若父帧已被挤出，按既有契约回落到 `GET /threads/{id}` 历史。这是"不新增通道"
  的代价，出现可感知的父帧丢失时再评估独立通道。
- **恢复按 task id 对齐，不带 child run 身份**：刷新列表与终态帧都按 `task:sa-xxx`
  归组；极端时序下（列表快照在 fetch 期间、且该 task 当时不在客户端终态表里）
  旧终态可能短暂盖住新 run 的卡片，直到下一次终态帧/刷新纠正。只影响展示，
  不影响服务端执行或权限；要彻底消除需让列表行携带 child run id。

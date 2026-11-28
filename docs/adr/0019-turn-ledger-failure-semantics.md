# ADR 0019：回合账本的失败语义（intent / effect / outcome）

- 状态：**提议（Proposed）。本 ADR 只定语义，不改实现。**
- 日期：2026-11-28
- 关联：issue #73、issue #55 / PR #70、`docs/design/run-recovery.md`、ADR 0013（items 是历史真相）
- 上游参考：`docs/reference/pi-agent-lessons.md` §2.1 的 effect sandwich

## 0. 一句话

有外部副作用的一步必须满足：**派发前先持久化 intent，结束后持久化 outcome**。
重启清扫看到"有 intent、没有 outcome"时，按工具类别的结论决定下一步：

- **重试安全**：允许模型/用户重试；
- **需轮询 handle**：只允许轮询已有句柄，禁止重新执行；
- **必须记为中断**：副作用未知，禁止自动重试，必须让人知道。

没有分类的工具一律按**必须记为中断**处理（fail closed）。

## 1. 背景：清扫现在只能回答"回合死了"，不能回答"做到哪了"

PR #70 给 `runs` 加了租约与心跳，`RunRepo::reap_stale` 用条件 UPDATE 把
心跳过期的 `running` 收口成 `failed(error='interrupted')`，并在同一事务里补一条
`error` item（`crates/roostbot-db/src/repo/runs.rs`）。这解决了"线程永远 409"，
但没有解决副作用语义：

- 收口文案是**无条件**的
  `"回合被中断：执行进程已退出……可以直接重发消息重试。"`
  （`crates/roostbot-store/src/thread/mod.rs:33` 的 `INTERRUPTED_ITEM_MESSAGE`）。
  这对只读工具成立；对 `run_command` / `execute_code` / MCP 下单类不成立。
- 进程可能死在"外部动作已经发生、结果还没落库"的窗口里。清扫只能看到
  `runs` 行，看不到"最后一次工具调用到底执行到哪"。
- 现有 `ToolCallStarted` 不是可靠的派发屏障：引擎**先 spawn 工具任务**，
  再到结果回收循环里发 `ToolCallStarted`（`crates/roostbot-agent/src/engine.rs`）；
  API 侧由 `HubSink` 把 item 推进无界队列后异步落库
  （`crates/roostbot-api/src/conversation.rs:58-75`）。因此：
  - 有 `ToolCall` item、没有 `ToolResult` item：**可能**执行了；
  - 没有 `ToolCall` item：**不能**证明没执行。
- 租约只证明**控制面进程**死了，不证明外部动作停了：交棒命令仍在容器/宿主机里跑，
  PTC 沙箱进程也可能继续。心跳 fencing 取消的是引擎，不是沙箱。

pi 的 effect sandwich 就是为这个窗口设计的：`commit intent → perform effect →
commit outcome`，重开落在 intent 阶段即表示"副作用可能已经发生"。

## 2. 术语与不变量

| 术语 | 含义 |
|---|---|
| **intent** | 派发前的持久事实：准备调用哪个工具、参数摘要、恢复类别、幂等键/句柄占位 |
| **effect** | 真实的外部动作（进程、文件、网络、消息、订单、键鼠……） |
| **outcome** | 结束后的持久事实：成功/失败 + 句柄 + 可审计摘要 |
| **effect unknown** | intent 已提交、outcome 未提交。语义只能是"**可能已发生**" |

不变量：

1. 对**非重试安全**的工具，intent 必须在 `tool.call` 之前**同步提交**；
   提交失败就不派发（宁可让这次调用失败，也不留无账的副作用）。
2. outcome 在工具返回后提交；进程崩溃时保持 NULL。
3. **intent + 无 outcome = 副作用未知**。这是清扫唯一可依赖的判据。
4. 反过来，**没有 intent 只能推出"没有派发过非重试安全调用"**，
   前提是第 1 条被实现。当前实现不满足第 1 条（见 §7）。
5. 账本记录的是"尝试过"，不是"没发生"。任何"证明没发生"的说法都需要外部系统配合。

## 3. 决策：三类恢复语义

| 类别 | 定义 | 模型/用户可以做什么 | 清扫要记什么 |
|---|---|---|---|
| **重试安全**<br>`RetrySafe` | 同参数重复执行不会产生额外副作用，或只是良性的覆盖/幂等删除 | 可以重试 | 不需要特殊处理；错误文案可以说"可重发" |
| **需轮询 handle**<br>`PollHandle` | 调用产生了持久句柄；状态只能由句柄/账本回答，不能靠重跑 | 只能按句柄轮询/等待/停止 | 把句柄写进中断收据，并指明查询入口 |
| **必须记为中断**<br>`Interrupted` | 没有安全的重试，也没有可轮询的句柄；副作用未知 | **不得自动重试**；必须让用户确认或换路径 | `effect_unknown=true`，在模型可见的地方说明 |

默认规则：**表里没有的工具 = `Interrupted`**。插件、动态 MCP、未来新增工具
都不会因为"没人分类"而被当成安全重试。

## 4. 工具分类表（每类一行结论）

"外部副作用"指回合之外可观察、可残留的变化；只读查询写"无/只读"。

| 工具 / 动作 | 外部副作用 | 结论 | 重启后的动作 |
|---|---|---|---|
| `read_file` / `list_dir` | 无 | **重试安全** | 直接重来 |
| `get_quote` / `get_daily_prices` / `get_market_overview` | 只读上游行情 | **重试安全** | 直接重来 |
| `list_bots` / `thread_status` / `load_skill` | 无 | **重试安全** | 直接重来 |
| `list_knowledge_notes` / `read_knowledge_note` / `search_knowledge_base` | 无 | **重试安全** | 直接重来 |
| `list_rooms` / `read_room` | 无 | **重试安全** | 直接重来 |
| `wait_agent` / `manage_chart_annotations(action='list')` | 无 | **重试安全** | 直接重来（`wait_agent` 的进程内 hub 缺口见 §7） |
| `update_plan` | 仅回合内 UI 状态 | **重试安全** | 整表覆盖，重来即可 |
| `write_file` / `write_knowledge_note` | 工作区文件 | **重试安全** | 同参数原子覆盖（同目录临时文件 + rename） |
| `manage_chart_annotations(action='remove'/'clear_all')` | 按 id 删除标注 | **重试安全** | 删除不存在的 id 是 no-op |
| `close_agent` | 取消子代理 | **重试安全** | 已结束视为成功（幂等） |
| `publish_artifact` | 制品版本 + 分享码 + 工作区事件 | **重试安全** | 按 `(workspace, path)` 复用；内容 `sha256`/入口不变就不出新版本 |
| `create_bot` | 新建 bot 行 | **重试安全** | 名字有部分唯一索引；重试可能得到 conflict，先 `list_bots` 确认 |
| `run_command`（**未交棒**） | 任意 shell 副作用 | **必须记为中断** | 没有 `command_jobs` 行；命令可能已经跑过，禁止自动重发 |
| `run_command`（**已交棒**，有 `job_id`） | 后台进程继续跑 | **需轮询 handle** | `GET /threads/{id}/commands`；执行面死后终态不可得，且 stop 是 501，见 §7 |
| `execute_code`（PTC） | 任意代码：工作区文件、网络、RPC 工具 | **必须记为中断** | `ptc_runs.run_id` 只是诊断句柄；沙箱进程可能仍在跑，不能安全重跑 |
| `execute_code` 脚本内的 RPC 工具调用 | 任意工具副作用 | **必须记为中断** | 当前没有按子调用落账；外层只能整体标中断 |
| MCP direct（**显式声明只读**且允许重试） | 外部只读 | **重试安全** | 只对白名单/annotation 成立；v1 默认没有这种声明 |
| MCP direct（默认/未知/写/下单类） | 外部不透明动作 | **必须记为中断** | 没有幂等键与状态查询；下单类不得自动重试 |
| `spawn_agent` / `delegate_to_analyst` | 建子线程并起回合 | **需轮询 handle** | `agent_id` / `task_id` + `subagents` 行；用 `GET /subagents` 查，不要重新 spawn |
| `send_message` | 给子代理追加一个回合 | **必须记为中断** | 没有幂等键；重发可能重复执行 |
| `schedule_wakeup` | 新增一条定时唤醒 | **需轮询 handle** | `thread_status.pending_wakeups` 能看到已有唤醒；确认没有再重排 |
| `report_to` | 父线程收件箱追加 | **必须记为中断** | 收件箱写入的 `idempotency_key=None`；重发会重复汇报 |
| `post_to_room` | 房间日志追加 item | **必须记为中断** | 每次新 item id；只能在 `read_room` 里人工核对 |
| `draw_chart_annotation` | 新增标注 | **必须记为中断** | 每次新 `annotation_id`；重来会重复画 |
| 桌面键鼠（WS，当前不是回合工具） | 真机输入 | **必须记为中断** | 没有 ack、没有账本；将来做成工具也只能按中断处理 |
| 工作区备份（HTTP，回合外） | 内容寻址快照 | **需轮询 handle** | `backup-status`；不属于回合账本，但语义按本表对齐 |
| 工作区恢复（HTTP，回合外） | 覆盖/恢复工作区文件 | **必须记为中断** | 破坏性操作，必须人工确认；不属于回合账本 |
| 未知 / 插件 / 未来工具 | 未知 | **必须记为中断** | fail closed |

说明：

- `publish_artifact` 的"重试安全"来自**内容去重**，不是外部系统幂等键：
  同一路径、同一快照内容不会追加新版本；文件在这期间被改写则会产生新版本，
  这是调用方可以接受的可见结果。
- `create_bot` 的"重试安全"来自名字唯一索引：最坏结果是 conflict，不会静默建两个。
- `schedule_wakeup` 的 handle 是唤醒行 id；模型在崩溃后没有这个 id，
  但 `thread_status` 能列出 pending wakeups，所以归入"轮询 handle"而不是中断。
- `execute_code` 即使有 `run_id` 也不归入"轮询 handle"：这个 id 只能证明
  "有一段脚本开始过"，不能回答脚本里哪个工具调用、哪次网络请求已经发生。

## 5. 与 #55 的租约/清扫怎么衔接

### 5.1 清扫时如何判定"这步的副作用未知"

**判据：同一 `run_id` 下存在 `intent` 行且 `outcome_at is null`。**

前提是 §2 不变量 1：非重试安全工具在派发前同步写 intent。这样：

- `intent` 存在、`outcome` 不存在 → 副作用未知；
- `intent` 与 `outcome` 都存在 → 该步已结束（成功或失败都可读）；
- 没有 `intent` → 没有派发过非重试安全调用（因为 intent 写在派发之前）；
  若最后一步是重试安全工具，可以安全重来。

清扫**不执行**任何工具、不重试、不回滚、不补偿。它只做三件事：

1. 用条件 UPDATE 收口 `runs`（#55 已有，不改）；
2. 查该 run 的未收口 intent，按 `recovery_class` 汇总；
3. 写一条**结构化中断收据**（见 5.3），并决定错误文案是否允许"重发"。

### 5.2 各类别的清扫动作

| 未收口 intent 的类别 | 清扫动作 |
|---|---|
| 全部 `RetrySafe`（或没有未收口 intent） | 收口 `failed(error='interrupted')`；文案可以写"可以直接重发" |
| 任一 `PollHandle` | 收口；把句柄写进收据（`job_id` / `run_id` / `agent_id` / `wakeup_id`）和查询入口；文案写"先轮询，不要重发" |
| 任一 `Interrupted` | 收口；标记 `effect_unknown=true`；文案写"副作用未知，禁止自动重试，请人工确认" |
| 同时存在多类 | **取最保守的一类**：`Interrupted > PollHandle > RetrySafe` |

句柄的查询来源（清扫可以直接 join，不需要模型先知道）：

| 工具 | 持久句柄 | 现有查询入口 |
|---|---|---|
| `run_command` 交棒 | `command_jobs.id`（`run_id` 可 join） | `GET /api/v1/threads/{id}/commands` |
| `execute_code` | `ptc_runs.id`（`run_id` 可 join） | **没有 HTTP/工具入口**；只能 DB 诊断（见 §7） |
| `spawn_agent` / `delegate_to_analyst` | `subagents.name` + `child_thread_id`（`parent_turn_id` 可 join） | `GET /api/v1/subagents` |
| `schedule_wakeup` | `thread_wakeups.id`（只有 `thread_id`，没有 run/turn 外键） | `thread_status.pending_wakeups` |

`thread_wakeups` 没有 run/turn 列，清扫无法严格按 run join。这是 §7 的缺口；
在此之前，`schedule_wakeup` 只能靠 `thread_id + prompt + fire_at` 近似匹配，
不能声称精确。

### 5.3 中断收据的形状（实现可引用）

建议在 `error` item 的 payload 或一个并列字段里带：

```json
{
  "kind": "effect_unknown",
  "recovery": "interrupted | poll_handle | retry_safe",
  "tool": "run_command",
  "call_id": "call_00_...",
  "effect_unknown": true,
  "handles": [
    {"kind": "command_job", "id": "…", "poll": "GET /threads/{id}/commands"}
  ],
  "message": "人读的解释"
}
```

要求：

- `recovery` 是 §3 的三个稳定字符串之一，供 #55 的实现直接匹配；
- `effect_unknown` 只由 `Interrupted` 产生；
- 没有 `handles` 时不能写"轮询"；
- 文案不得在 `effect_unknown=true` 时说"可以直接重发"。

### 5.4 模型重试的闸门

#55 的实现（以及后续任何重试入口）应调用一个**纯函数**：

```text
recovery_class(tool_name, args_json) -> RetrySafe | PollHandle | Interrupted
```

规则：

- 名字不在表里 → `Interrupted`；
- `run_command`：按"是否已经交棒"由调用时的句柄状态补充，默认 `Interrupted`；
- `manage_chart_annotations`：按 `args.action` 决定（list/remove/clear = `RetrySafe`）；
- MCP 动态名 `<server>__<tool>`：只有显式只读白名单才 `RetrySafe`，否则 `Interrupted`。

清扫只负责**记录结论**；是否允许模型重试由下一回合的入口读这条结论决定。
在 `effect_unknown=true` 时，模型不得用相同参数自动重发同一个工具。

## 6. 实现建议（不属于本 ADR 的强制决策）

1. **账本表**（名字待定，例如 `effect_intents`）：
   `(run_id, call_id)` 唯一，含 `turn_id`、`tool`、`args_sha256`、`recovery`、
   `handle_kind`、`handle_id`、`intent_at`、`outcome_at`、`outcome`。
   参数只存摘要求和脱敏预览，不存原始密钥。
2. **包装层**：在 `roostbot-api` 装配工具时给工具套 `LedgerTool`（与现有
   `timed_tools`、`DesktopAgentGate::wrap` 同一位置、同一手法），而不是逐个改工具。
   默认类别 `Interrupted`，所以新工具天然被覆盖。
3. **PTC RPC 子调用**：`start_rpc_bridge` 的 `dispatch_rpc` 也要经过包装层；
   给每次子调用分配 `<outer_call_id>:rpc:<n>` 的 `call_id`，否则脚本里的
   多个工具调用会共用外层 call id。
4. **同步落 intent**：非 `RetrySafe` 调用的 intent 插入要在 `tool.call` 之前
   commit；不要把它塞进现有的异步 item 持久化队列。
5. **outcome 尽力而为**：工具正常/异常返回都要更新 outcome；写失败只记日志，
   但下一轮清扫会把它当 unknown——这是安全的一侧。
6. **无数据库模式**：内存账本随进程消亡，本来就没有崩溃恢复语义；
   包装层应退化为 no-op，不要假装可恢复。

## 7. 现在做不到的语义，以及需要什么

| 现在做不到 | 原因（代码事实） | 需要什么 |
|---|---|---|
| **exactly-once**，或证明"副作用没发生" | 崩溃可以发生在"外部系统已提交、outcome 未写"之间 | 外部系统的幂等键或按客户端 id 查询；否则只能在 at-most-once（不重试）与 at-least-once（重试）之间选 |
| intent 一定先于 effect | 引擎先 spawn 工具任务，再发 `ToolCallStarted`；item 由无界队列异步落库 | §6 的同步 intent 包装层 |
| `run_command` 交棒后的终态 | `ExecServer` 只有"发起 + 等结果"，没有 status/kill；`stop_command` 明确返回 501（`routes/thread_lifecycle.rs`） | provider 侧 job 句柄 + status/kill API，或执行面自己把终态写回 `command_jobs` |
| `execute_code` 的沙箱生命周期 | 没有持久化沙箱进程句柄；`ptc_runs` 没有 watcher，`running` 行"不会被猜成终态"（`migrations/0024_ptc_runs.sql`），也没有查询接口 | 沙箱 handle + status/kill + 按线程查询 `ptc_runs` 的入口 |
| PTC 脚本内每个工具调用的副作用 | RPC 桥只转发 `Tool::call`，没有按子调用落 intent/outcome | §6 第 3 条的 RPC 子调用账本 |
| MCP 只读/破坏性分类 | `SnapshotTool` 只有 name/description/schema/binding，没有 MCP annotations | 持久化 `readOnlyHint`/`destructiveHint`/`idempotentHint`；没有就默认中断 |
| MCP 调用的重试安全 | JSON-RPC `id` 只是关联 id，不是幂等键；vendor 不支持 | 在 MCP 契约里透传幂等键，或由 vendor 提供按 id 查询 |
| `wait_agent` 重启后继续等 | `SubAgentHub` 是进程内 `Mutex<BTreeMap>`；重启后为空，`wait_agent` 找不到已有 agent，尽管 `subagents` 行还在 | 按父线程从 DB 重建 hub，或给 `wait_agent` 一条按 `subagents` 查询的实现 |
| `send_message` / `report_to` / `post_to_room` 去重 | 没有幂等键；收件箱列有 `idempotency_key`，但 `report_to` 传的是 `None` | 为这些动作定义稳定幂等键；items/inbox 支持按 key 去重 |
| `schedule_wakeup` 精确归属到 run | `thread_wakeups` 没有 `run_id`/`turn_id` | 迁移加列，或给唤醒一个幂等键 |
| `draw_chart_annotation` 去重 | 每次调用生成新的 `annotation_id` | 调用方提供稳定 id，或按内容哈希去重 |
| 桌面输入的可确认性 | WS 帧 fire-and-forget，没有 OS 级 ack | ack/可见状态，或永远按中断处理 |
| 模型看到"上一回合副作用未知" | `HistoryProjection` 丢弃 `error` item（ADR 0013），下一回合模型看不到中断收据 | 一条模型可见的中断收据（例如后续 `SystemMessage` item 或 `thread_status` 字段），否则"禁止模型重试"无法执行 |
| 清扫时 fence 掉沙箱 | 心跳只证明控制面活着；fencing 只取消引擎，不停沙箱 | 执行面租约/fencing token；在此之前 `failed` 只代表"控制面不再跟踪" |

明确不做：自动补偿/回滚。外部系统一旦提交，控制面没有通用的反向操作；
本 ADR 只要求把"未知"诚实记下来，把决定权交给用户或具体工具的补偿逻辑。

## 8. 代价

- 每个非 `RetrySafe` 工具调用多一次（派发前）到两次（结束后）数据库写入；
  只读/重试安全工具不写，成本集中在真正危险的动作上。
- 一张新表 + 迁移 + 清扫 join；#55 的 `reap_stale` 从"只改 runs"变成
  "还要读 intent 并生成收据"。
- 分类表是安全敏感配置：新工具默认 `Interrupted`，想放宽必须显式改表并测试。
- 若把中断收据注入下一回合的模型上下文，会改变 prompt 前缀，可能影响前缀缓存；
  只在 `effect_unknown=true` 时注入，把影响限制在真正需要的回合。
- 仍然没有 exactly-once；本 ADR 买到的是"不再假装知道"，不是"副作用不会重复"。

## 9. 何时重估

- `ExecServer` 获得 status/kill，或 provider 能写回命令终态 → `run_command`
  可以从"降级的中断"变成真正的 `PollHandle`。
- 沙箱 provider 获得持久 handle + status/kill → `execute_code` 可重估分类。
- MCP 快照开始保存 annotations / 幂等键 → MCP 行可以按工具细分。
- `SubAgentHub` 能从 DB 重建 → `wait_agent` 的缺口关闭，`spawn_agent` 的
  `PollHandle` 才真正闭环。
- 开始做自动重试/补偿 → 必须先有外部幂等键，并重新评估本表的默认值。
- 账本写入成为热点 → 再讨论批写/抽样，但不能牺牲"intent 先于 effect"。

## 10. 验收 / 给 #55 实现的引用清单

本 ADR 的验收标准：

- §4 每个工具类都有一行结论；
- #55 的实现可以直接用 §3 的三个稳定字符串和 §5.4 的 `recovery_class`
  决定 `error='interrupted'` 后是否允许模型重试；
- 清扫文案不再无条件说"可以直接重发"。

实现侧（后续 PR，不在本 ADR）：

1. 定义 `RecoveryClass` 与纯函数 `recovery_class(tool, args)`，覆盖 §4；
2. 建 intent/outcome 账本，包装层同步写 intent；
3. `reap_stale` 读取未收口 intent，按 §5.2 生成收据；
4. 中断收据进入模型可见的下一回合；
5. 测试：intent 先于 effect；崩溃在 intent/outcome 之间 → `effect_unknown`；
   三类工具各有一条清扫断言；未知工具默认中断；重试安全路径允许重发。

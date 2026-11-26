# 规划与任务识别

> 结论：分两级，**Codex 两级都有实现**，我们抄形状。
> - **回合级 plan**（已实现）：模型自己维护的 checklist，回答"这一步做什么"；
> - **线程级 goal**（未实现）：跨回合的持久目标 + 预算 + 自动续跑，回答"最终要达成什么"。
>
> 任务识别不做分类器——靠角色、工具面与提示词三层约束。

---

## 1. 回合级 plan（已实现）

### Codex 的做法

`codex-rs/protocol/src/plan_tool.rs`：一个 `update_plan` 工具，参数

```text
{ explanation?: string, plan: [{ step: string, status: pending|in_progress|completed }] }
```

要点：**整表替换**（没有 plan id、没有增删改单步）、只有三态、没有优先级/负责人。

### 我们的实现

| 位置 | 内容 |
|---|---|
| `crates/roostbot-tools/src/plan.rs` | `UpdatePlan` 工具 + `PlanState`（回合级持有者），上限 20 步 |
| `crates/roostbot-agent/src/plan.rs` | `PlanStep` / `PlanStepStatus`（agent 不依赖 protocol） |
| `crates/roostbot-agent/src/tool.rs` | `ToolOutput.events`：工具**捎带**内部事件，引擎按序发出 |
| `crates/roostbot-protocol/src/item.rs` | `ItemKind::Plan { steps }` |
| `crates/roostbot-protocol/src/notification.rs` | `item_updated`：同一 item id 整表替换 |
| `crates/roostbot-wire` | `AgentEvent::PlanUpdated` → 首次 `item_started(plan)`，之后每次 `item_updated(plan)` |

**为什么用 `item_updated` 而不是每条新 item**：计划是一个**持续存在的 UI 元素**，
前端按 `item_id` upsert；每次新建 item 会让列表越来越长。

**为什么工具事件走 `ToolOutput.events`**：工具拿不到 sink（`ToolCtx` 只有 id），
而给每个工具注入事件通道会把依赖搞复杂。返回值捎带是最小的接口。

---

## 2. 线程级 goal（Codex 有，我们未实现）

`codex-rs/ext/goal/` 是一个完整特性，值得照抄的四点：

### 2.1 对象

```text
ThreadGoal {
  objective            // ≤4000 字符
  status               // active | paused | blocked | usage_limited | budget_limited | complete
  token_budget         // 可选
  usage { tokens, elapsed_ms }
  remaining_tokens
}
```

### 2.2 三个工具，权限刻意不对称

| 工具 | 能做什么 |
|---|---|
| `get_goal` | 读目标 + 预算 + 已用 + 剩余 |
| `create_goal` | 建新目标（有未完成目标时会失败） |
| `update_goal` | **只能改 status**——预算与暂停由用户/系统控制 |

这条很关键：模型不能给自己加预算，也不能把 `budget_limited` 改成 `active`。

### 2.3 两条行为规则（写进工具描述，也是提示词约束）

- **`blocked` 需要连续 3 轮同样的阻塞条件**（含原始轮与自动续跑），才允许标记；
- **`complete` 必须是真的达成**，不能因为"预算快用完"或"我要停下来了"而标记完成。

这两条是防"模型过早放弃"和"模型假完成"的，比任何后处理都有效。

### 2.4 自动续跑（continuation）

目标处于 `active` 且预算未耗尽时，一个回合结束后系统会**自动起下一个回合**，
把 goal 作为 steering item 注入。这正是我们 `jobs` 表的用途：

```
turn_completed
  └─ worker 检查 thread.goal
       ├─ status = active 且预算未耗尽 → enqueue job(kind="goal_continue")
       └─ 否则不动（complete / blocked / budget_limited 就停）
```

**必须有的硬闸**：自动续跑没有预算上限 = 无限烧钱。Codex 用 `budget_limited` 状态兜住；
我们至少要有一条"每个 goal 最多续 N 轮 / 最多花 X token"的强制上限，且**由服务端检查**，
不依赖模型自觉。

---

## 3. 任务识别：不做分类器

Codex 里没有"意图分类模型"。它靠三层：

| 层 | Codex | 我们 |
|---|---|---|
| **角色** | `agent_type`（spawn 时选定）；`SessionSource` 区分 CLI/IDE/MCP | `Thread.mode`：`research` / `trade` / `code` |
| **工具面** | 角色决定挂哪些工具 | `mode` 决定工具注册表（交易模式才挂下单工具） |
| **提示词** | 每种 mode 有独立的 guidance 段 | 同一套模板按 `mode` 拼不同段落 |

第一版这样够用：

- 建线程时由用户显式选 mode（前端一个下拉框），或按入口推断（从 bot 来的 → bot 的 mode）；
- 首轮提示词里明确写"先判断这属于哪类任务，再决定是否需要计划"；
- **不做**离线分类器、不做意图标签体系——那需要标注数据，且更新成本高。

如果后期确实需要自动选 mode：用**便宜模型**在一次调用里做三选一打分（成本 ~100 token），
而不是训练分类器。这条写进未决问题。

---

## 4. 落地清单

| 事项 | 状态 |
|---|---|
| `update_plan` 工具 + 回合级 `PlanState` | ✅ |
| `plan` item + `item_updated` 通知 | ✅ |
| 工具捎带事件（`ToolOutput.events`） | ✅ |
| `Thread.goal` 持久化 + 三个 goal 工具 | ❌ 需要 store |
| goal 自动续跑（jobs） + 预算硬闸 | ❌ |
| `Thread.mode` + 按 mode 的工具面/提示词 | ❌ |
| 计划在长时间压缩后的保留策略 | ❌（压缩实现时一起做） |

## 5. 未决问题

1. **goal 与 turn 的关系**：一个 goal 跨多个 turn；`budget_limited` 时是静默停下还是发通知？
2. **自动续跑的节流**：连续续跑之间的最小间隔（防"模型每轮都说还没完"）。
3. **mode 变更**：线程跑一半能不能换 mode（换工具面）。倾向"不能"，与 `runtime` 同理。
4. **plan 的持久化**：现在是回合级内存态；压缩/重连后要不要恢复上一个计划？

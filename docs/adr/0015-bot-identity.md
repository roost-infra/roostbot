# ADR 0015：bot 是会话层的身份，线程属于它

- 状态：接受（批次 6b）
- 日期：2026-11-27

## 背景

批次 6 把 bot 做成了**产品对象**：用户手建、有名字与 role，房间/DM 里被当成员引用。
dsalpha 的 bot 不是这个意思——`112_bots_rooms.py` 的原文是 "the identity layer over
threads"：bot 是一个身份（name / persona / model / tools / approval / memory scope），
**线程属于它**；`services/bots/resolver.py` 是每回合的入口，"这一轮以谁的身份跑"
由线程带的 bot、或地方（工作区 / Home）的默认回答。

两者差一层：我们的 bot 没有归属、没有默认身份、也不参与回合装配，于是
"换个模型"只能新开线程，"哪个 bot 在回答"在线程上没有落点。

## 决策

1. **`bots` 补身份列**（迁移 `0021_bot_identity.sql`）：`workspace_id` / `persona` /
   `avatar` / `provider` / `skills` / `tools_allow` / `tools_deny` / `approval` /
   `memory_scopes` / `status` / `primary_thread_id` / `created_by`；`threads` 补
   `bot_id`（`on delete set null`）。
2. **resolver 的顺序是契约**（`roostbot-api/src/bot_resolver.rs`）：线程带的 bot →
   工作区的默认 analyst → Home 的 CoS（懒创建，`created_by = system`）→ `None`
   （legacy，不报错）。命中后 legacy 线程**只盖一次**（`update … where bot_id is null`）。
3. **模型优先级：`bot.model` > 线程设置 > 请求 > 目录默认**。身份带的模型**不**写回
   线程设置，所以 `PATCH /bots/{id}` 改的模型下一回合生效；"线程级 model 不可改"
   （409 `model_immutable`）仍然只管线程自己的设置。
4. **工具面在构造时过滤**（`tools_allow` 白名单、`tools_deny` 永远压过它），
   被滤掉的工具对模型不可见，而不是调用时才拒。
5. **审批档覆盖 `ROOSTBOT_GUARDED_TOOLS`**：`ask` = guarded 面（env ∪ 默认三个写工具）、
   `edits` = 只写类、`auto`/`full` = 不批；没有 bot 身份时 env 仍是 fallback。
   审批关掉**不等于**策略关掉：`ExecPolicy` / 工作区 `access` 仍在工具内生效。
6. **`paused` 的 bot 不回答**：`POST /threads/{id}/messages` → 409 `bot_paused`；
   线程、events、历史仍然可读。拒绝发生在盖章与建线程之前。
7. **回填口径照 112**：每个有线程的非 Home 工作区一个 analyst，线程指向它；
   **Home 不建 analyst**——Home 的身份是 CoS，由 resolver 懒创建，
   给 Home 回填 analyst 是角色回归，也会与 CoS 打架。存量 bot 能落到 Home 的落过去。

## 代价

- resolver 是每回合的一次存储读 + 可能的盖章写；线程表多一列与索引。
- 两套存储（内存 / PG）都要对齐"只盖一次"与"最老 analyst 是默认"的语义。
- `memory_scopes` / `skills` / `provider` 在**批次 6d 起已生效**：`workspace_composite_fs`
  按它们裁剪 `.agents/*` 挂载点（读 404 / 写 403 `memory_scope_denied`，空数组 =
  不限制，v1 兼容），`SkillFs` 按 `skills` 投影，模型解析按 `provider` 校验。
  这些只作用于 **agent 面**；HTTP `/memory`、`/workspaces/*/files` 仍按 principal 全量。
- 非 Home 工作区**不**懒创建 analyst（与 dsalpha 的 `ensure_workspace_bot` 不同）：
  没有 analyst 的工作区继续按 legacy 跑，分支 4 因此可达。
- 软删的 bot 同时被收成 `paused`；名字唯一性收窄到 `role = 'analyst'`
  （CoS 由服务端命名，不占用户命名空间）。

## 何时重估

- 需要"把 bot 搬到另一个工作区"或按工作区限制 bot 数量 → 补归属迁移与配额；
- 需要真正的记忆隔离 → `CompositeFs` 按 `memory_scopes` 选挂载点（批次 5b）；
- 房间/DM 的发送者也想落在线程身份上 → 线程 `bot_id` 与 `bot_threads` 的语义要再分；
- 需要 `bot_versions` 审计（dsalpha 有） → 当前 PATCH 不写版本行。

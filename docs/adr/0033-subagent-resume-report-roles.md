# ADR 0033：子代理对齐（resume / update / report / 角色预设 / 独立目录）

- 状态：接受
- 日期：2026-11-29
- 相关：issue #190、ADR 0006（子代理就是另一个 thread）、ADR 0008 / 0013（items 是历史）、
  ADR 0016（子代理运行层）、ADR 0022（父 run park）、issue #177（分析师角色与技能物化）

## 结论

在**不改数据模型**的前提下把子代理补齐到"能续跑、能改契约、能收结构化报告、有角色、
有独立工作目录"：

1. **`resume`**：断点 = 子线程里的**水位**（`turn_id` + `item_seq`）+ 产物路径 + 结案报告。
   不复制 messages —— 历史本来就在子线程的 items 里（ADR 0006/0008），`resume` 只是给
   同一条子线程**再起一个回合**，并用断点生成开场白（上次做到哪儿、上次结论与产物、
   现在的目标与约束）。
2. **`update` 与 `send` 分开**：`send` = 追加对话（给子代理加一句话）；`update` = 改
   **任务契约**（目标 / 约束）。在跑 → 写一条 `InboxKind::Steer` 绑当前 run，下一个
   步骤边界生效；已结束 → 落进断点，下一次 `resume` 带着新契约起跑。
3. **结构化报告**：`{summary, artifacts, findings, status}` 由 `report_to` 写入子代理
   断点（`subagent_checkpoints.report`）并照旧投进父线程收件箱；父代理从 `wait_agent`
   的返回值里直接拿到这四个字段（另有 `read_agent_report` 供事后重读）。
4. **角色预设**：`assets/subagent-roles/catalog.json`（`include_str!` 编入）定义
   `name / description / role_prompt / tools / deny_tools / skills`。三条生效路径：
   `role_prompt` 进会话 system 的**角色段**、`tools`/`deny_tools` 与 bot 的权限快照
   **相交**（只收窄，不放权）、`skills` 并进这一回合的技能白名单。
5. **独立工作目录**：每个子代理的工作目录是工作区里的 `.subagents/<sa-xxxxxxxx>`。
   文件工具的默认后端、`run_command` 的 cwd、远端沙箱的映射三处**同一算法**。

## 形态（在 issue 里先定下来的部分）

- **断点不存 messages**：`subagent_checkpoints` 一名字一行（迁移 `0050`），列按写入者
  分工（报告 / 水位 / 目标约束）；写入是**列级 patch**（`coalesce`），三个写入者互不
  覆盖。读永远是并集。
- **一条 SQL 覆盖"建断点 + 改一列"**：`insert … on conflict do update` 每列 `coalesce`，
  调用方不需要先问"有没有行"。
- **子代理身份进 `threads.settings.metadata.subagent`**（`{role, dir}`，jsonb，加性字段）：
  不用迁移，且 `sync_session_system` / `spawn_run` / `turn_exec` 三处都从同一处读。
- **角色目录是配置不是代码**：校验（名字唯一、非法空白名、空条目）在第一次读取时炸；
  未知角色名**不报错**（交棒路径传的是 bot 的 role 自由文本），按"不收窄"处理并记
  DEBUG 日志。
- **渲染顺序**：基础提示 → Bot 身份 → **子代理角色（含工作目录）** → 投资画像 →
  技能清单。角色段只有子代理线程有；普通线程的字节与引入之前逐字节一致（前缀缓存
  不受影响）。
- **工具面只窄不宽**：角色白名单与当前 allow **相交**（当前 allow 为空 = 全集时用它），
  黑名单**并入** deny。两者**零交集**时（角色写了这个工作区没有的工具名）保持身份的
  工具面并记 WARN：既不取角色白名单（那是给身份加权限 = 放权），也不退成全量（同一件事）。
  只读之类的意图由 `deny_tools` 表达，它永远权威。
- **报告是"本回合"的**：`reopen`（`send` / `resume` 起新回合）时清掉断点里的
  `report` / `artifacts`，保留 `goal` / `constraints`（后者是跨回合的任务契约）。
  收口时若本回合有报告就用它、没有就用最后一条 `agent_message` 兜底，并把 `status`
  一律改成**真实终态**（`report_to` 写的是它自己的声明，不知道回合最后失败与否）。
- **新工具三个**：`update_agent` / `resume_agent` / `read_agent_report`，`send_message`
  与 `close_agent` 语义不变，`wait_agent` 的返回值多一个 `report` 字段。
- **没有新 HTTP 端点**：能力都在工具面（模型用），`GET /api/v1/subagents/{name}` /
  `PUT` 的语义与形状不变，因此 `contract/implemented-routes.json` 无需重生成。

## 代价

- 一个子代理的"上下文恢复"依赖子线程 items 的可读性：子线程被删（`DELETE
  /subagents/{name}` 只解除关联，不删线程）或 items 被保留策略清掉时，`resume` 能恢复
  的只有断点里那几个字段，不是完整历史。
- 断点的水位（`item_seq`）目前只记录、不参与裁剪：`resume` 不用它截断历史。它存在是
  为了"这条断点覆盖到哪"在审计里可查（以及将来真要做截断时有依据）。
- `update` 打在**在跑**的子代理上是 steer 语义：模型在下一个步骤边界才看到，同一步里
  已经发出的工具调用不会被追回（与 T9 steering 的既有语义一致）。
- 角色只影响**工具面 / 提示词 / 技能白名单**，不影响模型：模型仍由父线程的 bot 身份
  决定（与 Codex 的 `agent_type` 一致，避免模型在运行时把自己换成更贵的）。
- 独立目录是**约定 + 默认根**，不是安全边界：子代理仍能用绝对路径或 `..`
  （在 `LocalFs` 的策略允许时）碰到工作区其它地方；真正的隔离仍靠沙箱 provider。
- 远端 provider 的子目录映射依赖"工作区根被挂到容器某个路径"这一前提；因此
  `workspace_composite_fs_in` 与 `turn_exec` 用同一个拼接算法，任何一方改动都必须
  同时改另一方（两处漂移 = 容器里文件工具与 `run_command` 看到不同目录）。

## 何时重估

- 需要"子代理被回收后仍能从断点重建完整上下文"时：断点要带 items 的快照（那会引入
  两份真相，必须先改 ADR 0008 的结论）。
- 需要角色影响模型 / 审批档时：角色要升级成 bot（`create_bot`，issue #177 的方向），
  届时 `metadata.subagent.role` 应改为"指向某个 bot"而不是目录里的名字。
- 需要真隔离（子代理看不到父目录）时：独立目录要变成挂载级的边界（沙箱 provider 层
  解决），而不是默认后端的根。
- 需要 `update` 追回已经发出的工具调用时：那是引擎的 checkpoint 能力（ADR 0013 明确
  不做），不是这一个工具的语义。

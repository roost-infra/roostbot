# ADR 0047：子代理按 dsalpa 语义执行（硬工具面 / 后台无提问 / workflow 必需步骤）

- 状态：接受
- 日期：2026-12-01

## 结论

`spawn_agent` 与 workflow `agent` step 派生出的线程都是**后台** run：

1. 角色预设的 `tools` / `deny_tools` 是硬工具面（`TurnTools::with_role`），
   条目支持尾部 `*`（`a-share__*`）覆盖运行时才存在的 MCP 工具名；
   预设 / sidecar MCP 工具在装配末尾再按同一份快照筛一次；
2. 后台线程移除 `ask_user`，且不装 `AskUserGate` / `ApprovalGate`，改由
   `BackgroundToolGate` 执行"只读 auto、需要人的动作直接 `Refuse`"；
3. workflow `agent` step 新增 `required` / `schema`：`required` 失败或输出
   `null` 是 run 级失败（`RequiredStepFailed`），`schema` 校验失败按步骤失败。

## 代价

- 后台子代理不能再向用户澄清（调用级错误回灌，模型只能基于已有信息继续）；
- `required` 让"单步失败不拖垮 run"的默认 continue 语义对关键步骤失效；
- 角色白名单支持前缀通配，`allowed_by` 的判定多一条分支（只影响显式带 `*`
  的配置，精确名字行为不变）。

## 何时重估

- 出现"需要人确认的后台任务"产品需求（例如可暂停的自动化）时，用显式的
  interrupt 配置恢复 HITL，而不是放宽默认拒绝；
- MCP 工具名不再需要通配（能在定义角色时静态列全）时，删除前缀匹配；
- workflow 需要按步骤重试预算时，把 `required` 扩成重试策略而不是继续加布尔位。

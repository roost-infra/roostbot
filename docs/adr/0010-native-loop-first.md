# ADR 0010：默认用手写 loop，ACP harness 只做可选 runtime

- 状态：接受（补充 ADR 0002）
- 日期：2026-11-26

## 背景

`roost-cloud` 证明了"同一套控制面跑多个 ACP harness"可行：DSH / Claude Code /
Grok Build 共用 ACP，Codex 用自己的 app-server。于是有个自然的想法：
**既然现成 harness 更强，为什么不直接用它，省掉自己写 loop？**

## 决策

**默认 runtime 是自带 loop（`kind: "native"`），ACP harness 作为可选项。**

理由三条，按重要性排序：

### 1. 差异化能力只能在 loop 里

产品的差异化不在"模型会不会调工具"，而在这一圈：

| 能力 | 自带 loop | ACP harness |
|---|---|---|
| 平台工具（行情、订单、制品、记忆） | 原生注册 | 只能经 **MCP** 注入 |
| 交易审批（`order_governance` + 限额规则） | 中间件里，强制 | 只能靠 harness 自己的审批（且 ACP 桥接当前是坏的） |
| PTC 模式（LLM 写脚本在沙箱跑） | 核心实现 | **没有**——harness 用自己的 bash/edit 工具 |
| 上下文策略（压缩阈值、工具面冻结、prompt 缓存断点） | 完全可控 | harness 自己的策略，不可注入 |
| 计费与用量归因 | 每个 token 都看得见 | 依赖 harness 上报（roost-cloud 实测：**usage 未归一化**） |

一旦把 loop 交给 harness，上面五项全部变成"要看 harness 愿不愿意"。

### 2. 审批必须由平台掌握（安全）

ACP 的权限桥接在 roost-cloud 实测是坏的（SDK 内部 `-32603`，循环引用序列化失败），
表现是**harness 的权限询问被静默忽略，回合照常完成**。

对一个能下单的产品，这条是致命的：不能让"审批"降级成"harness 的心情"。
自带 loop 里审批是普通中间件，走到第几步、问不问、拒绝后怎么收敛，都由我们决定。

### 3. harness 自带工具会绕过我们的策略

每个 harness 都有自己的 `bash` / `edit` / `apply_patch`，直接在工作区里执行。
这些调用**不经过**我们的 `ExecPolicy` 与 `SandboxPolicy`（除非把它们关掉）。
对一个要跑资金相关命令的产品，这等于开了一个我们看不见的口子。

## 但 ACP 仍有明确用途

| 场景 | 用哪个 runtime |
|---|---|
| 产品默认（研究、行情、交易、简报） | **native** |
| 用户明确要"像 Claude Code 那样改代码" | `claude-code` |
| 用户有 Codex 订阅、想用它的沙箱 | `codex` |
| 自托管者已经装了 DSH / Grok | `dsh` / `grok-build` |

也就是说 `Thread.runtime` 从第一天就是有意义的：默认 `native`，可选其它。

## 代价

- 我们要继续投入 loop 与中间件（这是已知的最大工作量）。
- 两种 runtime 的事件归一化都要维护（已有 `AgentEvent` 作为统一目标）。
- 多 runtime 让测试矩阵变大；缓解：把 ACP 适配器放在独立 crate，按需编译。

## 何时重估

满足任一条，就把对应 ACP harness 提到"与 native 平级"甚至默认：

1. 平台把交易/审批搬到**控制面**（回合结束后统一结算），loop 里不再需要强制审批；
2. ACP 权限桥接修复，且能携带我们的 `approval_id`；
3. 某个 harness 的能力明显超过我们能维护的 loop（例如原生支持子代理编排与压缩），
   且我们的差异化能力已全部通过 MCP 覆盖。

## 附带决定

`GET /v1/runtimes` 从第一天起就返回 `native` 一项（`available: true` 恒真），
这样前端选择器的形状从一开始就是最终的，不用等 ACP 接入再改。

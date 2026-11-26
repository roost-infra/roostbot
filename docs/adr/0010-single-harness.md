# ADR 0010：只做一个 harness —— 自研 loop，不引入多 runtime

- 状态：接受（**取代 ADR 0010 早期版本**：曾计划 native + ACP 多 runtime）
- 日期：2026-11-26

## 背景

我们评估过两条路：

1. **自研单一 harness**：一个 loop + 中间件 + 工具层，所有线程共用。
2. **多 runtime**：抄 roost-cloud 的四层模型（Control Plane / RuntimeManager / Provider / AgentAdapter），
   每个线程可选 dsh / claude-code / codex / grok-build。

第 2 条在 roost-cloud 里已被验证可行（四个 Bot 同一 workspace 各自跑通），但它带来的成本是持续的：

- 能力矩阵（4 harness × 6 能力位）驱动前端分支；
- 两套协议客户端（ACP + Codex app-server），而 ACP 的权限桥接实测是坏的；
- 每个 harness 一套私有事件要归一化；
- 审批与用量被 harness 接管，产品最需要控制的两件事反而失控。

## 决策

**只做一个 harness：`roostbot-agent` 的 loop。**

1. 不引入 `AgentAdapter` / `RuntimeProvider` 抽象，不做 `Thread.runtime`。
2. 外部 CLI（Claude Code / Codex / Grok / DSH）作为**工具**被 loop 调用，不是并列 runtime。
3. 会话状态、审批、用量、上下文策略全部由我们掌握。
4. 保留 `Model` / `Tool` / `AgentSink` 三个 trait 作为接缝；将来真需要第二个执行器时是新增实现。

## 代价

- Claude Code 类 CLI 的"自主多轮"能力被削弱：它只能在一个明确任务内自己跑，不能接管整个会话。
  对 `claude_code` 这个产品功能（"给个任务，拿结果"）够用。
- 如果某个外部 harness 出现了我们做不到的能力（比如原生子代理编排），我们要自己补。

## 何时重估

满足**全部**三条时，重新考虑多 runtime：

1. 出现一个外部 harness，其能力明显超过我们能维护的 loop；
2. 我们的差异化能力（平台工具、交易审批、PTC、上下文策略）已能全部通过工具/MCP 注入；
3. 审批与用量可以在控制面闭环，不依赖 harness 上报。

# 骨架清单：抄了哪些设计、哪些还没实现

> 例外：**agent loop 已经不是骨架了**（流式、取消、工具超时、审批、用量、步骤上限均已实现，
> 见 `docs/contracts/harness.md` 的"已经能跑的部分"）。

原则：**骨架 = 类型 + trait + 契约测试**，实现一律返回 `Unavailable` 或显式 `Unsupported`，
所以它可以被接线、被测试、被讨论，但**不会假装能用**。

| # | 设计（来自 Codex） | crate | 已搭好 | 待实现 | 优先级 |
|---|---|---|---|---|---|
| 1 | **ConfigLayerStack**（分层配置 + 溯源） | `roostbot-config` | `ConfigLayerSource`（4 层 + 预留 Workspace）、`ConfigLayer`、`ConfigLayerStack::merge`、`ConfigSnapshot::explain` | 从文件/环境变量装载各层；`explain` 的 CLI；热重载 | **P0** |
| 2 | **Approvals**（请求-响应，不是事件） | `roostbot-agent::approval` | `ApprovalId`、`ApprovalDecision`（approve/deny/approve_always）、`ApprovalBroker` trait、`DenyAllBroker`（安全默认） | 前端 `POST /turns/{id}/answer` 接进来；超时与撤销；"always" 的持久化 | **P0** |
| 3 | **SandboxPolicy**（可序列化策略对象） | `roostbot-policy` | 三态枚举、`allows_write`/`allows_network` 的前缀判断 | 路径规范化、符号链接、mount 命名空间 | P1 |
| 4 | **execpolicy**（前缀规则 + justification） | `roostbot-policy` | `PrefixRule`、`Decision`、`ExecPolicy::evaluate`（最长前缀优先 / forbid 压过 allow / shell 元字符降级为审批 / 空 argv 拒绝）、`Denial`/`Escalation`/`classify`（拒绝→升级审批） | Starlark 规则解析；`match`/`not_match` 自测；默认决策改为 Prompt | P1 |
| 5 | **apply-patch**（补丁而非全文） | `roostbot-patch` | 信封解析、三种操作、错误类型 | `seek_sequence` 模糊定位；流式解析；原子回滚 | P1 |
| 6 | **exec-server**（执行后端可替换） | `roostbot-exec` | `ExecServer` trait、`ExecRequest/Result`（`ExecResult.denial` 携带结构化拒绝）、`LocalExecServer`（**拒绝执行**） | 本机进程后端（超时/杀进程组）；沙箱后端（UDS/HTTP）；文件系统抽象 | P1 |
| 7 | **ThreadStore + HistoryProjection** ✅ | `roostbot-store` | `ThreadStore` trait、`ThreadEvent`、`MemoryThreadStore` / `PgThreadStore`（`items` 表 + 仓储）、`HistoryProjection::project(items, policy) -> Vec<Message>`（最近 20 turn / 100 消息，只在 user 边界切；plan/approval/error 不进模型上下文；`reasoning` **有条件**进——只留在带 `tool_calls` 的 assistant 上，见 ADR 0055） | `turns` 表；增量投影；压缩后的折叠规则；历史分页 | P1 |
| 8 | **compaction 分层**（预算 ⟂ 摘要） | `roostbot-compaction` | `TokenBudget::plan`（纯函数，含 40k/15% 双阈值）、`Compactor` trait、`CompactionMode` | 摘要提示词与模型选择；失败回退；"压缩后再压缩" | P2 |
| 9 | **code-mode**（脚本调工具） | 无独立 crate（实现于 `roostbot-tools::code_exec`） | —（未接线的骨架 crate 已在 #75 删除） | V8 运行时 **或** 远端沙箱运行时（选型未定）；`execute_code` 已是唯一入口 | P2 |
| 10 | **Guardian**（危险动作二次复核） | `roostbot-policy` | `Guardian` trait、`Action`、`GuardianVerdict`、`PermissiveGuardian` | 由一个 agent 复核（需要 runtime）；与审批流串起来 | P3 |
| 11 | **schema 导出**（类型不漂移） | — | 未开始 | `roostbot-server --dump-schema`（schemars → JSON Schema） | P0（半天） |
| 15 | **线程级 goal**（目标 + 预算 + 自动续跑） | — | 未开始 | `Thread.goal` 持久化、get/create/update 三工具、jobs 续跑、预算硬闸 | P1 |
| 14 | **类型安全客户端** | `roostbot-client` | `Client<T: Transport>`、paths、DTO、`FrameDecoder`、`RecordingTransport`、`ReqwestTransport`（feature `http`，含 UTF-8 安全的 SSE 切块） | `after` 游标重连 | P0 |
| 12 | **背压**（显式拒绝而非排队）✅ | `roostbot-api::admission` | `Admission`（`tokio::sync::Semaphore`，`ROOSTBOT_MAX_INFLIGHT_TURNS` 默认 8）、回合与 SSE 共享预算、`429 + Retry-After: 5` | worker 在 turn 结束时调 `release_turn`（骨架阶段已接受的 run 持有 permit） | P1 |

## 为什么骨架阶段就写测试

每条骨架都有 2–5 个测试，断言的是**契约**而不是实现：

- `ConfigLayerStack`：高层覆盖低层、`explain` 给出完整链条；
- `ExecPolicy`：最长前缀命中、forbid 压过 allow、含 shell 元字符降级为审批、空 argv 拒绝；
- `Denial`：`PolicyForbidden`/`ApprovalTimeout` 永远 `Fail`，三类沙箱拒绝可升级且 reason 非空；
- `SandboxPolicy`：excluded 优先于 writable_roots；
- `roostbot-patch`：信封缺一半要报错、未知行要报错、`apply` 必须显式 Unsupported；
- `compaction`：剩余 40k 提醒、剩余 20k 压缩、两者不重叠。

这些测试的价值是：**将来填实现时，如果不小心改了语义，测试会先红**。
而"返回 Unavailable"的骨架测试则保证：**没人会误以为它已经能用了**。

## 填实现的建议顺序

1. `roostbot-config` → 先把现有 `Settings::from_env` 改成"一层"，再叠 Project/Session 两层；
2. `roostbot-store` 的 Postgres 实现 → 替换现在 `runs`/`events` 两表，落成 `threads/turns/items`；
3. `roostbot-exec` 本机后端 → 有了它，工具层才真正能跑；
4. 其余按产品需要。

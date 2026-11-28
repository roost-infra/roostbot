# execute_code：唯一入口

> 状态：实现说明（不是 ADR，不改变任何契约）
> 相关：issue #75、契约 `docs/contracts/ptc.md`、实现 `crates/roostbot-tools/src/code_exec.rs`

## 0. 一句话

模型写的脚本只在 `crates/roostbot-tools/src/code_exec.rs` 里执行；仓库里**没有**第二套
代码模式（code-mode）抽象。要改 `execute_code` 的行为，只改这一个文件与它的契约。

## 1. 唯一入口

| 什么 | 在哪 |
|---|---|
| 工具名 | `EXECUTE_CODE_TOOL`（`"execute_code"`），常量 `code_exec::TOOL_NAME` |
| 工具实现 | `code_exec::ExecuteCode`（实现 `roostbot_agent::tool::Tool`） |
| 参数 | `code_exec::ExecuteCodeArgs`（`schemars` 生成 schema） |
| 装配 | `roostbot-api/src/conversation.rs` 构造 `ExecuteCode::new(exec_server, root, cwd)`，可选 `.with_surface(...)` / `.with_runs(...)` / `.with_ceiling(...)` / `.with_default_timeout_s(...)` |
| 注册辅助 | `code_exec::with_execute_code` / `surface_has_execute_code` |
| 对外导出 | `crates/roostbot-tools/src/lib.rs` 的 `pub use code_exec::{...}` |
| 行为契约 | `docs/contracts/ptc.md`（执行模型、能力、结果形状、错误码） |
| 测试 | `code_exec.rs` 的 `mod tests`（单元 + 端到端），`crates/roostbot-mcp-overlay/tests/ptc_interop.rs`（SDK 互操作） |

## 2. 文件内部的分层

`code_exec.rs` 一个文件里是刻意分层的，改代码时按层定位：

- **入口与校验**：`ExecuteCode::call` —— 代码体积、超时、`capabilities` 解析；
- **能力清单**：`Capability` / `CapabilitySet` —— `fs:read`、`fs:write:workspace`、`net:<name>`，
  部署上限与本次声明在运行前一次性检查（脚本中途不弹审批）；
- **执行落点**：`build_env` / `code_argv` —— 不继承控制面环境，只给白名单 + 显式 `env`；
- **SDK 生成**：`render_sdk` / `sitecustomize_source` —— 按本回合 `ToolSurface` 写
  `.roostbot/sdk/roostbot_tools.py`，脚本里显式 import；
- **回环 RPC**：`start_rpc_bridge` / `RpcBridge` —— 脚本内的工具调用回到控制面 `Tool::call`，
  超限结果落 `.roostbot/rpc-results/`；
- **账本与产物**：`PtcRunStore` / `MemoryPtcRunStore` / `Artifact` —— 全量输出与产物清单进
  `ptc_runs`，上下文只拿尾部输出。

## 3. 为什么没有 `CodeRuntime` trait

历史上有一个 105 行的骨架 crate，定义了 `CodeRuntime` trait、`ScriptRequest/ScriptResult`、
`ScriptLanguage` 与永远返回 `Unavailable` 的 `UnavailableRuntime`。它**全仓无依赖**，
真实现完全绕过它；留着只会让人误以为"实现这个 trait 就能换运行时"。

该 crate 已在 issue #75 删除，其中的类型没有被搬进 `roostbot-tools`：它们描述的是
"换运行时"这个尚未成立的需求，而 `ExecuteCodeArgs`、`PtcRunOutcome`、`Artifact`、
`PtcRunStore` 已经覆盖了实际用到的形状。`execute_code` 的重心是**能力审批、沙箱执行、
产物与账本**，不是运行时插拔。

如果将来"本地 V8 / 远端沙箱二选一"真的成为需求，先在 `code_exec.rs` 内部抽 seam 并写
行为测试，再补 ADR；不要重新建一个平行 crate。

## 4. 改动纪律

1. 改变对外行为（参数、结果形状、错误码、能力语义）先改 `docs/contracts/ptc.md`；
2. 新增/调整常量时检查 `crates/roostbot-api/src/conversation.rs` 的装配与
   `roostbot-mcp-overlay/tests/ptc_interop.rs` 的 SDK 互操作测试；
3. 不要在这里再引入第二套执行抽象；唯一入口就是本文件。

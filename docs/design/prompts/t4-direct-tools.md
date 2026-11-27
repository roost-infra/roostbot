# T4 prompt：直接工具面（direct / both 的 MCP 工具进 ToolSurface）

> 前置：T1（绑定）、T3（overlay）合并；T5（relay）可并行。
> 派之前把基线测试数与 main 对齐。

---

你负责 **T4：把 `direct` / `both` 绑定的 MCP 工具做成模型的 JSON 工具**。

## 工作目录

```bash
cd /Users/hjx/roostbot && ./scripts/wt.sh new mcp-t4-direct
cd /Users/hjx/roostbot-wt/mcp-t4-direct
export CARGO_TARGET_DIR=/Users/hjx/roostbot-wt/.target-mcp-t4-direct
```

## 第一步：先读 dsalpha，再动手（硬性）

1. `/Users/hjx/dsalpha/src/server/services/mcp_tool_split.py`（`DirectTool` / `DirectServerTools` / `split_server_tools`）
2. `/Users/hjx/dsalpha/src/server/services/tool_binding.py`（优先级与 clamp；**审批是独立轴**）
3. `/Users/hjx/dsalpha/src/server/services/egress/direct_tools.py`（**重点**：文件头 1-15 行说明
   "direct 路径把工具本身绑给模型，一次调用是一个 typed tool call，中间件看得见、UI 能渲染"；
   以及"the host dials its own relay on loopback with a relay JWT"）
4. `/Users/hjx/dsalpha/src/server/services/computer_manager/_mcp.py:430-470`（`build_direct_entries` 的接入点）
5. `/Users/hjx/dsalpha/src/ptc_agent/core/session.py:98-115`（`direct_mcp_tools` 为什么是 opaque）
6. 我们：`docs/design/mcp-implementation-plan.md` T4、`crates/roostbot-agent/src/tool.rs`（ToolSurface）、
   `crates/roostbot-api/src/conversation.rs`（工具装配点）、T1 产出的绑定查询

汇报里先写"我读到了什么"，特别是：**为什么 direct 路径要求 remote（http/sse）server，stdio 的为什么只能走 ptc**。

## 第二步：实现

### 关键约束（先确认，再动手）

1. **只有 remote server（http/sse）可以 direct**：stdio server 的进程在沙箱里，控制面起不了它；
   绑定为 `direct` 的 stdio server → 启动时报 409 `direct_requires_remote`（或降级 ptc + 警告，二者选一写清）。
2. **工具名**：`<server>__<tool>`（折叠后判重；与 T1 的 `fold_tool_name` 一致）。
3. **调用路径**：控制面 MCP 客户端（JSON-RPC over HTTP）→ 直连 vendor，**带 vault 里的 header 值**；
   若 T5 的 relay 已就位，则改走 relay（`POST /v1/egress/{grant}`），二选一在文档里写明 v1 用哪个。
4. **审批**：direct 工具默认按 bot 的 `approval` 档；`approval=ask` 时每次调用都要批（这是 direct 的核心价值：
   "one interceptable event"）。

### 代码落点

- `crates/roostbot-api/src/mcp_direct.rs`：
  - `direct_tools_for(state, workspace_id, bot) -> Vec<ToolSpec>`（按绑定过滤 + 折叠判重）；
  - `McpDirectTool`：实现 `roostbot_agent::tool::Tool`，`call()` 里发 JSON-RPC `tools/call`；
  - 结果体积上限 256 KiB（超出落文件只回路径，与 T2 一致）；
  - 错误映射：transport / 404 / 工具不存在 → 稳定 code。
- `conversation.rs`：在 `narrow_tools` **之后**把 direct 工具并入工具面
  （顺序：注册基础工具 → 身份窄化 → 并入 direct → PTC 二次装配）。
- `GET /workspaces/{id}/mcp/servers` 的响应里，每个 server 增加 `direct_tools: [...]` 摘要（可选，看契约）。

## 测试（≥12）

1. `binding=direct` 的工具出现在 ToolSurface；`ptc` 的不出现；`both` 两边都有
2. 折叠后重名 → 只注册一个（后者跳过并 warn）
3. 名字带 server 前缀且含非法字符时被规范化
4. 调用成功（假 HTTP MCP server 回 JSON-RPC）
5. 审批：`approval=ask` 产生 ApprovalRequest；`auto` 不产生
6. `direct` 的 stdio server → 409/降级（按你选的语义）
7. 结果 >256 KiB 落文件、只回路径
8. 工具不在快照里 → 调用返回 `tool_not_found`
9. 未配置 provider/网络 → 稳定 503 code，不 panic
10. 与 PTC 的 `both` 工具：Python 里能 import 且 JSON 工具也在（一条集成）

## 门禁

```bash
cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
```
不要跑 pg-smoke。

## 汇报（≤14 行）

- 分支 + commit、测试数
- **"我读到了什么"**（direct 为什么只能 remote）
- 工具命名与折叠判重的落点
- 调用路径选择（直连还是 relay）与理由
- 审批接线（哪一档触发）
- v1 的取舍与遗留

# 任务书：工具调用与结果的配对自洽（取消/中断后仍可重放）

## 背景：一个可复现的缺陷

回合被取消（用户点停止 / 中断 / 失败）时，正在跑的工具会**留下 `ToolCallStarted` 而没有 `ToolCallFinished`**：

```rust
// crates/roostbot-agent/src/engine.rs:600 的注释
// 被中止的工具可能留下 `ToolCallStarted` 而没有 `ToolCallFinished`；
// 这没问题——回合的终态事件已经把它截断。
```

对**实时 UI** 没问题（终态截断）；但 `ItemStarted` 也落库（`persistable_item`），于是 items 里会有一条
`status=started` 的 `ToolCall` 且**没有对应的 `ToolResult`**。

而投影（`crates/roostbot-store/src/thread/mod.rs`）对两类 item 的处理不一致：

```rust
ItemKind::AgentMessage { text } if item.status == ItemStatus::Completed => ...  // 有过滤
ItemKind::ToolCall { call_id, name, args } => ...                              // 没有过滤
```

下一轮投影会生成：

```
assistant(tool_calls=[{id: c1}])   ← 后面没有 tool 消息
user("算了，换个思路")
```

OpenAI 兼容接口会回 400：
`An assistant message with 'tool_calls' must be followed by tool messages responding to each tool_call_id`。

**后果：用户点过一次"停止"，下一句话可能发不出去。**

dsalpha 有对应的显式防线（`compaction/README.md`）：
> A safe edge has **no unanswered assistant tool call crossing it**.

## 要做

### 1. 引擎侧（根因）：结束回合时补合成结果

在**取消 / 超时 / 中断**路径上，为每个已发出、未完成的工具调用补一条：

```rust
ItemKind::ToolResult { call_id, ok: false, preview: "已取消（user）" }
```

要求：
- 只补**确实发过 `ToolCallStarted` 且没有结果**的；
- preview 里带原因（`user` / `timeout` / `interrupt`），模型下一轮能读懂；
- 顺序：在回合终止事件之前落库（保证 items 顺序里 tool_result 紧跟 tool_call 之后）；
- 不要影响已完成工具的结果。

### 2. 投影侧（兜底，兼容旧数据）

`HistoryProjection::project` 里，**跳过没有匹配结果的 `ToolCall`**（按 `call_id` 配对）。
这样已经写坏的历史（上线前的悬挂调用）不会再毒下一轮。

配对规则：
- 收集本段 items 里所有 `ToolResult` 的 `call_id`；
- `ToolCall` 的 `call_id` 不在其中 → 跳过（不产出 assistant.tool_calls）；
- 如果某条 assistant 消息因此变成"空文本 + 无 tool_calls"，整条不产出。

### 3. 测试（必须能复现原缺陷）

1. **取消场景**：假模型发起 1 个工具 → 工具里 sleep → 取消 → 断言：
   - items 里有 `ToolResult`（ok=false、preview 含"已取消"）；
   - 下一回合 `project()` 出的消息序列里，每个 `assistant.tool_calls[*].id` 都有对应 `role=tool` 消息。
2. **旧数据兜底**：手工构造"只有 ToolCall 没有 ToolResult"的 items → `project()` 不产出悬挂调用，
   且不 panic、不产出空 assistant。
3. **正常路径不回归**：完成的工具仍产出 call + result 两条消息，顺序不变。
4. **并行工具**：两个工具同时跑、取消其中一个 → 只给被取消的补结果，另一个的完成结果保留。
5. **投影窗口裁剪**：窗口切在 tool 对中间时，现有"按 turn 边界切"的测试保持绿。
6. **超时**：工具超时（`ToolError::Timeout`）走的是正常结果路径，断言 preview 有"超时"。

### 4. 文档

`docs/design/` 下加一节（或补进 `web-chat-protocol.md` 的"历史合成"）：
**历史自洽不变量**——每个 assistant 的 tool_call 必须有对应的 tool 结果；取消也要有"已取消"的结果。
说明这是"恢复=重放历史"能成立的前提。

## 边界

- 不要改 `crates/roostbot-store/src/thread/mod.rs` 里与**分页**相关的新代码（刚合并）；
- 不要动 `stream_metrics.rs` / `conversation.rs` 的指标打点；
- 协议不变（不新增 ItemKind；`ToolResult` 复用）。

## 验收

```bash
cargo fmt --all && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace
```
基线 **1114 测试**。**不要**跑 pg-smoke。

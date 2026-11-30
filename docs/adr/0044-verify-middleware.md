# 0041 verify 中间件：编辑后自动跑 scoped check

## 结论

`after_tool` 改为 `&mut ToolOutput`，并在发 `ToolCallFinished` / 写 `tool_result`
**之前**调用；新增 `roostbot-agent/src/verify.rs`：`write_file` / `edit_file` /
`apply_patch` 成功后把路径映射到 `crates/<name>`，跑 `cargo check -p <name>`，
结果作为 tool result 的附加段回给模型。同一步同一 crate 只跑一次（下一步再编辑
可重跑），默认 60s 超时，`ROOSTBOT_VERIFY=0` / `ROOSTBOT_MODEL_MODE=replay` 关闭。

## 代价

- 每次编辑多一次 `cargo check`；默认开启，宿主必须有 cargo 与源码树（远端沙箱
  工作区、根目录没有 `Cargo.toml` 的工作区都不装配；cargo 缺失时回"跳过并说明"）。
- `after_tool` 是内部中间件 API 的破坏性改动：所有实现 / 测试同步改为可变输出。
- 检查串行且不计入工具超时；单次编辑涉及 N 个 crate 的最坏耗时是 N × timeout。
- 只认 `crates/<name>/...`；`apps/*` 与普通工作区文件不做 Rust 检查（不退化到
  全 workspace）。

## 何时重估

- 需要 `apps/server` 等 workspace 成员或 clippy / test 级证据时；
- 把检查搬到沙箱执行面（Daytona 等远端 provider）时；
- 跨多 crate 的编辑在真实回合里造成明显延迟时（考虑并发或总预算）。

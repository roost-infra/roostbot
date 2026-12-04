//! 宿主工作区里的约定路径。
//!
//! 这些字符串是**多个面共同遵守的契约**（工具在 `D`、vault 在 `C`、沙箱侧的
//! env 指向它们），所以放在 K 面：谁都能依赖，也不会有任何一个实现 crate
//! 因为"顺手引用一个常量"而变成别人的依赖。

/// 每次 run 的私有目录名：`<workspace_root>/.roostbot/runs`。
///
/// 它下面按 `run_id` 再分一层。PTC 的 `code.py`、vault 的 `mcp_vault_secrets.json`
/// 等运行期产物都放这里，随 run 生命周期存在。
///
/// 原来它定义在 `roostbot_tools::code_exec`，导致 `roostbot-vault` 为了拼一个路径
/// 去依赖整个工具运行时（C → D）。上提到 core 后这条边消失。
pub const RUNS_DIR: &str = ".roostbot/runs";

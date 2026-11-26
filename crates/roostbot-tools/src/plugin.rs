//! 插件工具：把**已安装且启用**的插件清单里的工具声明挂进工具面（批次 12b）。
//!
//! 边界（`docs/contracts/plugins.md` §4）：
//! - **只有 `enabled = true` 的插件**才会被转换进工具面；停用的插件工具
//!   **根本不注册**，模型看不到、也调不到（不是"调了再拒绝"）；
//! - 名字加 `plugin__<插件名>__<工具名>` 前缀：两个插件可以各自声明同名工具，
//!   不加前缀会互相覆盖（registry 按名字索引）；
//! - 清单声明了高危权限（`fs:write` / `exec` …）时，**整个插件的工具**
//!   都带审批要求（[`Tool::requires_approval`]），由 `ApprovalGate` 消费；
//! - v1 **没有插件执行管线**（真正跑起来要在用户沙箱里，属批次 10/11 的
//!   能力）：调用一律回 [`ToolError::Refused`] 并说明原因，
//!   **不伪造执行结果**。
//!
//! 这里只做"声明 → 工具"的机械转换；"哪些插件 enabled"由调用方（API 层）
//! 先用 store 查出来，再决定要不要构造工具面。

use std::sync::Arc;

use async_trait::async_trait;
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolRegistry, ToolSpec};
use serde_json::Value;

/// 工具名前缀：`plugin__<插件>__<工具>`。
pub const PLUGIN_TOOL_PREFIX: &str = "plugin__";

/// 一条插件工具的声明（由清单 + `enabled` 派生，不含存储类型）。
#[derive(Debug, Clone, PartialEq)]
pub struct PluginToolSpec {
    /// 所属插件名（清单里的 `name`）。
    pub plugin: String,
    /// 工具在清单里的名字（不含前缀）。
    pub name: String,
    pub description: String,
    pub parameters: Value,
    /// 插件声明了高危权限 → 这个工具调用必须走审批。
    pub requires_approval: bool,
}

impl PluginToolSpec {
    /// 注入 registry / 广告给模型的名字（带插件前缀，避免跨插件重名）。
    #[must_use]
    pub fn tool_name(&self) -> String {
        tool_name(&self.plugin, &self.name)
    }
}

/// `plugin__<插件>__<工具>`。插件名与工具名各自的字符集都不含 `_`（插件名）
/// 或允许 `_`（工具名），前缀里的双下划线不会造成歧义解析困难。
#[must_use]
pub fn tool_name(plugin: &str, tool: &str) -> String {
    format!("{PLUGIN_TOOL_PREFIX}{plugin}__{tool}")
}

/// 一个插件工具。只携带声明，不含执行器——v1 没有执行管线。
#[derive(Debug, Clone)]
pub struct PluginTool {
    spec: PluginToolSpec,
}

impl PluginTool {
    #[must_use]
    pub const fn new(spec: PluginToolSpec) -> Self {
        Self { spec }
    }

    #[must_use]
    pub const fn declaration(&self) -> &PluginToolSpec {
        &self.spec
    }
}

#[async_trait]
impl Tool for PluginTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.spec.tool_name(),
            description: format!("[插件 {}] {}", self.spec.plugin, self.spec.description),
            parameters: self.spec.parameters.clone(),
        }
    }

    fn requires_approval(&self) -> bool {
        self.spec.requires_approval
    }

    /// 插件可能有副作用，同一回合内按调用顺序执行（与写文件类工具一致）。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, _args: Value) -> Result<ToolOutput, ToolError> {
        Err(ToolError::Refused(format!(
            "插件工具 {} 在 v1 没有执行管线：{}",
            self.spec.tool_name(),
            "插件代码只能在用户沙箱里执行（批次 10/11），控制面不代替它执行"
        )))
    }
}

/// 把若干工具声明变成可注册的工具。
#[must_use]
pub fn plugin_tools(specs: impl IntoIterator<Item = PluginToolSpec>) -> Vec<Arc<dyn Tool>> {
    specs
        .into_iter()
        .map(|spec| Arc::new(PluginTool::new(spec)) as Arc<dyn Tool>)
        .collect()
}

/// 注册进一个已有 registry（与 [`crate::with_fs_tools`] 同一惯例）。
#[must_use]
pub fn with_plugin_tools(
    registry: ToolRegistry,
    specs: impl IntoIterator<Item = PluginToolSpec>,
) -> ToolRegistry {
    for tool in plugin_tools(specs) {
        registry.register(tool);
    }
    registry
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn spec(plugin: &str, tool: &str, requires_approval: bool) -> PluginToolSpec {
        PluginToolSpec {
            plugin: plugin.to_owned(),
            name: tool.to_owned(),
            description: "d".to_owned(),
            parameters: json!({"type": "object"}),
            requires_approval,
        }
    }

    #[test]
    fn names_are_prefixed_and_approval_flag_reaches_the_surface() {
        let registry = with_plugin_tools(
            ToolRegistry::new(),
            [
                spec("market-brief", "fetch_quote", false),
                spec("danger", "exec_shell", true),
            ],
        );
        let surface = registry.surface();
        let names: Vec<&str> = surface
            .specs()
            .iter()
            .map(|spec| spec.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec![
                "plugin__danger__exec_shell",
                "plugin__market-brief__fetch_quote"
            ]
        );
        assert!(surface.requires_approval("plugin__danger__exec_shell"));
        assert!(!surface.requires_approval("plugin__market-brief__fetch_quote"));
        // 插件工具有副作用：串行执行。
        assert!(!surface.supports_parallel("plugin__market-brief__fetch_quote"));
    }

    #[tokio::test]
    async fn calling_a_plugin_tool_is_an_honest_refusal() {
        let tool = PluginTool::new(spec("market-brief", "fetch_quote", false));
        let ctx = ToolCtx {
            thread_id: roostbot_core::ThreadId::now(),
            run_id: roostbot_core::RunId::now(),
            call_id: "c1".to_owned(),
            turn_id: None,
        };
        let err = tool
            .call(&ctx, json!({}))
            .await
            .expect_err("v1 不应假装执行成功");
        assert!(matches!(err, ToolError::Refused(_)));
        assert!(err.to_string().contains("执行管线"));
    }
}

//! 插件工具面（批次 12b）：store 里的插件 → [`ToolRegistry`] 里的工具。
//!
//! **唯一转换点**。三条规则都只在这里判定，引擎与中间件不重复判断：
//! 1. `enabled = false` 的插件**整条跳过**——它的工具不注册，模型看不到；
//! 2. 插件声明了高危权限（`fs:write` / `exec` …）时，该插件的**所有**工具都带
//!    审批要求（`Tool::requires_approval`），由 `ApprovalGate` 消费；
//! 3. 工具名统一加 `plugin__<插件>__<工具>` 前缀，避免跨插件重名互相覆盖。
//!
//! 为什么转换放在 API 层而不是 store：store 只回答"装了哪些插件"，
//! 工具面属于运行时装配；因此 `roostbot-store` 不需要依赖 `roostbot-agent`。

use roostbot_agent::tool::{ToolRegistry, ToolSurface};
use roostbot_store::Plugin;
use roostbot_tools::{PluginToolSpec, with_plugin_tools};

/// 把插件列表变成工具声明：**只含已启用插件**，并带上审批要求。
#[must_use]
pub fn tool_specs(plugins: &[Plugin]) -> Vec<PluginToolSpec> {
    plugins
        .iter()
        .filter(|plugin| plugin.enabled)
        .flat_map(|plugin| {
            let requires_approval = plugin.requires_approval();
            let plugin_name = plugin.name.clone();
            plugin
                .manifest
                .tools
                .iter()
                .map(move |tool| PluginToolSpec {
                    plugin: plugin_name.clone(),
                    name: tool.name.clone(),
                    description: tool.description.clone(),
                    parameters: tool.parameters.clone(),
                    requires_approval,
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

/// 装配好的工具注册表（没启用的插件不在里面）。
#[must_use]
pub fn registry(plugins: &[Plugin]) -> ToolRegistry {
    with_plugin_tools(ToolRegistry::new(), tool_specs(plugins))
}

/// 直接拿本步工具面快照（测试与回合装配都方便）。
#[must_use]
pub fn surface(plugins: &[Plugin]) -> ToolSurface {
    registry(plugins).surface()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use uuid::Uuid;

    fn plugin(name: &str, enabled: bool, permissions: &[&str]) -> Plugin {
        let manifest = roostbot_store::PluginManifest::parse(&json!({
            "name": name,
            "version": "1.0.0",
            "tools": [
                {"name": "run", "description": "d", "parameters": {"type": "object"}},
                {"name": "peek", "description": "d", "parameters": {"type": "object"}}
            ],
            "permissions": permissions
        }))
        .expect("合法清单");
        Plugin {
            id: Uuid::now_v7(),
            user_id: "user-alice".to_owned(),
            workspace_id: None,
            name: manifest.name.clone(),
            version: manifest.version.clone(),
            description: None,
            manifest,
            enabled,
            installed_at: "2026-11-27T00:00:00.000Z".to_owned(),
            updated_at: "2026-11-27T00:00:00.000Z".to_owned(),
        }
    }

    #[test]
    fn disabled_plugins_contribute_no_tools() {
        let plugins = [plugin("market-brief", false, &[])];
        assert!(tool_specs(&plugins).is_empty());
        assert!(surface(&plugins).is_empty());
    }

    #[test]
    fn enabled_plugins_are_registered_with_prefixed_names() {
        let plugins = [plugin("market-brief", true, &["fs:read"])];
        let surface = surface(&plugins);
        assert_eq!(surface.len(), 2);
        let names: Vec<&str> = surface
            .specs()
            .iter()
            .map(|spec| spec.name.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["plugin__market-brief__peek", "plugin__market-brief__run"]
        );
        // 只声明了低危权限：不进审批。
        assert!(!surface.requires_approval("plugin__market-brief__run"));
    }

    #[test]
    fn high_risk_permissions_mark_every_tool_for_approval() {
        let plugins = [
            plugin("safe", true, &["fs:read"]),
            plugin("risky", true, &["fs:write"]),
            plugin("stopped", false, &["exec"]),
        ];
        let surface = surface(&plugins);
        assert!(surface.requires_approval("plugin__risky__run"));
        assert!(surface.requires_approval("plugin__risky__peek"));
        assert!(!surface.requires_approval("plugin__safe__run"));
        // 停用的高危插件既不注册、也不需要审批。
        assert!(surface.get("plugin__stopped__run").is_none());
        assert_eq!(surface.len(), 4);
    }
}

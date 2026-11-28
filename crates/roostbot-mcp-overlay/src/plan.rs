//! 一次安装的**生成计划**：上传批次、链接计划、清扫白名单、配置、幂等指纹。
//!
//! 计划是纯数据（不碰文件系统、不 spawn 进程），因此可以在单元测试里断言
//! "禁用后任何一层都不再出现"——不需要先跑一遍沙箱。

use std::collections::BTreeMap;

use serde_json::{Value, json};

use crate::config::generate_workspace_config;
use crate::layout::{
    CLIENT_BASENAME, CONFIG_BASENAME, OverlayLayout, TOOLS_INIT_BASENAME, TOOLS_INIT_BODY,
    relative_link_target,
};
use crate::spec::{ExcludedTools, McpServerSpec};
use crate::wrapper::generate_server;

/// overlay 生成逻辑的版本：改 wrapper/文档/config 的形状时手动 +1，
/// 让幂等指纹变化、下一次安装把新产物送进已有工作区。
pub const OVERLAY_CODEGEN_VERSION: &str = "1";

/// 一批要上传/写入的文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayFile {
    /// 绝对路径（沙箱里或 local 宿主上）。
    pub path: String,
    pub contents: String,
}

/// 一次安装要落地的全部东西。
#[derive(Debug, Clone)]
pub struct OverlayPlan {
    pub layout: OverlayLayout,
    pub workspace_id: String,
    /// claim 账本里的持有者标识（本仓库 = 工作区 id）。
    pub claim: String,
    /// 第一趟往返：wrapper 并集、文档、客户端、`__init__.py`。**不含 config**
    /// （版本号要在锁内写）。
    pub uploads: Vec<OverlayFile>,
    /// 第二趟：工作区里要重建的 `(链接, 相对目标)`。
    pub links: Vec<(String, String)>,
    /// 工作区 `tools/` 目录里要保留的条目名。
    pub ws_keep: Vec<String>,
    /// 本工作区配置（`computer_config_version` 由 reconcile 写）。
    pub config: Value,
    /// 每个 server 期望存在的文档文件名（并集清扫用）。
    pub expected_docs: BTreeMap<String, Vec<String>>,
    /// 本工作区启用的 server 名（排序）。
    pub server_names: Vec<String>,
    /// 幂等指纹：生成输入没变就不必再上传/对账。
    pub digest: String,
}

/// 构建计划。
///
/// `servers` 里 `enabled == false` 的条目在这里就被过滤掉：它们没有 wrapper、
/// 没有文档、没有链接、没有配置条目。判断只此一处，写入与清扫不可能各说各话。
#[must_use]
pub fn build_plan(
    layout: OverlayLayout,
    workspace_id: &str,
    servers: &[McpServerSpec],
    excluded: &ExcludedTools,
) -> OverlayPlan {
    let mut enabled: Vec<&McpServerSpec> = McpServerSpec::enabled_servers(servers);
    enabled.sort_by(|left, right| left.name.cmp(&right.name));

    let mut uploads = Vec::new();
    let mut links = Vec::new();
    let mut expected_docs = BTreeMap::new();
    let mut server_names = Vec::with_capacity(enabled.len());

    for server in &enabled {
        server_names.push(server.name.clone());
        let generated = generate_server(server, excluded);
        uploads.push(OverlayFile {
            path: layout.union_module(&server.name),
            contents: generated.source,
        });
        for (file_name, contents) in &generated.docs {
            uploads.push(OverlayFile {
                path: layout.union_doc(&server.name, file_name),
                contents: contents.clone(),
            });
        }
        expected_docs.insert(
            server.name.clone(),
            generated
                .docs
                .iter()
                .map(|(name, _)| name.clone())
                .collect(),
        );

        // 工作区层的两条链接都指向机器级并集：wrapper 文件、以及这个 server 的
        // 文档目录（`<server>/docs`）。先 remove 再 symlink（旧 overlay 的实体目录
        // 会让链接落进目录里），由 reconcile 脚本执行。
        let module_link = layout.workspace_module(&server.name);
        links.push((
            module_link.clone(),
            relative_link_target(&module_link, &layout.union_module(&server.name)),
        ));
        let docs_link = layout.workspace_server_docs(&server.name);
        links.push((
            docs_link.clone(),
            relative_link_target(&docs_link, &layout.union_server_docs(&server.name)),
        ));
    }

    // 工作区包的两块静态件：`__init__.py`（没有 import）与客户端真实文件。
    // 客户端必须落在 `tools/` 里：wrapper 用 `from tools.mcp_client import call_tool`，
    // 而 sys.path 只有 `<ws>/.agents`。
    uploads.push(OverlayFile {
        path: layout.tools_init(),
        contents: TOOLS_INIT_BODY.to_owned(),
    });
    uploads.push(OverlayFile {
        path: layout.client_path(),
        contents: crate::assets::client_source().to_owned(),
    });

    let mut ws_keep: Vec<String> = vec![
        TOOLS_INIT_BASENAME.to_owned(),
        CLIENT_BASENAME.to_owned(),
        CONFIG_BASENAME.to_owned(),
    ];
    for name in &server_names {
        ws_keep.push(format!("{name}.py"));
        ws_keep.push(name.clone());
    }
    ws_keep.sort();

    OverlayPlan {
        workspace_id: workspace_id.to_owned(),
        claim: workspace_id.to_owned(),
        digest: digest(workspace_id, servers, excluded),
        uploads,
        links,
        ws_keep,
        config: generate_workspace_config(workspace_id, servers),
        expected_docs,
        server_names,
        layout,
    }
}

impl OverlayPlan {
    /// reconcile 的输入 JSON（上传批次里的最后一个文件）。
    #[must_use]
    pub fn reconcile_args(&self, generation: &str) -> Value {
        let servers = self
            .config
            .get("servers")
            .cloned()
            .unwrap_or_else(|| json!({}));
        json!({
            "ledger": self.layout.union_ledger(),
            "lock": self.layout.union_lock(),
            "claim": self.claim,
            "dir_name": self.claim,
            "servers": servers,
            "union_tools": self.layout.union_tools_dir(),
            "union_docs": self.layout.union_docs_dir(),
            "ws_tools": self.layout.tools_dir(),
            "ws_keep": self.ws_keep,
            "ws_config_path": self.layout.config_path(),
            "ws_config": self.config,
            "expected_docs": self.expected_docs,
            "links": self
                .links
                .iter()
                .map(|(link, target)| json!([link, target]))
                .collect::<Vec<_>>(),
            "generation": generation,
        })
    }
}

/// 生成输入的指纹。
///
/// 覆盖：codegen 版本、客户端源码、工作区 id、排除集、以及每个启用 server 的
/// 完整配置与工具清单（名字/描述/schema）。任何一项变化都应该重装；
/// 什么都没变则**跳过两次往返**（回合开始前的幂等点）。
#[must_use]
pub fn digest(workspace_id: &str, servers: &[McpServerSpec], excluded: &ExcludedTools) -> String {
    let mut enabled: Vec<&McpServerSpec> = McpServerSpec::enabled_servers(servers);
    enabled.sort_by(|left, right| left.name.cmp(&right.name));
    let mut excluded_names: Vec<String> = excluded
        .iter()
        .map(|(server, tool)| format!("{server}/{tool}"))
        .collect();
    excluded_names.sort();
    let payload = json!({
        "codegen": OVERLAY_CODEGEN_VERSION,
        "client": sha256_hex(crate::assets::client_source().as_bytes()),
        "workspace": workspace_id,
        "excluded": excluded_names,
        "servers": enabled
            .iter()
            .map(|server| {
                let mut tools: Vec<&crate::spec::McpToolSpec> = server.tools.iter().collect();
                tools.sort_by(|left, right| left.name.cmp(&right.name));
                json!({
                    "name": server.name,
                    "transport": server.transport.as_str(),
                    "command": server.command,
                    "args": server.args,
                    "env": server.env,
                    "url": server.url,
                    "headers": server.headers,
                    "untrusted": server.untrusted,
                    "tools": tools
                        .iter()
                        .map(|tool| json!({
                            "name": tool.name,
                            "folded": tool.folded_name(),
                            "description": tool.description,
                            "schema": tool.input_schema,
                        }))
                        .collect::<Vec<_>>(),
                })
            })
            .collect::<Vec<_>>(),
    });
    sha256_hex(payload.to_string().as_bytes())
}

/// `sha256` 的十六进制串。
///
/// sha2 0.11 起 `finalize()` 返回 hybrid-array 的 `Array`（不再实现 `LowerHex`），
/// 统一走 `roostbot-core` 的十六进制实现，避免各 crate 各写一份。
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    roostbot_core::hash::sha256_hex(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec::{ExcludedTools, McpServerSpec, McpToolSpec};
    use serde_json::json;

    fn echo() -> McpToolSpec {
        McpToolSpec {
            folded_name: None,
            name: "echo".to_owned(),
            description: Some("Return the given text unchanged.".to_owned()),
            input_schema: json!({
                "type": "object",
                "properties": {"text": {"type": "string"}},
                "required": ["text"],
            }),
        }
    }

    fn demo() -> McpServerSpec {
        let mut server = McpServerSpec::stdio("demo", "python3");
        server.tools = vec![echo()];
        server
    }

    fn layout() -> OverlayLayout {
        OverlayLayout::new("/tmp/ws")
    }

    #[test]
    fn links_are_relative_and_point_into_the_internal_union() {
        let plan = build_plan(layout(), "ws-1", &[demo()], &ExcludedTools::default());
        assert_eq!(plan.links.len(), 2, "{:?}", plan.links);
        assert_eq!(
            plan.links[0],
            (
                "/tmp/ws/.agents/tools/demo.py".to_owned(),
                "../.internal/tools/demo.py".to_owned()
            )
        );
        assert_eq!(
            plan.links[1],
            (
                "/tmp/ws/.agents/tools/demo/docs".to_owned(),
                "../../.internal/tools/docs/demo".to_owned()
            )
        );
        for (_, target) in &plan.links {
            assert!(
                !target.starts_with('/'),
                "绝对链接恢复进另一台机器就断: {target}"
            );
        }
    }

    #[test]
    fn plan_uploads_union_wrapper_docs_client_and_empty_init() {
        let plan = build_plan(layout(), "ws-1", &[demo()], &ExcludedTools::default());
        let paths: Vec<&str> = plan.uploads.iter().map(|file| file.path.as_str()).collect();
        assert!(
            paths.contains(&"/tmp/ws/.agents/.internal/tools/demo.py"),
            "{paths:?}"
        );
        assert!(
            paths.contains(&"/tmp/ws/.agents/.internal/tools/docs/demo/echo.md"),
            "{paths:?}"
        );
        assert!(
            paths.contains(&"/tmp/ws/.agents/tools/mcp_client.py"),
            "{paths:?}"
        );
        assert!(
            paths.contains(&"/tmp/ws/.agents/tools/__init__.py"),
            "{paths:?}"
        );
        // config 不在第一趟：版本号必须在锁内写。
        assert!(
            !paths.contains(&"/tmp/ws/.agents/tools/mcp_client_config.json"),
            "{paths:?}"
        );
        let init = plan
            .uploads
            .iter()
            .find(|file| file.path.ends_with("__init__.py"))
            .expect("__init__.py");
        assert!(!init.contents.contains("import tools"), "{}", init.contents);
    }

    #[test]
    fn keep_list_covers_every_thing_that_is_not_a_server_link() {
        let plan = build_plan(layout(), "ws-1", &[demo()], &ExcludedTools::default());
        for name in [
            "__init__.py",
            "mcp_client.py",
            "mcp_client_config.json",
            "demo.py",
            "demo",
        ] {
            assert!(
                plan.ws_keep.iter().any(|entry| entry == name),
                "缺 {name}: {:?}",
                plan.ws_keep
            );
        }
    }

    #[test]
    fn disabled_server_is_absent_from_every_layer() {
        let mut disabled = demo();
        disabled.enabled = false;
        let plan = build_plan(layout(), "ws-1", &[disabled], &ExcludedTools::default());
        assert!(plan.server_names.is_empty());
        assert!(plan.links.is_empty());
        assert!(
            !plan.uploads.iter().any(|file| file.path.contains("/demo")),
            "禁用后并集里不该再有它的文件"
        );
        let config_servers = plan.config["servers"].as_object().expect("对象");
        assert!(config_servers.is_empty(), "{}", plan.config);
        // 清扫白名单不含 demo → 旧链接会被 remove。
        assert!(
            !plan
                .ws_keep
                .iter()
                .any(|entry| entry == "demo.py" || entry == "demo")
        );
    }

    #[test]
    fn digest_is_stable_and_tracks_every_generation_input() {
        let base = digest("ws-1", &[demo()], &ExcludedTools::default());
        assert_eq!(base, digest("ws-1", &[demo()], &ExcludedTools::default()));

        let mut changed_tool = demo();
        changed_tool.tools[0].description = Some("different".to_owned());
        assert_ne!(
            base,
            digest("ws-1", &[changed_tool], &ExcludedTools::default())
        );

        let mut excluded = ExcludedTools::default();
        excluded.insert(("demo".to_owned(), "echo".to_owned()));
        assert_ne!(base, digest("ws-1", &[demo()], &excluded));

        assert_ne!(base, digest("ws-2", &[demo()], &ExcludedTools::default()));

        let mut disabled = demo();
        disabled.enabled = false;
        assert_ne!(base, digest("ws-1", &[disabled], &ExcludedTools::default()));
    }

    #[test]
    fn reconcile_args_carry_paths_claim_and_config() {
        let plan = build_plan(layout(), "ws-1", &[demo()], &ExcludedTools::default());
        let args = plan.reconcile_args(&plan.digest);
        assert_eq!(args["claim"], json!("ws-1"));
        assert_eq!(args["dir_name"], json!("ws-1"));
        assert_eq!(
            args["ledger"],
            json!("/tmp/ws/.agents/.internal/tools/.union.json")
        );
        assert_eq!(
            args["union_tools"],
            json!("/tmp/ws/.agents/.internal/tools")
        );
        assert_eq!(args["ws_tools"], json!("/tmp/ws/.agents/tools"));
        assert_eq!(args["generation"], json!(plan.digest));
        assert_eq!(args["servers"]["demo"]["transport"], json!("stdio"));
        assert_eq!(args["links"][0][0], json!("/tmp/ws/.agents/tools/demo.py"));
    }
}

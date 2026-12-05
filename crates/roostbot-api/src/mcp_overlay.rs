//! 控制面到 overlay 生成器的接线（T3）。
//!
//! 这一层只做三件事：**读启用集合**（工作区级 + `new_workspaces` 的用户级）→
//! **选落点**（local 直写宿主目录；docker/daytona 走 `ExecServer`）→ **调生成器**。
//! 生成、上传、对账都在 `roostbot-mcp-overlay` 里，HTTP 面不认识 wrapper 文件。
//!
//! 三个触发点：
//! 1. MCP 配置变更（工作区级 create/update/delete/启用/导入）；
//! 2. 工作区 start（`POST .../start`）；
//! 3. 回合开始前（`turn_exec`）——幂等：生成指纹没变就只读一次账本。
//!
//! 用户级 server 的变更多个工作区都会受影响，不在 PATCH 里同步扇出（一次
//! `binding` 改动会变成 N 个沙箱的串行 I/O）；由第 3 个触发点在各自的下一回合
//! 收口。这是刻意的取舍，不是遗漏。

use roostbot_core::WorkspaceId;
use roostbot_mcp_overlay::install::{InstallOutcome, OverlayError, OverlayTarget, install};
use roostbot_mcp_overlay::layout::OverlayLayout;
use roostbot_mcp_overlay::spec::{ExcludedTools, McpServerSpec, McpToolSpec, Transport};
use roostbot_policy::SandboxPolicy;
use roostbot_ports::SandboxProviderKind;
use roostbot_store::{McpServerKey, McpTransport, SnapshotTool, ToolSnapshot, split_tools};
use std::collections::HashSet;
use tracing::Instrument;

use crate::state::AppState;

/// 工作区 overlay 的安装入口。
///
/// `excluded_tools` 现在是空集：`binding=direct` 的工具不生成 wrapper 这件事由
/// **T1 的绑定层**决定（唯一实现）。本批次只把参数接上，等 T1 合并后在这里一行
/// 填充：
///
/// ```text
/// // TODO(mcp-binding): T1 合并后从快照表读 binding，
/// // 把 binding == direct 的 (server, folded_tool) 填进来。
/// let excluded = ExcludedTools::new();
/// ```
///
/// # Errors
/// 读存储失败、选不到落点、生成/上传/对账失败都返回 [`OverlayError`]。
pub async fn install_workspace_tools(
    state: &AppState,
    workspace_id: WorkspaceId,
) -> Result<InstallOutcome, OverlayError> {
    // overlay 是"工具为什么 import 不到"的第一现场：span 包住读配置 → 选落点 →
    // 生成/上传/对账整段，指标按终态记 `mcp_overlay_installs_total{result}`。
    let result = install_workspace_tools_inner(state, workspace_id)
        .instrument(tracing::info_span!(
            "mcp_overlay.install",
            %workspace_id
        ))
        .await;
    let result_label = match &result {
        Ok(InstallOutcome::Installed(_)) => "installed",
        Ok(InstallOutcome::Skipped { .. }) => "skipped",
        Err(_) => "error",
    };
    state.telemetry.mcp_overlay_install(result_label);
    result
}

async fn install_workspace_tools_inner(
    state: &AppState,
    workspace_id: WorkspaceId,
) -> Result<InstallOutcome, OverlayError> {
    let workspace = state
        .stores
        .workspace
        .get(workspace_id)
        .await
        .map_err(|err| OverlayError::Store(format!("读工作区失败: {err}")))?;
    let user_id = workspace
        .as_ref()
        .map(|workspace| workspace.owner_id.clone());

    let mut servers: Vec<McpServerSpec> = Vec::new();
    // `binding=direct`-only 的工具不生成 wrapper（与 dsalpha `split_server_tools`
    // 一致；`both` 两边都有）。绑定判定是 T1 `resolve_tool` 的唯一实现，这里只消费
    // 快照行上物化的 `binding`，不重算。
    let mut excluded = ExcludedTools::new();
    let mut owned: HashSet<String> = HashSet::new();

    for server in state
        .stores
        .mcp
        .list_servers(workspace_id)
        .await
        .map_err(|err| OverlayError::Store(format!("读 MCP 配置失败: {err}")))?
        .into_iter()
        .filter(|server| server.enabled)
    {
        let key = McpServerKey::workspace(workspace_id, server.name.clone());
        let snapshot = snapshot_of(state, &key).await?;
        owned.insert(server.name.clone());
        servers.push(spec_of_server(
            &server.name,
            server.transport,
            server.command.as_deref(),
            &server.args,
            &server.env_refs,
            server.url.as_deref(),
            &server.header_refs,
            server.tool_exposure_mode,
            &snapshot,
            &mut excluded,
        ));
    }

    if let Some(user_id) = user_id {
        // 用户级 server 只继承 `new_workspaces = true` 的；同名的以工作区自有为准
        // （与 `GET .../mcp/servers` 的合并规则一致：更具体的作用域胜出）。
        let inherited = state
            .stores
            .mcp_user
            .list_inherited_servers(&user_id)
            .await
            .map_err(|err| OverlayError::Store(format!("读用户级 MCP 配置失败: {err}")))?;
        for server in inherited.into_iter().filter(|server| server.enabled) {
            if owned.contains(&server.name) {
                continue;
            }
            let key = McpServerKey::user(user_id.clone(), server.name.clone());
            let snapshot = snapshot_of(state, &key).await?;
            servers.push(spec_of_server(
                &server.name,
                server.transport,
                server.command.as_deref(),
                &server.args,
                &server.env_refs,
                server.url.as_deref(),
                &server.header_refs,
                server.tool_exposure_mode,
                &snapshot,
                &mut excluded,
            ));
        }
    }

    let Some(target) = target_for(state, workspace_id).await else {
        tracing::debug!(
            %workspace_id,
            "没有执行面（provider / exec 都没配），跳过 MCP overlay"
        );
        return Ok(InstallOutcome::Skipped { config_version: 0 });
    };

    // 全禁用 + 从没装过：没有可清扫的旧状态，不用为一个空目录跑两次往返。
    // （禁用前装过的必须继续跑，否则旧链接/旧 config 会留下来。）
    let layout = OverlayLayout::new(target.root());
    if servers.is_empty()
        && !target.exists(&layout.config_path()).await
        && !target.exists(&layout.union_ledger()).await
    {
        return Ok(InstallOutcome::Skipped { config_version: 0 });
    }

    let outcome = install(&target, &workspace_id.to_string(), &servers, &excluded).await?;
    tracing::debug!(
        %workspace_id,
        status = if matches!(outcome, InstallOutcome::Installed(_)) { "installed" } else { "skipped" },
        servers = servers.len(),
        config_version = outcome.config_version(),
        "MCP overlay 触发点完成"
    );
    Ok(outcome)
}

/// 触发点用的 best-effort 版本：失败只记日志。
///
/// 配置写入、工作区启动、回合开始都不应该因为"overlay 没装好"而失败——overlay
/// 是让工具可调用的准备动作，不是配置事务的一部分。agent 下一次 `import` 失败时
/// 会看到明确的 `ModuleNotFoundError`，日志里有原因。
pub async fn refresh_best_effort(state: &AppState, workspace_id: WorkspaceId) {
    match install_workspace_tools(state, workspace_id).await {
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(
                %workspace_id,
                error = %err,
                "MCP overlay 刷新失败（本回合仍可继续；下次触发会重试）"
            );
        }
    }
}

/// Overlay 目标解析的上限。
///
/// 它只影响"这次刷不刷 overlay"，不该拖住回合。
const OVERLAY_TARGET_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// 选落点：执行面从哪来，overlay 就落在哪。
///
/// - `state.exec`（测试注入 / 单机本地执行）：宿主路径；
/// - provider：local 用宿主路径，docker/daytona 用 `ExecServer` + `/workspace`；
/// - e2b/ssh 未实现 → `None`（不假装装好了）。
async fn target_for(state: &AppState, workspace_id: WorkspaceId) -> Option<OverlayTarget> {
    let host_root = state.workspace_root_for_id(workspace_id).await;
    if state.exec.is_some() {
        return Some(OverlayTarget::local(host_root));
    }
    let provider = state.sandbox.as_ref()?;
    match provider.kind() {
        SandboxProviderKind::Local => Some(OverlayTarget::local(host_root)),
        SandboxProviderKind::Docker | SandboxProviderKind::Daytona => {
            // **不调 `create`**：配置变更/回合前触发时机器可能没起来，为一个 overlay
            // 顺手把沙箱拉起来是反向的因果；`handle_for + exec_server` 只拿执行器，
            // 机器不在时 exec/read 会失败，这一次刷新退化成 best-effort（下个 start
            // 或回合收口）。start 路由自己的 `create` 计数也不被这里放大。
            let handle = provider.handle_for(&workspace_id.to_string());
            // 供应商的 CLI 可能**无限阻塞**（实测：docker 守护进程卡死时
            // `exec_server` 永不返回，整个回合就此挂住）。overlay 是 best-effort，
            // 超时就跳过这一次刷新——下个回合/下次配置变更会重试。
            let server =
                tokio::time::timeout(OVERLAY_TARGET_TIMEOUT, provider.exec_server(&handle))
                    .await
                    .ok()?
                    .ok()?;
            // 路径口径跟 p22 统一：按工作区的 `dir_name`（含用户隔离）算，
            // 不再直接用 `<data_dir>/workspaces/<id>`。
            let cwd = crate::sandbox::default_cwd(provider.kind(), &host_root);
            let policy = SandboxPolicy::WorkspaceWrite {
                writable_roots: vec![cwd.clone()],
                network_access: false,
                excluded: Vec::new(),
            };
            Some(OverlayTarget::remote(server, cwd.clone(), cwd, policy))
        }
        SandboxProviderKind::E2b | SandboxProviderKind::Ssh => None,
    }
}

/// 读一个 server 的工具快照。
///
/// 快照是 T1 的唯一工具清单来源：`mcp_servers.tools` 缓存不再喂任何读者（旧缓存
/// 会在 T3 这里产生第二套"有哪些工具/走哪条路"的语义）。从未同步过 = 空快照，
/// 生成一个没有函数的 wrapper（宁可不广告，也不猜）。
async fn snapshot_of(state: &AppState, key: &McpServerKey) -> Result<ToolSnapshot, OverlayError> {
    state
        .stores
        .mcp_snapshots
        .snapshot(key)
        .await
        .map_err(|err| OverlayError::Store(format!("读工具快照失败: {err}")))
}

/// 快照 → 生成器输入，并顺手填 `excluded`。
///
/// 9 个参数都是 server 行上的字段（读快照前已校验、无嵌套结构可打包）；拆成一个
/// `&McpServer` + `&UserMcpServer` 两种入参会把"读哪一行"的分支带进生成器输入，
/// 反而让两个作用域容易串。
#[allow(clippy::too_many_arguments)]
///
/// **共享 `split_tools`**（T1 的唯一实现）：`direct`-only 进 `excluded`
///（不生成 wrapper/文档），`both` 与 `ptc` 进 wrapper。折叠名直接用快照列，
/// 不在这里重算。
fn spec_of_server(
    name: &str,
    transport: McpTransport,
    command: Option<&str>,
    args: &[String],
    env_refs: &[String],
    url: Option<&str>,
    header_refs: &[String],
    exposure: roostbot_store::McpToolExposureMode,
    snapshot: &ToolSnapshot,
    excluded: &mut ExcludedTools,
) -> McpServerSpec {
    let transport = match transport {
        McpTransport::Stdio => Transport::Stdio,
        McpTransport::Sse => Transport::Sse,
        McpTransport::Http => Transport::Http,
    };

    let split = split_tools(
        snapshot
            .tools
            .iter()
            .map(|tool| (tool.folded_name.as_str(), tool.binding)),
    );
    let sandboxed: HashSet<&str> = split.sandbox.iter().map(String::as_str).collect();
    let direct: HashSet<&str> = split.direct.iter().map(String::as_str).collect();
    // **只有 remote（sse/http）的 `direct`-only 工具才从 wrapper 里排除。**
    //
    // stdio 的 direct 路径按构造不存在（进程在沙箱里，控制面起不了它），
    // 所以把它排除掉会让这个工具**两条路都走不通**——既没有 wrapper 可 import，
    // 也没有 typed call 可发。dsalpha 的 `relayable` 是同一判断（它拨的是
    // streamable HTTP，stdio 没有可拨地址）。这里保留 wrapper，让它退化成 ptc。
    let remote = !matches!(transport, Transport::Stdio);
    if remote {
        for folded in direct.difference(&sandboxed) {
            excluded.insert((name.to_owned(), (*folded).to_owned()));
        }
    }

    McpServerSpec {
        name: name.to_owned(),
        transport,
        command: command.map(str::to_owned),
        args: args.to_vec(),
        env: env_refs
            .iter()
            .map(|secret| (secret.clone(), format!("${{vault:{secret}}}")))
            .collect(),
        url: url.map(str::to_owned),
        headers: header_refs
            .iter()
            .map(|secret| (secret.clone(), format!("${{vault:{secret}}}")))
            .collect(),
        // 调用点只把启用的传进来；这里再写一次 `true`，让生成器的"禁用"分支只由
        // 测试/示例覆盖，而不会在生产路径上意外触发。
        enabled: true,
        // 本仓库没有进程内 builtin server：存储里的行全部由用户配置，按不可信处理
        //（fail closed：猜错的代价是多做一次 sanitize，不是 docstring breakout）。
        untrusted: true,
        tools: snapshot
            .tools
            .iter()
            .filter(|tool| sandboxed.contains(tool.folded_name.as_str()))
            .map(|tool| tool_spec(tool, exposure))
            .collect(),
    }
}

fn tool_spec(tool: &SnapshotTool, exposure: roostbot_store::McpToolExposureMode) -> McpToolSpec {
    // 工具描述是 server 给的不可信文本：进 wrapper/docstring 之前先按 server 级
    // exposure 压缩，并带只读标注（issue #256）。
    let description =
        crate::mcp_surface::description_with_read_only(exposure, &tool.description, tool.read_only);
    McpToolSpec {
        name: tool.name.clone(),
        // 折叠名照抄库里的列（唯一键），读路径不重算。
        folded_name: Some(tool.folded_name.clone()),
        description: Some(description).filter(|text| !text.is_empty()),
        input_schema: tool.schema.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Arc;

    use roostbot_core::{Env, Settings, WorkspaceId};
    use roostbot_mcp_overlay::layout::OverlayLayout;
    use roostbot_mcp_overlay::python_available;
    use roostbot_policy::ExecPolicy;
    use roostbot_sandbox::local::LocalExecServer;
    use roostbot_store::{
        BindingSettings, McpServerDraft, McpTool, SnapshotToolDraft, ToolBinding, resolve_tool,
        split_tools,
    };
    use serde_json::json;

    use super::*;

    fn settings(data_dir: std::path::PathBuf) -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            data_dir,
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    /// stdio 的 `direct`-only 工具**不能**从 wrapper 里排除——否则两条路都走不通。
    #[test]
    fn stdio_direct_only_tools_keep_their_wrapper() {
        use roostbot_store::ToolBinding;
        let snapshot = roostbot_store::ToolSnapshot {
            synced_at: Some("2026-01-01T00:00:00Z".to_owned()),
            tools: vec![
                roostbot_store::SnapshotTool {
                    name: "echo".to_owned(),
                    folded_name: "echo".to_owned(),
                    description: "echo".to_owned(),
                    schema: json!({"type": "object"}),
                    binding: ToolBinding::Direct,
                    read_only: false,
                },
                roostbot_store::SnapshotTool {
                    name: "both_tool".to_owned(),
                    folded_name: "both_tool".to_owned(),
                    description: "both".to_owned(),
                    schema: json!({"type": "object"}),
                    binding: ToolBinding::Both,
                    read_only: false,
                },
            ],
        };
        let mut excluded = ExcludedTools::new();
        let _ = spec_of_server(
            "demo",
            McpTransport::Stdio,
            Some("python3"),
            &[],
            &[],
            None,
            &[],
            roostbot_store::McpToolExposureMode::Summary,
            &snapshot,
            &mut excluded,
        );
        assert!(excluded.is_empty(), "stdio 不应排除任何工具: {excluded:?}");

        let mut excluded = ExcludedTools::new();
        let _ = spec_of_server(
            "demo",
            McpTransport::Http,
            None,
            &[],
            &[],
            Some("https://example.com/mcp"),
            &[],
            roostbot_store::McpToolExposureMode::Summary,
            &snapshot,
            &mut excluded,
        );
        assert!(
            excluded.contains(&("demo".to_owned(), "echo".to_owned())),
            "http 的 direct-only 应该被排除: {excluded:?}"
        );
        assert!(
            !excluded.contains(&("demo".to_owned(), "both_tool".to_owned())),
            "both 两边都有，不应排除"
        );
    }

    fn demo_draft() -> McpServerDraft {
        McpServerDraft {
            name: "demo".to_owned(),
            transport: McpTransport::Stdio,
            command: Some("python3".to_owned()),
            args: vec!["/opt/demo_server.py".to_owned()],
            env_refs: Vec::new(),
            url: None,
            header_refs: Vec::new(),
            enabled: true,
            description: String::new(),
            instruction: String::new(),
            tool_exposure_mode: roostbot_store::McpToolExposureMode::Summary,
            placement: roostbot_store::McpPlacement::Sandbox,
            discovery_uses_secrets: false,
            source_plugin: None,
        }
    }

    /// 反例：`mcp_servers.tools` 缓存里放一个快照没有的工具。它**不能**出现在
    /// wrapper 里——工具清单的唯一来源是 T1 快照。
    fn stale_cache() -> McpTool {
        McpTool {
            name: "cache_only_tool".to_owned(),
            description: Some("should never reach the sandbox".to_owned()),
            input_schema: json!({"type": "object"}),
        }
    }

    async fn fixture() -> (AppState, WorkspaceId, std::path::PathBuf) {
        let data_dir = std::env::temp_dir().join(format!(
            "roostbot-mcp-overlay-{}-{}",
            std::process::id(),
            WorkspaceId::now()
        ));
        std::fs::create_dir_all(&data_dir).expect("临时数据目录");
        let state = AppState::builder(settings(data_dir.clone()), None)
            .without_sandbox()
            .with_exec(Arc::new(LocalExecServer::new(
                ExecPolicy::default(),
                data_dir.clone(),
            )))
            .build();
        let workspace_id = WorkspaceId::now();
        state
            .stores
            .mcp
            .create_server(workspace_id, demo_draft())
            .await
            .expect("写 server 行");
        let key = McpServerKey::workspace(workspace_id, "demo");
        state
            .stores
            .mcp
            .set_tools(
                workspace_id,
                "demo",
                vec![stale_cache()],
                "2026-01-01T00:00:00Z",
            )
            .await
            .expect("旧缓存");
        state
            .stores
            .mcp_snapshots
            .replace_snapshot(
                &key,
                vec![
                    SnapshotToolDraft::new(
                        "echo",
                        "Return the given text unchanged.",
                        json!({
                            "type": "object",
                            "properties": {"text": {"type": "string"}},
                            "required": ["text"],
                        }),
                    ),
                    SnapshotToolDraft::new(
                        "Place Order",
                        "Place an order (must stay direct-only).",
                        json!({"type": "object"}),
                    ),
                ],
                "2026-01-01T00:00:00Z",
            )
            .await
            .expect("写快照");
        let mut overrides = BTreeMap::new();
        overrides.insert("Place Order".to_owned(), ToolBinding::Direct);
        state
            .stores
            .mcp_snapshots
            .set_binding_settings(
                &key,
                BindingSettings {
                    preset: None,
                    overrides,
                },
            )
            .await
            .expect("写绑定");
        (state, workspace_id, data_dir)
    }

    #[tokio::test]
    async fn snapshot_is_the_only_tool_source_and_direct_only_has_no_wrapper() {
        if !python_available() {
            eprintln!("skipping: python3 不可用（reconcile 需要它）");
            return;
        }
        let (state, workspace_id, data_dir) = fixture().await;
        let outcome = install_workspace_tools(&state, workspace_id)
            .await
            .expect("安装");
        assert!(
            matches!(outcome, InstallOutcome::Installed(_)),
            "{outcome:?}"
        );

        let layout = OverlayLayout::new(
            state
                .workspace_root_for_id(workspace_id)
                .await
                .to_string_lossy(),
        );
        let module = std::fs::read_to_string(layout.union_module("demo")).expect("wrapper");
        assert!(module.contains("def echo("), "{module}");
        // direct-only：没有 wrapper（它只进 T4 的工具面）。
        assert!(
            !module.contains("place_order") && !module.contains("Place Order"),
            "{module}"
        );
        assert!(!module.contains("place_order("), "{module}");
        // 缓存不再是工具来源。
        assert!(!module.contains("cache_only_tool"), "{module}");
        let config = std::fs::read_to_string(layout.config_path()).expect("config");
        assert!(config.contains("\"demo\""), "{config}");

        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[tokio::test]
    async fn switching_binding_to_both_restores_the_wrapper() {
        if !python_available() {
            eprintln!("skipping: python3 不可用（reconcile 需要它）");
            return;
        }
        let (state, workspace_id, data_dir) = fixture().await;
        install_workspace_tools(&state, workspace_id)
            .await
            .expect("第一次安装");
        let layout = OverlayLayout::new(
            state
                .workspace_root_for_id(workspace_id)
                .await
                .to_string_lossy(),
        );

        // `both` 两边都有：改绑后重装（指纹变化必须逼出一次真实 reconcile）。
        let key = McpServerKey::workspace(workspace_id, "demo");
        let mut overrides = BTreeMap::new();
        overrides.insert("Place Order".to_owned(), ToolBinding::Both);
        state
            .stores
            .mcp_snapshots
            .set_binding_settings(
                &key,
                BindingSettings {
                    preset: None,
                    overrides,
                },
            )
            .await
            .expect("写绑定");
        let outcome = install_workspace_tools(&state, workspace_id)
            .await
            .expect("第二次安装");
        assert!(matches!(outcome, InstallOutcome::Installed(_)));
        let module = std::fs::read_to_string(layout.union_module("demo")).expect("wrapper");
        assert!(module.contains("def Place_Order("), "{module}");
        let _ = std::fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn split_tools_agrees_with_the_binding_rule_we_consume() {
        // 只是钉住语义：direct-only 不在 sandbox，both 在两边都在。
        let split = split_tools([
            ("echo", ToolBinding::Ptc),
            ("order", ToolBinding::Direct),
            ("both", ToolBinding::Both),
        ]);
        assert_eq!(split.sandbox, vec!["echo", "both"]);
        assert_eq!(split.direct, vec!["order", "both"]);
        assert_eq!(
            resolve_tool(
                "order",
                &BindingSettings::default(),
                None,
                roostbot_store::ToolKind::Standard
            )
            .binding,
            ToolBinding::Ptc
        );
    }
}

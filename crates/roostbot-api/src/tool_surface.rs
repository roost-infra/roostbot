//! 工作区级工具面投影（ADR 0032，issue #193）。
//!
//! 两件事，都发生在**回合装配的最后一段**（`conversation::spawn_run`）：
//!
//! 1. **裁剪**：按 `WorkspaceToolSettings` 把不允许的工具从 registry 摘掉。位置是
//!    刻意的——在 direct（MCP）工具并入**之后**（MCP 名字这一步才存在），在 PTC
//!    二次装配**之前**（`execute_code` 的 SDK 只导出本回合真正允许的工具）。
//! 2. **暴露模式**：`compact` 时给每条工具描述套一层装饰器压成一行。也在 PTC
//!    之前，SDK 里的 docstring 与模型看到的签名因此一起变小。
//!
//! # 为什么是"改 registry"而不是"工具内部判断"
//!
//! 与 `bot_resolver::narrow_tools` 同一口径：被裁掉的工具对模型**不可见**，而不是
//! 调用时才被拒。模型不该被诱导去调一个注定失败的签名。
//!
//! # 为什么只读一次
//!
//! 配置在回合开始时读一次，整个回合用同一份——"运行中改配置 = 下一回合生效"因此
//! 是装配顺序的自然结果，不需要额外机制（与 skills 的追加语义一致，见 ADR 0032 §2.4）。

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolRegistry, ToolSpec};
use roostbot_core::WorkspaceId;
use roostbot_protocol::tool_surface::{ToolExposureMode, WorkspaceToolSettings};
use roostbot_store::McpServerKey;
use serde_json::json;

use crate::error::ApiError;
use crate::state::AppState;

/// 一份配置里每个名单的长度上限（只是防呆）。
pub const MAX_SETTING_NAMES: usize = 200;
/// 单个名字的字符上限（内置工具名最长 < 30，MCP 工具名上限 64）。
pub const MAX_SETTING_NAME_CHARS: usize = 128;

// ------------------------------------------------------------------ 投影

/// 把工作区配置投影到工具集上：先裁剪，再按暴露模式装饰。
///
/// 默认配置（不裁剪 + `detailed`）**原样返回**：不装饰、不注销，工具面逐字不变
/// ——升级不改行为的那一侧。
#[must_use]
pub fn apply(registry: ToolRegistry, settings: &WorkspaceToolSettings) -> ToolRegistry {
    if settings.is_default() {
        return registry;
    }
    let mut removed = 0_usize;
    for spec in registry.specs() {
        let Some(tool) = registry.get(&spec.name) else {
            continue;
        };
        if !settings.allows_with_mcp_server(&spec.name, tool.mcp_server_name()) {
            registry.unregister(&spec.name);
            removed += 1;
        }
    }
    if removed > 0 {
        tracing::info!(
            removed,
            left = registry.len(),
            "按工作区工具面配置裁剪了本回合的工具"
        );
    }
    if settings.tool_exposure_mode == ToolExposureMode::Compact {
        compact_descriptions(registry, ToolExposureMode::Compact)
    } else {
        registry
    }
}

/// 本回合**一个工具都不暴露**（"读配置失败"这条 fail-closed 路径专用）。
///
/// 读失败时我们**不知道用户禁用了什么**，按默认（不裁剪）装配等于把已禁用的工具
/// 还给模型——那违反"禁用后不出现在模型工具列表"的验收口径。空工具面是诚实的：
/// 模型这一回合只能靠已有上下文作答，而空 `tools` 是 provider 的合法输入
/// （`openai.rs` 里 `if !request.tools.is_empty()` 才写这个字段）。
pub fn clear(registry: ToolRegistry) -> ToolRegistry {
    for spec in registry.specs() {
        registry.unregister(&spec.name);
    }
    registry
}

/// 只装饰**一个**工具（同名覆盖）。
///
/// PTC 的二次装配在裁剪**之后**重新注册了 `execute_code`，它自己的描述也要跟着
/// 压——否则一条完整描述就抵掉 `compact` 的收益。
pub fn compact_tool(registry: &ToolRegistry, name: &str) {
    let Some(tool) = registry.get(name) else {
        return;
    };
    registry.register(Arc::new(ExposureTool {
        inner: tool,
        mode: ToolExposureMode::Compact,
    }));
}

/// 把每条工具描述换成"一行摘要"。
///
/// 逐个 `register`（同名覆盖）而不是重建 registry：装饰器只改 `spec.description`，
/// 转发其余全部语义（并行性、审批、副作用、动作分类、调用本体）。
#[must_use]
fn compact_descriptions(registry: ToolRegistry, mode: ToolExposureMode) -> ToolRegistry {
    for spec in registry.specs() {
        let Some(tool) = registry.get(&spec.name) else {
            continue;
        };
        registry.register(Arc::new(ExposureTool { inner: tool, mode }));
    }
    registry
}

/// 工具描述装饰器：只改 `spec()` 的 `description`，别的一律转发。
///
/// **参数 schema 不动**：模型要靠它传参，压 schema 等于让调用失败。
#[derive(Debug)]
struct ExposureTool {
    inner: Arc<dyn Tool>,
    mode: ToolExposureMode,
}

#[async_trait]
impl Tool for ExposureTool {
    fn mcp_server_name(&self) -> Option<&str> {
        self.inner.mcp_server_name()
    }

    fn spec(&self) -> ToolSpec {
        let mut spec = self.inner.spec();
        let description = self.mode.describe(&spec.description);
        spec.description = description;
        spec
    }

    fn supports_parallel(&self) -> bool {
        self.inner.supports_parallel()
    }

    fn requires_approval(&self) -> bool {
        self.inner.requires_approval()
    }

    fn effects(&self) -> roostbot_agent::tool::ToolEffects {
        self.inner.effects()
    }

    fn action_kind(&self) -> roostbot_core::ActionKind {
        self.inner.action_kind()
    }

    async fn call(&self, ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        self.inner.call(ctx, args).await
    }
}

// ------------------------------------------------------------------ 读配置

/// 读这个工作区的工具面配置。`None` = **读失败**（调用方必须 fail closed，
/// 见 [`clear`]）。
///
/// 注意"没有配置行"**不是** `None`：存储层对没有行的情况返回默认值
/// （不裁剪 + `detailed`，= 今天的行为），所以这两种情况在类型上就分得开。
pub async fn settings_for_workspace(
    state: &AppState,
    workspace_id: Option<WorkspaceId>,
) -> Option<WorkspaceToolSettings> {
    let Some(workspace_id) = workspace_id else {
        return Some(WorkspaceToolSettings::default());
    };
    match state.stores.workspace.tool_settings(workspace_id).await {
        Ok(settings) => Some(settings),
        Err(err) => {
            tracing::error!(
                %workspace_id,
                error = %err,
                "读工作区工具面配置失败；本回合按空工具面装配（fail closed）"
            );
            None
        }
    }
}

// ------------------------------------------------------------------ 校验

/// 这个工作区可见的工具名 / MCP server 名（写入时校验用）。
///
/// 内置工具取自 [`crate::bot_tool_names::KNOWN_TOOL_NAMES`]——那是**准入集合**，
/// 不是当前部署的实际 registry：部署关掉执行面时仍允许提前配好 `execute_code`。
#[derive(Debug, Default)]
pub struct KnownSurface {
    /// 可见的 MCP server（原名；含已禁用的行——白名单可以先配后启用）。
    pub servers: BTreeSet<String>,
    /// **已同步过**（有快照）的 server：这些 server 的工具名必须逐字命中快照。
    pub synced_servers: BTreeSet<String>,
    /// 合法工具名：内置工具的准入集合 ∪ 快照里的 `<server>__<tool>`。
    pub tools: BTreeSet<String>,
}

impl KnownSurface {
    /// Concrete registry names only. For an unsynced server accept a canonical
    /// unambiguous prefix so tools can be configured before the first sync.
    fn knows_tool(&self, name: &str) -> bool {
        if self.tools.contains(name) {
            return true;
        }
        let Some((prefix, tool)) = name.split_once("__") else {
            return false;
        };
        if tool.is_empty() {
            return false;
        }
        let mut servers = self
            .servers
            .iter()
            .filter(|server| crate::mcp_direct::sanitize_segment(server) == prefix);
        servers
            .next()
            .is_some_and(|server| !self.synced_servers.contains(server))
            && servers.next().is_none()
    }
}

/// 读这个工作区可见的 server 与工具。
///
/// **目录读不出来就是 503/500，不当成空目录**：把一次存储抖动读成"工作区里没有
/// 这个 server"会把一次合法的写入变成 400 `unknown_mcp_server`，用户根本没法定位。
pub async fn known_surface(
    state: &AppState,
    workspace_id: WorkspaceId,
    owner: &str,
) -> Result<KnownSurface, ApiError> {
    let mut surface = KnownSurface {
        servers: BTreeSet::new(),
        synced_servers: BTreeSet::new(),
        tools: crate::bot_tool_names::KNOWN_TOOL_NAMES
            .iter()
            .map(|name| (*name).to_owned())
            .collect(),
    };
    // 工作区自己的 server（含已禁用的：白名单可以先配、后启用）。
    let rows = state
        .stores
        .mcp
        .list_servers(workspace_id)
        .await
        .map_err(catalog_error)?;
    for row in rows {
        surface.servers.insert(row.name);
    }
    // 继承来的用户级 server。
    let rows = state
        .stores
        .mcp_user
        .list_inherited_servers(owner)
        .await
        .map_err(catalog_error)?;
    for row in rows {
        surface.servers.insert(row.name);
    }
    // 内置浏览器 server（部署配了端点、能力开关打开时才有）。
    if let Some(builtin) = crate::browser::browser_mcp_entry_for(state) {
        surface.servers.insert(builtin.name);
    }
    // `assets/mcp/` 的预设：地址来自部署环境变量，不占工作区行。
    let (presets, _errors) = crate::mcp_presets::load_presets(&crate::mcp_presets::presets_dir());
    for preset in presets {
        surface.servers.insert(preset.name);
    }
    if let Ok(packs) = crate::mcp_presets::bundled_packs() {
        surface.servers.extend(
            packs
                .iter()
                .filter(|pack| crate::mcp_presets::sidecar_pack_selected(pack))
                .map(|pack| pack.name.clone()),
        );
    }
    // 快照里的工具 → `<server>__<tool>`（与注册时的拼写逐字一致）。
    //
    // 作用域按 server 的来源试两次（工作区优先，再退到用户级）。两层都没同步过时
    // `synced` 为 false——那就只校验形状（见 `KnownSurface::knows_tool`）。
    let servers: Vec<String> = surface.servers.iter().cloned().collect();
    for server in servers {
        let (names, synced) = server_snapshot(state, workspace_id, owner, &server).await;
        if synced {
            surface.synced_servers.insert(server.clone());
        }
        for tool in names {
            surface
                .tools
                .insert(crate::mcp_direct::direct_tool_name(&server, &tool));
        }
    }
    Ok(surface)
}

/// 目录读失败 → 503/500，**不**当成空目录（见 [`known_surface`] 的文档）。
fn catalog_error(err: roostbot_store::McpStoreError) -> ApiError {
    match err {
        roostbot_store::McpStoreError::Unavailable(_) => {
            ApiError::service_unavailable_with(json!({
                "code": "mcp_unavailable",
                "message": "读 MCP server 目录失败，请稍后重试",
            }))
        }
        other => ApiError::Internal(format!("读 MCP server 目录失败: {other}")),
    }
}

/// 一个 server 快照里的工具名 + 是否已同步过。
///
/// 工作区作用域优先，再退到用户级（继承来的 server 快照存在用户作用域）。快照读
/// 失败按"未同步"处理并 WARN：此时只校验形状，不让一次读抖动把合法配置挡在门外。
async fn server_snapshot(
    state: &AppState,
    workspace_id: WorkspaceId,
    owner: &str,
    server: &str,
) -> (Vec<String>, bool) {
    for key in [
        McpServerKey::workspace(workspace_id, server),
        McpServerKey::user(owner, server),
    ] {
        match state.stores.mcp_snapshots.snapshot(&key).await {
            Ok(snapshot) if snapshot.is_synced() => {
                return (
                    snapshot.tools.into_iter().map(|tool| tool.name).collect(),
                    true,
                );
            }
            Ok(_) => {}
            Err(err) => {
                tracing::warn!(%key, error = %err, "读 MCP 工具快照失败；未知名校验按未同步处理");
            }
        }
    }
    (Vec::new(), false)
}

/// 写入前的强校验：未知名 / 黑白名单冲突 → 400（`detail.code` 稳定）。
///
/// 顺手做归一：去空白、去重、保序。
pub fn validate(
    settings: &mut WorkspaceToolSettings,
    known: &KnownSurface,
) -> Result<(), ApiError> {
    normalize(&mut settings.enabled_tools, "enabled_tools")?;
    normalize(&mut settings.disabled_tools, "disabled_tools")?;
    normalize(&mut settings.enabled_mcp_servers, "enabled_mcp_servers")?;

    // Server shorthand has no meaning in the deny list. Check it before
    // conflicts, but keep a built-in tool valid if a server shares its name.
    for name in &settings.disabled_tools {
        if known.servers.contains(name) && !known.tools.contains(name) {
            return Err(unknown_tool(
                name,
                "（禁用整台 server 请用 enabled_mcp_servers 白名单，或逐条写工具名）",
            ));
        }
    }

    // 同一个名字既在白名单又在黑名单：写错了，不是"黑名单优先"能解释的意图。
    if let Some(name) = settings
        .enabled_tools
        .iter()
        .find(|name| settings.disabled_tools.contains(name))
    {
        return Err(ApiError::bad_request_with(json!({
            "code": "tool_conflict",
            "message": format!("{name} 同时在 enabled_tools 与 disabled_tools 里"),
            "name": name,
        })));
    }
    for name in &settings.enabled_tools {
        let server_shorthand = !name.contains("__") && known.servers.contains(name);
        if !server_shorthand && !known.knows_tool(name) {
            return Err(unknown_tool(name, ""));
        }
    }
    for name in &settings.disabled_tools {
        if !known.knows_tool(name) {
            return Err(unknown_tool(name, ""));
        }
    }
    for name in &settings.enabled_mcp_servers {
        if !known.servers.contains(name) {
            return Err(ApiError::bad_request_with(json!({
                "code": "unknown_mcp_server",
                "message": format!("工作区里没有这个 MCP server: {name}"),
                "name": name,
            })));
        }
    }
    Ok(())
}

fn unknown_tool(name: &str, hint: &str) -> ApiError {
    ApiError::bad_request_with(json!({
        "code": "unknown_tool",
        "message": format!("工作区里没有这个工具: {name}{hint}"),
        "name": name,
    }))
}

/// 去空白、丢掉空串、去重（保序）、长度上限。
fn normalize(names: &mut Vec<String>, field: &str) -> Result<(), ApiError> {
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut out = Vec::with_capacity(names.len());
    for raw in names.drain(..) {
        let name = raw.trim();
        if name.is_empty() {
            continue;
        }
        if name.chars().count() > MAX_SETTING_NAME_CHARS {
            return Err(ApiError::bad_request_with(json!({
                "code": "name_too_long",
                "message": format!("{field} 里的名字超过 {MAX_SETTING_NAME_CHARS} 字符"),
                "field": field,
            })));
        }
        if seen.insert(name.to_owned()) {
            out.push(name.to_owned());
        }
    }
    if out.len() > MAX_SETTING_NAMES {
        return Err(ApiError::bad_request_with(json!({
            "code": "too_many_names",
            "message": format!("{field} 最多 {MAX_SETTING_NAMES} 项"),
            "field": field,
        })));
    }
    *names = out;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use roostbot_core::{RunId, ThreadId};
    use roostbot_protocol::tool_surface::COMPACT_DESCRIPTION_CHARS;

    use super::*;

    #[derive(Debug)]
    struct FakeTool {
        spec: ToolSpec,
        parallel: bool,
        calls: Arc<Mutex<Vec<String>>>,
    }

    impl FakeTool {
        fn new(name: &str, description: &str) -> Self {
            Self {
                spec: ToolSpec {
                    name: name.to_owned(),
                    description: description.to_owned(),
                    parameters: json!({"type": "object", "properties": {}}),
                },
                parallel: true,
                calls: Arc::new(Mutex::new(Vec::new())),
            }
        }
    }

    #[async_trait]
    impl Tool for FakeTool {
        fn spec(&self) -> ToolSpec {
            self.spec.clone()
        }

        fn supports_parallel(&self) -> bool {
            self.parallel
        }

        async fn call(
            &self,
            _ctx: &ToolCtx,
            _args: serde_json::Value,
        ) -> Result<ToolOutput, ToolError> {
            self.calls
                .lock()
                .expect("测试锁未被毒化")
                .push("call".to_owned());
            Ok(ToolOutput::text("ok"))
        }
    }

    fn registry(names: &[(&str, &str)]) -> ToolRegistry {
        let registry = ToolRegistry::new();
        for (name, description) in names {
            registry.register(Arc::new(FakeTool::new(name, description)));
        }
        registry
    }

    fn names_of(registry: &ToolRegistry) -> Vec<String> {
        registry.specs().into_iter().map(|spec| spec.name).collect()
    }

    #[test]
    fn default_settings_leave_the_surface_untouched() {
        let registry = registry(&[("execute_code", "跑代码"), ("read_file", "读文件")]);
        let out = apply(registry, &WorkspaceToolSettings::default());
        assert_eq!(names_of(&out), vec!["execute_code", "read_file"]);
    }

    #[test]
    fn disabled_tool_leaves_the_surface() {
        let registry = registry(&[("execute_code", "跑代码"), ("read_file", "读文件")]);
        let settings = WorkspaceToolSettings {
            disabled_tools: vec!["execute_code".to_owned()],
            ..WorkspaceToolSettings::default()
        };
        let out = apply(registry, &settings);
        assert_eq!(names_of(&out), vec!["read_file"]);
        assert!(out.get("execute_code").is_none());
    }

    #[test]
    fn enabled_list_keeps_only_those_tools() {
        let registry = registry(&[("execute_code", "跑代码"), ("read_file", "读文件")]);
        let settings = WorkspaceToolSettings {
            enabled_tools: vec!["read_file".to_owned()],
            ..WorkspaceToolSettings::default()
        };
        assert_eq!(names_of(&apply(registry, &settings)), vec!["read_file"]);
    }

    #[test]
    fn server_whitelist_drops_other_servers_tools() {
        let registry = registry(&[("execute_code", "跑代码")]);
        for (server, tool) in [("gh", "create_issue"), ("other", "ping")] {
            let draft = crate::mcp_presets::PresetToolDraft {
                spec: FakeTool::new(&format!("{server}__{tool}"), tool).spec,
                remote_name: tool.to_owned(),
            };
            registry.register(Arc::new(crate::mcp_presets::PresetMcpTool::new(
                server,
                "http://127.0.0.1:9/mcp",
                &draft,
                false,
            )));
        }
        let settings = WorkspaceToolSettings {
            enabled_mcp_servers: vec!["gh".to_owned()],
            ..WorkspaceToolSettings::default()
        };
        assert_eq!(
            names_of(&apply(registry, &settings)),
            vec!["execute_code", "gh__create_issue"]
        );
    }

    #[test]
    fn compact_mode_shrinks_the_whole_surface_description_length() {
        let long = |prefix: &str| format!("{prefix}\n\n第二段还有一堆细节{}", "细节".repeat(120));
        let detail_one = long("读文件的完整说明：");
        let detail_two = long("执行代码的完整说明：");
        let registry = registry(&[
            ("read_file", detail_one.as_str()),
            ("execute_code", detail_two.as_str()),
        ]);
        let detailed_total: usize = registry
            .specs()
            .iter()
            .map(|spec| spec.description.chars().count())
            .sum();

        let settings = WorkspaceToolSettings {
            tool_exposure_mode: ToolExposureMode::Compact,
            ..WorkspaceToolSettings::default()
        };
        let out = apply(registry, &settings);
        let compact_total: usize = out
            .specs()
            .iter()
            .map(|spec| spec.description.chars().count())
            .sum();

        // 每条原文 ~250 字、压到 ≤80 字，理论上能到 3 倍以上；断言"至少减半"是
        // 验收口径（"前缀明显变小"）的保守版本，不把具体的压缩比钉死。
        assert!(
            compact_total * 2 <= detailed_total,
            "compact 后描述总长应至少减半: {compact_total} vs {detailed_total}"
        );
        for spec in out.specs() {
            assert!(!spec.description.contains('\n'), "compact 描述必须是一行");
            assert!(
                spec.description.chars().count() <= COMPACT_DESCRIPTION_CHARS,
                "单条描述不超过上限（省略号计入）: {}",
                spec.description.chars().count()
            );
            // schema 原样：压 schema 等于让模型没法传参。
            assert_eq!(spec.parameters, json!({"type": "object", "properties": {}}));
        }
    }

    #[tokio::test]
    async fn compact_keeps_parallel_and_call_semantics() {
        let registry = registry(&[("read_file", "读文件的完整说明\n第二段")]);
        let settings = WorkspaceToolSettings {
            tool_exposure_mode: ToolExposureMode::Compact,
            ..WorkspaceToolSettings::default()
        };
        let out = apply(registry, &settings);
        let tool = out.get("read_file").expect("装饰器保留名字");
        assert!(tool.supports_parallel(), "装饰器不能改变并行语义");
        assert!(!tool.requires_approval());
        let ctx = ToolCtx {
            thread_id: ThreadId::now(),
            run_id: RunId::now(),
            call_id: "call-1".to_owned(),
            turn_id: None,
            preapproved: false,
        };
        tool.call(&ctx, json!({}))
            .await
            .expect("调用转发到内层工具");
    }

    fn known_surface(servers: &[&str], tools: &[&str]) -> KnownSurface {
        KnownSurface {
            servers: servers.iter().map(|name| (*name).to_owned()).collect(),
            synced_servers: BTreeSet::new(),
            tools: crate::bot_tool_names::KNOWN_TOOL_NAMES
                .iter()
                .map(|name| (*name).to_owned())
                .chain(tools.iter().map(|name| (*name).to_owned()))
                .collect(),
        }
    }

    fn synced_known_surface(server: &str, tools: &[&str]) -> KnownSurface {
        let mut surface = known_surface(&[server], tools);
        surface.synced_servers.insert(server.to_owned());
        surface
    }

    fn settings_with(
        enabled: &[&str],
        disabled: &[&str],
        servers: &[&str],
    ) -> WorkspaceToolSettings {
        WorkspaceToolSettings {
            enabled_tools: enabled.iter().map(|name| (*name).to_owned()).collect(),
            disabled_tools: disabled.iter().map(|name| (*name).to_owned()).collect(),
            enabled_mcp_servers: servers.iter().map(|name| (*name).to_owned()).collect(),
            tool_exposure_mode: ToolExposureMode::Detailed,
        }
    }

    #[test]
    fn unknown_tool_is_rejected_with_a_stable_code() {
        let known = known_surface(&["gh"], &[]);
        let mut settings = settings_with(&[], &["no_such_tool"], &[]);
        let err = validate(&mut settings, &known).expect_err("未知名必须 400");
        let ApiError::Structured { status, detail, .. } = err else {
            panic!("未知名必须是结构化 400");
        };
        assert_eq!(status, axum::http::StatusCode::BAD_REQUEST);
        assert_eq!(detail["code"], "unknown_tool");
        assert_eq!(detail["name"], "no_such_tool");
    }

    #[test]
    fn same_name_in_both_lists_is_a_conflict() {
        let known = known_surface(&["gh"], &[]);
        let mut settings = settings_with(&["execute_code"], &["execute_code"], &[]);
        let err = validate(&mut settings, &known).expect_err("冲突必须 400");
        let ApiError::Structured { detail, .. } = err else {
            panic!("冲突必须是结构化 400");
        };
        assert_eq!(detail["code"], "tool_conflict");
    }

    #[test]
    fn unknown_mcp_server_is_rejected() {
        let known = known_surface(&["gh"], &[]);
        let mut settings = settings_with(&[], &[], &["nope"]);
        let err = validate(&mut settings, &known).expect_err("未知 server 必须 400");
        let ApiError::Structured { detail, .. } = err else {
            panic!("未知 server 必须是结构化 400");
        };
        assert_eq!(detail["code"], "unknown_mcp_server");
    }

    #[test]
    fn known_mcp_tool_and_server_pass_validation() {
        let known = known_surface(&["gh"], &["gh__create_issue"]);
        let mut settings = settings_with(&["execute_code"], &["gh__create_issue"], &["gh"]);
        validate(&mut settings, &known).expect("合法配置通过");
    }

    #[test]
    fn unsynced_server_still_accepts_a_wellformed_tool_name() {
        // 快照还没同步：只知道 server，工具清单为空 → 形状对就放行。
        let known = known_surface(&["gh"], &[]);
        let mut settings = settings_with(&[], &["gh__create_issue"], &[]);
        validate(&mut settings, &known).expect("未同步的 server 允许先配");
    }

    #[test]
    fn synced_server_rejects_a_tool_that_is_not_in_the_snapshot() {
        // 快照已同步：工具名必须逐字存在，挡掉 `gh__create_isssue` 这类拼写错误。
        let known = synced_known_surface("gh", &["gh__create_issue"]);
        let mut settings = settings_with(&[], &["gh__create_isssue"], &[]);
        let err = validate(&mut settings, &known).expect_err("已同步 server 的未知名必须 400");
        let ApiError::Structured { detail, .. } = err else {
            panic!("未知名必须是结构化 400");
        };
        assert_eq!(detail["code"], "unknown_tool");
        assert_eq!(detail["name"], "gh__create_isssue");

        // 快照里有的名字仍然通过。
        let mut ok = settings_with(&[], &["gh__create_issue"], &[]);
        validate(&mut ok, &known).expect("快照里的工具名合法");
    }

    #[test]
    fn a_bare_server_name_is_a_valid_entry_in_enabled_tools() {
        // `enabled_tools: ["gh"]` = "这台 server 的全部工具"（与 `allows` 一致）。
        let known = synced_known_surface("gh", &["gh__create_issue"]);
        let mut settings = settings_with(&["gh"], &[], &[]);
        validate(&mut settings, &known).expect("server 名可以作整台简写");
        assert!(known.knows_tool("gh__create_issue"));
    }

    #[test]
    fn server_shorthand_in_disabled_tools_is_rejected() {
        let known = known_surface(&["gh", "gh__alias"], &[]);
        for (enabled, server) in [(&[][..], "gh"), (&["gh"][..], "gh"), (&[][..], "gh__alias")] {
            let mut settings = settings_with(enabled, &[server], &[]);
            let err = validate(&mut settings, &known).expect_err("server shorthand is enable only");
            let ApiError::Structured { detail, .. } = err else {
                panic!("expected structured error");
            };
            assert_eq!(detail["code"], "unknown_tool");
            assert!(
                detail["message"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("enabled_mcp_servers")
            );
        }
    }

    #[test]
    fn an_explicit_tool_entry_does_not_enable_a_server_with_the_same_name() {
        let known = known_surface(&["gh", "gh__echo"], &["gh__echo"]);
        let mut settings = settings_with(&["gh__echo"], &[], &[]);
        validate(&mut settings, &known).expect("the selected tool is known");
        assert!(settings.allows_with_mcp_server("gh__echo", Some("gh")));
        assert!(!settings.allows_with_mcp_server("gh_echo__other", Some("gh__echo")));

        let mut settings = settings_with(&[], &[], &["gh__echo"]);
        validate(&mut settings, &known).expect("the full server name is known");
        assert!(settings.allows_with_mcp_server("gh_echo__other", Some("gh__echo")));
    }

    #[test]
    fn synced_empty_snapshot_rejects_unknown_tools() {
        let known = synced_known_surface("gh", &[]);
        assert!(!known.knows_tool("gh__missing"));
    }

    #[test]
    fn concrete_tool_validation_does_not_infer_server_identity_from_an_ambiguous_prefix() {
        let mut known = known_surface(&["git_hub", "git__hub"], &[]);
        known.synced_servers.insert("git__hub".to_owned());
        assert!(!known.knows_tool("git_hub__missing"));
        assert!(!known.knows_tool("git__hub"));
        known.tools.insert("git_hub__known".to_owned());
        assert!(known.knows_tool("git_hub__known"));

        let known = synced_known_surface("git__hub", &[]);
        assert!(!known.knows_tool("git_hub__missing"));
    }

    #[test]
    fn clear_empties_the_registry() {
        let registry = registry(&[("execute_code", "跑代码"), ("read_file", "读文件")]);
        assert!(
            names_of(&clear(registry)).is_empty(),
            "fail closed 必须清空工具面"
        );
    }

    #[test]
    fn normalize_trims_dedupes_and_drops_blanks() {
        let known = known_surface(&[], &[]);
        let mut settings = WorkspaceToolSettings {
            enabled_tools: vec![
                "  read_file ".to_owned(),
                "read_file".to_owned(),
                String::new(),
                "   ".to_owned(),
            ],
            ..WorkspaceToolSettings::default()
        };
        validate(&mut settings, &known).expect("归一后合法");
        assert_eq!(settings.enabled_tools, vec!["read_file"]);
    }
}

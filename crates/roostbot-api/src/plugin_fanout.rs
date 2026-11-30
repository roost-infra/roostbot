//! 插件的 **fan-out**：安装不是第四层配置，而是一次分发。
//!
//! dsalpha 的原文（`services/plugins/__init__.py:1-8`）：
//!
//! > The plugin is a **wrapper, never a fourth config tier**: components fan into
//! > `user_mcp_servers` / `user_skills` stamped with provenance, and **the resolver
//! > never learns plugins exist**.
//!
//! 落到本仓库就是两处写入：
//! 1. `skills/<name>/` → `skills` 表一行（`source_plugin = <插件名>`，
//!    用户级作用域，`enabled` 跟随插件开关）；
//! 2. `mcpServers.<key>` → `mcp_servers` 表一行（写在用户的 **home 工作区**，
//!    因为 McpStore 按 workspace 组织；`source_plugin` 同样有值）。
//!
//! 卸载按 `source_plugin` 删这两类行；`PATCH enabled=false` 不删行，只翻
//! `skills.enabled` / `mcp_servers.enabled`——用户对组件做的改动不会因为
//! 插件启停而丢失。agent 侧（`.agents/skills` 投影、工具面）**只读两张表**，
//! 永远看不到"插件"这个概念。
//!
//! 安装不整体事务化（与 dsalpha 一致）：先落 `plugins` 行，再 fan-out，最后写
//! 组件报告；fan-out 中途失败时回滚已写行并删插件行。更新是"先删旧 fan-out
//! 再装新的"，因此旧组件不会残留成孤儿。

use std::io::Write;

use roostbot_core::WorkspaceId;
use roostbot_store::{
    ComponentKind, MAX_SKILL_BYTES, MAX_SKILL_NAME_CHARS, McpServer, McpServerDraft, McpStoreError,
    McpTransport, NewPlugin, NewSkill, Plugin, PluginComponent, SkillRecord, SkillStoreError,
};
use serde_json::{Map, Value, json};

use crate::auth::Principal;
use crate::error::plugin::PluginError;
use crate::plugins_package::{Diagnostic, McpEntryPlan, ValidatedPackage};
use crate::routes::workspaces::ensure_home_workspace;
use crate::state::AppState;

/// 一次安装 / 更新做过的事。形状照 dsalpha 的 `InstallReport`。
#[derive(Debug, Clone, serde::Serialize)]
pub struct InstallReport {
    /// 每条声明的组件结果（`created|exists|updated|invalid|skipped`）。
    pub components: Vec<PluginComponent>,
    pub diagnostics: Vec<Diagnostic>,
    pub servers_created: usize,
    pub skills_created: usize,
}

impl InstallReport {
    fn new(components: Vec<PluginComponent>, diagnostics: Vec<Diagnostic>) -> Self {
        let servers_created = components
            .iter()
            .filter(|component| {
                component.kind == ComponentKind::Mcp && component.status == "created"
            })
            .count();
        let skills_created = components
            .iter()
            .filter(|component| {
                component.kind == ComponentKind::Skill && component.status == "created"
            })
            .count();
        Self {
            components,
            diagnostics,
            servers_created,
            skills_created,
        }
    }
}

/// 安装 / 更新的结果：插件当前的安装事实 + 这次调用的报告。
#[derive(Debug, Clone)]
pub struct Installed {
    pub plugin: Plugin,
    pub report: InstallReport,
}

// ---------------------------------------------------------------- 安装 / 更新

/// 新装一个已校验的包。
pub async fn install(
    state: &AppState,
    principal: &Principal,
    package: &ValidatedPackage,
    source_ref: Option<String>,
) -> Result<Installed, PluginError> {
    let user_id = principal.user_id.clone();
    let home = ensure_home_workspace(state, principal).await?;

    // 先占插件名：同名 → 409，且一个组件都还没写。
    let plugin = state
        .stores
        .plugins
        .create_plugin(NewPlugin {
            user_id: user_id.clone(),
            workspace_id: None,
            manifest: package.manifest.clone(),
            mcp_document: package.mcp_document.clone(),
            readme: package.readme.clone(),
            components: Vec::new(),
            source_ref,
            enabled: true,
        })
        .await?;

    match fan_out(state, &user_id, home.id, package).await {
        Ok((components, diagnostics)) => {
            let plugin = state
                .stores
                .plugins
                .set_components(&user_id, &plugin.name, components.clone())
                .await?;
            Ok(Installed {
                plugin,
                report: InstallReport::new(components, diagnostics),
            })
        }
        Err(err) => {
            rollback(state, &user_id, home.id, &plugin.name).await;
            Err(err)
        }
    }
}

/// 用新包替换已安装插件：先删旧 fan-out，再装新的。
pub async fn replace(
    state: &AppState,
    principal: &Principal,
    name: &str,
    package: &ValidatedPackage,
    source_ref: Option<String>,
) -> Result<Installed, PluginError> {
    let user_id = principal.user_id.clone();
    let existing = state
        .stores
        .plugins
        .get_plugin(&user_id, name)
        .await?
        .ok_or_else(|| PluginError::NotFound(name.to_owned()))?;
    if package.name() != name {
        return Err(PluginError::NameMismatch {
            name: package.name().to_owned(),
            path_name: name.to_owned(),
        });
    }
    let home = ensure_home_workspace(state, principal).await?;

    // 旧组件先清掉：不删的话 mcp 同名会报 exists、改名会留孤儿行。
    delete_fan_out(state, &user_id, home.id, name).await?;

    match fan_out(state, &user_id, home.id, package).await {
        Ok((components, diagnostics)) => {
            let plugin = state
                .stores
                .plugins
                .update_plugin(
                    &user_id,
                    &existing.name,
                    NewPlugin {
                        user_id: user_id.clone(),
                        workspace_id: None,
                        manifest: package.manifest.clone(),
                        mcp_document: package.mcp_document.clone(),
                        readme: package.readme.clone(),
                        components: Vec::new(),
                        source_ref,
                        enabled: existing.enabled,
                    },
                )
                .await?;
            let plugin = state
                .stores
                .plugins
                .set_components(&user_id, &plugin.name, components.clone())
                .await?;
            Ok(Installed {
                plugin,
                report: InstallReport::new(components, diagnostics),
            })
        }
        Err(err) => {
            rollback(state, &user_id, home.id, name).await;
            Err(err)
        }
    }
}

/// 卸载：按 provenance 删技能行 / MCP server 行，再删插件行。
pub async fn uninstall(
    state: &AppState,
    principal: &Principal,
    name: &str,
) -> Result<(), PluginError> {
    let user_id = principal.user_id.clone();
    if state
        .stores
        .plugins
        .get_plugin(&user_id, name)
        .await?
        .is_none()
    {
        return Err(PluginError::NotFound(name.to_owned()));
    }
    let home = ensure_home_workspace(state, principal).await?;
    delete_fan_out(state, &user_id, home.id, name).await?;
    let removed = state.stores.plugins.delete_plugin(&user_id, name).await?;
    if removed {
        Ok(())
    } else {
        // 先查后删之间被并发卸载：按 404 处理（幂等语义）。
        Err(PluginError::NotFound(name.to_owned()))
    }
}

/// 插件级启停：不删行，只翻两处 `enabled`。
pub async fn set_enabled(
    state: &AppState,
    principal: &Principal,
    name: &str,
    enabled: bool,
) -> Result<Plugin, PluginError> {
    let user_id = principal.user_id.clone();
    let plugin = state
        .stores
        .plugins
        .set_plugin_enabled(&user_id, name, enabled)
        .await?;
    state
        .stores
        .skills
        .set_enabled_by_source_plugin(&user_id, name, enabled)
        .await
        .map_err(skill_error)?;
    let home = ensure_home_workspace(state, principal).await?;
    state
        .stores
        .mcp
        .set_enabled_by_source_plugin(home.id, name, enabled)
        .await
        .map_err(mcp_error)?;
    Ok(plugin)
}

/// 插件 fen-out 出来的技能行（含停用的）。
pub async fn plugin_skills(
    state: &AppState,
    user_id: &str,
    name: &str,
) -> Result<Vec<SkillRecord>, PluginError> {
    state
        .stores
        .skills
        .list_by_source_plugin(user_id, name)
        .await
        .map_err(skill_error)
}

/// 插件 fan-out 出来的 MCP server 行（含停用的）。
///
/// 读路径**不建** home 工作区：没有 home 就说明这个用户从没装过带 MCP 的
/// 插件（fan-out 写在 home 里），直接返回空列表比"读一次顺带造一个工作区"干净。
pub async fn plugin_servers(
    state: &AppState,
    principal: &Principal,
    name: &str,
) -> Result<Vec<McpServer>, PluginError> {
    let Some(workspace_id) = existing_home_workspace(state, &principal.user_id).await? else {
        return Ok(Vec::new());
    };
    state
        .stores
        .mcp
        .list_servers_by_source_plugin(workspace_id, name)
        .await
        .map_err(mcp_error)
}

async fn existing_home_workspace(
    state: &AppState,
    user_id: &str,
) -> Result<Option<WorkspaceId>, PluginError> {
    let workspaces = state
        .stores
        .workspace
        .list(user_id, 100)
        .await
        .map_err(crate::error::ApiError::from)?;
    Ok(workspaces
        .into_iter()
        .find(|workspace| workspace.name == "home")
        .map(|workspace| workspace.id))
}

// ---------------------------------------------------------------- 组件 fan-out

async fn fan_out(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
    package: &ValidatedPackage,
) -> Result<(Vec<PluginComponent>, Vec<Diagnostic>), PluginError> {
    let plugin_name = package.name();
    let mut components = Vec::new();
    let mut diagnostics = package.diagnostics.clone();

    for plan in &package.skills {
        let kind = ComponentKind::Skill;
        if let Err(reason) = valid_skill_name(&plan.dir) {
            components.push(
                PluginComponent::new(kind, plan.dir.clone(), "invalid")
                    .with_name("")
                    .with_reason(reason),
            );
            continue;
        }
        if plan.content.len() as u64 > MAX_SKILL_BYTES {
            components.push(
                PluginComponent::new(kind, plan.dir.clone(), "invalid")
                    .with_name(&plan.dir)
                    .with_reason(format!(
                        "技能内容 {} 字节，超过 {MAX_SKILL_BYTES} 字节上限",
                        plan.content.len()
                    )),
            );
            continue;
        }
        let existing = state
            .stores
            .skills
            .get(user_id, None, &plan.dir)
            .await
            .map_err(skill_error)?;
        if let Some(existing) = existing {
            // 同名技能已存在：**不动它**（用户可能已经改过）。
            let mut component = PluginComponent::new(kind, plan.dir.clone(), "exists")
                .with_name(existing.name)
                .with_reason("同名技能已存在，保持原样");
            component.warnings.clone_from(&plan.warnings);
            components.push(component);
            continue;
        }
        match state
            .stores
            .skills
            .create(
                NewSkill::new(user_id, None, plan.dir.clone(), plan.content.clone())
                    .with_description(plan.description.clone())
                    .with_source_plugin(Some(plugin_name.to_owned())),
            )
            .await
        {
            Ok(record) => components.push(
                PluginComponent::new(kind, plan.dir.clone(), "created")
                    .with_name(record.name)
                    .with_warnings(plan.warnings.clone()),
            ),
            // 并发安装同一个包：数据库唯一索引先赢，按 exists 报。
            Err(SkillStoreError::Conflict(_)) => {
                components.push(PluginComponent::new(kind, plan.dir.clone(), "exists"));
            }
            Err(err) => return Err(skill_error(err)),
        }
    }

    for entry in &package.mcp {
        let kind = ComponentKind::Mcp;
        let plan = match parse_mcp_entry(entry) {
            Ok(plan) => plan,
            Err(reason) => {
                components.push(
                    PluginComponent::new(kind, entry.key.clone(), "invalid")
                        .with_name("")
                        .with_reason(reason),
                );
                continue;
            }
        };
        let mut component = PluginComponent::new(kind, entry.key.clone(), "created");
        component.warnings.clone_from(&plan.warnings);
        if let Some(warning) = plan.warnings.first() {
            diagnostics.push(Diagnostic {
                level: "warning",
                scope: "entry",
                target: entry.key.clone(),
                code: "secrets_not_bound".to_owned(),
                message: warning.clone(),
            });
        }

        match state.stores.mcp.get_server(workspace_id, &plan.name).await {
            Ok(existing) => {
                "exists".clone_into(&mut component.status);
                component.name = existing.name;
                "同名 MCP server 已存在，保持原样".clone_into(&mut component.reason);
                components.push(component);
                continue;
            }
            Err(McpStoreError::ServerNotFound(_)) => {}
            Err(err) => return Err(mcp_error(err)),
        }

        let draft = McpServerDraft {
            name: plan.name.clone(),
            transport: plan.transport,
            command: plan.command,
            args: plan.args,
            env_refs: plan.env_refs,
            url: plan.url,
            header_refs: plan.header_refs,
            enabled: true,
            description: String::new(),
            instruction: String::new(),
            tool_exposure_mode: roostbot_store::McpToolExposureMode::Summary,
            // 插件 fan-out 的 server 默认按 transport 放置（stdio 只能沙箱）：
            // app connector 的默认 sandbox 由 #286 显式写 placement。
            placement: if plan.transport == roostbot_store::McpTransport::Stdio {
                roostbot_store::McpPlacement::Sandbox
            } else {
                roostbot_store::McpPlacement::Host
            },
            discovery_uses_secrets: false,
            source_plugin: Some(plugin_name.to_owned()),
        };
        match state.stores.mcp.create_server(workspace_id, draft).await {
            Ok(server) => {
                component.name = server.name;
                components.push(component);
            }
            Err(McpStoreError::ServerExists(_)) => {
                "exists".clone_into(&mut component.status);
                components.push(component);
            }
            Err(McpStoreError::TooManyServers { limit }) => {
                "invalid".clone_into(&mut component.status);
                component.reason = format!("工作区 MCP server 已达上限 {limit}");
                components.push(component);
            }
            Err(err) => return Err(mcp_error(err)),
        }
    }

    components.sort_by(|left, right| {
        left.kind
            .as_str()
            .cmp(right.kind.as_str())
            .then_with(|| left.key.cmp(&right.key))
    });
    Ok((components, diagnostics))
}

async fn delete_fan_out(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
    name: &str,
) -> Result<(), PluginError> {
    state
        .stores
        .skills
        .delete_by_source_plugin(user_id, name)
        .await
        .map_err(skill_error)?;
    state
        .stores
        .mcp
        .delete_servers_by_source_plugin(workspace_id, name)
        .await
        .map_err(mcp_error)?;
    Ok(())
}

/// 安装失败的回滚：删掉本插件名下的全部组件行与插件行。尽力而为（记日志）。
async fn rollback(state: &AppState, user_id: &str, workspace_id: WorkspaceId, name: &str) {
    if let Err(err) = delete_fan_out(state, user_id, workspace_id, name).await {
        tracing::warn!(plugin = %name, error = ?err, "插件安装回滚：删组件失败");
    }
    if let Err(err) = state.stores.plugins.delete_plugin(user_id, name).await {
        tracing::warn!(plugin = %name, error = ?err, "插件安装回滚：删插件行失败");
    }
}

// ---------------------------------------------------------------- 组件校验

const MCP_SERVER_NAME_PATTERN: &str = "^[a-z0-9][a-z0-9_-]{0,63}$";

/// 技能目录名会变成 `.agents/skills/<name>/SKILL.md` 的路径段（与
/// `routes/skills.rs::normalize_name` 同一套字符集）。
fn valid_skill_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("技能目录名为空".to_owned());
    }
    if name.chars().count() > MAX_SKILL_NAME_CHARS {
        return Err(format!("技能名超过 {MAX_SKILL_NAME_CHARS} 个字符"));
    }
    if name == "." || name == ".." {
        return Err("技能名不能是 . 或 ..".to_owned());
    }
    if !name
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
    {
        return Err("技能名只允许字母、数字与 . - _".to_owned());
    }
    Ok(())
}

fn valid_mcp_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first.is_ascii_digit())
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
}

#[derive(Debug, Clone)]
struct McpPlan {
    name: String,
    transport: McpTransport,
    command: Option<String>,
    args: Vec<String>,
    env_refs: Vec<String>,
    url: Option<String>,
    header_refs: Vec<String>,
    warnings: Vec<String>,
}

fn parse_mcp_entry(entry: &McpEntryPlan) -> Result<McpPlan, String> {
    if !valid_mcp_name(&entry.key) {
        return Err(format!(
            "MCP server 名必须匹配 {MCP_SERVER_NAME_PATTERN}，收到 {:?}",
            entry.key
        ));
    }
    let object = entry
        .value
        .as_object()
        .ok_or_else(|| "条目必须是 JSON 对象".to_owned())?;
    let command = string_field(object, "command")?;
    let url = string_field(object, "url")?;
    let declared = object
        .get("type")
        .or_else(|| object.get("transport"))
        .and_then(Value::as_str);
    let transport = match declared {
        Some(raw) => McpTransport::parse(raw)
            .ok_or_else(|| format!("transport 只能是 stdio/sse/http，收到 {raw:?}"))?,
        None if command.is_some() => McpTransport::Stdio,
        None if url.is_some() => McpTransport::Http,
        None => return Err("条目缺少 type（或 command / url）".to_owned()),
    };
    let args = string_list(object, "args")?;
    let env = string_map_keys(object, "env")?;
    let headers = string_map_keys(object, "headers")?;

    let mut warnings = Vec::new();
    match transport {
        McpTransport::Stdio if command.is_none() => {
            return Err("stdio 条目必须有 command".to_owned());
        }
        McpTransport::Sse | McpTransport::Http if url.is_none() => {
            return Err(format!("{transport} 条目必须有 url"));
        }
        _ => {}
    }
    if !env.0.is_empty() || !headers.0.is_empty() {
        warnings.push(
            "包里的 env / headers 只有键名会保存为 secret 引用；值不会落库\
             （v1 没有 secret 绑定），需要用户自己在 vault 里配置"
                .to_owned(),
        );
    }
    if env.1 || headers.1 {
        warnings.push("env / headers 的值不是字符串，已忽略".to_owned());
    }

    Ok(McpPlan {
        name: entry.key.clone(),
        transport,
        command,
        args,
        env_refs: env.0,
        url,
        header_refs: headers.0,
        warnings,
    })
}

fn string_field(object: &Map<String, Value>, field: &str) -> Result<Option<String>, String> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if value.trim().is_empty() => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(format!("{field} 必须是字符串")),
    }
}

fn string_list(object: &Map<String, Value>, field: &str) -> Result<Vec<String>, String> {
    match object.get(field) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => items
            .iter()
            .map(|item| {
                item.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("{field} 必须是字符串数组"))
            })
            .collect(),
        Some(_) => Err(format!("{field} 必须是字符串数组")),
    }
}

/// `env` / `headers` 只取**键名**（secret 引用），返回 (键, 是否有非字符串值)。
fn string_map_keys(
    object: &Map<String, Value>,
    field: &str,
) -> Result<(Vec<String>, bool), String> {
    match object.get(field) {
        None | Some(Value::Null) => Ok((Vec::new(), false)),
        Some(Value::Object(map)) => {
            let mut keys: Vec<String> = map.keys().cloned().collect();
            keys.sort();
            let mut coerced = false;
            for value in map.values() {
                if !value.is_null() && !value.as_str().is_some_and(str::is_empty) {
                    // 非空值（字符串或其它）都不会被保存。
                    coerced |= !value.is_string();
                }
            }
            Ok((keys, coerced))
        }
        Some(_) => Err(format!("{field} 必须是对象（键名 → 值）")),
    }
}

// ---------------------------------------------------------------- export

/// 重新打包成一个 zip：plugin.json / mcp.json / README / skills。
///
/// 组件从**当前行**生成，而不是从安装时的快照：用户删掉的组件不会被导出，
/// 用户改过的技能内容导出的就是改过的那份。密钥值永远不在包里——store 里
/// 只有 `env_refs`（键名），导出时键名留着、值留空（要求重新配置）。
pub async fn export_zip(
    state: &AppState,
    principal: &Principal,
    plugin: &Plugin,
) -> Result<Vec<u8>, PluginError> {
    let skills = plugin_skills(state, &principal.user_id, &plugin.name).await?;
    let servers = plugin_servers(state, principal, &plugin.name).await?;
    build_export_zip(plugin, &skills, &servers).map_err(|err| {
        PluginError::Internal(json!({
            "code": "export_failed",
            "reason": err.to_string(),
        }))
    })
}

fn build_export_zip(
    plugin: &Plugin,
    skills: &[SkillRecord],
    servers: &[McpServer],
) -> std::io::Result<Vec<u8>> {
    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let mut add = |path: &str, bytes: &[u8]| -> std::io::Result<()> {
            zip.start_file(path, options)?;
            zip.write_all(bytes)
        };
        add("plugin.json", &pretty_json(&plugin.manifest.to_value())?)?;
        if !servers.is_empty() {
            add("mcp.json", &pretty_json(&mcp_document(servers))?)?;
        }
        if let Some(readme) = &plugin.readme {
            add("README.md", readme.as_bytes())?;
        }
        for skill in skills {
            add(
                &format!("skills/{}/SKILL.md", skill.name),
                skill.content.as_bytes(),
            )?;
        }
        zip.finish()?;
    }
    Ok(buffer.into_inner())
}

fn pretty_json(value: &Value) -> std::io::Result<Vec<u8>> {
    let mut bytes =
        serde_json::to_vec_pretty(value).map_err(|err| std::io::Error::other(err.to_string()))?;
    bytes.push(b'\n');
    Ok(bytes)
}

/// 从 `mcp_servers` 行重建 `mcp.json`（密钥值留空）。
fn mcp_document(servers: &[McpServer]) -> Value {
    let mut document = Map::new();
    let mut entries = Map::new();
    for server in servers {
        let mut entry = Map::new();
        entry.insert(
            "type".to_owned(),
            Value::String(server.transport.to_string()),
        );
        match server.transport {
            McpTransport::Stdio => {
                if let Some(command) = &server.command {
                    entry.insert("command".to_owned(), Value::String(command.clone()));
                }
                if !server.args.is_empty() {
                    entry.insert(
                        "args".to_owned(),
                        Value::Array(server.args.iter().cloned().map(Value::String).collect()),
                    );
                }
                if !server.env_refs.is_empty() {
                    entry.insert("env".to_owned(), empty_map(&server.env_refs));
                }
            }
            McpTransport::Sse | McpTransport::Http => {
                if let Some(url) = &server.url {
                    entry.insert("url".to_owned(), Value::String(url.clone()));
                }
                if !server.header_refs.is_empty() {
                    entry.insert("headers".to_owned(), empty_map(&server.header_refs));
                }
            }
        }
        entries.insert(server.name.clone(), Value::Object(entry));
    }
    document.insert("mcpServers".to_owned(), Value::Object(entries));
    Value::Object(document)
}

fn empty_map(keys: &[String]) -> Value {
    let mut map = Map::new();
    for key in keys {
        map.insert(key.clone(), Value::String(String::new()));
    }
    Value::Object(map)
}

// ---------------------------------------------------------------- 错误映射

fn skill_error(err: SkillStoreError) -> PluginError {
    match err {
        SkillStoreError::NotFound(name) => PluginError::Internal(json!({
            "code": "skill_not_found",
            "name": name,
        })),
        // 冲突在组件层面被吃掉；走到这里说明是调用方没处理的路径。
        SkillStoreError::Conflict(name) => PluginError::Internal(json!({
            "code": "skill_conflict",
            "name": name,
        })),
        SkillStoreError::Unavailable(message) => PluginError::Unavailable(message),
    }
}

fn mcp_error(err: McpStoreError) -> PluginError {
    match err {
        McpStoreError::Unavailable(message) => PluginError::Unavailable(message),
        other => PluginError::Internal(json!({
            "code": "mcp_component_failed",
            "reason": other.to_string(),
        })),
    }
}

/// 组件的展示顺序：技能在前、MCP 在后，同类按 key。
#[must_use]
pub fn sorted_components(skills: &[SkillRecord], servers: &[McpServer]) -> Vec<ComponentStatus> {
    let mut components: Vec<ComponentStatus> = skills
        .iter()
        .map(|skill| ComponentStatus {
            kind: "skill",
            key: skill.name.clone(),
            name: skill.name.clone(),
            status: if skill.enabled { "enabled" } else { "disabled" },
            enabled: skill.enabled,
            source_plugin: skill.source_plugin.clone(),
        })
        .chain(servers.iter().map(|server| ComponentStatus {
            kind: "mcp",
            key: server.name.clone(),
            name: server.name.clone(),
            status: if server.enabled {
                "enabled"
            } else {
                "disabled"
            },
            enabled: server.enabled,
            source_plugin: server.source_plugin.clone(),
        }))
        .collect();
    components.sort_by(|left, right| {
        left.kind
            .cmp(right.kind)
            .then_with(|| left.key.cmp(&right.key))
    });
    components
}

/// `GET /plugins/{name}` 的组件视图：**当前行**的状态（`enabled` / `disabled`）。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ComponentStatus {
    pub kind: &'static str,
    pub key: String,
    pub name: String,
    /// `enabled` / `disabled`（当前行状态，不是安装时的结果）。
    pub status: &'static str,
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_plugin: Option<String>,
}

/// 给 `PluginView` 用的组件清单（技能 + MCP，按 kind/key 排序）。
pub async fn live_components(
    state: &AppState,
    principal: &Principal,
    name: &str,
) -> Result<Vec<ComponentStatus>, PluginError> {
    let skills = plugin_skills(state, &principal.user_id, name).await?;
    let servers = plugin_servers(state, principal, name).await?;
    Ok(sorted_components(&skills, &servers))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(key: &str, value: Value) -> McpEntryPlan {
        McpEntryPlan {
            key: key.to_owned(),
            value,
        }
    }

    #[test]
    fn skill_names_match_the_projection_rules() {
        assert!(valid_skill_name("review").is_ok());
        assert!(valid_skill_name("review.diff").is_ok());
        assert!(valid_skill_name("..").is_err());
        assert!(valid_skill_name("a/b").is_err());
        assert!(valid_skill_name("").is_err());
        assert!(valid_skill_name(&"a".repeat(MAX_SKILL_NAME_CHARS + 1)).is_err());
    }

    #[test]
    fn mcp_entry_parses_stdio_and_http() {
        let stdio = parse_mcp_entry(&entry(
            "github",
            json!({"type": "stdio", "command": "npx", "args": ["-y", "server"],
                   "env": {"GITHUB_TOKEN": "secret-value"}}),
        ))
        .expect("stdio 合法");
        assert_eq!(stdio.transport, McpTransport::Stdio);
        assert_eq!(stdio.env_refs, vec!["GITHUB_TOKEN"]);
        assert!(!stdio.warnings.is_empty(), "值不落库必须提示");

        let http = parse_mcp_entry(&entry(
            "search",
            json!({"type": "http", "url": "https://example.com/mcp"}),
        ))
        .expect("http 合法");
        assert_eq!(http.transport, McpTransport::Http);
    }

    #[test]
    fn mcp_entry_rejects_bad_shapes() {
        assert!(parse_mcp_entry(&entry("Bad_Name", json!({"command": "x"}))).is_err());
        assert!(parse_mcp_entry(&entry("x", json!({"type": "grpc"}))).is_err());
        assert!(parse_mcp_entry(&entry("x", json!({"type": "stdio"}))).is_err());
        assert!(parse_mcp_entry(&entry("x", json!({"type": "http"}))).is_err());
        assert!(parse_mcp_entry(&entry("x", json!({"args": [1]}))).is_err());
    }

    #[test]
    fn export_document_never_carries_secret_values() {
        let server = McpServer {
            workspace_id: WorkspaceId::now(),
            name: "github".to_owned(),
            transport: McpTransport::Stdio,
            command: Some("npx".to_owned()),
            args: vec!["-y".to_owned()],
            env_refs: vec!["GITHUB_TOKEN".to_owned()],
            url: None,
            header_refs: Vec::new(),
            enabled: true,
            placement: roostbot_store::McpPlacement::Sandbox,
            discovery_uses_secrets: false,
            description: String::new(),
            instruction: String::new(),
            tool_exposure_mode: roostbot_store::McpToolExposureMode::Summary,
            version: 1,
            tools: Vec::new(),
            tools_synced_at: None,
            source_plugin: Some("market-brief".to_owned()),
            created_at: "now".to_owned(),
            updated_at: "now".to_owned(),
        };
        let document = mcp_document(&[server]);
        assert_eq!(
            document["mcpServers"]["github"]["env"]["GITHUB_TOKEN"],
            json!(""),
            "导出只能带键名，不能带值"
        );
    }
}

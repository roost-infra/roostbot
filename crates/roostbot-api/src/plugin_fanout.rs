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

use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::time::Duration;

use std::sync::Arc;

use roostbot_core::WorkspaceId;
use roostbot_ports::{ExecServer, SandboxProviderKind};
use roostbot_store::{
    ComponentKind, DiscoveryErrorKind, DiscoveryRecord, MAX_PLUGINS_PER_USER, MAX_SKILL_BYTES,
    MAX_SKILL_NAME_CHARS, McpServer, McpServerDraft, McpServerKey, McpStoreError, McpTransport,
    NewPlugin, NewPluginSubagent, NewSkill, Plugin, PluginComponent, SkillRecord, SkillStoreError,
    SnapshotToolDraft,
};
use serde_json::{Map, Value, json};

use crate::auth::Principal;
use crate::error::plugin::PluginError;
use crate::plugin_sandbox::{
    ProvisionReport, ProvisionRequest, ProvisionStatus, ProvisionTarget, SandboxPaths,
    ServerSandboxSpec,
};
use crate::plugins_package::{Diagnostic, McpEntryPlan, PackageFiles, ValidatedPackage};
use crate::routes::workspaces::ensure_home_workspace;
use crate::state::AppState;

/// 一条 MCP 条目的**安装期**探测结果。
///
/// 安装期的探测边界是安全边界（CodeRabbit #291）：
/// - stdio 命令**不在安装期执行**——上传包指定的宿主程序不能借安装请求启动；
/// - HTTP 只对回环地址探活，且不跟随重定向；公网 URL 不做安装期探活，
///   避免把安装请求变成 SSRF 跳板。
///
/// 因此 `skipped` 是正常状态（不是"握手通过"），真正的握手推迟到首次运行。
#[derive(Debug, Clone, serde::Serialize)]
pub struct ProbeReport {
    /// MCP 条目的 key。
    pub component: String,
    /// `stdio` / `http` / `sse`。
    pub transport: String,
    /// `passed` / `skipped`。
    pub status: &'static str,
    pub reason: String,
}

/// 一次安装 / 更新做过的事。形状照 dsalpha 的 `InstallReport`。
#[derive(Debug, Clone, serde::Serialize)]
pub struct InstallReport {
    /// 每条声明的组件结果（`created|exists|updated|invalid|skipped`）。
    pub components: Vec<PluginComponent>,
    pub diagnostics: Vec<Diagnostic>,
    pub servers_created: usize,
    pub skills_created: usize,
    pub subagents_created: usize,
    /// 本次安装写进 vault 的凭据名（用户 multipart 里提供的值）。
    pub secrets_created: Vec<String>,
    /// 包里声明、但 vault 里仍缺的凭据（安装前已由 422 拒绝；成功时为空的防御字段）。
    pub secrets_required: Vec<crate::plugins_package::SecretPlan>,
    /// 没有被建模的包内顶层条目（README 之外的 LICENSE / 扩展目录）。
    pub dropped_files: Vec<String>,
    /// 每个 MCP 条目的安装期探测状态（`passed` / `skipped` 及原因）。
    pub probes: Vec<ProbeReport>,
    /// 沙箱内落地结果（ADR 0054）；`None` = 这次没有任何条目需要在沙箱里装东西。
    pub provisioning: Option<ProvisionReport>,
}

impl InstallReport {
    fn new(
        components: Vec<PluginComponent>,
        diagnostics: Vec<Diagnostic>,
        probes: Vec<ProbeReport>,
        secrets_created: Vec<String>,
        package: &ValidatedPackage,
        provisioning: Option<ProvisionReport>,
    ) -> Self {
        // `needs_secrets` 的组件行也是这次安装创建的（只是凭据待补），
        // 计入 created 才不会让内置包报告"一个 server 都没装"。
        let count = |kind: ComponentKind| {
            components
                .iter()
                .filter(|component| {
                    component.kind == kind
                        && matches!(component.status.as_str(), "created" | "needs_secrets")
                })
                .count()
        };
        Self {
            servers_created: count(ComponentKind::Mcp),
            skills_created: count(ComponentKind::Skill),
            subagents_created: count(ComponentKind::Subagent),
            components,
            diagnostics,
            secrets_created,
            secrets_required: Vec::new(),
            dropped_files: package.dropped_files.clone(),
            probes,
            provisioning,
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
    provided_secrets: &BTreeMap<String, String>,
) -> Result<Installed, PluginError> {
    install_with(
        state,
        principal,
        package,
        source_ref,
        provided_secrets,
        false,
    )
    .await
}

/// 内置包的新装：与 [`install`] 同一条管线，但缺凭据的条目报
/// `needs_secrets`（行照常落库，用户之后在 vault 补齐），不把整包拒绝。
pub async fn install_bundled(
    state: &AppState,
    principal: &Principal,
    package: &ValidatedPackage,
    source_ref: Option<String>,
    provided_secrets: &BTreeMap<String, String>,
) -> Result<Installed, PluginError> {
    install_with(
        state,
        principal,
        package,
        source_ref,
        provided_secrets,
        true,
    )
    .await
}

async fn install_with(
    state: &AppState,
    principal: &Principal,
    package: &ValidatedPackage,
    source_ref: Option<String>,
    provided_secrets: &BTreeMap<String, String>,
    report_needs_secrets: bool,
) -> Result<Installed, PluginError> {
    let user_id = principal.user_id.clone();

    // 先校验后写库：数量上限、凭据可解析、server 握手都在任何行落库之前。
    let (mut preflight_diagnostics, probes, needs_secrets) =
        preflight(state, principal, package, provided_secrets, false).await?;
    // vault 是另一处持久层：安装失败要把本次写进去的凭据恢复原值（新增的删掉、
    // 覆盖的写回旧密文），否则"同名插件冲突"之类的失败会留下副作用。
    let vault_backup = backup_provided_secrets(state, principal, provided_secrets).await?;
    let secrets_created = match write_provided_secrets(state, principal, provided_secrets).await {
        Ok(created) => created,
        Err(err) => {
            restore_provided_secrets(state, principal, &vault_backup).await;
            return Err(err);
        }
    };
    let home = match ensure_home_workspace(state, principal).await {
        Ok(home) => home,
        Err(err) => {
            restore_provided_secrets(state, principal, &vault_backup).await;
            return Err(err.into());
        }
    };

    // 先占插件名：同名 → 409，且一个组件都还没写。
    let plugin = match state
        .stores
        .plugins
        .create_plugin(NewPlugin {
            user_id: user_id.clone(),
            workspace_id: None,
            manifest: package.manifest.clone(),
            mcp_document: sanitize_mcp_document(package.mcp_document.as_ref()),
            readme: package.readme.clone(),
            components: Vec::new(),
            source_ref,
            content_hash: package.content_hash.clone(),
            enabled: true,
            package_manifest: package.package_manifest(),
            ..Default::default()
        })
        .await
    {
        Ok(plugin) => plugin,
        Err(err) => {
            restore_provided_secrets(state, principal, &vault_backup).await;
            return Err(err.into());
        }
    };

    let paths = plugin_paths(state, home.id, package.name()).await;
    match fan_out(
        state,
        &user_id,
        home.id,
        package,
        &needs_secrets,
        report_needs_secrets,
        Some(&paths),
    )
    .await
    {
        Ok(FanOut {
            components,
            mut diagnostics,
            sandbox_servers,
        }) => {
            diagnostics.append(&mut preflight_diagnostics);
            match state
                .stores
                .plugins
                .set_components(&user_id, &plugin.name, components.clone())
                .await
            {
                Ok(plugin) => {
                    // 组件行已经落库，现在才装进沙箱：安装器要靠从这些行生成的
                    // `mcp_client_config.json` 认出 server，先装后写行会做一次空发现。
                    let provisioning = provision_mcp(
                        state,
                        &user_id,
                        home.id,
                        &plugin.name,
                        &package.content_hash,
                        &package.files,
                        &sandbox_servers,
                        false,
                    )
                    .await;
                    push_provision_diagnostics(provisioning.as_ref(), &mut diagnostics);
                    let plugin = persist_provisioning(state, &user_id, plugin, &provisioning).await;
                    Ok(Installed {
                        plugin,
                        report: InstallReport::new(
                            components,
                            diagnostics,
                            probes,
                            secrets_created,
                            package,
                            provisioning,
                        ),
                    })
                }
                Err(err) => {
                    rollback(state, &user_id, home.id, &plugin.name).await;
                    restore_provided_secrets(state, principal, &vault_backup).await;
                    Err(err.into())
                }
            }
        }
        Err(err) => {
            rollback(state, &user_id, home.id, &plugin.name).await;
            restore_provided_secrets(state, principal, &vault_backup).await;
            Err(err)
        }
    }
}

/// 用新包替换已安装插件：先删旧 fan-out，再装新的；任一步失败都把旧安装放回去。
pub async fn replace(
    state: &AppState,
    principal: &Principal,
    name: &str,
    package: &ValidatedPackage,
    source_ref: Option<String>,
    provided_secrets: &BTreeMap<String, String>,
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

    // 更新也必须先校验：失败时旧安装原样保留（不先删旧 fan-out）。
    let (mut preflight_diagnostics, probes, needs_secrets) =
        preflight(state, principal, package, provided_secrets, true).await?;
    let vault_backup = backup_provided_secrets(state, principal, provided_secrets).await?;
    let secrets_created = match write_provided_secrets(state, principal, provided_secrets).await {
        Ok(created) => created,
        Err(err) => {
            restore_provided_secrets(state, principal, &vault_backup).await;
            return Err(err);
        }
    };
    let home = match ensure_home_workspace(state, principal).await {
        Ok(home) => home,
        Err(err) => {
            restore_provided_secrets(state, principal, &vault_backup).await;
            return Err(err.into());
        }
    };

    // 更新会先删旧 fan-out；失败时必须能把这些行原样放回去（组件跟着旧安装恢复，
    // 而不是把插件行一起删掉——那是新装失败的回滚语义）。
    let old_fan_out = match snapshot_fan_out(state, &user_id, home.id, name).await {
        Ok(snapshot) => snapshot,
        Err(err) => {
            restore_provided_secrets(state, principal, &vault_backup).await;
            return Err(err);
        }
    };
    // 旧组件先清掉：不删的话 mcp 同名会报 exists、改名会留孤儿行。
    if let Err(err) = delete_fan_out(state, &user_id, home.id, name).await {
        restore_fan_out(state, &user_id, home.id, name, &old_fan_out).await;
        restore_plugin_facts(state, &user_id, &existing).await;
        restore_components_enabled(state, principal, name, existing.enabled).await;
        restore_provided_secrets(state, principal, &vault_backup).await;
        return Err(err);
    }

    let paths = plugin_paths(state, home.id, package.name()).await;
    match fan_out(
        state,
        &user_id,
        home.id,
        package,
        &needs_secrets,
        false,
        Some(&paths),
    )
    .await
    {
        Ok(FanOut {
            components,
            mut diagnostics,
            sandbox_servers,
        }) => {
            diagnostics.append(&mut preflight_diagnostics);
            match apply_update(
                state,
                principal,
                &existing,
                package,
                source_ref,
                components.clone(),
            )
            .await
            {
                Ok(plugin) => {
                    // 新版本可能把沙箱服务**全删了**：`provision_mcp` 在清单为空时
                    // 直接返回 `None`，旧进程就会一直留着占端口，而库里的行已经
                    // 不指向它。这时整目录拆掉（含 `data/`）——新版已经不认它了。
                    if sandbox_servers.is_empty() && !sandbox_specs_of(&existing).is_empty() {
                        teardown_sandbox(state, home.id, &plugin.name).await;
                    }
                    let provisioning = provision_mcp(
                        state,
                        &user_id,
                        home.id,
                        &plugin.name,
                        &package.content_hash,
                        &package.files,
                        &sandbox_servers,
                        // 更新一律重跑：`content_hash` 现在覆盖整棵树（清单、脚本都
                        // 算进去），但用户的"更新"动作本身就要求重新落地一次。
                        true,
                    )
                    .await;
                    push_provision_diagnostics(provisioning.as_ref(), &mut diagnostics);
                    let plugin = persist_provisioning(state, &user_id, plugin, &provisioning).await;
                    Ok(Installed {
                        plugin,
                        report: InstallReport::new(
                            components,
                            diagnostics,
                            probes,
                            secrets_created,
                            package,
                            provisioning,
                        ),
                    })
                }
                Err(err) => {
                    restore_fan_out(state, &user_id, home.id, name, &old_fan_out).await;
                    restore_plugin_facts(state, &user_id, &existing).await;
                    restore_components_enabled(state, principal, name, existing.enabled).await;
                    restore_provided_secrets(state, principal, &vault_backup).await;
                    Err(err)
                }
            }
        }
        Err(err) => {
            restore_fan_out(state, &user_id, home.id, name, &old_fan_out).await;
            restore_plugin_facts(state, &user_id, &existing).await;
            restore_components_enabled(state, principal, name, existing.enabled).await;
            restore_provided_secrets(state, principal, &vault_backup).await;
            Err(err)
        }
    }
}

/// 更新安装事实 + 组件报告；插件停用时让新组件跟随父插件状态。
async fn apply_update(
    state: &AppState,
    principal: &Principal,
    existing: &Plugin,
    package: &ValidatedPackage,
    source_ref: Option<String>,
    components: Vec<PluginComponent>,
) -> Result<Plugin, PluginError> {
    let user_id = &principal.user_id;
    let plugin = state
        .stores
        .plugins
        .update_plugin(
            user_id,
            &existing.name,
            NewPlugin {
                user_id: user_id.clone(),
                workspace_id: None,
                manifest: package.manifest.clone(),
                mcp_document: sanitize_mcp_document(package.mcp_document.as_ref()),
                readme: package.readme.clone(),
                components: Vec::new(),
                source_ref,
                content_hash: package.content_hash.clone(),
                enabled: existing.enabled,
                package_manifest: package.package_manifest(),
                ..Default::default()
            },
        )
        .await?;
    let plugin = state
        .stores
        .plugins
        .set_components(user_id, &plugin.name, components)
        .await?;
    // 更新已停用的插件时，新建的 subagent 默认是启用的；fan-out 完成后按父插件
    // 状态同步一次，避免"父插件停用、组件却在跑"的分裂状态。
    if !existing.enabled {
        sync_components_enabled(state, principal, &existing.name, false).await?;
    }
    Ok(plugin)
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
    // **先提交状态，再动不可逆的东西。** 沙箱目录拆了就装不回来（`stage` 会重建
    // 包树，但用户装在 `data/` 里的 venv 与模型缓存在里面）。如果先拆、`delete_fan_out`
    // 又因为存储抖动失败，接口返回错误、插件仍在列表里，而它的数据已经没了——
    // 用户看到的是"还在装着的插件，点重跑要重装"。
    //
    // 拆目录不依赖这些行：pidfile 在 `${PLUGIN_DATA}/run` 下，按插件名整个删，
    // 不逐台猜。所以顺序换过来是安全的。
    delete_fan_out(state, &user_id, home.id, name).await?;
    let removed = state.stores.plugins.delete_plugin(&user_id, name).await?;
    if !removed {
        // 先查后删之间被并发卸载：按 404 处理（幂等语义）。此时目录还没动。
        return Err(PluginError::NotFound(name.to_owned()));
    }
    // 走到这里插件行已经没了，清理失败只能记日志（再报错会让人以为卸载没成功）。
    teardown_sandbox(state, home.id, name).await;
    Ok(())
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
    sync_components_enabled(state, principal, name, enabled).await?;
    Ok(plugin)
}

/// 把插件名下的三种组件行同步到同一个启用状态（不删行）。
///
/// 启停接口与"更新已停用插件"共用：更新会重建组件行，重建后必须再同步一次。
async fn sync_components_enabled(
    state: &AppState,
    principal: &Principal,
    name: &str,
    enabled: bool,
) -> Result<(), PluginError> {
    let user_id = &principal.user_id;
    state
        .stores
        .skills
        .set_enabled_by_source_plugin(user_id, name, enabled)
        .await
        .map_err(skill_error)?;
    let home = ensure_home_workspace(state, principal).await?;
    state
        .stores
        .mcp
        .set_enabled_by_source_plugin(home.id, name, enabled)
        .await
        .map_err(mcp_error)?;
    state
        .stores
        .plugins
        .set_plugin_subagents_enabled(user_id, name, enabled)
        .await?;
    Ok(())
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

// ---------------------------------------------------------------- 安装前检查

/// 安装 / 更新前的**纯检查**：数量上限、凭据可解析、MCP server 探测。
///
/// 这里在任何写库动作之前返回；失败时调用方一个组件都没写。返回
/// `(diagnostics, probes)`：`probes` 里 `skipped` 的条目表示安装期**没有**做
/// 握手（stdio 一律不执行；非回环 HTTP 不探活）——这不是"通过"，调用方要能看到。
///
/// 除了 `SecretsRequired` 与 `ProbeFailed`，其余发现（缺少未声明的 secret、
/// 远端 server 跳过探活）走 diagnostics，不阻断安装。
async fn preflight(
    state: &AppState,
    principal: &Principal,
    package: &ValidatedPackage,
    provided: &BTreeMap<String, String>,
    updating: bool,
) -> Result<
    (
        Vec<Diagnostic>,
        Vec<ProbeReport>,
        BTreeMap<String, Vec<String>>,
    ),
    PluginError,
> {
    let user_id = &principal.user_id;
    if !updating {
        let installed = state
            .stores
            .plugins
            .list_plugins(user_id, MAX_PLUGINS_PER_USER)
            .await?;
        if installed.len() >= MAX_PLUGINS_PER_USER {
            return Err(PluginError::TooManyPlugins {
                limit: MAX_PLUGINS_PER_USER,
            });
        }
    }

    let vault = state
        .stores
        .mcp
        .user_vault_snapshot(user_id)
        .await
        .map_err(mcp_error)?;
    let resolvable =
        |name: &str| vault.ciphertexts.contains_key(name) || provided.contains_key(name);

    let missing: Vec<Value> = package
        .secrets
        .iter()
        .filter(|secret| !resolvable(&secret.name))
        .map(|secret| serde_json::to_value(secret).unwrap_or(Value::Null))
        .collect();
    if !missing.is_empty() {
        return Err(PluginError::SecretsRequired { secrets: missing });
    }

    let declared: std::collections::BTreeSet<&str> = package
        .secrets
        .iter()
        .map(|secret| secret.name.as_str())
        .collect();
    let mut diagnostics = Vec::new();
    let mut probes = Vec::new();
    let mut needs_secrets = BTreeMap::new();
    for entry in &package.mcp {
        // 坏条目只影响自己：fan-out 会报 invalid，这里不探活。
        let Ok(plan) = parse_mcp_entry(entry) else {
            continue;
        };
        let mut unreachable = Vec::new();
        for reference in plan.env_refs.iter().chain(plan.header_refs.iter()) {
            if !resolvable(reference) && !declared.contains(reference.as_str()) {
                unreachable.push(reference.clone());
            }
        }
        if !unreachable.is_empty() {
            needs_secrets.insert(entry.key.clone(), unreachable.clone());
            diagnostics.push(Diagnostic {
                level: "warning",
                scope: "entry",
                target: entry.key.clone(),
                code: "secrets_not_bound".to_owned(),
                message: format!(
                    "{} 引用的凭据不在 vault 里（{}）；已跳过握手，安装后需在 vault 配置",
                    entry.key,
                    unreachable.join(", ")
                ),
            });
            probes.push(ProbeReport {
                component: entry.key.clone(),
                transport: plan.transport.to_string(),
                status: "skipped",
                reason: format!("引用的凭据不在 vault 里（{}）", unreachable.join(", ")),
            });
            continue;
        }
        probes.push(probe_entry(state, &vault.ciphertexts, provided, &entry.key, &plan).await?);
    }
    Ok((diagnostics, probes, needs_secrets))
}

/// 把用户本次上传提供的凭据写进用户级 vault（明文只在请求里存在）。
///
/// **先把所有名字校验完再写**：否则排在前面的合法名会留下半套凭据；调用方的
/// vault 回滚只是兜底，正常路径不该产生副作用。
async fn write_provided_secrets(
    state: &AppState,
    principal: &Principal,
    provided: &BTreeMap<String, String>,
) -> Result<Vec<String>, PluginError> {
    for name in provided.keys() {
        if !valid_secret_name(name) {
            return Err(PluginError::BadRequest(json!({
                "code": "invalid_secret_name",
                "name": name,
            })));
        }
    }
    let mut created = Vec::with_capacity(provided.len());
    for (name, value) in provided {
        let ciphertext = state.secrets.seal(value).map_err(|err| {
            PluginError::Internal(json!({
                "code": "secret_seal_failed",
                "reason": err.to_string(),
            }))
        })?;
        let fingerprint = state.secrets.fingerprint(value);
        if state
            .stores
            .mcp
            .user_secret_exists(&principal.user_id, name)
            .await
            .map_err(mcp_error)?
        {
            state
                .stores
                .mcp
                .update_user_secret(&principal.user_id, name, ciphertext, fingerprint)
                .await
                .map_err(mcp_error)?;
        } else {
            state
                .stores
                .mcp
                .create_user_secret(
                    &principal.user_id,
                    name,
                    ciphertext,
                    fingerprint,
                    "插件安装",
                )
                .await
                .map_err(mcp_error)?;
        }
        created.push(name.clone());
    }
    Ok(created)
}

fn valid_secret_name(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    name.len() <= 64
        && (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '.' | '-'))
}

const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// 一次安装期探测。探测失败 = 整包拒绝（422 `mcp_handshake_failed`）。
///
/// 安全边界（CodeRabbit #291）：
/// - **stdio 不执行**：`is_file()` 只证明文件存在，不能证明调用方有权以服务身份
///   启动它；安装期执行上传包指定的宿主程序 = 上传即可 RCE。
/// - **HTTP 只探回环地址，且探测客户端禁止重定向**：否则回环上的服务可以把探测
///   请求跳到任意目标（SSRF 跳板）。非回环地址不做安装期探活。
///
/// 未执行的条目返回 `skipped`（不是"通过"），在安装报告的 `probes` 里如实标明。
async fn probe_entry(
    state: &AppState,
    vault: &BTreeMap<String, Vec<u8>>,
    provided: &BTreeMap<String, String>,
    component: &str,
    plan: &McpPlan,
) -> Result<ProbeReport, PluginError> {
    let transport = plan.transport.to_string();
    // 装进用户沙箱的条目：它说的"回环"是**沙箱里的**回环，不是控制面的。安装期
    // 在控制面探 `127.0.0.1:<port>` 等于去问宿主上同端口的某个陌生服务——既探不出
    // 真假，还可能把用户的凭据发给别人（ADR 0054 §5）。真正的握手在沙箱里、
    // `install` / `start` 之后由安装器做（`health` + 发现）。
    if plan.sandbox.is_some() || plan.placement == Some(roostbot_store::McpPlacement::Sandbox) {
        return Ok(ProbeReport {
            component: component.to_owned(),
            transport,
            status: "skipped",
            reason: "条目装进用户沙箱：控制面不探沙箱内的回环地址，握手在沙箱里做".to_owned(),
        });
    }
    match plan.transport {
        McpTransport::Stdio => Ok(ProbeReport {
            component: component.to_owned(),
            transport,
            status: "skipped",
            reason: "安装期不执行上传包指定的宿主程序（安全）；stdio 握手推迟到首次运行".to_owned(),
        }),
        McpTransport::Sse | McpTransport::Http => {
            probe_http(state, vault, provided, component, plan).await
        }
    }
}

async fn probe_http(
    state: &AppState,
    vault: &BTreeMap<String, Vec<u8>>,
    provided: &BTreeMap<String, String>,
    component: &str,
    plan: &McpPlan,
) -> Result<ProbeReport, PluginError> {
    let transport = plan.transport.to_string();
    let Some(raw) = plan.url.as_deref() else {
        return Ok(ProbeReport {
            component: component.to_owned(),
            transport,
            status: "skipped",
            reason: "条目没有 url".to_owned(),
        });
    };
    let url = url::Url::parse(raw).map_err(|err| PluginError::ProbeFailed {
        component: component.to_owned(),
        reason: format!("url 非法: {err}"),
    })?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(PluginError::ProbeFailed {
            component: component.to_owned(),
            reason: "url 必须是 http / https".to_owned(),
        });
    }
    // 公网 URL 的可用性不该由安装请求来决定（也会变成 SSRF 跳板）：只探回环。
    if !url.host_str().is_some_and(is_loopback_host) {
        return Ok(ProbeReport {
            component: component.to_owned(),
            transport,
            status: "skipped",
            reason: "非回环地址不在安装期探活（避免 SSRF）；首次运行时握手".to_owned(),
        });
    }
    // 用**用户自己的**已解析凭据去探回环端点：只发给回环目标，且探测客户端不跟随
    // 重定向（见 `probe_http_endpoint`）。其他地址一概不发送凭据。
    let headers = resolved_header_values(state, vault, provided, &plan.header_refs);
    crate::mcp_direct::probe_http_endpoint(raw, headers, PROBE_TIMEOUT)
        .await
        .map_err(|err| {
            // 上游回复可能是内部服务信息：只进服务端日志，对用户给稳定短语。
            tracing::warn!(component = %component, error = ?err, "插件 MCP HTTP 探活失败");
            PluginError::ProbeFailed {
                component: component.to_owned(),
                reason: "HTTP 探活失败（initialize 未成功）".to_owned(),
            }
        })?;
    Ok(ProbeReport {
        component: component.to_owned(),
        transport,
        status: "passed",
        reason: String::new(),
    })
}

/// 把 header refs 解析成实际发送的 header 值（vault 里是密文，按需解封）。
fn resolved_header_values(
    state: &AppState,
    vault: &BTreeMap<String, Vec<u8>>,
    provided: &BTreeMap<String, String>,
    names: &[String],
) -> Vec<(String, String)> {
    let mut values = Vec::new();
    for name in names {
        let value = if let Some(value) = provided.get(name) {
            Some(value.clone())
        } else {
            vault
                .get(name)
                .and_then(|ciphertext| state.secrets.open(ciphertext).ok())
        };
        if let Some(value) = value {
            values.push((name.clone(), value));
        }
    }
    values
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

// ---------------------------------------------------------------- 组件 fan-out

async fn fan_out(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
    package: &ValidatedPackage,
    needs_secrets: &BTreeMap<String, Vec<String>>,
    report_needs_secrets: bool,
    paths: Option<&crate::plugin_sandbox::SandboxPaths>,
) -> Result<FanOut, PluginError> {
    let plugin_name = package.name();
    let mut components = Vec::new();
    let mut diagnostics = package.diagnostics.clone();
    // 需要在沙箱里落地的 server（只有真创建出来的行才收：`exists` 的归别的安装管）。
    let mut sandbox_servers: Vec<(String, crate::plugin_sandbox::ServerSandboxSpec)> = Vec::new();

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

    for plan in &package.subagents {
        let kind = ComponentKind::Subagent;
        if !valid_subagent_name(&plan.name) {
            components.push(
                PluginComponent::new(kind, plan.key.clone(), "invalid")
                    .with_name("")
                    .with_reason(format!(
                        "subagent 名必须匹配 {MCP_SERVER_NAME_PATTERN}，收到 {:?}",
                        plan.name
                    )),
            );
            continue;
        }
        if plan.instructions.trim().is_empty() {
            components.push(
                PluginComponent::new(kind, plan.key.clone(), "invalid")
                    .with_name(&plan.name)
                    .with_reason("subagent 没有正文（instructions 为空或只有空白）"),
            );
            continue;
        }
        let mut component = PluginComponent::new(kind, plan.key.clone(), "created")
            .with_name(&plan.name)
            .with_renamed(plan.renamed)
            .with_warnings(plan.warnings.clone());
        match state
            .stores
            .plugins
            .create_plugin_subagent(NewPluginSubagent {
                user_id: user_id.to_owned(),
                name: plan.name.clone(),
                display_name: plan.display_name.clone(),
                description: plan.description.clone(),
                instructions: plan.instructions.clone(),
                source_plugin: plugin_name.to_owned(),
            })
            .await
        {
            Ok(_) => components.push(component),
            Err(roostbot_store::PluginStoreError::Exists(_)) => {
                "exists".clone_into(&mut component.status);
                "同名 subagent 已存在，保持原样".clone_into(&mut component.reason);
                components.push(component);
            }
            Err(err) => return Err(err.into()),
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

        // 放置：清单显式声明优先，其次「有 sandbox 块 = 沙箱」，最后按 transport
        // 的契约默认（stdio 只能沙箱，http/sse 默认控制面）。
        let placement = match plan.placement {
            Some(placement) => placement,
            None if plan.sandbox.is_some() => roostbot_store::McpPlacement::Sandbox,
            None => crate::mcp_surface::default_placement(plan.transport, false),
        };
        // 沙箱侧的绝对路径：`${PLUGIN_ROOT}` / `${PLUGIN_DATA}` / `${SERVER_ROOT}`
        // 必须在这里展开成人能看懂的真路径，因为 mcp_client.py 拿到的配置就是
        // 这份 command / args / url——它不认识这些变量。
        //
        // 取不到执行面时保留字面量：那些行本来也起不来，报错里带 `${SERVER_ROOT}`
        // 反而更容易看出是哪一步没做（诚实降级，不编一个大概对的路径）。
        let server_root = plan
            .sandbox
            .as_ref()
            .and_then(|spec| paths.map(|paths| paths.server_root(&plan.name, spec)));
        let expand = |value: &str| -> String {
            match (paths, server_root.as_deref()) {
                (Some(paths), Some(root)) => {
                    let single = [value.to_owned()];
                    paths.expand(&single, root).remove(0)
                }
                (Some(paths), None) => {
                    let single = [value.to_owned()];
                    paths.expand(&single, &paths.root).remove(0)
                }
                (None, _) => value.to_owned(),
            }
        };
        let command = plan.command.as_deref().map(&expand);
        let args: Vec<String> = plan.args.iter().map(|arg| expand(arg)).collect();
        let url = plan.url.as_deref().map(&expand);

        let draft = McpServerDraft {
            name: plan.name.clone(),
            transport: plan.transport,
            command,
            args,
            env_refs: plan.env_refs,
            url,
            header_refs: plan.header_refs,
            enabled: true,
            // 从清单搬过来（见 `McpPlan::description` 的注释）。
            description: plan.description.clone(),
            instruction: plan.instruction.clone(),
            tool_exposure_mode: plan
                .exposure
                .unwrap_or(roostbot_store::McpToolExposureMode::Summary),
            placement,
            discovery_uses_secrets: false,
            source_plugin: Some(plugin_name.to_owned()),
        };
        let sandbox_spec = plan.sandbox.clone();
        match state.stores.mcp.create_server(workspace_id, draft).await {
            Ok(server) => {
                if let Some(spec) = sandbox_spec {
                    sandbox_servers.push((server.name.clone(), spec));
                }
                component.name = server.name;
                // 内置包的凭据是可后补的：行已经落库，但报告要如实说还缺钥匙，
                // 不能把"装上了"误报成"能用了"。
                if report_needs_secrets && let Some(missing) = needs_secrets.get(&entry.key) {
                    "needs_secrets".clone_into(&mut component.status);
                    component.reason = format!(
                        "已安装；缺少凭据 {}，请在 vault 补齐后使用",
                        missing.join(", ")
                    );
                }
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
    Ok(FanOut {
        components,
        diagnostics,
        sandbox_servers,
    })
}

/// 一次 fan-out 的产物。
struct FanOut {
    components: Vec<PluginComponent>,
    diagnostics: Vec<Diagnostic>,
    /// 需要在沙箱里落地的 server（`key` → 规格）。
    sandbox_servers: Vec<(String, crate::plugin_sandbox::ServerSandboxSpec)>,
}

// ------------------------------------------------- 沙箱内落地（ADR 0054）

/// 沙箱内插件安装的总开关。
///
/// 默认**开**：契约（`docs/contracts/mcp.md` §1）本来就要求 server 跑在用户
/// 沙箱里，"装上但没人装"才是缺陷。给一个显式关闸是因为它会在用户机器上执行
/// 插件作者写的命令——运维需要一条不需要改代码就能停下来的路。
fn sandbox_install_enabled() -> bool {
    match std::env::var("ROOSTBOT_PLUGIN_SANDBOX_INSTALL") {
        Ok(raw) => !matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "0" | "off" | "false" | "no" | "disable" | "disabled"
        ),
        Err(_) => true,
    }
}

/// 该工作区在沙箱里的插件路径。
///
/// 纯函数（只看 provider 的 kind）：**不要求机器已经起来**，因为
/// `mcp_servers.command/args/url` 落库时就要写上真路径，那是安装期的事。
async fn plugin_paths(state: &AppState, workspace_id: WorkspaceId, plugin: &str) -> SandboxPaths {
    let host_root = state.workspace_root_for_id(workspace_id).await;
    // `state.exec`（测试注入 / 单机）与 local provider 都是宿主路径，
    // 与 `mcp_overlay::target_for` 的判定同口径。
    let kind = match (&state.exec, &state.sandbox) {
        (Some(_), _) => SandboxProviderKind::Local,
        (None, Some(provider)) => provider.kind(),
        (None, None) => SandboxProviderKind::Local,
    };
    SandboxPaths::new(&crate::sandbox::default_cwd(kind, &host_root), plugin)
}

/// 一次落地用的执行面。
struct Surface {
    exec: Arc<dyn ExecServer>,
    cwd: String,
}

/// 取执行面；`None` = 这个部署/工作区现在没有可执行的地方。
///
/// 与 `routes::mcp::discovery_sandbox` 同口径：只拿执行器、不在这里 `create`
/// 机器（那是工作区 start 的事）。e2b/ssh 未实现，不假装装好了。
async fn provision_surface(state: &AppState, workspace_id: WorkspaceId) -> Option<Surface> {
    let host_root = state.workspace_root_for_id(workspace_id).await;
    if let Some(exec) = state.exec.clone() {
        crate::routes::workspaces::ensure_dir(&host_root).ok()?;
        return Some(Surface {
            exec,
            cwd: host_root.to_string_lossy().into_owned(),
        });
    }
    let provider = state.sandbox.clone()?;
    let kind = provider.kind();
    if matches!(kind, SandboxProviderKind::E2b | SandboxProviderKind::Ssh) {
        return None;
    }
    if kind == SandboxProviderKind::Local {
        crate::routes::workspaces::ensure_dir(&host_root).ok()?;
    }
    let handle = provider.handle_for(&workspace_id.to_string());
    // 供应商 CLI 可能无限阻塞（docker 守护进程卡死），给一个上限。
    let exec = tokio::time::timeout(Duration::from_secs(30), provider.exec_server(&handle))
        .await
        .ok()?
        .ok()?;
    Some(Surface {
        exec,
        cwd: crate::sandbox::default_cwd(kind, &host_root),
    })
}

/// 装完之后把 MCP server 真的落进用户沙箱，并在沙箱里跑一次 `tools/list`。
///
/// **永不失败**：这是"让工具真的能调"的准备动作，不是安装事务的一部分。任何
/// 问题都变成报告里的行 + 诊断，用户能在 UI 上看到"装上了但没跑起来"，并且
/// 能点重跑（`POST /api/v1/plugins/{name}/provision`）。
async fn provision_mcp(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
    plugin: &str,
    content_hash: &str,
    files: &PackageFiles,
    servers: &[(String, ServerSandboxSpec)],
    force: bool,
) -> Option<ProvisionReport> {
    if servers.is_empty() {
        return None;
    }
    let paths = plugin_paths(state, workspace_id, plugin).await;
    // 控制面留一份包树：沙箱被重建（docker recreate / 镜像换代）、或这次压根没有
    // 执行面（工作区还没启动）时，靠它重新 stage，不必让用户重装。所以留档排在
    // **所有闸门之前**——包括 kill switch：开关关掉时"装不上"不能变成"以后也补
    // 不上"，否则运维把 `ROOSTBOT_PLUGIN_SANDBOX_INSTALL` 打开之后，用户点重跑
    // 只会拿到 `plugin_package_unavailable`，只能重装插件。
    // 失败只记日志：落不了盘不该拦住这次安装。
    match crate::plugins_package::stash_package(
        &state.settings.data_dir,
        user_id,
        plugin,
        content_hash,
        files,
    ) {
        Ok(dir) => tracing::debug!(plugin = %plugin, dir = %dir.display(), "插件包树已留档"),
        Err(err) => tracing::warn!(plugin = %plugin, error = %err, "插件包树留档失败"),
    }
    if !sandbox_install_enabled() {
        return Some(ProvisionReport::unavailable(
            content_hash,
            &paths.root,
            "本部署关闭了沙箱内插件安装（ROOSTBOT_PLUGIN_SANDBOX_INSTALL=off）",
        ));
    }
    let Some(surface) = provision_surface(state, workspace_id).await else {
        return Some(ProvisionReport::unavailable(
            content_hash,
            &paths.root,
            "这个部署现在没有可用的沙箱执行面；启动工作区后点重跑",
        ));
    };
    // 缺钥匙不在这里拦：交给 `plugin_sandbox` 逐台报 `blocked_secrets`，
    // 这样有 3 台缺凭据、1 台齐全时，齐全的那台照样装上。
    let secret_names = crate::plugin_sandbox::vault_refs(servers);
    let secrets = match crate::vault::resolve_secret_values(state, user_id, &secret_names).await {
        Ok(secrets) => secrets,
        Err(err) => {
            tracing::warn!(plugin = %plugin, error = %err, "沙箱插件安装：解封凭据失败");
            BTreeMap::new()
        }
    };
    // overlay 先刷一次：`mcp_client_config.json` 里得先有这些行，沙箱里的
    // `mcp_client` 才认得出要发现的 server。
    crate::mcp_overlay::refresh_best_effort(state, workspace_id).await;
    let target = ProvisionTarget {
        exec: surface.exec.as_ref(),
        cwd: surface.cwd.clone(),
    };
    let report = match crate::plugin_sandbox::provision(
        &target,
        ProvisionRequest {
            plugin,
            content_hash,
            files,
            servers: servers.to_vec(),
            force,
            secrets: &secrets,
        },
    )
    .await
    {
        Ok(report) => report,
        Err(err) => {
            tracing::warn!(plugin = %plugin, error = %err, "沙箱插件安装失败");
            ProvisionReport::unavailable(content_hash, &paths.root, &err)
        }
    };
    // 装上的逐个发现。失败也落一条 error 快照（与 `routes/mcp` 同一语义：
    // 宁可不暴露工具，也不暴露上一轮的半套缓存）。
    for (name, entry) in &report.servers {
        if entry.status != crate::plugin_sandbox::ServerStatus::Installed {
            continue;
        }
        discover_into_snapshot(state, workspace_id, name, &target).await;
    }
    // 快照变了 → wrapper 里才会有函数可 import。
    crate::mcp_overlay::refresh_best_effort(state, workspace_id).await;
    Some(report)
}

/// 沙箱内 `tools/list` → 工具快照。
async fn discover_into_snapshot(
    state: &AppState,
    workspace_id: WorkspaceId,
    name: &str,
    target: &ProvisionTarget<'_>,
) {
    let server = match state.stores.mcp.get_server(workspace_id, name).await {
        Ok(server) => server,
        Err(err) => {
            tracing::warn!(server = %name, error = %err, "落地后发现前读 server 行失败");
            return;
        }
    };
    let key = McpServerKey::workspace(workspace_id, name.to_owned());
    let fingerprint = crate::mcp_surface::workspace_fingerprint(&server);
    let record = match crate::plugin_sandbox::discover(target, name).await {
        Ok(discovery) => {
            let drafts: Vec<SnapshotToolDraft> = discovery
                .tools
                .iter()
                .map(|tool| {
                    SnapshotToolDraft::new(
                        tool.name.clone(),
                        tool.description.clone().unwrap_or_default(),
                        tool.input_schema.clone(),
                    )
                })
                .collect();
            let (tools, skipped) = crate::mcp_surface::sanitize_discovered_tools(drafts);
            if !skipped.is_empty() {
                tracing::warn!(
                    server = %name,
                    skipped = skipped.len(),
                    "沙箱内发现结果里有形状不合法的工具；已丢弃"
                );
            }
            DiscoveryRecord::Ok {
                fingerprint,
                server_name: discovery
                    .server
                    .name
                    .clone()
                    .unwrap_or_else(|| name.to_owned()),
                server_version: discovery.server.version.clone().unwrap_or_default(),
                tools,
            }
        }
        Err(failure) => {
            tracing::warn!(
                server = %name,
                kind = %failure.kind,
                error = %failure.message,
                "插件 server 的沙箱内 tools/list 失败"
            );
            DiscoveryRecord::Error {
                fingerprint,
                kind: DiscoveryErrorKind::parse(&failure.kind).unwrap_or(DiscoveryErrorKind::Other),
                message: failure.message,
            }
        }
    };
    if let Err(err) = state
        .stores
        .mcp_snapshots
        .record_discovery(&key, record)
        .await
    {
        tracing::warn!(server = %name, error = %err, "写入 MCP 工具快照失败");
    }
}

/// 落地结果 → 诊断（失败要让用户在安装响应里就看见，不必去翻日志）。
fn push_provision_diagnostics(report: Option<&ProvisionReport>, diagnostics: &mut Vec<Diagnostic>) {
    let Some(report) = report else { return };
    if let Some(reason) = &report.reason {
        diagnostics.push(Diagnostic {
            level: "warning",
            scope: "plugin",
            target: String::new(),
            code: "sandbox_unavailable".to_owned(),
            message: reason.clone(),
        });
        return;
    }
    for (name, entry) in &report.servers {
        if matches!(
            entry.status,
            crate::plugin_sandbox::ServerStatus::Installed
                | crate::plugin_sandbox::ServerStatus::Skipped
        ) {
            continue;
        }
        diagnostics.push(Diagnostic {
            level: "warning",
            scope: "entry",
            target: name.clone(),
            code: format!("sandbox_{}", status_code(entry.status)),
            message: entry.reason.clone().unwrap_or_default(),
        });
    }
    if report.status == ProvisionStatus::Failed {
        diagnostics.push(Diagnostic {
            level: "error",
            scope: "plugin",
            target: String::new(),
            code: "sandbox_provision_failed".to_owned(),
            message: format!(
                "插件已安装，但所有 server 都没能在沙箱里跑起来（见逐条 diagnostics）；\
                 修好后可重跑 POST /api/v1/plugins/{}/provision",
                report.root
            ),
        });
    }
}

fn status_code(status: crate::plugin_sandbox::ServerStatus) -> &'static str {
    match status {
        crate::plugin_sandbox::ServerStatus::Installed => "installed",
        crate::plugin_sandbox::ServerStatus::Skipped => "skipped",
        crate::plugin_sandbox::ServerStatus::Failed => "failed",
        crate::plugin_sandbox::ServerStatus::BlockedSecrets => "blocked_secrets",
        crate::plugin_sandbox::ServerStatus::Timeout => "timeout",
    }
}

/// `POST /api/v1/plugins/{name}/provision`：显式重跑沙箱落地（ADR 0054）。
///
/// 安装时已经自动跑过一次；这条路径存在的理由是**失败可重试**：用户补了 vault
/// 凭据、包作者修了 `install` argv、或沙箱刚被重建起来。
///
/// # Errors
///
/// - `NotFound`：插件不存在（含"不是你的"）。
/// - `SandboxUnavailable`：这个部署现在没有可用的执行面（409）。
/// - `BadRequest`：控制面没有这份包树的留档 → 需要重装（说不出"已装好"就不要说）。
pub async fn reprovision(
    state: &AppState,
    principal: &Principal,
    name: &str,
    force: bool,
) -> Result<ProvisionReport, PluginError> {
    let user_id = principal.user_id.clone();
    let plugin = state
        .stores
        .plugins
        .get_plugin(&user_id, name)
        .await?
        .ok_or_else(|| PluginError::NotFound(name.to_owned()))?;
    let home = ensure_home_workspace(state, principal).await?;

    // 沙箱规格从**已落库的** `mcp_document` 取：那才是"这个插件现在装了什么"的
    // 唯一事实，从包重新解析会给出"包里写了什么"，两者在更新失败时会分叉。
    //
    // 再和**这个工作区里真属于本插件的行**取交集：安装时如果某个同名 server 早就
    // 存在（`exists`），草案不会建行、也不归本插件所有，但 `mcp_document` 里仍然
    // 留着那条清单。只按文档落地的话，重跑会去装一份不属于这个插件的服务，还把
    // 工具快照写到别人那行上。
    let owned: BTreeSet<String> = match state.stores.mcp.list_servers(home.id).await {
        Ok(rows) => rows
            .into_iter()
            .filter(|row| row.source_plugin.as_deref() == Some(plugin.name.as_str()))
            .map(|row| row.name)
            .collect(),
        Err(err) => {
            return Err(PluginError::Unavailable(format!(
                "读工作区 MCP 行失败: {err}"
            )));
        }
    };
    let servers: Vec<(String, ServerSandboxSpec)> = sandbox_specs_of(&plugin)
        .into_iter()
        .filter(|(key, _)| {
            let mine = owned.contains(key);
            if !mine {
                tracing::debug!(plugin = %plugin.name, server = %key, "同名 server 不归本插件，重跑时跳过落地");
            }
            mine
        })
        .collect();
    if servers.is_empty() {
        return Err(PluginError::BadRequest(json!({
            "code": "plugin_has_no_sandbox_servers",
            "name": name,
            "message": "这个插件的 MCP 条目都没有 sandbox 块，没有需要在沙箱里落地的东西",
        })));
    }

    // 包树留档：沙箱重建 / 换机器都靠它重新 stage。缺席就是"本机制上线前装的"，
    // 只能重装——用空树去 stage 会把原来装好的东西冲掉。
    let files = match crate::plugins_package::load_package(
        &state.settings.data_dir,
        &user_id,
        &plugin.name,
        &plugin.content_hash,
    ) {
        Ok(files) => files,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(PluginError::BadRequest(json!({
                "code": "plugin_package_unavailable",
                "name": name,
                "message": "控制面没有这份插件包树的留档（本机制上线前安装的插件）；请重装插件",
            })));
        }
        Err(err) => {
            return Err(PluginError::Unavailable(format!(
                "读插件包树留档失败: {err}"
            )));
        }
    };

    let report = provision_mcp(
        state,
        &user_id,
        home.id,
        &plugin.name,
        &plugin.content_hash,
        &files,
        &servers,
        force,
    )
    .await
    .ok_or_else(|| PluginError::SandboxUnavailable {
        reason: "这个部署现在没有可用的沙箱执行面；启动工作区后重试".to_owned(),
    })?;
    // 安装时"没有执行面"只是降级（不能把一次装成功的插件回滚掉），但用户显式点
    // 重跑时，那就是**这次请求**的失败原因——他要的是"现在给我装上"，不是一份
    // 写着"装不了"的报告。
    if report.status == ProvisionStatus::SandboxUnavailable {
        return Err(PluginError::SandboxUnavailable {
            reason: report
                .reason
                .clone()
                .unwrap_or_else(|| "这个部署现在没有可用的沙箱执行面".to_owned()),
        });
    }
    let value = serde_json::to_value(&report).map_err(|err| {
        PluginError::Internal(json!({
            "code": "provision_report_unserializable",
            "message": err.to_string(),
        }))
    })?;
    if let Err(err) = state
        .stores
        .plugins
        .set_plugin_provisioning(&user_id, &plugin.name, value)
        .await
    {
        // 报告写不进去不能把一次成功的落地说成失败。
        tracing::warn!(plugin = %plugin.name, error = %err, "写入插件落地报告失败");
    }
    Ok(report)
}

/// 从已落库的 `mcp_document` 里取回 `(server 名, sandbox 块)`。
///
/// 只取有 `sandbox` 块的条目：没有它的条目一行都不碰（向后兼容，ADR 0054 §1）。
fn sandbox_specs_of(plugin: &Plugin) -> Vec<(String, ServerSandboxSpec)> {
    let Some(document) = plugin.mcp_document.as_ref() else {
        return Vec::new();
    };
    let Some(servers) = document.get("mcpServers").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut specs = Vec::new();
    for (key, entry) in servers {
        match ServerSandboxSpec::parse(entry.get("sandbox")) {
            Ok(Some(spec)) => specs.push((key.clone(), spec)),
            Ok(None) => {}
            Err(err) => {
                tracing::warn!(plugin = %plugin.name, server = %key, error = %err, "沙箱块不合法，跳过");
            }
        }
    }
    specs.sort_by(|left, right| left.0.cmp(&right.0));
    specs
}

/// 卸载时拆掉沙箱里的插件目录与进程（尽力而为）。
///
/// 与 `provision_mcp` 同理**不返回错误**：拆不掉（机器已经没了、执行面不可用）
/// 不该拦住用户卸载——否则一个挂掉的沙箱就会把插件永久钉在列表里。
async fn teardown_sandbox(state: &AppState, workspace_id: WorkspaceId, plugin: &str) {
    if let Some(surface) = provision_surface(state, workspace_id).await {
        let target = ProvisionTarget {
            exec: surface.exec.as_ref(),
            cwd: surface.cwd.clone(),
        };
        if let Err(err) = crate::plugin_sandbox::teardown(&target, plugin).await {
            tracing::warn!(plugin = %plugin, error = %err, "拆除沙箱内的插件失败");
        }
    }
    // 控制面留的那份包树也删掉：卸载之后它只是磁盘垃圾（而且里面有插件的代码）。
    for user_dir in plugin_package_users(state, plugin) {
        let _ = std::fs::remove_dir_all(&user_dir);
    }
}

/// `<data_dir>/plugin-packages/<user>/<plugin>` 这一层目录（删包树用）。
fn plugin_package_users(state: &AppState, plugin: &str) -> Vec<std::path::PathBuf> {
    let root = state.settings.data_dir.join("plugin-packages");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path().join(plugin))
        .filter(|path| path.is_dir())
        .collect()
}

/// 把落地报告写回 `plugins.provisioning`。
///
/// 写失败只是"详情页看不到报告"，不能让一次成功的安装变成 500——所以吞掉错误、
/// 记日志，返回原 plugin 行。
async fn persist_provisioning(
    state: &AppState,
    user_id: &str,
    plugin: Plugin,
    report: &Option<ProvisionReport>,
) -> Plugin {
    let Some(report) = report else {
        return plugin;
    };
    let Ok(value) = serde_json::to_value(report) else {
        tracing::warn!(plugin = %plugin.name, "落地报告序列化失败");
        return plugin;
    };
    match state
        .stores
        .plugins
        .set_plugin_provisioning(user_id, &plugin.name, value)
        .await
    {
        Ok(updated) => updated,
        Err(err) => {
            tracing::warn!(plugin = %plugin.name, error = %err, "写入插件落地报告失败");
            plugin
        }
    }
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
    state
        .stores
        .plugins
        .delete_plugin_subagents(user_id, name)
        .await?;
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

// ---------------------------------------------------------------- 更新回滚（快照 / 恢复）

/// 某插件名下三类 fan-out 行的快照。更新失败时用它把旧安装原样放回去。
#[derive(Debug, Default)]
struct FanOutSnapshot {
    skills: Vec<SkillRecord>,
    servers: Vec<McpServer>,
    subagents: Vec<roostbot_store::PluginSubagent>,
}

async fn snapshot_fan_out(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
    name: &str,
) -> Result<FanOutSnapshot, PluginError> {
    Ok(FanOutSnapshot {
        skills: state
            .stores
            .skills
            .list_by_source_plugin(user_id, name)
            .await
            .map_err(skill_error)?,
        servers: state
            .stores
            .mcp
            .list_servers_by_source_plugin(workspace_id, name)
            .await
            .map_err(mcp_error)?,
        subagents: state
            .stores
            .plugins
            .list_plugin_subagents(user_id, name)
            .await?,
    })
}

/// 把旧 fan-out 行放回去（先清掉可能写了一半的新行）。尽力而为，失败只记日志。
async fn restore_fan_out(
    state: &AppState,
    user_id: &str,
    workspace_id: WorkspaceId,
    name: &str,
    snapshot: &FanOutSnapshot,
) {
    if let Err(err) = delete_fan_out(state, user_id, workspace_id, name).await {
        tracing::warn!(plugin = %name, error = ?err, "插件更新回滚：清半成品组件失败");
    }
    for skill in &snapshot.skills {
        if let Err(err) = restore_skill(state, user_id, skill).await {
            tracing::warn!(plugin = %name, skill = %skill.name, error = ?err, "插件更新回滚：恢复技能失败");
        }
    }
    for server in &snapshot.servers {
        if let Err(err) = state
            .stores
            .mcp
            .create_server(workspace_id, mcp_draft_from(server))
            .await
        {
            tracing::warn!(plugin = %name, server = %server.name, error = ?err, "插件更新回滚：恢复 MCP server 失败");
        }
    }
    for subagent in &snapshot.subagents {
        if let Err(err) = state
            .stores
            .plugins
            .create_plugin_subagent(NewPluginSubagent {
                user_id: user_id.to_owned(),
                name: subagent.name.clone(),
                display_name: subagent.display_name.clone(),
                description: subagent.description.clone(),
                instructions: subagent.instructions.clone(),
                source_plugin: subagent.source_plugin.clone(),
            })
            .await
        {
            tracing::warn!(plugin = %name, subagent = %subagent.name, error = ?err, "插件更新回滚：恢复 subagent 失败");
        }
    }
}

async fn restore_skill(
    state: &AppState,
    user_id: &str,
    skill: &SkillRecord,
) -> Result<(), PluginError> {
    // 已经存在（并发重装）就不要覆盖用户当前行。
    if state
        .stores
        .skills
        .get(user_id, skill.workspace_id, &skill.name)
        .await
        .map_err(skill_error)?
        .is_some()
    {
        return Ok(());
    }
    let mut new_skill = NewSkill::new(
        user_id,
        skill.workspace_id,
        skill.name.clone(),
        skill.content.clone(),
    )
    .with_description(skill.description.clone())
    .with_files(skill.files.clone())
    .with_entry_path(skill.entry_path.clone())
    .with_command(skill.command.clone())
    .with_allowed_tools(skill.allowed_tools.clone())
    .with_source_plugin(skill.source_plugin.clone());
    new_skill.confirmed = skill.confirmed;
    state
        .stores
        .skills
        .create(new_skill)
        .await
        .map_err(skill_error)?;
    Ok(())
}

fn mcp_draft_from(server: &McpServer) -> McpServerDraft {
    McpServerDraft {
        name: server.name.clone(),
        transport: server.transport,
        command: server.command.clone(),
        args: server.args.clone(),
        env_refs: server.env_refs.clone(),
        url: server.url.clone(),
        header_refs: server.header_refs.clone(),
        enabled: server.enabled,
        placement: server.placement,
        discovery_uses_secrets: server.discovery_uses_secrets,
        description: server.description.clone(),
        instruction: server.instruction.clone(),
        tool_exposure_mode: server.tool_exposure_mode,
        source_plugin: server.source_plugin.clone(),
    }
}

/// 更新失败时恢复插件的安装事实与组件报告（用户可能已经改过这些行）。
async fn restore_plugin_facts(state: &AppState, user_id: &str, existing: &Plugin) {
    let new_plugin = NewPlugin {
        user_id: user_id.to_owned(),
        workspace_id: existing.workspace_id,
        manifest: existing.manifest.clone(),
        mcp_document: existing.mcp_document.clone(),
        readme: existing.readme.clone(),
        components: existing.components.clone(),
        source_ref: existing.source_ref.clone(),
        content_hash: existing.content_hash.clone(),
        enabled: existing.enabled,
        package_manifest: existing.package_manifest.clone(),
        ..Default::default()
    };
    if let Err(err) = state
        .stores
        .plugins
        .update_plugin(user_id, &existing.name, new_plugin)
        .await
    {
        tracing::warn!(plugin = %existing.name, error = ?err, "插件更新回滚：恢复插件行失败");
    }
    if let Err(err) = state
        .stores
        .plugins
        .set_components(user_id, &existing.name, existing.components.clone())
        .await
    {
        tracing::warn!(plugin = %existing.name, error = ?err, "插件更新回滚：恢复组件报告失败");
    }
}

/// 恢复旧 fan-out 后把组件启停同步回父插件状态。
///
/// `restore_fan_out` 重建的 subagent 由存储默认成启用（`NewPluginSubagent` 没有
/// enabled 字段），所以「已停用插件更新失败」时必须再按父插件状态同步一次，
/// 否则回滚会把 subagent 变成启用。尽力而为（失败只记日志）。
async fn restore_components_enabled(
    state: &AppState,
    principal: &Principal,
    name: &str,
    enabled: bool,
) {
    if let Err(err) = sync_components_enabled(state, principal, name, enabled).await {
        tracing::warn!(plugin = %name, error = ?err, "插件更新回滚：同步组件启停失败");
    }
}

// ---------------------------------------------------------------- vault 回滚

/// 本次上传提供的凭据在 vault 里的**原值**：`None` = 之前不存在。
#[derive(Debug, Default)]
struct VaultBackup {
    previous: BTreeMap<String, Option<Vec<u8>>>,
}

async fn backup_provided_secrets(
    state: &AppState,
    principal: &Principal,
    provided: &BTreeMap<String, String>,
) -> Result<VaultBackup, PluginError> {
    if provided.is_empty() {
        return Ok(VaultBackup::default());
    }
    let snapshot = state
        .stores
        .mcp
        .user_vault_snapshot(&principal.user_id)
        .await
        .map_err(mcp_error)?;
    let mut previous = BTreeMap::new();
    for name in provided.keys() {
        previous.insert(name.clone(), snapshot.ciphertexts.get(name).cloned());
    }
    Ok(VaultBackup { previous })
}

/// 安装 / 更新失败时恢复 vault：覆盖的写回旧密文，本次新增的删掉。尽力而为。
async fn restore_provided_secrets(state: &AppState, principal: &Principal, backup: &VaultBackup) {
    for (name, previous) in &backup.previous {
        let result: Result<(), PluginError> = match previous {
            Some(ciphertext) => {
                let fingerprint = match state.secrets.open(ciphertext) {
                    Ok(plaintext) => state.secrets.fingerprint(&plaintext),
                    Err(err) => {
                        tracing::warn!(secret = %name, error = ?err, "插件失败回滚：旧凭据解不开，跳过恢复");
                        continue;
                    }
                };
                state
                    .stores
                    .mcp
                    .update_user_secret(&principal.user_id, name, ciphertext.clone(), fingerprint)
                    .await
                    .map_err(mcp_error)
                    .map(|_| ())
            }
            None => state
                .stores
                .mcp
                .delete_user_secret(&principal.user_id, name)
                .await
                .map_err(mcp_error),
        };
        if let Err(err) = result {
            tracing::warn!(secret = %name, error = ?err, "插件失败回滚：恢复 vault 失败");
        }
    }
}

/// 落库前抹掉 `mcp.json` 里的内联凭据值。
///
/// `mcp_servers` 行只存键名（secret 引用），但 `plugins.mcp_document` 是**原文**。
/// 直接存原文会把用户内联在 env / headers 里的明文一起写进持久层；这里保留
/// 键名与 `{"secret": "NAME"}` 绑定，把字符串值替换成空串（与导出口径一致：
/// 值永远不落库，要求用户重新配置 / 走 vault）。
fn sanitize_mcp_document(document: Option<&Value>) -> Option<Value> {
    let document = document?;
    let mut sanitized = document.clone();
    let Some(servers) = sanitized
        .get_mut("mcpServers")
        .and_then(Value::as_object_mut)
    else {
        return Some(sanitized);
    };
    for entry in servers.values_mut() {
        let Some(entry) = entry.as_object_mut() else {
            continue;
        };
        for field in ["env", "headers"] {
            let Some(values) = entry.get_mut(field).and_then(Value::as_object_mut) else {
                continue;
            };
            for value in values.values_mut() {
                if value.is_string() && !value.as_str().is_some_and(str::is_empty) {
                    *value = Value::String(String::new());
                }
            }
        }
    }
    Some(sanitized)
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

fn valid_subagent_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 64 {
        return false;
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_lowercase() || first.is_ascii_digit() || first == '_')
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '_' || ch == '-')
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
    /// 清单里显式声明的放置；缺省按 transport 推导。
    placement: Option<roostbot_store::McpPlacement>,
    /// 沙箱内落地规格（ADR 0054）；`None` = 这条 server 不需要在沙箱里装东西。
    sandbox: Option<crate::plugin_sandbox::ServerSandboxSpec>,
    /// 进 prompt 的说明 / 指令（`mcp_surface::workspace_capability_section`）。
    ///
    /// 这两条是**模型唯一能看到"这个 server 是干什么的"的入口**：不写，agent 只会
    /// 看到 server 名和工具数量，然后凭名字猜什么时候该用——这是曾经的真实状态。
    description: String,
    instruction: String,
    /// `summary` / `detailed`；`None` = 用默认（summary）。
    exposure: Option<roostbot_store::McpToolExposureMode>,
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

    // `placement`：ADR 0042 的两个值。这里不校验 stdio+host 的组合——
    // 那是 `mcp_surface::validate_placement` 的职责，草案构造时统一走一次。
    let placement = match string_field(object, "placement")? {
        Some(raw) => Some(
            roostbot_store::McpPlacement::parse(&raw)
                .ok_or_else(|| format!("placement 只能是 host/sandbox，收到 {raw:?}"))?,
        ),
        None => None,
    };
    let description = string_field(object, "description")?.unwrap_or_default();
    let instruction = string_field(object, "instruction")?.unwrap_or_default();
    let exposure =
        match string_field(object, "tool_exposure_mode")? {
            Some(raw) => Some(roostbot_store::McpToolExposureMode::parse(&raw).ok_or_else(
                || format!("tool_exposure_mode 只能是 summary/detailed，收到 {raw:?}"),
            )?),
            None => None,
        };
    let sandbox = crate::plugin_sandbox::ServerSandboxSpec::parse(object.get("sandbox"))?;
    match (sandbox.is_some(), placement) {
        // 有沙箱落地块却没说放哪儿：只能是 sandbox——把 http 也搬进沙箱是
        // `sandbox` 块的**唯一**语义，别让作者两处都写才算数。
        (true, None) => {
            warnings.push("条目带 sandbox 块，placement 按 sandbox 处理".to_owned());
        }
        // **`host` + `sandbox` 块是自相矛盾的清单，直接拒。** host 放置意味着
        // 控制面自己拨这个 server，而 `sandbox` 块起的进程在用户沙箱里——控制面
        // 拨不到它。以前这里只是个 warn、草案保留 host，结果是"进程起了、工具
        // 面里没有，还占着端口"。宁可在安装期报 invalid，也不留这种半截状态。
        (true, Some(roostbot_store::McpPlacement::Host)) => {
            return Err(
                "placement 是 host，却又写了 sandbox 块：host 由控制面直连，派不上\
                 沙箱里的进程。要么去掉沙箱块，要么把 placement 写成 sandbox"
                    .to_owned(),
            );
        }
        (true, Some(roostbot_store::McpPlacement::Sandbox)) | (false, _) => {}
    }

    Ok(McpPlan {
        name: entry.key.clone(),
        transport,
        command,
        args,
        env_refs: env.0,
        url,
        header_refs: headers.0,
        placement,
        sandbox,
        description,
        instruction,
        exposure,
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
            for (key, value) in map {
                if let Some(secret) = secret_binding_name(value) {
                    // 运行时只按 ref 的名字解引用 vault（ref 名 = env 变量名 / header 名），
                    // 跨名绑定需要 store 侧额外的绑定列；v1 明确拒绝，避免"看起来装上了、
                    // 实际运行时不带凭据"的静默错绑（CodeRabbit #291）。
                    if secret != key {
                        return Err(format!(
                            "{field}.{key} 的显式 secret 绑定暂不支持跨名引用（{secret} ≠ {key}）；\
                             ref 名就是 vault 名，请把值存进 vault 的 {key}"
                        ));
                    }
                    continue;
                }
                if !value.is_null() && !value.as_str().is_some_and(str::is_empty) {
                    coerced |= !value.is_string();
                }
            }
            Ok((keys, coerced))
        }
        Some(_) => Err(format!("{field} 必须是对象（键名 → 值）")),
    }
}

/// `{"secret": "NAME"}` / `{"$secret": "NAME"}` → `Some("NAME")`。
fn secret_binding_name(value: &Value) -> Option<&str> {
    let object = value.as_object()?;
    if object.len() != 1 {
        return None;
    }
    object
        .get("secret")
        .or_else(|| object.get("$secret"))
        .and_then(Value::as_str)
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
    let subagents = state
        .stores
        .plugins
        .list_plugin_subagents(&principal.user_id, &plugin.name)
        .await?;
    build_export_zip(plugin, &skills, &servers, &subagents).map_err(|err| {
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
    subagents: &[roostbot_store::PluginSubagent],
) -> std::io::Result<Vec<u8>> {
    // 导出的清单必须与 ZIP 实际内容一致：原始 `files` 白名单里的 LICENSE 等
    // 文件没有落库（只在 `dropped_files` 里留了名字），继续声明会让导出包重新
    // 上传时被"包内不存在"拒绝。这里按实际写出内容重生成。
    let mut exported = vec!["plugin.json".to_owned()];
    if !servers.is_empty() {
        exported.push("mcp.json".to_owned());
    }
    if plugin.readme.is_some() {
        exported.push("README.md".to_owned());
    }
    for skill in skills {
        exported.push(format!("skills/{}/SKILL.md", skill.name));
    }
    for subagent in subagents {
        exported.push(format!("agents/{}.md", subagent.name));
    }
    exported.sort();

    let mut manifest = plugin.manifest.to_value();
    if let Some(object) = manifest.as_object_mut()
        && object.contains_key("files")
    {
        object.insert("files".to_owned(), json!(exported));
    }

    let mut buffer = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        let mut add = |path: &str, bytes: &[u8]| -> std::io::Result<()> {
            zip.start_file(path, options)?;
            zip.write_all(bytes)
        };
        add("plugin.json", &pretty_json(&manifest)?)?;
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
        for subagent in subagents {
            let display_name = frontmatter_scalar(&subagent.display_name);
            let description = frontmatter_scalar(&subagent.description);
            let display_line = if !display_name.is_empty() && display_name != subagent.name {
                format!("display_name: {display_name}\n")
            } else {
                String::new()
            };
            let front = format!(
                "---\nname: {}\ndescription: {}\n{display_line}---\n\n",
                subagent.name, description
            );
            add(
                &format!("agents/{}.md", subagent.name),
                format!("{front}{}", subagent.instructions).as_bytes(),
            )?;
        }
        zip.finish()?;
    }
    Ok(buffer.into_inner())
}

/// frontmatter 是**行式**解析：值里不能出现换行，否则导出包重新上传时字段会
/// 被截断/串行。空白压缩成单个空格，保留其余字符。
fn frontmatter_scalar(value: &str) -> String {
    value.split_whitespace().collect::<Vec<_>>().join(" ")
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
pub fn sorted_components(
    skills: &[SkillRecord],
    servers: &[McpServer],
    subagents: &[roostbot_store::PluginSubagent],
) -> Vec<ComponentStatus> {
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
        .chain(subagents.iter().map(|subagent| ComponentStatus {
            kind: "subagent",
            key: subagent.name.clone(),
            name: subagent.name.clone(),
            status: if subagent.enabled {
                "enabled"
            } else {
                "disabled"
            },
            enabled: subagent.enabled,
            source_plugin: Some(subagent.source_plugin.clone()),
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
    let subagents = state
        .stores
        .plugins
        .list_plugin_subagents(&principal.user_id, name)
        .await?;
    Ok(sorted_components(&skills, &servers, &subagents))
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

    #[test]
    fn inline_secret_values_are_scrubbed_before_persisting() {
        let document = json!({
            "mcpServers": {
                "github": {
                    "type": "stdio",
                    "command": "npx",
                    "env": {"GITHUB_TOKEN": "ghp_plaintext", "EMPTY": ""},
                },
                "search": {
                    "type": "http",
                    "url": "https://example.com/mcp",
                    "headers": {"Authorization": "Bearer plaintext"},
                }
            }
        });
        let sanitized = sanitize_mcp_document(Some(&document)).expect("有文档");
        assert_eq!(
            sanitized["mcpServers"]["github"]["env"]["GITHUB_TOKEN"],
            json!(""),
            "内联明文不能进 plugins.mcp_document"
        );
        assert_eq!(
            sanitized["mcpServers"]["search"]["headers"]["Authorization"],
            json!("")
        );
        // 键名与空值保留（空值表示"按同名到 vault 解析"）。
        assert_eq!(sanitized["mcpServers"]["github"]["env"]["EMPTY"], json!(""));
        assert_eq!(
            document["mcpServers"]["github"]["env"]["GITHUB_TOKEN"],
            json!("ghp_plaintext"),
            "只处理落库副本，不改校验用的原文"
        );
    }

    #[test]
    fn same_name_secret_binding_is_accepted_but_cross_name_is_not() {
        let same = parse_mcp_entry(&entry(
            "github",
            json!({"type": "stdio", "command": "npx",
                   "env": {"GITHUB_TOKEN": {"secret": "GITHUB_TOKEN"}}}),
        ))
        .expect("同名绑定合法");
        assert_eq!(same.env_refs, vec!["GITHUB_TOKEN"]);

        let cross = parse_mcp_entry(&entry(
            "github",
            json!({"type": "http", "url": "https://example.com/mcp",
                   "headers": {"Authorization": {"secret": "SERVICE_TOKEN"}}}),
        ));
        assert!(
            cross.is_err(),
            "跨名绑定在 v1 没有运行时支持，必须明确拒绝而不是静默错绑"
        );
    }

    #[test]
    fn export_frontmatter_is_single_line() {
        assert_eq!(frontmatter_scalar("Code\nReviewer"), "Code Reviewer");
        assert_eq!(frontmatter_scalar("  多行\r\n描述  "), "多行 描述");
    }
}

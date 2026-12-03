//! 插件（批次 12c，10 条路由）：安装 / 列表 / 查询 / 删除 / 启停 / 导出 / 升级上传。
//!
//! 形状与错误码见 `docs/contracts/plugins.md`。核心约定（与 dsalpha 对齐）：
//!
//! - 插件是**分发包装，不是第四层配置**：上传一个 zip / tar.gz，包里的
//!   `skills/<name>/` 与 `mcpServers` 条目 fan-out 成 `skills` / `mcp_servers`
//!   两表里的行（带 `source_plugin` provenance）。agent 侧只看见技能与 MCP
//!   server——**没有 `plugin__` 工具前缀，也没有"插件工具"**；
//! - 上传是 **multipart**（字段 `file` + 可选 `subdir`），包 ≤ 8 MiB；
//! - 致命问题（归档读不了 / `plugin.json` 缺 name、version / 一个包多个插件）
//!   → **422**，一个字节都不落库；可容忍的问题（某个技能名非法、同名已存在）
//!   → **201 + 每组件 status**；
//! - `GET …/export` 重新打成 zip，能直接再上传（round-trip 有契约测试）；
//! - `POST /plugins` 的 `{source_url}` 安装：只认 https；GitHub / GitLab /
//!   Codeberg / Bitbucket 的 repo / tree URL 先归一化成 archive + `subdir`，
//!   下载走 [`crate::plugin_source`]（逐跳校验重定向、拒绝内网地址、DNS 钉住、
//!   30 s 总超时、≤ 64 MiB），拿到字节后复用 multipart 的校验 + 安装管线；
//! - `POST …/update` 的远程更新仍是 **501**：远程"更新"要保留 enabled 并先删旧
//!   fan-out，v1 只提供 `update/upload`，不在这里猜；
//! - `POST …/sse-upgrades` 仍 501：sse → streamable HTTP 的升级属于 MCP 细节
//!   （mcpp 批次），v1 不在这里猜。

use std::collections::BTreeMap;
use std::sync::Arc;

use axum::Extension;
use axum::Json;
use axum::extract::multipart::Multipart;
use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::Method;
use axum::http::header;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use roostbot_store::{MAX_PACKAGE_BYTES, MAX_PLUGINS_PER_USER, Plugin, is_valid_plugin_name};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::error::plugin::PluginError;
use crate::plugin_catalog;
use crate::plugin_fanout::{self, ComponentStatus, InstallReport};
use crate::plugin_source::{self, PluginSourceDownloader};
use crate::plugins_package::{validate_files, validate_package};
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(Method::GET, "/api/v1/plugins", || get(list_plugins)),
    route(Method::POST, "/api/v1/plugins", || post(create_plugin)),
    // 静态段 `upload` / `bundled` 排在动态段前面只是便于阅读：matchit 本身静态优先。
    route(Method::POST, "/api/v1/plugins/upload", || {
        post(upload_plugin)
    }),
    route(
        Method::POST,
        "/api/v1/plugins/bundled/{pack}/install",
        || post(install_bundled_plugin),
    ),
    route(Method::GET, "/api/v1/plugins/{name}", || get(get_plugin)),
    route(Method::DELETE, "/api/v1/plugins/{name}", || {
        delete(uninstall_plugin)
    }),
    route(Method::PATCH, "/api/v1/plugins/{name}/enabled", || {
        patch(set_plugin_enabled)
    }),
    route(Method::GET, "/api/v1/plugins/{name}/export", || {
        get(export_plugin)
    }),
    route(Method::POST, "/api/v1/plugins/{name}/update", || {
        post(update_plugin)
    }),
    route(Method::POST, "/api/v1/plugins/{name}/update/upload", || {
        post(update_plugin_upload)
    }),
    // ADR 0054：显式重跑"把 MCP 装进这个用户的沙箱"。安装时已经自动跑过一次，
    // 这条路由存在的理由是**失败可重试**：补了 vault 凭据、修了包、或沙箱刚起来。
    route(Method::POST, "/api/v1/plugins/{name}/provision", || {
        post(provision_plugin)
    }),
    route(Method::POST, "/api/v1/plugins/{name}/sse-upgrades", || {
        post(upgrade_stream_unsupported)
    }),
];

/// 本模块的路由集合（[`crate::routes::modules`] 里注册）。
#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

const DEFAULT_LIMIT: usize = 50;
const MAX_LIMIT: usize = 200;
const MAX_README_EXCERPT_CHARS: usize = 2_000;

// ---------------------------------------------------------------- 视图

/// 一个已安装插件。组件清单来自**当前行**，不是安装时的快照。
#[derive(Debug, Clone, Serialize)]
pub struct PluginView {
    pub name: String,
    pub version: String,
    pub description: Option<String>,
    pub author: Option<String>,
    pub license: Option<String>,
    pub keywords: Vec<String>,
    pub enabled: bool,
    /// README 摘要（前 2000 字符）；原文在 export 里原样回写。
    pub readme_excerpt: Option<String>,
    /// 技能 + MCP server + subagent 的当前状态（`enabled` / `disabled`）。
    pub components: Vec<ComponentStatus>,
    /// 整包内容指纹（issue #255）。旧行（0062 之前）是空串。
    pub content_hash: String,
    /// 最近一次"装进用户沙箱"的报告（ADR 0054）；`null` = 从没做过
    /// （没装过 / 装的时候还没有这套机制 / 这个插件没有沙箱条目）。
    pub provisioning: Option<Value>,
    pub installed_at: String,
    pub updated_at: String,
}

impl PluginView {
    fn of(plugin: &Plugin, components: Vec<ComponentStatus>) -> Self {
        Self {
            name: plugin.name.clone(),
            version: plugin.version.clone(),
            description: plugin.manifest.description.clone(),
            author: plugin.manifest.author.clone(),
            license: plugin.manifest.license.clone(),
            keywords: plugin.manifest.keywords.clone(),
            enabled: plugin.enabled,
            readme_excerpt: plugin
                .readme
                .as_ref()
                .map(|readme| readme.chars().take(MAX_README_EXCERPT_CHARS).collect()),
            components,
            content_hash: plugin.content_hash.clone(),
            provisioning: plugin.provisioning.clone(),
            installed_at: plugin.installed_at.clone(),
            updated_at: plugin.updated_at.clone(),
        }
    }
}

/// 安装 / 更新响应：插件当前状态 + 这次调用的每组件报告。
#[derive(Debug, Clone, Serialize)]
pub struct InstallResponse {
    pub plugin: PluginView,
    pub report: InstallReport,
}

async fn view_of(
    state: &AppState,
    principal: &Principal,
    plugin: &Plugin,
) -> Result<PluginView, PluginError> {
    let components = plugin_fanout::live_components(state, principal, &plugin.name).await?;
    Ok(PluginView::of(plugin, components))
}

async fn install_response(
    state: &AppState,
    principal: &Principal,
    installed: plugin_fanout::Installed,
) -> Result<Json<InstallResponse>, PluginError> {
    let plugin = view_of(state, principal, &installed.plugin).await?;
    Ok(Json(InstallResponse {
        plugin,
        report: installed.report,
    }))
}

#[derive(Debug, Default, Deserialize)]
pub struct ListQuery {
    #[serde(default)]
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub struct EnabledBody {
    #[serde(default)]
    pub enabled: Option<bool>,
}

// ---------------------------------------------------------------- 校验 / 工具函数

fn normalize_limit(raw: Option<u32>) -> usize {
    raw.and_then(|value| usize::try_from(value).ok())
        .unwrap_or(DEFAULT_LIMIT)
        .clamp(1, MAX_LIMIT)
}

fn require_name(name: &str) -> Result<(), PluginError> {
    if is_valid_plugin_name(name) {
        Ok(())
    } else {
        Err(PluginError::InvalidName {
            name: name.to_owned(),
        })
    }
}

async fn owned_plugin(state: &AppState, user_id: &str, name: &str) -> Result<Plugin, PluginError> {
    require_name(name)?;
    state
        .stores
        .plugins
        .get_plugin(user_id, name)
        .await?
        .ok_or_else(|| PluginError::NotFound(name.to_owned()))
}

fn created_response(location: &str, body: impl IntoResponse) -> Result<Response, PluginError> {
    let location = HeaderValue::from_str(location).map_err(|_| {
        PluginError::Internal(json!({
            "code": "invalid_content_location",
        }))
    })?;
    let mut response = (StatusCode::CREATED, body).into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_LOCATION, location);
    Ok(response)
}

/// multipart 上传 / URL 下载共用的包信封：`file`（必填）+ `subdir`（可选）。
struct UploadedPackage {
    filename: Option<String>,
    subdir: Option<String>,
    /// `secrets` 字段（可选）：`{NAME: "value"}`，写入用户级 vault 后丢弃明文。
    secrets: BTreeMap<String, String>,
    /// 优先写入 `plugins.source_ref` 的来源描述；multipart 上传为空（回退文件名）。
    source_ref: Option<String>,
    bytes: Vec<u8>,
}

async fn read_package(mut multipart: Multipart) -> Result<UploadedPackage, PluginError> {
    let mut filename = None;
    let mut subdir = None;
    let mut secrets = BTreeMap::new();
    let mut bytes = None;
    loop {
        let field = multipart.next_field().await.map_err(|err| {
            PluginError::BadRequest(json!({
                "code": "invalid_upload",
                "field": "file",
                "reason": format!("multipart 读不了: {err}"),
            }))
        })?;
        let Some(field) = field else { break };
        match field.name().unwrap_or_default() {
            "file" => {
                if filename.is_none() {
                    filename = field.file_name().map(str::to_owned);
                }
                let data = field.bytes().await.map_err(|err| {
                    PluginError::BadRequest(json!({
                        "code": "invalid_upload",
                        "field": "file",
                        "reason": format!("file 读不了: {err}"),
                    }))
                })?;
                if data.len() > MAX_PACKAGE_BYTES {
                    return Err(PluginError::UploadTooLarge {
                        limit: MAX_PACKAGE_BYTES,
                    });
                }
                bytes = Some(data.to_vec());
            }
            "subdir" => {
                let text = field.text().await.map_err(|err| {
                    PluginError::BadRequest(json!({
                        "code": "invalid_upload",
                        "field": "subdir",
                        "reason": format!("subdir 读不了: {err}"),
                    }))
                })?;
                subdir = Some(text).filter(|value| !value.trim().is_empty());
            }
            "secrets" => {
                let text = field.text().await.map_err(|err| {
                    PluginError::BadRequest(json!({
                        "code": "invalid_upload",
                        "field": "secrets",
                        "reason": format!("secrets 读不了: {err}"),
                    }))
                })?;
                let value: serde_json::Value = serde_json::from_str(&text).map_err(|err| {
                    PluginError::BadRequest(json!({
                        "code": "invalid_upload",
                        "field": "secrets",
                        "reason": format!("secrets 必须是 JSON 对象: {err}"),
                    }))
                })?;
                let object = value.as_object().ok_or_else(|| {
                    PluginError::BadRequest(json!({
                        "code": "invalid_upload",
                        "field": "secrets",
                        "reason": "secrets 必须是 JSON 对象",
                    }))
                })?;
                for (name, value) in object {
                    let Some(value) = value.as_str() else {
                        return Err(PluginError::BadRequest(json!({
                            "code": "invalid_upload",
                            "field": "secrets",
                            "reason": format!("secret {name} 的值必须是字符串"),
                        })));
                    };
                    secrets.insert(name.clone(), value.to_owned());
                }
            }
            _ => {
                // 未知字段忽略：前端可能带新字段，不因未知字段拒绝整个上传。
            }
        }
    }
    let bytes = bytes.ok_or_else(|| {
        PluginError::BadRequest(json!({
            "code": "invalid_upload",
            "field": "file",
            "reason": "file 字段必填（zip 或 tar.gz）",
        }))
    })?;
    Ok(UploadedPackage {
        filename,
        subdir,
        secrets,
        source_ref: None,
        bytes,
    })
}

/// 解包 + 校验放到阻塞线程：8 MiB 的 zip 解包不该占着 reactor。
async fn parse_package(
    upload: UploadedPackage,
) -> Result<
    (
        crate::plugins_package::ValidatedPackage,
        Option<String>,
        BTreeMap<String, String>,
    ),
    PluginError,
> {
    let UploadedPackage {
        filename,
        subdir,
        secrets,
        source_ref,
        bytes,
    } = upload;
    // URL 安装把来源 URL 写进 source_ref；multipart 上传沿用文件名（既有语义）。
    let source_ref = source_ref.or_else(|| filename.clone());
    let package = tokio::task::spawn_blocking(move || {
        validate_package(&bytes, filename.as_deref(), subdir.as_deref())
    })
    .await
    .map_err(|err| {
        PluginError::Internal(json!({
            "code": "plugin_parse_failed",
            "reason": err.to_string(),
        }))
    })?
    .map_err(PluginError::from)?;
    Ok((package, source_ref, secrets))
}

/// 供 `POST /plugins/{name}/update` 用的诚实 501（远程"更新"未实现）。
fn source_url_unsupported(route: &str) -> PluginError {
    PluginError::NotImplemented(json!({
        "code": "source_url_unsupported",
        "hint": format!(
            "v1 不支持从 URL / git 远程更新插件；用 multipart 上传新包（{route}）"
        ),
    }))
}

// ---------------------------------------------------------------- 列表 / 查询

/// `GET /api/v1/plugins`
///
/// 响应形状对准前端 `PluginListResponse`（`ChatAgent/utils/api/plugins.ts`）：
/// 除 `plugins` 外还要 `max_plugins` 与 `remaining_slots`——插件页用它们判断
/// "还能装几个"（cap 检测）。上限是存储层的 [`MAX_PLUGINS_PER_USER`]。
/// `remaining_slots = max_plugins - 已安装数`。已安装数不能用本页条数算：
/// `limit` 默认 50 < 上限 64，翻页时会把剩余槽位算多；这里按上限一次取全量
/// （最多 64 行）再切出本页。
pub async fn list_plugins(
    State(state): State<AppState>,
    principal: Principal,
    Query(query): Query<ListQuery>,
) -> Result<Json<Value>, PluginError> {
    let installed = state
        .stores
        .plugins
        .list_plugins(&principal.user_id, MAX_PLUGINS_PER_USER)
        .await?;
    let limit = normalize_limit(query.limit);
    let mut views = Vec::with_capacity(installed.len().min(limit));
    for plugin in installed.iter().take(limit) {
        views.push(view_of(&state, &principal, plugin).await?);
    }
    Ok(Json(json!({
        "plugins": views,
        "next_cursor": Value::Null,
        "max_plugins": MAX_PLUGINS_PER_USER,
        "remaining_slots": MAX_PLUGINS_PER_USER.saturating_sub(installed.len()),
    })))
}

/// `GET /api/v1/plugins/{name}`
pub async fn get_plugin(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Json<PluginView>, PluginError> {
    let plugin = owned_plugin(&state, &principal.user_id, &name).await?;
    Ok(Json(view_of(&state, &principal, &plugin).await?))
}

/// `POST /api/v1/plugins/{name}/provision` 的请求体。
#[derive(Debug, Default, Deserialize)]
pub struct ProvisionBody {
    /// `true` = 忽略 `.provisioned` 指纹重跑（换了包、要重装依赖时用）。
    #[serde(default)]
    pub force: bool,
}

/// `POST /api/v1/plugins/{name}/provision`：把这个插件的 MCP 重装进用户沙箱。
///
/// 200 + `{plugin, provisioning}`；404 `plugin_not_found`；
/// 409 `sandbox_unavailable`（ADR 0054 §4）。
///
/// 请求体可省（`{}` 或空）。**同步执行**：它可能跑几分钟的 `install` argv，
/// 与安装请求同一预算（1800 s）。
pub async fn provision_plugin(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    body: Option<Json<ProvisionBody>>,
) -> Result<Json<Value>, PluginError> {
    require_name(&name)?;
    let force = body.map(|Json(body)| body.force).unwrap_or(false);
    let report = plugin_fanout::reprovision(&state, &principal, &name, force).await?;
    let plugin = owned_plugin(&state, &principal.user_id, &name).await?;
    Ok(Json(json!({
        "plugin": view_of(&state, &principal, &plugin).await?,
        "provisioning": serde_json::to_value(&report).unwrap_or(Value::Null),
    })))
}

// ---------------------------------------------------------------- 安装 / 更新

/// `POST /api/v1/plugins` 的请求体：只认 `{source_url}`（其他字段忽略）。
#[derive(Debug, Deserialize)]
pub struct CreatePluginBody {
    /// 远程包地址（https）。缺字段 / 空串 → 400 `invalid_source_url`。
    #[serde(default)]
    pub source_url: Option<String>,
}

/// `POST /api/v1/plugins`：`{source_url}` 远程安装 → 201 + `{plugin, report}`。
///
/// 来源先经 [`plugin_source::resolve_source`] 归一化：forge tree URL 会换成
/// 对应站点的 archive 地址，tree path / `#subdir=` 作为 `subdir` 传给
/// `validate_package`；裸 repo 用 `HEAD`（默认分支）；直接 `.zip` / `.tar.gz`
/// URL 原样下载。
///
/// 下载默认走 [`plugin_source::HttpPluginSourceDownloader`]；路由可以从请求
/// extension 注入 [`PluginSourceDownloader`]——契约测试用它离网跑成功 / 失败
/// 路径，生产路由不装这个 extension。拿到字节后与 multipart 上传走同一条
/// 校验 + [`plugin_fanout::install`] 管线（同名插件同样是 409，不静默更新）。
///
/// 错误：URL 非法 / 目标地址不允许 / forge 路径无法识别 → 400
/// `invalid_source_url`；下载失败 / 超时 / 重定向异常 / 非 2xx → 502
/// `fetch_failed`；包超过 64 MiB → 413 `upload_too_large`；包校验与安装冲突
/// 沿用上传的 422 / 409。
pub async fn create_plugin(
    State(state): State<AppState>,
    principal: Principal,
    downloader: Option<Extension<Arc<dyn PluginSourceDownloader>>>,
    body: Result<Json<CreatePluginBody>, JsonRejection>,
) -> Result<Response, ApiError> {
    let Json(body) = body.map_err(|_| {
        PluginError::BadRequest(json!({
            "code": "invalid_source_url",
            "field": "source_url",
            "reason": "invalid_body",
        }))
    })?;
    let source = plugin_source::resolve_source(body.source_url.as_deref().unwrap_or_default())?;
    let downloader = downloader.map_or_else(
        plugin_source::default_downloader,
        |Extension(downloader)| downloader,
    );
    let bytes = downloader.download(source.download_url.as_str()).await?;
    // 生产下载器已经流式截断；这里再守一次契约，注入的假下载器也绕不过上限。
    if bytes.len() > plugin_source::MAX_SOURCE_PACKAGE_BYTES {
        return Err(PluginError::UploadTooLarge {
            limit: plugin_source::MAX_SOURCE_PACKAGE_BYTES,
        }
        .into());
    }
    let upload = UploadedPackage {
        filename: source.filename,
        subdir: source.subdir,
        secrets: BTreeMap::new(),
        source_ref: Some(plugin_source::source_ref_from_url(&source.source_url)),
        bytes,
    };
    let (package, source_ref, secrets) = parse_package(upload).await?;
    let installed =
        plugin_fanout::install(&state, &principal, &package, source_ref, &secrets).await?;
    let name = installed.plugin.name.clone();
    let body = install_response(&state, &principal, installed).await?;
    let location = format!("/api/v1/plugins/{name}");
    Ok(created_response(&location, body)?)
}

/// `POST /api/v1/plugins/bundled/{pack}/install` 的可选请求体。
#[derive(Debug, Default, Deserialize)]
pub struct BundledInstallBody {
    /// 本次安装一并写进用户 vault 的凭据；缺省 = 不写，组件报 `needs_secrets`。
    #[serde(default)]
    pub secrets: BTreeMap<String, String>,
}

/// `POST /api/v1/plugins/bundled/{pack}/install`：安装编进二进制的内置包 → 201。
///
/// 不碰网络也不解析归档：`plugin.json` / README 来自 `assets/plugins/<pack>/`，
/// `mcp.json` 由 `assets/mcp/<pack>.json` 生成，组装后走与上传 / URL 安装同一套
/// [`validate_files`] + [`plugin_fanout::install_bundled`] 管线。包内声明的
/// env / header 凭据缺失时**不拒绝整包**：组件行照常落库，报告为
/// `needs_secrets`，用户之后在 vault 补齐即可。
///
/// 错误：未知 `{pack}` → 404 `plugin_not_found`；内置资产坏了 → 500
/// `bundled_package_invalid`（构建期问题）；同名插件已安装 → 409 `plugin_exists`。
pub async fn install_bundled_plugin(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(pack): AxumPath<String>,
    body: Result<Json<BundledInstallBody>, JsonRejection>,
) -> Result<Response, PluginError> {
    let bundled =
        plugin_catalog::bundled_plugin(&pack).ok_or_else(|| PluginError::NotFound(pack.clone()))?;
    let files = bundled.package_files().map_err(|reason| {
        PluginError::Internal(json!({
            "code": "bundled_package_invalid",
            "pack": bundled.name,
            "reason": reason,
        }))
    })?;
    let package = tokio::task::spawn_blocking(move || validate_files(files, None, None))
        .await
        .map_err(|err| {
            PluginError::Internal(json!({
                "code": "bundled_package_invalid",
                "pack": bundled.name,
                "reason": err.to_string(),
            }))
        })?
        .map_err(PluginError::from)?;
    // 请求体可选：无 body / 非 JSON 都按"没带凭据"处理（内置包不因缺 key 失败）。
    let secrets = body.map(|Json(body)| body.secrets).unwrap_or_default();
    let source_ref = Some(format!("bundled:{}", bundled.dir));
    let installed =
        plugin_fanout::install_bundled(&state, &principal, &package, source_ref, &secrets).await?;
    let name = installed.plugin.name.clone();
    let body = install_response(&state, &principal, installed).await?;
    let location = format!("/api/v1/plugins/{name}");
    created_response(&location, body)
}

/// `POST /api/v1/plugins/upload`：multipart（`file` + 可选 `subdir`）→ 201。
pub async fn upload_plugin(
    State(state): State<AppState>,
    principal: Principal,
    multipart: Multipart,
) -> Result<Response, PluginError> {
    let (package, source_ref, secrets) = parse_package(read_package(multipart).await?).await?;
    let installed =
        plugin_fanout::install(&state, &principal, &package, source_ref, &secrets).await?;
    let name = installed.plugin.name.clone();
    let body = install_response(&state, &principal, installed).await?;
    let location = format!("/api/v1/plugins/{name}");
    created_response(&location, body)
}

/// `POST /api/v1/plugins/{name}/update`：远程更新 v1 → 501（先确认 404）。
pub async fn update_plugin(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Response, PluginError> {
    let _ = owned_plugin(&state, &principal.user_id, &name).await?;
    Err(source_url_unsupported(
        "POST /api/v1/plugins/{name}/update/upload",
    ))
}

/// `POST /api/v1/plugins/{name}/update/upload`：multipart 替换 → 200 + 报告。
pub async fn update_plugin_upload(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    multipart: Multipart,
) -> Result<Json<InstallResponse>, PluginError> {
    let _ = owned_plugin(&state, &principal.user_id, &name).await?;
    let (package, source_ref, secrets) = parse_package(read_package(multipart).await?).await?;
    let installed =
        plugin_fanout::replace(&state, &principal, &name, &package, source_ref, &secrets).await?;
    install_response(&state, &principal, installed).await
}

// ---------------------------------------------------------------- 启停 / 卸载

/// `PATCH /api/v1/plugins/{name}/enabled`
pub async fn set_plugin_enabled(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
    Json(body): Json<EnabledBody>,
) -> Result<Json<PluginView>, PluginError> {
    require_name(&name)?;
    let Some(enabled) = body.enabled else {
        return Err(PluginError::InvalidEnabled);
    };
    let plugin = plugin_fanout::set_enabled(&state, &principal, &name, enabled).await?;
    Ok(Json(view_of(&state, &principal, &plugin).await?))
}

/// `DELETE /api/v1/plugins/{name}` → 204（技能 / MCP server 行一起删）。
pub async fn uninstall_plugin(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<StatusCode, PluginError> {
    require_name(&name)?;
    plugin_fanout::uninstall(&state, &principal, &name).await?;
    Ok(StatusCode::NO_CONTENT)
}

// ---------------------------------------------------------------- 导出

/// `GET /api/v1/plugins/{name}/export`：重新打成可再上传的 zip。
pub async fn export_plugin(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Response, PluginError> {
    let plugin = owned_plugin(&state, &principal.user_id, &name).await?;
    let bytes = plugin_fanout::export_zip(&state, &principal, &plugin).await?;
    let disposition = format!(
        "attachment; filename=\"{}-{}.zip\"",
        plugin.name, plugin.version
    );
    let disposition = HeaderValue::from_str(&disposition)
        .map_err(|_| PluginError::Internal(json!({ "code": "invalid_content_disposition" })))?;
    let mut response = (StatusCode::OK, bytes).into_response();
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    response
        .headers_mut()
        .insert(header::CONTENT_DISPOSITION, disposition);
    Ok(response)
}

// ---------------------------------------------------------------- 升级（v1 未实现）

/// `POST /api/v1/plugins/{name}/sse-upgrades`
///
/// sse → streamable HTTP 的探测 / 升级是 **MCP 细节**（mcpp 批次），
/// 插件层没有资格替它猜；先确认插件存在（404 优先），再诚实回 501。
pub async fn upgrade_stream_unsupported(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(name): AxumPath<String>,
) -> Result<Response, PluginError> {
    let plugin = owned_plugin(&state, &principal.user_id, &name).await?;
    Err(PluginError::NotImplemented(json!({
        "code": "upgrade_stream_unsupported",
        "name": plugin.name,
        "hint": "sse 升级属于 MCP 细节（mcpp 批次）；v1 用 update/upload 换包",
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limit_is_clamped() {
        assert_eq!(normalize_limit(None), DEFAULT_LIMIT);
        assert_eq!(normalize_limit(Some(0)), 1);
        assert_eq!(normalize_limit(Some(9999)), MAX_LIMIT);
    }

    #[test]
    fn names_are_validated_before_hitting_the_store() {
        assert!(require_name("market-brief").is_ok());
        assert!(require_name("Market_Brief").is_err());
        assert!(require_name("").is_err());
    }

    #[test]
    fn remote_update_is_honestly_unsupported() {
        // `POST /plugins` 已经实现 URL 安装（见 `plugin_source`）；只有远程
        // "更新"仍是 501——它要保留 enabled / 组件语义，不在 v1 猜。
        let err = source_url_unsupported("POST /api/v1/plugins/{name}/update/upload");
        assert_eq!(err.status(), StatusCode::NOT_IMPLEMENTED);
        assert_eq!(err.detail_json()["code"], "source_url_unsupported");
    }
}

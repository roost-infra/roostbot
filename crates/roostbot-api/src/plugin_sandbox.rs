//! 插件在**用户沙箱**里的落地（ADR 0054）。
//!
//! 这一层只做四件事，且**不碰 `AppState`**（谁提供沙箱由调用方决定，见
//! `plugin_fanout`）：解析清单里的 `sandbox` 块 → 把包树 / git 源摊进沙箱 →
//! 跑 `install` / `start` / `health` → 回到沙箱里跑一次 `tools/list`。
//!
//! 路径约定（沙箱内，全部相对工作区根）：
//!
//! ```text
//! .roostbot/plugins/<plugin>/root/        暂存的插件包树（${PLUGIN_ROOT}）
//! .roostbot/plugins/<plugin>/data/        跨版本保留的数据（${PLUGIN_DATA}）
//! .roostbot/plugins/<plugin>/data/servers/<key>/   git 源的 server 树（${SERVER_ROOT}）
//! .roostbot/plugins/<plugin>/data/run/<key>.pid    start 的 pidfile
//! .roostbot/plugins/<plugin>/data/logs/<key>.log   start 的日志
//! .roostbot/plugins/<plugin>/root/.provisioned     幂等指纹 + 上次报告
//! ```
//!
//! 为什么把 sandbox 执行面当参数而不是自己去查：安装发生在
//! `plugin_fanout::install*` 里，那里已经能拿到 `AppState`；把"去哪儿执行"留在
//! 调用方，这一层就可以用假 `ExecServer` 在单测里完整跑一遍（含失败注入）。

use std::collections::{BTreeMap, BTreeSet};

use roostbot_ports::{ExecError, ExecRequest, ExecResult, ExecServer};
use roostbot_policy::SandboxPolicy;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::plugins_package::PackageFiles;

/// 沙箱里放插件落地的目录（相对工作区根）。
pub const PLUGINS_DIR: &str = ".roostbot/plugins";

/// 单条 `install` 命令的超时（毫秒）。
pub const INSTALL_TIMEOUT_MS: u64 = 600_000;

/// 一个插件整包 `install` 阶段的总预算（毫秒）；超预算后剩下一律 `timeout`。
pub const PROVISION_BUDGET_MS: u64 = 1_800_000;

/// `health` 的缺省等待 / 轮询间隔（秒）与上限。
pub const HEALTH_TIMEOUT_S: u64 = 120;
pub const HEALTH_INTERVAL_S: u64 = 2;
pub const HEALTH_TIMEOUT_MAX_S: u64 = 900;
pub const HEALTH_INTERVAL_MAX_S: u64 = 30;

/// 每台 server 落进报告的日志尾巴大小。
pub const LOG_TAIL_BYTES: usize = 4096;

/// 沙箱内一次 `tools/list` 的墙钟上限（毫秒）。
pub const DISCOVER_TIMEOUT_MS: u64 = 60_000;

/// `sandbox.source`：把上游仓库摊进沙箱。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct GitSource {
    /// 必须是 `https://` 或以 `git@` 形式给出的 URL（`http://` 拒绝）。
    pub url: String,
    /// 分支 / tag / commit；缺省 `HEAD`。
    pub rev: Option<String>,
}

/// 启动后的探活方式（二选一）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HealthProbe {
    pub tcp: Option<String>,
    pub http: Option<String>,
    pub timeout_s: u64,
    pub interval_s: u64,
}

impl HealthProbe {
    /// 给出的目标（报告与日志里用）。
    #[must_use]
    pub fn target(&self) -> Option<&str> {
        self.tcp.as_deref().or(self.http.as_deref())
    }
}

/// 一个 `mcpServers` 条目里的 `sandbox` 块。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ServerSandboxSpec {
    pub source: Option<GitSource>,
    /// 顺序执行的 argv 列表；非 0 退出即该 server 落地失败。
    pub install: Vec<Vec<String>>,
    /// 常驻进程的 argv 列表；幂等（pidfile 活着就不重启）。
    pub start: Vec<Vec<String>>,
    pub health: Option<HealthProbe>,
    pub env: BTreeMap<String, String>,
}

impl ServerSandboxSpec {
    /// `install` / `start` / `source` 全空 ⇒ 作者只声明了 server，不要求落地。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.source.is_none() && self.install.is_empty() && self.start.is_empty()
    }

    /// 从条目对象里的 `sandbox` 字段解析。
    ///
    /// 宽容：没有 `sandbox` 键 ⇒ `Ok(None)`；有但不是对象、或字段类型不对 ⇒
    /// `Err(reason)`（这一条 server 记 `invalid`，不拖垮整包）。
    ///
    /// # Errors
    ///
    /// `sandbox` 不是对象、argv 不是字符串数组、`source.git` 不是 https 等。
    pub fn parse(value: Option<&Value>) -> Result<Option<Self>, String> {
        let Some(value) = value else {
            return Ok(None);
        };
        if value.is_null() {
            return Ok(None);
        }
        let object = value
            .as_object()
            .ok_or_else(|| "sandbox 必须是 JSON 对象".to_owned())?;
        let source = match object.get("source") {
            None | Some(Value::Null) => None,
            Some(raw) => {
                let source = raw
                    .as_object()
                    .ok_or_else(|| "sandbox.source 必须是 JSON 对象".to_owned())?;
                let url = source
                    .get("git")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|url| !url.is_empty())
                    .ok_or_else(|| "sandbox.source.git 必须是非空字符串".to_owned())?
                    .to_owned();
                let rev = match source.get("rev") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(rev)) if !rev.trim().is_empty() => {
                        Some(rev.trim().to_owned())
                    }
                    Some(_) => return Err("sandbox.source.rev 必须是非空字符串".to_owned()),
                };
                Some(GitSource { url, rev })
            }
        };
        let install = parse_argv_list(object.get("install"), "sandbox.install")?;
        let start = parse_argv_list(object.get("start"), "sandbox.start")?;
        let health = match object.get("health") {
            None | Some(Value::Null) => None,
            Some(raw) => Some(parse_health(raw)?),
        };
        let env = match object.get("env") {
            None | Some(Value::Null) => BTreeMap::new(),
            Some(Value::Object(map)) => {
                let mut env = BTreeMap::new();
                for (key, value) in map {
                    let Some(value) = value.as_str() else {
                        return Err(format!("sandbox.env.{key} 必须是字符串"));
                    };
                    if key.is_empty() || key.contains('\0') || value.contains('\0') {
                        return Err("sandbox.env 的键或值含 NUL / 空键".to_owned());
                    }
                    // 密钥只能走 vault 引用：`sandbox.env` 会随 `plugins.mcp_document`
                    // 落库，一个明文 token 写进去就是永久泄露。名字像密钥却给了字面值
                    // ⇒ 直接拒绝，别让作者以为"能跑就行"。
                    if is_secret_key(key) && !value.contains("${vault:") {
                        return Err(format!(
                            "sandbox.env.{key} 看起来是密钥：必须写成 \"${{vault:{key}}}\" \
                             由 vault 提供，不能把字面值放进插件包"
                        ));
                    }
                    env.insert(key.clone(), value.to_owned());
                }
                env
            }
            Some(_) => return Err("sandbox.env 必须是 JSON 对象".to_owned()),
        };
        Ok(Some(Self {
            source,
            install,
            start,
            health,
            env,
        }))
    }
}

fn parse_argv_list(raw: Option<&Value>, field: &str) -> Result<Vec<Vec<String>>, String> {
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    if raw.is_null() {
        return Ok(Vec::new());
    }
    let commands = raw
        .as_array()
        .ok_or_else(|| format!("{field} 必须是二维字符串数组（命令 = argv 数组）"))?;
    let mut out = Vec::with_capacity(commands.len());
    for command in commands {
        let argv = command
            .as_array()
            .ok_or_else(|| format!("{field} 的每条命令必须是 argv 数组"))?
            .iter()
            .map(|arg| {
                arg.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("{field} 的 argv 元素必须是字符串"))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if argv.is_empty() || argv[0].trim().is_empty() {
            return Err(format!("{field} 的命令不能是空数组"));
        }
        if argv.iter().any(|arg| arg.contains('\0')) {
            return Err(format!("{field} 的 argv 含 NUL"));
        }
        out.push(argv);
    }
    Ok(out)
}

fn parse_health(raw: &Value) -> Result<HealthProbe, String> {
    let object = raw
        .as_object()
        .ok_or_else(|| "sandbox.health 必须是 JSON 对象".to_owned())?;
    let tcp = match object.get("tcp") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.trim().is_empty() => Some(value.trim().to_owned()),
        Some(_) => return Err("sandbox.health.tcp 必须是非空字符串".to_owned()),
    };
    let http = match object.get("http") {
        None | Some(Value::Null) => None,
        Some(Value::String(value)) if !value.trim().is_empty() => Some(value.trim().to_owned()),
        Some(_) => return Err("sandbox.health.http 必须是非空字符串".to_owned()),
    };
    match (&tcp, &http) {
        (Some(_), Some(_)) => {
            return Err("sandbox.health 只能给 tcp 或 http 之一".to_owned());
        }
        (None, None) => {
            return Err("sandbox.health 需要 tcp 或 http".to_owned());
        }
        _ => {}
    }
    let number = |field: &str, default: u64, max: u64| -> Result<u64, String> {
        match object.get(field) {
            None | Some(Value::Null) => Ok(default),
            Some(value) => value
                .as_u64()
                .filter(|value| *value > 0)
                .map(|value| value.min(max))
                .ok_or_else(|| format!("sandbox.health.{field} 必须是正整数")),
        }
    };
    Ok(HealthProbe {
        tcp,
        http,
        timeout_s: number("timeout_s", HEALTH_TIMEOUT_S, HEALTH_TIMEOUT_MAX_S)?,
        interval_s: number("interval_s", HEALTH_INTERVAL_S, HEALTH_INTERVAL_MAX_S)?,
    })
}

/// 一个插件在沙箱里的两个根目录（都已改写成沙箱内绝对路径）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxPaths {
    /// `${PLUGIN_ROOT}`。
    pub root: String,
    /// `${PLUGIN_DATA}`。
    pub data: String,
}

impl SandboxPaths {
    /// `workspace_cwd` 是**沙箱里**的工作区根（local = 宿主路径，容器 = 挂载点）。
    #[must_use]
    pub fn new(workspace_cwd: &str, plugin: &str) -> Self {
        let base = format!(
            "{}/{PLUGINS_DIR}/{plugin}",
            workspace_cwd.trim_end_matches('/')
        );
        Self {
            root: format!("{base}/root"),
            data: format!("{base}/data"),
        }
    }

    /// `${SERVER_ROOT}`：有 git 源时落在 `${PLUGIN_DATA}/servers/<key>`，否则就是包根。
    #[must_use]
    pub fn server_root(&self, key: &str, spec: &ServerSandboxSpec) -> String {
        if spec.source.is_some() {
            format!("{}/servers/{key}", self.data)
        } else {
            self.root.clone()
        }
    }

    /// 第 `index` 条 `start` 命令的 pidfile（`start` 的幂等键）。
    ///
    /// **一个 server 可以有多个常驻进程**（`start` 是 argv 的列表），所以 pid 与
    /// 日志都要按序号分开。共用一个的话第二条命令会读到第一条的 pidfile、判成
    /// "已经活着"直接返回成功——那台机器其实只起了一个进程，而且卸载时也只杀得掉
    /// 一个。
    #[must_use]
    pub fn pidfile(&self, key: &str, index: usize) -> String {
        format!("{}/run/{key}.{index}.pid", self.data)
    }

    /// 第 `index` 条 `start` 命令的日志路径。
    #[must_use]
    pub fn logfile(&self, key: &str, index: usize) -> String {
        format!("{}/logs/{key}.{index}.log", self.data)
    }

    /// 幂等指纹文件。
    #[must_use]
    pub fn marker(&self) -> String {
        format!("{}/.provisioned", self.root)
    }

    /// 把 `${PLUGIN_ROOT}` / `${PLUGIN_DATA}` / `${SERVER_ROOT}` 展开成沙箱内路径。
    #[must_use]
    pub fn expand(&self, argv: &[String], server_root: &str) -> Vec<String> {
        argv.iter()
            .map(|arg| {
                arg.replace("${SERVER_ROOT}", server_root)
                    .replace("${PLUGIN_ROOT}", &self.root)
                    .replace("${PLUGIN_DATA}", &self.data)
            })
            .collect()
    }
}

/// 一台 server 的落地终态（落进 `plugins.provisioning` 与安装报告）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServerStatus {
    /// 装好了，`health` 也过了（没配 `health` 时 = `install` 全 0 退出）。
    Installed,
    /// 清单里没有 `sandbox` 块：只是个声明，安装器不碰它。
    Skipped,
    /// `install` / `start` / `health` 任一步失败。
    Failed,
    /// `sandbox.env` 里的 `${vault:NAME}` 在 vault 里没有值：命令就算跑起来也会
    /// 带着一句字面量 `"${vault:NAME}"`，宁可不动它，等用户补凭据。
    BlockedSecrets,
    /// 预算是被 `PROVISION_BUDGET_MS` 用光的（与 `Failed` 分开：可重跑）。
    Timeout,
}

/// 一台 server 的落地报告。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerProvision {
    pub status: ServerStatus,
    /// 人话原因（失败时必填）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// `source.git` 的 URL（装了 git 源时）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// 最后一条 `install` 的退出码。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_exit: Option<i32>,
    /// `health` 通过时的目标（`127.0.0.1:50059`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
    /// 失败时的输出尾巴（已脱敏、≤ [`LOG_TAIL_BYTES`]）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_tail: Option<String>,
    pub duration_ms: u64,
}

impl ServerProvision {
    #[must_use]
    pub fn skipped() -> Self {
        Self {
            status: ServerStatus::Skipped,
            reason: Some("清单没有 sandbox 块，不落地".to_owned()),
            source: None,
            install_exit: None,
            health: None,
            log_tail: None,
            duration_ms: 0,
        }
    }
}

/// 一个插件整体落地的终态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProvisionStatus {
    /// 所有带 `sandbox` 块的 server 都 `installed`。
    Installed,
    /// 至少一台失败 / 超时；其余可能已成功。
    Partial,
    /// 全失败（或全部跳过以外的集合为空以外的情况由 `report` 细看）。
    Failed,
    /// 这个部署没有执行面（或机器起不来）：不写指纹，留着下次重跑。
    SandboxUnavailable,
}

/// 落地报告（`plugins.provisioning`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProvisionReport {
    pub status: ProvisionStatus,
    /// RFC 3339。
    pub provisioned_at: String,
    /// 本次落地对应的整包内容指纹（幂等键）。
    pub content_hash: String,
    /// 沙箱里的插件根（排错用）。
    pub root: String,
    /// 整体失败原因（`sandbox_unavailable` 时必填）；逐台原因在 `servers` 里。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// 逐台终态，键是 `mcpServers` 的 key。
    #[serde(default)]
    pub servers: BTreeMap<String, ServerProvision>,
}

impl ProvisionReport {
    #[must_use]
    pub fn unavailable(content_hash: &str, root: &str, reason: &str) -> Self {
        Self {
            status: ProvisionStatus::SandboxUnavailable,
            provisioned_at: chrono::Utc::now().to_rfc3339(),
            content_hash: content_hash.to_owned(),
            root: root.to_owned(),
            reason: Some(reason.to_owned()),
            servers: BTreeMap::new(),
        }
    }
}

/// 落地目标：沙箱执行面 + 沙箱里的工作区根。
pub struct ProvisionTarget<'a> {
    pub exec: &'a dyn ExecServer,
    /// 沙箱里的工作区根（`${PLUGIN_ROOT}` 的父的父）。
    pub cwd: String,
}

/// 一次落地的输入。
pub struct ProvisionRequest<'a> {
    pub plugin: &'a str,
    pub content_hash: &'a str,
    /// 归一化的插件包树（路径相对包根）。
    pub files: &'a PackageFiles,
    /// `(server key, sandbox 块)`；不含 `sandbox` 块的条目由调用方过滤。
    pub servers: Vec<(String, ServerSandboxSpec)>,
    /// `true` = 忽略指纹重跑。
    pub force: bool,
    /// 已从 vault 解封的凭据值（名 → 明文），供 `sandbox.env` 里的
    /// `${vault:NAME}` 引用。**只在本进程内存里**：不落库、不进报告、不进日志。
    pub secrets: &'a BTreeMap<String, String>,
}

/// 沙箱里的一次 `tools/list` 结果。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DiscoveredTool {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Value,
}

/// 沙箱里发现的服务器身份（`initialize` 的 `serverInfo`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct DiscoveredServer {
    pub name: Option<String>,
    pub version: Option<String>,
}

/// 在沙箱里跑一次 `tools/list` 的结果。
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SandboxDiscovery {
    pub server: DiscoveredServer,
    pub tools: Vec<DiscoveredTool>,
}

/// 发现失败的原因（映射到 `mcp_discovery_snapshots.error_kind`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DiscoveryFailure {
    /// `missing_dependency` / `timeout` / `auth` / `other`。
    pub kind: String,
    pub message: String,
}

/// 落地一个插件：stage → source → install → start → health。
///
/// 幂等：`root/.provisioned` 里的指纹等于 `content_hash` 且 `force = false` ⇒
/// 直接返回上次报告（`status` 保持原值），一次命令都不跑。
///
/// 失败隔离：任何一台 server 失败只污染它自己那一行，其余继续。
///
/// # Errors
///
/// 只在"连插件目录都建不起来"以外的意外（读不了 marker）时返回 `Err`。执行面
/// 不可用会降级成 [`ProvisionStatus::SandboxUnavailable`]，因为这个部署可能只是
/// 没配执行面（本地开发 / OSS 部署），不是这次安装的错。
pub async fn provision(
    target: &ProvisionTarget<'_>,
    request: ProvisionRequest<'_>,
) -> Result<ProvisionReport, String> {
    let ctx = Ctx {
        exec: target.exec,
        cwd: target.cwd.clone(),
        paths: SandboxPaths::new(&target.cwd, request.plugin),
    };

    // 1) 幂等短路。指纹相同 = 同一份包已经在这个沙箱里落地过，重跑只会把
    //    已经装好的 venv / 编译产物再折腾一遍（尤其 git 源要重新 fetch）。
    if !request.force
        && let Some(marker) = read_marker(&ctx).await
        && marker.content_hash == request.content_hash
    {
        return Ok(marker.report);
    }

    // 2) 目录骨架。执行面都没有时到这里就退化成 `sandbox_unavailable`：
    //    `mkdir` 失败几乎只可能是"这个部署没有沙箱"或"机器没起来"。
    if let Err(err) = ensure_dirs(&ctx).await {
        return Ok(ProvisionReport::unavailable(
            request.content_hash,
            &ctx.paths.root,
            &err,
        ));
    }

    // 3) 暂存包树。换版本时先清空 `root`：否则旧版本的文件会留在原地被新版本
    //    的 install 命令读到（`data/` 保留，那是用户的 venv 与模型缓存）。
    if let Err(err) = stage(&ctx, request.files).await {
        return Ok(ProvisionReport::unavailable(
            request.content_hash,
            &ctx.paths.root,
            &format!("暂存插件包失败: {err}"),
        ));
    }

    // 4) 逐台落地。按 key 排序：报告与执行顺序都要可复现。
    //
    // 预算用**绝对截止时间**而不是"还剩多少毫秒"：每条命令前重算余量，整包就不会
    // 因为每台各拿一份新的小预算而超支（上一台花 1750 s、这台两条各 40 s 的
    // install 会各自合规、合起来 1830 s 还报 installed）。
    let mut specs = request.servers;
    specs.sort_by(|left, right| left.0.cmp(&right.0));
    // 清单里已经不存在的 server：把它上次起的进程停掉。不停会一直占着端口，而新
    // 清单已经不指向它了——用户下次装别的东西撞端口时根本查不到是谁占的。
    reap_removed(&ctx, &specs).await;
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_millis(PROVISION_BUDGET_MS);
    let mut servers = BTreeMap::new();
    for (key, spec) in specs {
        if spec.is_empty() {
            servers.insert(key, ServerProvision::skipped());
            continue;
        }
        if std::time::Instant::now() >= deadline {
            servers.insert(
                key,
                ServerProvision {
                    status: ServerStatus::Timeout,
                    reason: Some(format!(
                        "整包安装预算 {}s 已用完，这台留到下次重跑",
                        PROVISION_BUDGET_MS / 1000
                    )),
                    source: spec.source.as_ref().map(|source| redact_url(&source.url)),
                    install_exit: None,
                    health: None,
                    log_tail: None,
                    duration_ms: 0,
                },
            );
            continue;
        }
        servers.insert(
            key.clone(),
            provision_server(&ctx, &key, &spec, deadline, request.force, request.secrets).await,
        );
    }

    let report = ProvisionReport {
        status: overall(&servers),
        provisioned_at: chrono::Utc::now().to_rfc3339(),
        content_hash: request.content_hash.to_owned(),
        root: ctx.paths.root.clone(),
        reason: None,
        servers,
    };
    // 5) 只有真的过了才写指纹：失败的报告也要写，下一次同一个坏包不会无限重装
    //    （用户显式点"重跑"走 `force`）。指纹是 content_hash，失败也记，所以
    //    "同一个坏包"不会每次安装都重来一遍。
    let _ = write_marker(&ctx, &report).await;
    Ok(report)
}

/// 反装：杀掉 pidfile 里的进程，删掉 `${PLUGIN_ROOT}` 与 `${PLUGIN_DATA}`。
///
/// 尽力而为——用户点卸载时 DB 行该删还是要删，这里只是"别把进程和几百兆 venv
/// 留在人家机器上"。pidfile 不存在 / 进程已死都不算错。
///
/// # Errors
///
/// 只有 `exec` 整体不可用（没有执行面）才返回 `Err`，调用方记日志即可。
pub async fn teardown(target: &ProvisionTarget<'_>, plugin: &str) -> Result<(), String> {
    let dir = format!(
        "{}/{}",
        target.cwd.trim_end_matches('/'),
        format_args!("{PLUGINS_DIR}/{plugin}")
    );
    let script = r#"
dir="$1"
if [ -d "$dir/data/run" ]; then
  for f in "$dir/data/run/"*.pid; do
    [ -f "$f" ] || continue
    p=$(cat "$f" 2>/dev/null) || continue
    [ -n "$p" ] || continue
    # `start` 用 setsid 起了新会话，所以 pid 就是进程组号：先按组杀，否则
    # python/node 派生的子进程会留在那里继续占端口，下次 start 就撞车。
    kill -TERM -- "-$p" 2>/dev/null || kill -TERM "$p" 2>/dev/null || true
  done
fi
rm -rf "$dir"
"#;
    let result = target
        .exec
        .exec(ExecRequest {
            command: vec![
                "sh".to_owned(),
                "-c".to_owned(),
                script.to_owned(),
                "sh".to_owned(),
                dir,
            ],
            cwd: Some(target.cwd.clone()),
            env: Vec::new(),
            timeout_ms: 60_000,
            policy: SandboxPolicy::DangerFullAccess,
        })
        .await
        .map_err(|err| format!("拆除沙箱内的插件目录失败: {err}"))?;
    if result.exit_code != 0 {
        return Err(format!(
            "拆除沙箱内的插件目录失败（exit {}）: {}",
            result.exit_code,
            tail_text(&result.stderr, &[])
        ));
    }
    Ok(())
}

/// 在沙箱里跑一次 `tools/list`（stdio 与 http 同一条路径）。
///
/// 前提：调用方已经为该工作区装好了 overlay（`.agents/tools/mcp_client.py` +
/// `mcp_client_config.json`），并且 `server` 就在这份配置里。实现走沙箱内的
/// Python：它正是回合真正调用时用的客户端，控制面直连会给出"控制面能连、
/// 沙箱连不上"的假成功。
///
/// # Errors
///
/// 客户端缺失、配置里没有这个 server、握手 / `tools/list` 失败、超时。
pub async fn discover(
    target: &ProvisionTarget<'_>,
    server: &str,
) -> Result<SandboxDiscovery, DiscoveryFailure> {
    let tools_dir = join_root(&target.cwd, roostbot_mcp_overlay::layout::TOOLS_DIR);
    let script_path = join_root(&target.cwd, ".roostbot/plugins/.discover.py");
    let args = vec![
        python_bin().to_owned(),
        script_path.clone(),
        tools_dir.clone(),
        server.to_owned(),
        ((DISCOVER_TIMEOUT_MS / 1000).saturating_sub(5).max(5)).to_string(),
    ];
    let policy = SandboxPolicy::DangerFullAccess;
    target
        .exec
        .write_file(&script_path, DISCOVER_SCRIPT, &policy)
        .await
        .map_err(|err| DiscoveryFailure {
            kind: "missing_dependency".to_owned(),
            message: format!("写发现脚本失败: {err}"),
        })?;
    let result = target
        .exec
        .exec(ExecRequest {
            command: args,
            cwd: Some(target.cwd.clone()),
            env: Vec::new(),
            timeout_ms: DISCOVER_TIMEOUT_MS,
            policy,
        })
        .await
        .map_err(|err| DiscoveryFailure {
            kind: match err {
                ExecError::Timeout(_) => "timeout",
                ExecError::Unavailable(_) => "missing_dependency",
                _ => "other",
            }
            .to_owned(),
            message: format!("沙箱内 tools/list 无法执行: {err}"),
        })?;
    let payload = result
        .stdout
        .lines()
        .rev()
        .find_map(|line| line.strip_prefix(DISCOVER_MARKER))
        .ok_or_else(|| DiscoveryFailure {
            kind: classify(&result.stderr),
            message: format!(
                "沙箱内 tools/list 没有返回结果（exit {}）: {}",
                result.exit_code,
                tail_text(&result.stderr, &[])
            ),
        })?;
    let parsed: Value = serde_json::from_str(payload).map_err(|err| DiscoveryFailure {
        kind: "other".to_owned(),
        message: format!("沙箱内 tools/list 返回的不是合法 JSON: {err}"),
    })?;
    discovery_from_value(&parsed)
}

/// 发现结果 JSON → [`SandboxDiscovery`]。
fn discovery_from_value(value: &Value) -> Result<SandboxDiscovery, DiscoveryFailure> {
    let tools = value
        .get("tools")
        .and_then(Value::as_array)
        .ok_or_else(|| DiscoveryFailure {
            kind: "other".to_owned(),
            message: "sandbox 发现结果缺少 tools 数组".to_owned(),
        })?
        .iter()
        .filter_map(|tool| {
            let name = tool.get("name")?.as_str()?.to_owned();
            Some(DiscoveredTool {
                name,
                description: tool
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                input_schema: tool
                    .get("input_schema")
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({"type": "object"})),
            })
        })
        .collect();
    Ok(SandboxDiscovery {
        server: DiscoveredServer {
            name: value
                .get("server_name")
                .and_then(Value::as_str)
                .map(str::to_owned),
            version: value
                .get("server_version")
                .and_then(Value::as_str)
                .map(str::to_owned),
        },
        tools,
    })
}

/// 一次落地里反复用到的东西。
struct Ctx<'a> {
    exec: &'a dyn ExecServer,
    cwd: String,
    paths: SandboxPaths,
}

impl Ctx<'_> {
    /// 跑一条命令（argv，不经 shell）。
    async fn run(
        &self,
        argv: Vec<String>,
        cwd: &str,
        env: &BTreeMap<String, String>,
        timeout_ms: u64,
    ) -> Result<ExecResult, ExecError> {
        let mut envs: Vec<(String, String)> = env
            .iter()
            .map(|(key, value)| (key.clone(), value.clone()))
            .collect();
        // 沙箱里的 pip / npm 没有 TTY：不加这些的话进度条会把日志写成上千行 \r。
        if !envs
            .iter()
            .any(|(key, _)| key == "PIP_DISABLE_PIP_VERSION_CHECK")
        {
            envs.push(("PIP_DISABLE_PIP_VERSION_CHECK".to_owned(), "1".to_owned()));
        }
        if !envs.iter().any(|(key, _)| key == "PYTHONUNBUFFERED") {
            envs.push(("PYTHONUNBUFFERED".to_owned(), "1".to_owned()));
        }
        self.exec
            .exec(ExecRequest {
                command: argv,
                cwd: Some(cwd.to_owned()),
                env: envs,
                timeout_ms,
                // 与 `POST …/sandbox/packages` 同口径：装依赖要写工作区之外
                // （venv、npm 全局、cargo 缓存），只读 / 仅工作区可写都装不动。
                policy: SandboxPolicy::DangerFullAccess,
            })
            .await
    }
}

/// 把 `sandbox.env` 里的 `${vault:NAME}` 换成明文。
///
/// 缺失的钥匙**不静默降级**：整台 server 报 `blocked_secrets`。返回的明文只用于
/// 本次 exec 的 env，不写盘、不进日志（报告里的日志尾巴还会按值脱敏）。
fn resolve_env(
    declared: &BTreeMap<String, String>,
    secrets: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, String> {
    let mut missing: Vec<String> = Vec::new();
    let mut out = BTreeMap::new();
    for (key, value) in declared {
        let mut resolved = String::with_capacity(value.len());
        let mut rest = value.as_str();
        while let Some(start) = rest.find("${vault:") {
            let (head, tail) = rest.split_at(start);
            resolved.push_str(head);
            let Some(end) = tail.find('}') else {
                return Err(format!("sandbox.env.{key} 的 ${{vault: 没有闭合"));
            };
            let name = &tail["${vault:".len()..end];
            match secrets.get(name) {
                Some(secret) => resolved.push_str(secret),
                None => missing.push(name.to_owned()),
            }
            rest = &tail[end + 1..];
        }
        resolved.push_str(rest);
        out.insert(key.clone(), resolved);
    }
    if missing.is_empty() {
        Ok(out)
    } else {
        missing.sort();
        Err(format!(
            "缺少凭据 {}：在 vault 里补齐后重跑（这台 server 没有被动过）",
            missing.join(", ")
        ))
    }
}

/// 收集一组 server 的 `sandbox.env` 里引用到的 vault 名（去重、排序）。
#[must_use]
pub fn vault_refs(servers: &[(String, ServerSandboxSpec)]) -> Vec<String> {
    let mut names: BTreeSet<String> = BTreeSet::new();
    for (_, spec) in servers {
        for value in spec.env.values() {
            let mut rest = value.as_str();
            while let Some(start) = rest.find("${vault:") {
                let tail = &rest[start..];
                let Some(end) = tail.find('}') else { break };
                names.insert(tail["${vault:".len()..end].to_owned());
                rest = &tail[end + 1..];
            }
        }
    }
    names.into_iter().collect()
}

async fn ensure_dirs(ctx: &Ctx<'_>) -> Result<(), String> {
    let dirs = [
        ctx.paths.root.clone(),
        format!("{}/servers", ctx.paths.data),
        format!("{}/run", ctx.paths.data),
        format!("{}/logs", ctx.paths.data),
    ];
    let mut argv = vec!["mkdir".to_owned(), "-p".to_owned()];
    argv.extend(dirs);
    let result = ctx
        .run(argv, &ctx.cwd, &BTreeMap::new(), 30_000)
        .await
        .map_err(|err| format!("创建插件目录失败: {err}"))?;
    if result.exit_code != 0 {
        return Err(format!(
            "创建插件目录失败（exit {}）: {}",
            result.exit_code,
            tail_text(&result.stderr, &[])
        ));
    }
    Ok(())
}

/// 把包树写进 `${PLUGIN_ROOT}`。
///
/// 换版本时先 `rm -rf root`：旧版本文件留在原地会被新版本的 install 读到。
/// `data/` 不动——那是 venv、模型缓存这些"重装一次要几分钟"的东西。
async fn stage(ctx: &Ctx<'_>, files: &PackageFiles) -> Result<(), String> {
    let root = ctx.paths.root.clone();
    let clean = ctx
        .run(
            vec![
                "sh".to_owned(),
                "-c".to_owned(),
                format!("rm -rf {} && mkdir -p {}", sh_quote(&root), sh_quote(&root)),
            ],
            &ctx.cwd,
            &BTreeMap::new(),
            60_000,
        )
        .await
        .map_err(|err| format!("清理插件根失败: {err}"))?;
    if clean.exit_code != 0 {
        return Err(format!(
            "清理插件根失败（exit {}）: {}",
            clean.exit_code,
            tail_text(&clean.stderr, &[])
        ));
    }

    let mut created: BTreeSet<String> = BTreeSet::new();
    for (path, bytes) in files {
        // 包里的路径在上游已经归一化过，这里再守一次：任何越界路径直接跳过，
        // 不能靠"上游应该不会"。
        let Some(relative) = safe_relative(path) else {
            continue;
        };
        let dest = join_root(&root, &relative);
        let policy = SandboxPolicy::DangerFullAccess;
        if let Some((parent, _)) = dest.rsplit_once('/')
            && created.insert(parent.to_owned())
        {
            mkdir(ctx, parent).await?;
        }
        if let Ok(text) = std::str::from_utf8(bytes) {
            ctx.exec
                .write_file(&dest, text, &policy)
                .await
                .map_err(|err| format!("写 {relative} 失败: {err}"))?;
            continue;
        }
        // 二进制文件：`write_file` 只吃 `&str`，所以先写 base64 再在沙箱里
        // 解码。用位置参数传路径，避免把用户文件名拼进 shell 语法。
        let staged = format!("{dest}.b64");
        let encoded = {
            use base64::Engine as _;
            base64::engine::general_purpose::STANDARD.encode(bytes)
        };
        ctx.exec
            .write_file(&staged, &encoded, &policy)
            .await
            .map_err(|err| format!("写 {relative}.b64 失败: {err}"))?;
        let decoded = ctx
            .run(
                vec![
                    "sh".to_owned(),
                    "-c".to_owned(),
                    "base64 -d \"$1\" > \"$2\" && rm -f \"$1\"".to_owned(),
                    "sh".to_owned(),
                    staged.clone(),
                    dest.clone(),
                ],
                &ctx.cwd,
                &BTreeMap::new(),
                60_000,
            )
            .await
            .map_err(|err| format!("解码 {relative} 失败: {err}"))?;
        if decoded.exit_code != 0 {
            return Err(format!(
                "解码 {relative} 失败（exit {}）: {}",
                decoded.exit_code,
                tail_text(&decoded.stderr, &[])
            ));
        }
    }
    Ok(())
}

async fn mkdir(ctx: &Ctx<'_>, dir: &str) -> Result<(), String> {
    let result = ctx
        .run(
            vec!["mkdir".to_owned(), "-p".to_owned(), dir.to_owned()],
            &ctx.cwd,
            &BTreeMap::new(),
            30_000,
        )
        .await
        .map_err(|err| format!("创建 {dir} 失败: {err}"))?;
    if result.exit_code != 0 {
        return Err(format!(
            "创建 {dir} 失败（exit {}）: {}",
            result.exit_code,
            tail_text(&result.stderr, &[])
        ));
    }
    Ok(())
}

/// 落地一台 server。返回的永远是报告行，不返回错误。
async fn provision_server(
    ctx: &Ctx<'_>,
    key: &str,
    spec: &ServerSandboxSpec,
    deadline: std::time::Instant,
    force: bool,
    request_secrets: &BTreeMap<String, String>,
) -> ServerProvision {
    let started = std::time::Instant::now();
    let server_root = ctx.paths.server_root(key, spec);
    let mut entry = ServerProvision {
        status: ServerStatus::Installed,
        reason: None,
        // **报告里不留带凭据的 URL。** `https://user:token@host/repo` 这种私有源
        // 很常见，而报告会进 `plugins.provisioning`（落库、进 API 响应），等于把
        // 凭据写到另一个地方。userinfo 一律抹成 `***`。
        source: spec.source.as_ref().map(|source| redact_url(&source.url)),
        install_exit: None,
        health: None,
        log_tail: None,
        duration_ms: 0,
    };
    // `${vault:NAME}` → 明文。缺任何一把钥匙就整台不动：带着字面量
    // `"${vault:NAME}"` 去 pip / 服务里跑，比不跑更难查。
    let env = match resolve_env(&spec.env, request_secrets) {
        Ok(env) => env,
        Err(reason) => {
            entry.status = ServerStatus::BlockedSecrets;
            entry.reason = Some(reason);
            entry.duration_ms = started.elapsed().as_millis() as u64;
            return entry;
        }
    };
    // 脱敏用的秘密值：声明里引用到的（不论解出来没有）都要抹。
    let secrets = secret_values(&env, spec);

    // 每一步之前都重新算余量：传一个"总预算"快照进去的话，前面几台各花掉
    // 大半预算、最后一台又各自拿到一份新的 50 s，"整包不超过 1800 s"就不成立。
    let remaining = || {
        deadline
            .saturating_duration_since(std::time::Instant::now())
            .as_millis() as u64
    };

    // git 源
    if let Some(source) = &spec.source
        && let Err(reason) = sync_source(ctx, &server_root, source, remaining()).await
    {
        entry.status = ServerStatus::Failed;
        entry.reason = Some(reason);
        entry.duration_ms = started.elapsed().as_millis() as u64;
        return entry;
    }

    // install：顺序执行，第一条非 0 就停（后面的命令基本都依赖前一条的产物）。
    for argv in &spec.install {
        let left = remaining();
        if left == 0 {
            entry.status = ServerStatus::Timeout;
            entry.reason = Some(format!(
                "整包安装预算 {}s 已用完，这台留到下次重跑",
                PROVISION_BUDGET_MS / 1000
            ));
            entry.duration_ms = started.elapsed().as_millis() as u64;
            return entry;
        }
        let argv = ctx.paths.expand(argv, &server_root);
        let timeout = left.min(INSTALL_TIMEOUT_MS);
        match ctx.run(argv, &server_root, &env, timeout).await {
            Ok(result) if result.exit_code == 0 => {
                entry.install_exit = Some(0);
            }
            Ok(result) => {
                entry.status = ServerStatus::Failed;
                entry.install_exit = Some(result.exit_code);
                entry.reason = Some(format!("install 命令退出码 {}", result.exit_code));
                entry.log_tail = Some(tail_text(
                    &format!("{}\n{}", result.stdout, result.stderr),
                    &secrets,
                ));
                entry.duration_ms = started.elapsed().as_millis() as u64;
                return entry;
            }
            Err(ExecError::Timeout(_)) => {
                entry.status = ServerStatus::Timeout;
                entry.reason = Some(format!("install 命令超时（{timeout} ms）"));
                entry.duration_ms = started.elapsed().as_millis() as u64;
                return entry;
            }
            Err(err) => {
                entry.status = ServerStatus::Failed;
                entry.reason = Some(format!("install 命令无法执行: {err}"));
                entry.duration_ms = started.elapsed().as_millis() as u64;
                return entry;
            }
        }
    }

    // start：每条命令一个 pidfile / 日志（`start` 是列表，一个 server 可以有多个
    // 常驻进程）。`force`（更新、显式重跑）会先停旧的再起新的：旧进程跑的是上一版
    // 的参数与目录，留着它等于"报告新版本、实际旧进程"。
    for (index, argv) in spec.start.iter().enumerate() {
        let argv = ctx.paths.expand(argv, &server_root);
        if let Err(reason) =
            start_detached(ctx, key, index, &argv, &server_root, &env, force, &secrets).await
        {
            entry.status = ServerStatus::Failed;
            entry.reason = Some(reason);
            entry.duration_ms = started.elapsed().as_millis() as u64;
            return entry;
        }
    }

    // health：探活。没配就当 install 成功即完成（有些 stdio server 由客户端按需
    // 拉起，根本没有可以探的端口）。
    if let Some(health) = &spec.health {
        match wait_health(ctx, health).await {
            Ok(target) => entry.health = Some(target),
            Err(reason) => {
                entry.status = ServerStatus::Failed;
                entry.reason = Some(reason);
                entry.log_tail = read_log_tail(ctx, key, &secrets).await;
                entry.duration_ms = started.elapsed().as_millis() as u64;
                return entry;
            }
        }
    }

    entry.duration_ms = started.elapsed().as_millis() as u64;
    entry
}

/// git clone / fetch + reset（幂等，且**不** `clean -fdx`：那会删掉 `${SERVER_ROOT}`
/// 里 install 建出来的 venv）。
async fn sync_source(
    ctx: &Ctx<'_>,
    server_root: &str,
    source: &GitSource,
    budget_ms: u64,
) -> Result<(), String> {
    validate_git_url(&source.url)?;
    // `--depth 1` + `fetch <rev>` 同时覆盖分支 / tag / commit：`clone --branch`
    // 对裸 SHA 不成立，而插件作者经常钉 SHA。
    let script = r#"
set -e
repo="$1"; url="$2"; rev="$3"
if [ -d "$repo/.git" ]; then
  git -C "$repo" remote set-url origin "$url"
  git -C "$repo" fetch --depth 1 origin "${rev:-HEAD}"
  git -C "$repo" reset --hard FETCH_HEAD
else
  mkdir -p "$(dirname "$repo")"
  git clone --depth 1 "$url" "$repo"
  if [ -n "$rev" ]; then
    git -C "$repo" fetch --depth 1 origin "$rev"
    git -C "$repo" reset --hard FETCH_HEAD
  fi
fi
git -C "$repo" rev-parse HEAD
"#;
    let argv = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        script.to_owned(),
        "sh".to_owned(),
        server_root.to_owned(),
        source.url.clone(),
        source.rev.clone().unwrap_or_default(),
    ];
    let result = ctx
        .run(
            argv,
            &ctx.cwd,
            &BTreeMap::new(),
            budget_ms.min(INSTALL_TIMEOUT_MS),
        )
        .await
        .map_err(|err| format!("拉取 {} 失败: {err}", source.url))?;
    if result.exit_code != 0 {
        return Err(format!(
            "拉取 {} 失败（exit {}）: {}",
            source.url,
            result.exit_code,
            tail_text(&result.stderr, &[])
        ));
    }
    Ok(())
}

/// 后台拉起常驻进程。
///
/// 用一段固定的启动脚本 + 位置参数，而不是把 argv 拼成字符串：包作者写的参数里
/// 出现引号 / 空格 / `$` 时，拼字符串会被 shell 重新解释（那是命令注入）。
async fn start_detached(
    ctx: &Ctx<'_>,
    key: &str,
    index: usize,
    argv: &[String],
    cwd: &str,
    env: &BTreeMap<String, String>,
    restart: bool,
    secrets: &[String],
) -> Result<(), String> {
    let pidfile = ctx.paths.pidfile(key, index);
    let logfile = ctx.paths.logfile(key, index);
    // 幂等：pidfile 指向的进程还活着 ⇒ 不重启（重装插件不该打断正在跑的服务）。
    // `restart` 时反过来：先按进程组停掉旧的再起。**更新版本必须重启**——旧进程
    // 还跑在上一版的参数上，`stage` 甚至已经把它的 ${PLUGIN_ROOT} 换掉了；不重启
    // 会出现"报告写了新指纹 installed，跑的却是旧进程"，健康检查也照样过。
    if restart {
        stop_pidfile(ctx, &pidfile).await;
    } else if is_alive(ctx, &pidfile).await {
        return Ok(());
    }
    let script = format!("{}/{}", ctx.paths.data, START_SCRIPT_REL);
    ctx.exec
        .write_file(&script, START_SCRIPT, &SandboxPolicy::DangerFullAccess)
        .await
        .map_err(|err| format!("写启动脚本失败: {err}"))?;
    let mut command = vec![
        "sh".to_owned(),
        script,
        cwd.to_owned(),
        logfile.clone(),
        pidfile.clone(),
    ];
    command.extend(argv.iter().cloned());
    let result = ctx
        .run(command, &ctx.cwd, env, 60_000)
        .await
        .map_err(|err| format!("启动失败: {err}"))?;
    if result.exit_code != 0 {
        return Err(format!(
            "启动失败（exit {}）: {}",
            result.exit_code,
            tail_text(&result.stderr, secrets)
        ));
    }
    // 启动脚本只负责 fork + 写 pid，`$!` 在子进程已经死了之后照样能写进去。
    // 等一小会儿再问一次：入口不存在 / 缺参数时进程会立刻退出，这时必须报
    // `failed`，不能报 `installed`（否则用户看到的是"装好了"、工具面里是空的）。
    for _ in 0..START_SETTLE_CHECKS {
        tokio::time::sleep(START_SETTLE_INTERVAL).await;
        if is_alive(ctx, &pidfile).await {
            return Ok(());
        }
    }
    Err(format!(
        "启动后进程立刻退出了（{}），看日志：{logfile}{}",
        argv.first().cloned().unwrap_or_default(),
        match read_log_tail(ctx, key, secrets).await {
            Some(tail) if !tail.is_empty() => format!("\n{tail}"),
            _ => String::new(),
        }
    ))
}

/// 停掉清单里已经没有的 server 的常驻进程。
///
/// 只在"换了版本、某台被删掉"时有活干；全新安装时 `data/run` 是空的，一次
/// `sh` 就返回。名字从 pidfile 的 `<key>.<n>.pid` 里切出来，和本次要装的 key
/// 集合比对——保留的那些一根手指都不碰（重装不该打断正在跑的服务）。
async fn reap_removed(ctx: &Ctx<'_>, specs: &[(String, ServerSandboxSpec)]) {
    // 保留集合是 **(key, index) 对**，不是 server key：`news` 从两条 `start`
    // 改成一条时，`news.1.pid` 对应的进程在新清单里已经不存在了，只按 key 比对会
    // 把它一直留着——接着占端口、占内存，而没有任何东西指向它。
    let mut keep = String::new();
    for (key, spec) in specs {
        for index in 0..spec.start.len() {
            keep.push_str(key);
            keep.push('.');
            keep.push_str(&index.to_string());
            keep.push('\n');
        }
    }
    let run_dir = format!("{}/run", ctx.paths.data);
    let _ = ctx
        .run(
            vec![
                "sh".to_owned(),
                "-c".to_owned(),
                "keep=\"$2\"; for f in \"$1\"/*.pid; do [ -f \"$f\" ] || continue; \
                 base=$(basename \"$f\" .pid); \
                 case \"\n$keep\" in *\"\n$base\n\"*) continue;; esac; \
                 p=$(cat \"$f\" 2>/dev/null); \
                 [ -n \"$p\" ] && { kill -TERM -- \"-$p\" 2>/dev/null || kill -TERM \"$p\" 2>/dev/null || true; }; \
                 rm -f \"$f\"; done; true"
                    .to_owned(),
                "sh".to_owned(),
                run_dir,
                keep,
            ],
            &ctx.cwd,
            &BTreeMap::new(),
            60_000,
        )
        .await;
}

/// pidfile 指向的进程是否还活着。
async fn is_alive(ctx: &Ctx<'_>, pidfile: &str) -> bool {
    ctx.run(
        vec![
            "sh".to_owned(),
            "-c".to_owned(),
            "p=$(cat \"$1\" 2>/dev/null) || exit 1; [ -n \"$p\" ] || exit 1; kill -0 \"$p\" 2>/dev/null"
                .to_owned(),
            "sh".to_owned(),
            pidfile.to_owned(),
        ],
        &ctx.cwd,
        &BTreeMap::new(),
        15_000,
    )
    .await
    .map(|result| result.exit_code == 0)
    .unwrap_or(false)
}

/// 按**进程组**停掉 pidfile 记的那个进程。
///
/// `start` 用 `setsid` 起，所以 pid 就是 pgid；只 `kill` leader 会把子进程留在
/// 原地继续占端口。`sh` 里 `kill -TERM -- -$p` 失败（不是组长）时退回单 pid。
async fn stop_pidfile(ctx: &Ctx<'_>, pidfile: &str) {
    let _ = ctx
        .run(
            vec![
                "sh".to_owned(),
                "-c".to_owned(),
                "p=$(cat \"$1\" 2>/dev/null) || exit 0; [ -n \"$p\" ] || exit 0; \
                 kill -TERM -- \"-$p\" 2>/dev/null || kill -TERM \"$p\" 2>/dev/null || true; \
                 rm -f \"$1\""
                    .to_owned(),
                "sh".to_owned(),
                pidfile.to_owned(),
            ],
            &ctx.cwd,
            &BTreeMap::new(),
            30_000,
        )
        .await;
}

async fn wait_health(ctx: &Ctx<'_>, health: &HealthProbe) -> Result<String, String> {
    let Some(target) = health.target() else {
        return Err("health 既没有 tcp 也没有 http".to_owned());
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(health.timeout_s);
    loop {
        match probe_once(ctx, health).await {
            Ok(ready) => return Ok(ready),
            Err(last) => {
                // 先探后判：第一次探测在 deadline 之前跑，超时后才带着"最后一次
                // 怎样"退出，用户能直接看出是端口没起、还是路径写错。
                if std::time::Instant::now() >= deadline {
                    return Err(format!(
                        "{} 在 {}s 内没有就绪，最后一次: {last}",
                        target, health.timeout_s
                    ));
                }
                tokio::time::sleep(std::time::Duration::from_secs(health.interval_s)).await;
            }
        }
    }
}

/// 探一次活：`Ok(目标)` = 就绪，`Err(说明)` = 还没就绪。
async fn probe_once(ctx: &Ctx<'_>, health: &HealthProbe) -> Result<String, String> {
    let (probe, target) = match (&health.tcp, &health.http) {
        (Some(address), _) => (tcp_probe(address), address.clone()),
        (_, Some(url)) => (http_probe(url), url.clone()),
        _ => return Err("health 既没有 tcp 也没有 http".to_owned()),
    };
    let timeout = (health.interval_s * 1000).saturating_add(5_000);
    match ctx.run(probe, &ctx.cwd, &BTreeMap::new(), timeout).await {
        Ok(result) if result.exit_code == 0 => Ok(target),
        Ok(result) => Err(format!(
            "exit {}: {}",
            result.exit_code,
            tail_text(&format!("{}{}", result.stdout, result.stderr), &[])
        )),
        Err(err) => Err(format!("探活无法执行: {err}")),
    }
}

fn tcp_probe(address: &str) -> Vec<String> {
    // 用 bash 的 `/dev/tcp`：沙箱镜像是 Ubuntu，bash 必有；比 nc 少一个依赖。
    // `$1` 走位置参数，地址里的 `:` 不会被当成 shell 语法。
    vec![
        "bash".to_owned(),
        "-c".to_owned(),
        "exec 3<>/dev/tcp/\"${1%:*}\"/\"${1##*:}\"".to_owned(),
        "bash".to_owned(),
        address.to_owned(),
    ]
}

fn http_probe(url: &str) -> Vec<String> {
    vec![
        "curl".to_owned(),
        "-fsS".to_owned(),
        "--max-time".to_owned(),
        "5".to_owned(),
        "-o".to_owned(),
        "/dev/null".to_owned(),
        url.to_owned(),
    ]
}

async fn read_marker(ctx: &Ctx<'_>) -> Option<MarkerFile> {
    let text = ctx
        .exec
        .read_file(&ctx.paths.marker(), &SandboxPolicy::DangerFullAccess)
        .await
        .ok()?;
    serde_json::from_str(&text).ok()
}

async fn write_marker(ctx: &Ctx<'_>, report: &ProvisionReport) -> Result<(), String> {
    let marker = MarkerFile {
        content_hash: report.content_hash.clone(),
        report: report.clone(),
    };
    let body = serde_json::to_string_pretty(&marker).map_err(|err| err.to_string())?;
    ctx.exec
        .write_file(&ctx.paths.marker(), &body, &SandboxPolicy::DangerFullAccess)
        .await
        .map_err(|err| format!("写 .provisioned 失败: {err}"))
}

/// 读某台 server 的日志尾巴。
///
/// 一个 server 可能有多个常驻进程（`logs/<key>.<n>.log`），所以这里把同前缀的
/// 全部拼起来——出问题时真正有信息量的往往不是第 0 个进程的日志。
async fn read_log_tail(ctx: &Ctx<'_>, key: &str, secrets: &[String]) -> Option<String> {
    let logs_dir = format!("{}/logs", ctx.paths.data);
    let prefix = format!("{key}.");
    let result = ctx
        .run(
            vec![
                "sh".to_owned(),
                "-c".to_owned(),
                "for f in \"$1\"/\"$2\"*.log; do [ -f \"$f\" ] && { echo \"== $f\"; \
                 tail -c 2048 \"$f\"; echo; }; done"
                    .to_owned(),
                "sh".to_owned(),
                logs_dir,
                prefix,
            ],
            &ctx.cwd,
            &BTreeMap::new(),
            30_000,
        )
        .await
        .ok()?;
    let text = result.stdout;
    let tail = tail_text(&text, secrets);
    (!tail.is_empty()).then_some(tail)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct MarkerFile {
    content_hash: String,
    report: ProvisionReport,
}

/// 报告整体终态。
fn overall(servers: &BTreeMap<String, ServerProvision>) -> ProvisionStatus {
    if servers.is_empty() {
        // 一台都不需要落地（清单里没有 `sandbox` 块）：不算失败。
        return ProvisionStatus::Installed;
    }
    let installed = servers
        .values()
        .filter(|entry| entry.status == ServerStatus::Installed)
        .count();
    let clean = servers.values().all(|entry| {
        matches!(
            entry.status,
            ServerStatus::Installed | ServerStatus::Skipped
        )
    });
    if clean {
        ProvisionStatus::Installed
    } else if installed > 0 {
        ProvisionStatus::Partial
    } else {
        ProvisionStatus::Failed
    }
}

/// 包里的相对路径：拒绝绝对路径与任何 `..` 段。
fn safe_relative(path: &str) -> Option<String> {
    let trimmed = path.trim().trim_start_matches("./");
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.contains('\\') {
        return None;
    }
    if trimmed
        .split('/')
        .any(|segment| segment.is_empty() || segment == "." || segment == "..")
    {
        return None;
    }
    Some(trimmed.to_owned())
}

fn join_root(base: &str, relative: &str) -> String {
    let base = base.trim_end_matches('/');
    let relative = relative.trim_start_matches('/');
    if relative.is_empty() {
        base.to_owned()
    } else {
        format!("{base}/{relative}")
    }
}

fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

fn validate_git_url(url: &str) -> Result<(), String> {
    if url.starts_with("https://") || url.starts_with("ssh://") || url.starts_with("git@") {
        Ok(())
    } else {
        Err(format!(
            "sandbox.source.git 只接受 https:// / ssh:// / git@ 形式，收到 {url:?}"
        ))
    }
}

/// 注入进沙箱进程的秘密值（报告里的日志要按它们脱敏）。
///
/// 判据是**变量名像密钥且值有实质长度**：把 `PYTHONUNBUFFERED=1` 这类普通变量
/// 也当秘密去 replace，会把日志里的数字全打成 `[secret]`。
/// 够长、够像凭据的阈值。低于这个长度的值不参与脱敏替换。
const MIN_SECRET_CHARS: usize = 6;

fn secret_values(env: &BTreeMap<String, String>, spec: &ServerSandboxSpec) -> Vec<String> {
    let mut values: Vec<String> = env
        .iter()
        .filter(|(key, value)| is_secret_key(key) && value.chars().count() >= MIN_SECRET_CHARS)
        .map(|(_, value)| value.clone())
        .collect();
    // 声明里还是 `${vault:...}` 占位的（没解出来）不用抹，解出来的已经在上面的
    // `env` 里了。
    let _ = spec;
    values.sort();
    values.dedup();
    values
}

fn is_secret_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    ["TOKEN", "KEY", "SECRET", "PASSWORD", "PASSWD", "CREDENTIAL"]
        .iter()
        .any(|needle| upper.contains(needle))
}

/// 日志尾巴：截到 [`LOG_TAIL_BYTES`]，并抹掉已知秘密值。
fn tail_text(text: &str, secrets: &[String]) -> String {
    // **先脱敏，再截断。** 反过来的话，一个密钥如果正好被切在日志尾巴的边界上，
    // 留下的是它的前半截——那仍然是一条可用的线索，而脱敏已经"做过了"。
    let mut redacted = text.replace('\r', "\n");
    for secret in secrets {
        // 太短的值（`1`、`on`、`true`）当密钥替换会把日志打得面目全非，而且
        // 它们也不可能是真凭据。门槛与 `secret_values` 保持一致。
        if secret.chars().count() >= MIN_SECRET_CHARS {
            redacted = redacted.replace(secret.as_str(), "[secret]");
        }
    }
    let chars: Vec<char> = redacted.chars().collect();
    let kept: String = if chars.len() > LOG_TAIL_BYTES {
        chars[chars.len() - LOG_TAIL_BYTES..].iter().collect()
    } else {
        redacted
    };
    kept.trim().to_owned()
}

/// 抹掉 URL 里的 userinfo（`https://user:token@host/repo` → `https://***@host/repo`）。
///
/// 私有源把凭据直接写在 URL 里很常见，而这些字符串会进落库的落地报告与日志。
fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_owned();
    };
    let Some((userinfo, host)) = rest.split_once('@') else {
        return url.to_owned();
    };
    // 只有 userinfo 里带 `:` 或整段像凭据时才抹（`git@github.com:` 这类 SSH 写法
    // 是用户名而不是密码，抹了反而看不出是哪个账号拉的）。
    if userinfo.contains(':') || userinfo.len() > 32 {
        format!("{scheme}://***@{host}")
    } else {
        url.to_owned()
    }
}

/// 沙箱里没有结果时，从 stderr 猜一个 `error_kind`（对齐 store 的枚举取值）。
fn classify(stderr: &str) -> String {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("no module named") || lower.contains("command not found") {
        "missing_dependency".to_owned()
    } else if lower.contains("timed out") || lower.contains("timeout") {
        "timeout".to_owned()
    } else if lower.contains("unauthorized") || lower.contains("401") || lower.contains("403") {
        "credentials".to_owned()
    } else if lower.contains("connection refused") || lower.contains("connect") {
        "network".to_owned()
    } else if lower.contains("jsonrpc") || lower.contains("protocol") {
        "protocol".to_owned()
    } else {
        "other".to_owned()
    }
}

fn python_bin() -> &'static str {
    "python3"
}

/// 启动脚本：`sh <script> <cwd> <log> <pidfile> <argv…>`。
///
/// `setsid nohup` 让服务脱离本次 `exec` 的会话：`docker exec` 返回后子进程不会
/// 跟着被回收（daytona 的 SSH 也一样）。argv 全是位置参数，shell 不再做分词。
const START_SCRIPT_REL: &str = "run/.start.sh";

/// 启动脚本本体：`sh <script> <cwd> <log> <pidfile> <argv…>`。
///
/// `setsid nohup` 让服务脱离本次 `exec` 的会话：`docker exec` 返回后子进程不会
/// 跟着被回收（daytona 的 SSH 同理）。argv 全部走位置参数，shell 不再分词——
/// 包作者的参数里有引号 / `$` 时也不会被重新解释。
const START_SCRIPT: &str = r#"cwd="$1"
log="$2"
pid="$3"
shift 3
cd "$cwd" || exit 1
mkdir -p "$(dirname "$log")" "$(dirname "$pid")"
setsid nohup "$@" >>"$log" 2>&1 </dev/null &
echo $! >"$pid"
"#;

/// 发现脚本在 stdout 最后一行打的记号。公开是给契约测试用的：假执行面要能
/// 造出"真脚本"的输出，而不是让测试自己猜一个字符串。
pub const DISCOVER_MARKER: &str = "__ROOSTBOT_TOOLS__";

/// `start` 之后隔多久确认一次子进程还在（以及确认几次）。
///
/// 启动脚本是"fork 完就返回"，父 shell 不会等子进程——入口不存在时 `$!` 照样
/// 写得进去，进程却已经死了。等一小会儿再看一眼，能把"起来就退出"变成
/// `failed` 而不是假的 `installed`。三次 × 500 ms 足够覆盖解释器启动崩溃。
const START_SETTLE_CHECKS: usize = 3;
const START_SETTLE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// 沙箱内的 `tools/list` 驱动脚本。
///
/// 只在沙箱里跑，用回合真正会用的那个客户端（`.agents/tools/mcp_client.py`）：
/// 控制面直连 http 会给出"控制面能连、沙箱连不上"的假成功。
const DISCOVER_SCRIPT: &str = r#"import json, os, sys

tools_dir, server, timeout = sys.argv[1], sys.argv[2], float(sys.argv[3])
workspace = os.path.dirname(os.path.dirname(os.path.abspath(tools_dir)))
sys.path.insert(0, tools_dir)
os.environ.setdefault(
    "ROOSTBOT_MCP_CONFIG", os.path.join(tools_dir, "mcp_client_config.json")
)
try:
    import mcp_client
except Exception as err:  # noqa: BLE001 - 客户端缺失要如实报，不能静默成功
    sys.stderr.write("import mcp_client failed: %r\n" % (err,))
    raise SystemExit(3)

try:
    tools = mcp_client.list_tools(server, timeout)
except Exception as err:  # noqa: BLE001
    sys.stderr.write("list_tools failed: %r\n" % (err,))
    raise SystemExit(4)
finally:
    try:
        mcp_client.close_all()
    except Exception:  # noqa: BLE001
        pass

payload = {"workspace": workspace, "tools": []}
for tool in tools:
    payload["tools"].append(
        {
            "name": str(tool.get("name") or ""),
            "description": tool.get("description"),
            "input_schema": tool.get("inputSchema")
            or tool.get("input_schema")
            or {"type": "object"},
        }
    )
sys.stdout.write("\n__ROOSTBOT_TOOLS__" + json.dumps(payload, ensure_ascii=False) + "\n")
"#;

#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_ports::{ExecError, ExecResult, FileInfo};
    use std::sync::Mutex;

    /// 假沙箱：记录每条命令，按"命令里出现的关键字"给出预设结果。
    #[derive(Debug)]
    struct FakeSandbox {
        state: Mutex<FakeState>,
    }

    #[derive(Debug, Default)]
    struct FakeState {
        files: BTreeMap<String, String>,
        commands: Vec<Vec<String>>,
        /// (关键字, 退出码)；命中第一条即用，未命中 = 0。
        exits: Vec<(String, i32)>,
        /// 探活成功前要失败几次（模拟"刚启动还没就绪"）。
        health_misses: usize,
        /// `exec` 整体不可用（没有执行面的部署）。
        unavailable: bool,
    }

    impl FakeSandbox {
        fn new() -> Self {
            Self {
                state: Mutex::new(FakeState::default()),
            }
        }

        fn with_exit(self, needle: &str, code: i32) -> Self {
            self.state
                .lock()
                .unwrap()
                .exits
                .push((needle.to_owned(), code));
            self
        }

        fn with_unavailable(self) -> Self {
            self.state.lock().unwrap().unavailable = true;
            self
        }

        fn commands(&self) -> Vec<Vec<String>> {
            self.state.lock().unwrap().commands.clone()
        }

        /// 只看这一段之后发出的命令（force 重跑要区分"这次发了什么"）。
        fn reset_commands(&self) {
            self.state.lock().unwrap().commands.clear();
        }

        fn files(&self) -> BTreeMap<String, String> {
            self.state.lock().unwrap().files.clone()
        }

        fn file(&self, path: &str) -> Option<String> {
            self.state.lock().unwrap().files.get(path).cloned()
        }

        fn write(&self, path: &str, body: &str) {
            self.state
                .lock()
                .unwrap()
                .files
                .insert(path.to_owned(), body.to_owned());
        }
    }

    #[async_trait::async_trait]
    impl ExecServer for FakeSandbox {
        async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
            let mut state = self.state.lock().unwrap();
            if state.unavailable {
                return Err(ExecError::Unavailable("没有执行面".to_owned()));
            }
            state.commands.push(request.command.clone());
            let joined = request.command.join(" ");
            let mut exit = 0;
            for (needle, code) in &state.exits {
                if joined.contains(needle.as_str()) {
                    exit = *code;
                    break;
                }
            }
            // 启动脚本：真脚本是 `setsid nohup "$@" ... &; echo $! >"$pid"`。假的
            // 这里只做它**可观察的后果**——把 pidfile 写出来，否则后面的
            // "起来之后确认还活着"必然判死，测试也就测不到真实路径。
            // 参数顺序见 `START_SCRIPT` 的调用点：sh <script> <cwd> <log> <pid> ..。
            if joined.contains(START_SCRIPT_REL)
                && let Some(pidfile) = request.command.get(4)
            {
                state.files.insert(pidfile.clone(), "4242".to_owned());
            }
            // 幂等探活：真脚本先 `cat "$1"`（pidfile）再 `kill -0`。假文件系统
            // 里有这个 pidfile 就当进程活着——不然默认 exit 0 会让第一次启动
            // 就被"已经活着"短路掉，测的就不是要测的东西了。
            if joined.contains("kill -0") {
                let pidfile = request.command.last().cloned().unwrap_or_default();
                exit = i32::from(!state.files.contains_key(&pidfile));
            }
            // 停旧进程：真脚本会 `rm -f "$1"`，假的跟着删，免得"停过了还活着"。
            if joined.contains("kill -TERM")
                && let Some(pidfile) = request.command.last().cloned()
            {
                state.files.remove(&pidfile);
            }
            // 探活：`exec 3<>/dev/tcp/...` 命中；前 N 次失败模拟启动中。
            if (joined.contains("/dev/tcp/") || joined.contains("curl -fsS"))
                && state.health_misses > 0
            {
                state.health_misses -= 1;
                exit = 1;
            }
            Ok(ExecResult {
                exit_code: exit,
                stdout: String::new(),
                stderr: if exit != 0 {
                    "boom".to_owned()
                } else {
                    String::new()
                },
                duration_ms: 1,
                denial: None,
            })
        }

        async fn read_file(
            &self,
            path: &str,
            _policy: &SandboxPolicy,
        ) -> Result<String, ExecError> {
            self.state
                .lock()
                .unwrap()
                .files
                .get(path)
                .cloned()
                .ok_or_else(|| ExecError::Unavailable(format!("没有 {path}")))
        }

        async fn write_file(
            &self,
            path: &str,
            contents: &str,
            _policy: &SandboxPolicy,
        ) -> Result<(), ExecError> {
            self.write(path, contents);
            Ok(())
        }

        async fn list(&self, _path: &str) -> Result<Vec<FileInfo>, ExecError> {
            Ok(Vec::new())
        }
    }

    fn spec(install: Vec<Vec<&str>>, start: Vec<Vec<&str>>) -> ServerSandboxSpec {
        ServerSandboxSpec {
            source: None,
            install: install
                .into_iter()
                .map(|argv| argv.into_iter().map(str::to_owned).collect())
                .collect(),
            start: start
                .into_iter()
                .map(|argv| argv.into_iter().map(str::to_owned).collect())
                .collect(),
            health: None,
            env: BTreeMap::new(),
        }
    }

    fn target(exec: &FakeSandbox) -> ProvisionTarget<'_> {
        ProvisionTarget {
            exec,
            cwd: "/ws".to_owned(),
        }
    }

    fn files(entries: &[(&str, &str)]) -> PackageFiles {
        entries
            .iter()
            .map(|(path, body)| ((*path).to_owned(), body.as_bytes().to_vec()))
            .collect()
    }

    #[test]
    fn parse_rejects_bad_shapes() {
        assert!(ServerSandboxSpec::parse(None).unwrap().is_none());
        assert!(
            ServerSandboxSpec::parse(Some(&serde_json::json!("nope"))).is_err(),
            "sandbox 必须是对象"
        );
        assert!(
            ServerSandboxSpec::parse(Some(&serde_json::json!({"install": ["pip install x"]})))
                .is_err(),
            "install 必须是二维数组，不是字符串数组"
        );
        assert!(
            ServerSandboxSpec::parse(Some(
                &serde_json::json!({"health": {"tcp": "a:1", "http": "http://a"}})
            ))
            .is_err(),
            "tcp / http 只能二选一"
        );
        assert!(
            ServerSandboxSpec::parse(Some(&serde_json::json!({"source": {"git": ""}}))).is_err()
        );
    }

    #[test]
    fn parse_fills_health_defaults_and_clamps() {
        let spec = ServerSandboxSpec::parse(Some(&serde_json::json!({
            "install": [["python3", "-c", "pass"]],
            "health": {"tcp": "127.0.0.1:50059", "timeout_s": 99999},
        })))
        .unwrap()
        .unwrap();
        let health = spec.health.unwrap();
        assert_eq!(health.timeout_s, HEALTH_TIMEOUT_MAX_S, "超时按上限夹住");
        assert_eq!(health.interval_s, HEALTH_INTERVAL_S);
        assert_eq!(health.target(), Some("127.0.0.1:50059"));
    }

    #[test]
    fn paths_expand_the_three_variables() {
        let paths = SandboxPaths::new("/ws/", "quant-mcp");
        assert_eq!(paths.root, "/ws/.roostbot/plugins/quant-mcp/root");
        assert_eq!(paths.data, "/ws/.roostbot/plugins/quant-mcp/data");
        assert_eq!(
            paths.pidfile("news", 0),
            "/ws/.roostbot/plugins/quant-mcp/data/run/news.0.pid"
        );
        let git = ServerSandboxSpec {
            source: Some(GitSource {
                url: "https://github.com/JingxuanC/news-mcp".to_owned(),
                rev: None,
            }),
            ..Default::default()
        };
        assert_eq!(
            paths.server_root("news", &git),
            "/ws/.roostbot/plugins/quant-mcp/data/servers/news"
        );
        let inline = ServerSandboxSpec::default();
        assert_eq!(
            paths.server_root("news", &inline),
            "/ws/.roostbot/plugins/quant-mcp/root"
        );
        let argv = vec![
            "${SERVER_ROOT}/.venv/bin/python".to_owned(),
            "${PLUGIN_DATA}/logs/x".to_owned(),
        ];
        assert_eq!(
            paths.expand(&argv, "/srv"),
            vec![
                "/srv/.venv/bin/python",
                "/ws/.roostbot/plugins/quant-mcp/data/logs/x"
            ]
        );
    }

    #[test]
    fn safe_relative_rejects_escapes() {
        assert_eq!(
            safe_relative("servers/news/server.py").as_deref(),
            Some("servers/news/server.py")
        );
        assert!(safe_relative("../etc/passwd").is_none());
        assert!(safe_relative("/etc/passwd").is_none());
        assert!(safe_relative("a/../../b").is_none());
        assert!(safe_relative("").is_none());
    }

    #[tokio::test]
    async fn stages_files_and_runs_install_in_server_root() {
        let no_secrets = BTreeMap::new();
        let sandbox = FakeSandbox::new();
        let report = provision(
            &target(&sandbox),
            ProvisionRequest {
                plugin: "demo",
                content_hash: "sha256:abc",
                files: &files(&[("servers/news/server.py", "print(1)")]),
                servers: vec![(
                    "news".to_owned(),
                    spec(vec![vec!["pip", "install", "-r", "req.txt"]], vec![]),
                )],
                force: false,
                secrets: &no_secrets,
            },
        )
        .await
        .unwrap();

        assert_eq!(report.status, ProvisionStatus::Installed);
        assert_eq!(report.servers["news"].status, ServerStatus::Installed);
        assert_eq!(
            sandbox
                .file("/ws/.roostbot/plugins/demo/root/servers/news/server.py")
                .as_deref(),
            Some("print(1)"),
            "包树要落进沙箱里的插件根（PLUGIN_ROOT）"
        );
        assert!(
            sandbox
                .commands()
                .iter()
                .any(|argv| argv.join(" ").contains("pip install -r req.txt")),
            "install 要在沙箱里真的跑"
        );
        assert!(
            sandbox
                .file("/ws/.roostbot/plugins/demo/root/.provisioned")
                .is_some(),
            "要写幂等指纹"
        );
    }

    #[tokio::test]
    async fn failed_install_only_poisons_its_own_row() {
        let no_secrets = BTreeMap::new();
        let sandbox = FakeSandbox::new().with_exit("pip install bad", 2);
        let report = provision(
            &target(&sandbox),
            ProvisionRequest {
                plugin: "demo",
                content_hash: "sha256:abc",
                files: &PackageFiles::new(),
                servers: vec![
                    (
                        "bad".to_owned(),
                        spec(vec![vec!["pip", "install", "bad"]], vec![]),
                    ),
                    (
                        "good".to_owned(),
                        spec(vec![vec!["pip", "install", "good"]], vec![]),
                    ),
                ],
                force: false,
                secrets: &no_secrets,
            },
        )
        .await
        .unwrap();

        assert_eq!(report.status, ProvisionStatus::Partial);
        assert_eq!(report.servers["bad"].status, ServerStatus::Failed);
        assert_eq!(report.servers["bad"].install_exit, Some(2));
        assert!(report.servers["bad"].log_tail.is_some(), "失败要带日志尾巴");
        assert_eq!(report.servers["good"].status, ServerStatus::Installed);
    }

    #[tokio::test]
    async fn same_content_hash_short_circuits() {
        let no_secrets = BTreeMap::new();
        let sandbox = FakeSandbox::new();
        let package = files(&[("README.md", "hi")]);
        let request = || ProvisionRequest {
            plugin: "demo",
            content_hash: "sha256:abc",
            files: &package,
            servers: vec![(
                "news".to_owned(),
                spec(vec![vec!["pip", "install", "x"]], vec![]),
            )],
            force: false,
            secrets: &no_secrets,
        };
        let first = provision(&target(&sandbox), request()).await.unwrap();
        let executed = sandbox.commands().len();
        assert!(executed > 0);

        let second = provision(&target(&sandbox), request()).await.unwrap();
        assert_eq!(second.content_hash, first.content_hash);
        assert_eq!(sandbox.commands().len(), executed, "指纹没变就不该再跑命令");

        // force 会重跑；新指纹也会重跑。
        let forced = ProvisionRequest {
            force: true,
            ..request()
        };
        let _ = provision(&target(&sandbox), forced).await.unwrap();
        assert!(sandbox.commands().len() > executed, "force 必须重跑");
    }

    #[tokio::test]
    async fn unavailable_exec_degrades_instead_of_failing() {
        let no_secrets = BTreeMap::new();
        let sandbox = FakeSandbox::new().with_unavailable();
        let report = provision(
            &target(&sandbox),
            ProvisionRequest {
                plugin: "demo",
                content_hash: "sha256:abc",
                files: &PackageFiles::new(),
                servers: vec![],
                force: false,
                secrets: &no_secrets,
            },
        )
        .await
        .unwrap();
        assert_eq!(report.status, ProvisionStatus::SandboxUnavailable);
        assert!(report.reason.is_some());
    }

    #[tokio::test]
    async fn skipped_when_no_sandbox_block() {
        let no_secrets = BTreeMap::new();
        let sandbox = FakeSandbox::new();
        // 调用方只会把带 `sandbox` 块的条目传进来；空的 spec 仍然要如实报 skipped。
        let report = provision(
            &target(&sandbox),
            ProvisionRequest {
                plugin: "demo",
                content_hash: "sha256:abc",
                files: &PackageFiles::new(),
                servers: vec![("quiet".to_owned(), ServerSandboxSpec::default())],
                force: false,
                secrets: &no_secrets,
            },
        )
        .await
        .unwrap();
        assert_eq!(report.status, ProvisionStatus::Installed);
        assert_eq!(report.servers["quiet"].status, ServerStatus::Skipped);
    }

    #[tokio::test]
    async fn start_uses_positional_argv_and_reruns_without_force_are_free() {
        let no_secrets = BTreeMap::new();
        let sandbox = FakeSandbox::new();
        let package = files(&[]);
        let run = |force: bool| ProvisionRequest {
            plugin: "demo",
            content_hash: "sha256:abc",
            files: &package,
            servers: vec![(
                "news".to_owned(),
                spec(vec![], vec![vec!["python3", "-m", "news_mcp"]]),
            )],
            force,
            secrets: &no_secrets,
        };
        provision(&target(&sandbox), run(false)).await.unwrap();
        let starts = |sandbox: &FakeSandbox| {
            sandbox
                .commands()
                .iter()
                .filter(|argv| {
                    argv.first().map(String::as_str) == Some("sh")
                        && argv
                            .get(1)
                            .is_some_and(|script| script.ends_with(".start.sh"))
                })
                .count()
        };
        assert_eq!(starts(&sandbox), 1, "第一次要真的拉起");
        // 位置参数：`sh <script> <cwd> <log> <pid> <argv..>`。这是"不把作者写的
        // 参数拼进 shell"的唯一保证，改坏了就是命令注入。
        let launched = sandbox
            .commands()
            .into_iter()
            .find(|argv| {
                argv.first().map(String::as_str) == Some("sh")
                    && argv
                        .get(1)
                        .is_some_and(|script| script.ends_with(".start.sh"))
            })
            .expect("有启动命令");
        assert_eq!(
            launched[2], "/ws/.roostbot/plugins/demo/root",
            "cwd 走位置参数（无 git 源时 SERVER_ROOT 就是包根）"
        );
        assert!(launched[3].ends_with("logs/news.0.log"), "{launched:?}");
        assert!(launched[4].ends_with("run/news.0.pid"), "{launched:?}");
        assert_eq!(&launched[5..], ["python3", "-m", "news_mcp"]);

        // 不带 force 且指纹没变：`.provisioned` 直接短路，连命令都不发。
        sandbox.reset_commands();
        provision(&target(&sandbox), run(false)).await.unwrap();
        assert_eq!(starts(&sandbox), 0, "同一份内容不该重跑");
    }

    #[tokio::test]
    async fn reap_keeps_only_the_start_commands_that_still_exist() {
        let no_secrets = BTreeMap::new();
        let sandbox = FakeSandbox::new();
        let package = files(&[]);
        // `news` 上一版是两条 `start`，这一版改成一条：`news.1.pid` 对应的进程在
        // 新清单里已经不存在了，必须被回收，而 `news.0` 一根手指都不碰。
        sandbox.write("/ws/.roostbot/plugins/demo/data/run/news.0.pid", "11\n");
        sandbox.write("/ws/.roostbot/plugins/demo/data/run/news.1.pid", "22\n");
        sandbox.write("/ws/.roostbot/plugins/demo/data/run/old.0.pid", "33\n");
        provision(
            &target(&sandbox),
            ProvisionRequest {
                plugin: "demo",
                content_hash: "sha256:abc",
                files: &package,
                servers: vec![(
                    "news".to_owned(),
                    spec(vec![], vec![vec!["python3", "-m", "news_mcp"]]),
                )],
                force: false,
                secrets: &no_secrets,
            },
        )
        .await
        .unwrap();
        let reap = sandbox
            .commands()
            .into_iter()
            .find(|argv| {
                argv.join(" ").contains("kill -TERM")
                    && argv.last().is_some_and(|keep| keep.contains("news.0"))
            })
            .expect("落地前要有一次回收");
        let keep = reap.last().unwrap();
        assert!(keep.contains("news.0"), "还在清单里的要保留: {keep:?}");
        assert!(
            !keep.contains("news.1"),
            "被删掉的第二条 start 要回收: {keep:?}"
        );
    }

    #[tokio::test]
    async fn force_restarts_the_managed_process() {
        let no_secrets = BTreeMap::new();
        let sandbox = FakeSandbox::new();
        let package = files(&[]);
        let servers = vec![(
            "news".to_owned(),
            spec(vec![], vec![vec!["python3", "-m", "news_mcp"]]),
        )];
        let run = || ProvisionRequest {
            plugin: "demo",
            content_hash: "sha256:abc",
            files: &package,
            servers: servers.clone(),
            force: false,
            secrets: &no_secrets,
        };
        provision(&target(&sandbox), run()).await.unwrap();
        assert!(
            sandbox
                .files()
                .contains_key("/ws/.roostbot/plugins/demo/data/run/news.0.pid"),
            "启动脚本要留下 pidfile"
        );
        // force：旧进程跑的是上一版的参数与目录，必须先停再起——不然报告写的是
        // 新指纹、跑的还是旧进程。
        sandbox.reset_commands();
        let mut forced = run();
        forced.force = true;
        provision(&target(&sandbox), forced).await.unwrap();
        let commands = sandbox.commands();
        // **要认准"停的是这台的那个 pidfile"**，不能只看到 `kill -TERM` 就算：
        // `reap_removed` 每次落地前都会发一条带 `kill -TERM` 的回收脚本（它最后
        // 一个参数是保留名单，不是 pidfile）。按整条命令模糊匹配的话，把
        // `stop_pidfile` 整个删掉测试照样绿——那就白测了。
        let stop = commands.iter().position(|argv| {
            argv.join(" ").contains("kill -TERM")
                && argv
                    .last()
                    .is_some_and(|last| last.ends_with("run/news.0.pid"))
        });
        let start = commands.iter().position(|argv| {
            argv.first().map(String::as_str) == Some("sh")
                && argv
                    .get(1)
                    .is_some_and(|script| script.ends_with(".start.sh"))
        });
        assert!(stop.is_some(), "force 要按进程组停旧的: {commands:?}");
        assert!(start.is_some(), "force 要重新拉起: {commands:?}");
        assert!(stop < start, "先停再起: {commands:?}");
    }

    #[test]
    fn discovery_from_value_keeps_schemas_and_skips_unnamed() {
        let value = serde_json::json!({
            "tools": [
                {"name": "get_news", "description": "d", "input_schema": {"type": "object"}},
                {"description": "没有名字的条目要被忽略"},
            ],
            "server_name": "news",
        });
        let discovery = discovery_from_value(&value).unwrap();
        assert_eq!(discovery.tools.len(), 1);
        assert_eq!(discovery.tools[0].name, "get_news");
        assert_eq!(discovery.server.name.as_deref(), Some("news"));
    }

    #[tokio::test]
    async fn discover_parses_marker_line_from_stdout() {
        let sandbox = FakeSandbox::new();
        let exec = MarkerExec {
            payload: format!(
                "{DISCOVER_MARKER}{}",
                serde_json::json!({"tools": [{"name": "t", "input_schema": {"type": "object"}}]})
            ),
        };
        let discovery = discover(
            &ProvisionTarget {
                exec: &exec,
                cwd: "/ws".to_owned(),
            },
            "news",
        )
        .await
        .unwrap();
        assert_eq!(discovery.tools.len(), 1);
        assert_eq!(discovery.tools[0].name, "t");
        let _ = sandbox;
    }

    #[derive(Debug)]
    struct MarkerExec {
        payload: String,
    }

    #[async_trait::async_trait]
    impl ExecServer for MarkerExec {
        async fn exec(&self, _request: ExecRequest) -> Result<ExecResult, ExecError> {
            Ok(ExecResult {
                exit_code: 0,
                stdout: format!("noise\n{}\n", self.payload),
                stderr: String::new(),
                duration_ms: 1,
                denial: None,
            })
        }

        async fn read_file(&self, _path: &str, _p: &SandboxPolicy) -> Result<String, ExecError> {
            Err(ExecError::Unavailable("nope".to_owned()))
        }

        async fn write_file(
            &self,
            _path: &str,
            _c: &str,
            _p: &SandboxPolicy,
        ) -> Result<(), ExecError> {
            Ok(())
        }

        async fn list(&self, _path: &str) -> Result<Vec<FileInfo>, ExecError> {
            Ok(Vec::new())
        }
    }
}

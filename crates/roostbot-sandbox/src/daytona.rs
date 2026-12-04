//! Daytona provider：纯 `reqwest` 调 Daytona REST API。
//!
//! **Rust 侧没有官方/社区 Daytona SDK**（crates.io 搜不到），所以端点、请求体、
//! 鉴权头全部照 Python SDK 源码抄，逐条标注出处（`file:line`，SDK 版本 0.210.0，
//! 装在 `/Users/hjx/dsalpha/.venv/lib/python3.13/site-packages/`）。
//!
//! 两套 base URL，别混：
//! - **控制面**：`https://app.daytona.io/api`（`daytona/_sync/daytona.py:142`），
//!   负责 create/get/stop/archive/autostop/toolbox-proxy-url；
//! - **toolbox**：`{toolboxProxyUrl}/{sandboxId}/...`
//!   （`daytona/internal/toolbox_api_client_proxy.py:71-76`），负责 exec 与文件读写。
//!
//! 鉴权两边一样：`Authorization: Bearer <api_key>`
//! （`daytona/_sync/daytona.py:199`；toolbox 客户端复制同一份 default_headers，
//! 见 `daytona/_sync/daytona.py:805`）。
//!
//! 与 dsalpha 的差别：dsalpha 走 SDK 的 `sandbox.process.exec` 等对象方法；
//! 这里直接发 HTTP，因此**响应解析也归我们**（[`parse_exec_result`]、[`state_from_value`]）。

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use roostbot_policy::SandboxPolicy;
use roostbot_ports::{
    EnvProvider, EnvUpdate, ExecError, ExecRequest, ExecResult, ExecServer, FileInfo,
    FileTransferProvider, MetricsProvider, RecoveryProvider, SandboxFailureKind, SandboxHandle,
    SandboxMetrics, SandboxProvider, SandboxProviderKind, SandboxSpec, SandboxState,
    SessionCommand, SessionLogs, SessionProvider, classify_exec_error, map_workspace_path,
    sandbox_join,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::DEFAULT_DAYTONA_BASE_URL;
use crate::snapshot::{SandboxTier, default_snapshot_name};

/// 沙箱里工作区的默认根目录（dsalpha `src/ptc_agent/core/paths.py:16`：
/// `DEFAULT_SANDBOX_ROOT = "/home/workspace"`）。
pub const DEFAULT_SANDBOX_ROOT: &str = "/home/workspace";

/// 覆盖沙箱根目录的环境变量名。
pub const ROOT_ENV: &str = "ROOSTBOT_DAYTONA_ROOT";

/// 创建沙箱时放行的域名清单（逗号分隔 → `domainAllowList`，issue #156）。
pub const DOMAIN_ALLOWLIST_ENV: &str = "ROOSTBOT_DAYTONA_DOMAIN_ALLOWLIST";

/// 创建沙箱时放行的 CIDR 清单（逗号分隔 → `networkAllowList`，issue #156）。
pub const NETWORK_ALLOWLIST_ENV: &str = "ROOSTBOT_DAYTONA_NETWORK_ALLOWLIST";

/// 宿主不可用 / 瞬时失败持续多久后允许重建（issue #97 P1，单位分钟）。
pub const REBUILD_AFTER_ENV: &str = "ROOSTBOT_DAYTONA_REBUILD_AFTER_MINUTES";

/// 上传宿主工作区时跳过的目录名：版本库 / 依赖 / 构建产物 / 记忆挂载点。
///
/// `.agents` 也跳过：它是控制面的挂载点（`CompositeFs` 路由到别处），
/// 沙箱里没有它的宿主路径；上传只会多传一份看不见的副本。
const UPLOAD_SKIP_DIRS: [&str; 4] = [".git", "node_modules", "target", ".agents"];

/// 单个文件上传上限（超过就跳过并告警）。工作区是代码仓库，不是数据集仓库。
const UPLOAD_MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
/// 一次同步的总字节上限。
const UPLOAD_MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// 一次同步的文件数上限（超出部分不再收集，避免把回合拖死）。
const UPLOAD_MAX_FILES: usize = 2_000;
/// 批量上传每个 multipart 请求装多少个文件（toolbox `/files/bulk-upload`）。
const UPLOAD_BATCH_FILES: usize = 16;

/// 新沙箱初始化状态（写在**沙箱内**工作区根下，跨控制面重启有效）。
///
/// 路径形如 `.roostbot/.seed-<sandbox-id>-pending` / `-done`。用 sandbox id
/// 隔离：宿主种子不可能预置同名文件，避免用户文件被当成"已完成初始化"标记。
/// 只靠进程内状态不够：控制面重启后无法区分"已初始化"和"上次种到一半"。
const SEED_MARKER_DIR: &str = ".roostbot";
/// 跳过清单最多逐条列多少个文件（再多的只记一条汇总，避免清单本身过肥）。
const UPLOAD_SKIP_REPORT_MAX: usize = 2_000;

/// 资产 / 技能同步缓存的 TTL（issue #215，对齐 dsalpha a0d394a）。
///
/// 签名能覆盖"宿主侧清单 / 配置变了"，但 vault / connector secret 没有版本号，
/// 只能靠短 TTL 保证最终重新下发。30s 是 dsalpha 验证过的折中：足够挡住同一批
/// 回合里的重复 create，又不至于让新 secret 等太久。
const ASSET_SYNC_TTL: Duration = Duration::from_secs(30);

/// 沙箱内状态文件的安全 id（不允许拼出子路径）。
fn safe_sandbox_id(sandbox_id: &str) -> String {
    sandbox_id
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

/// 沙箱内初始化标记 / 跳过清单的路径：`.roostbot/.seed-<sandbox-id>-<kind>`。
fn seed_state_path(sandbox_root: &str, sandbox_id: &str, kind: &str) -> String {
    sandbox_join(
        sandbox_root,
        &format!(
            "{SEED_MARKER_DIR}/.seed-{}-{kind}",
            safe_sandbox_id(sandbox_id)
        ),
    )
}

/// 资产 / 技能同步缓存：`.roostbot/.asset-sync-<sandbox-id>.json`。
///
/// 放在**沙箱里**而不是进程内：控制面重启 / 多副本共享同一台沙箱时，
/// 签名与 TTL 仍然有效（issue #215 验收第 2 条）。
fn asset_sync_cache_path(sandbox_root: &str, sandbox_id: &str) -> String {
    sandbox_join(
        sandbox_root,
        &format!(
            "{SEED_MARKER_DIR}/.asset-sync-{}.json",
            safe_sandbox_id(sandbox_id)
        ),
    )
}

// ---------------------------------------------------------------- 资产同步缓存
//
// 与 dsalpha 的 `mcp_config_version` + `skills_signature` + 30s TTL 对齐
// （issue #215）。roostbot 没有把 skills / MCP 配置作为独立文件同步进沙箱
// （`.agents` 是控制面挂载点，见 ADR 0030），所以签名覆盖的是**宿主上传清单**
// 加上 `SandboxSpec.env`（控制面可以把 MCP 配置版本 / 资产版本塞进 env）。
// secret 没有版本号，靠 TTL 兜底。

/// 参与签名的单个宿主文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AssetManifestEntry {
    relative: String,
    size: u64,
    mtime_ns: u128,
}

/// 持久化在沙箱里的同步缓存记录。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct AssetSyncCache {
    /// 租户隔离：缓存只能用于同一个工作区。
    workspace_id: String,
    /// 清单 + env 的 SHA-256。
    signature: String,
    /// 上次同步的 unix 毫秒时间戳（写进沙箱，跨进程有效）。
    synced_at_ms: u64,
    /// 上次同步过的相对路径：TTL 过期 / 签名变化后只补**缺失**文件，
    /// 不覆盖沙箱里可能更新过的文件（ADR 0030）。
    #[serde(default)]
    files: Vec<String>,
}

/// 清单 + 配置的稳定签名；同样的输入永远得到同样的 hex。
fn asset_signature(
    workspace_id: &str,
    env: &[(String, String)],
    manifest: &[AssetManifestEntry],
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"roostbot-asset-sync-v1\0");
    hasher.update(workspace_id.as_bytes());
    hasher.update(b"\0");

    // env 排序：签名只看内容，不看调用方拼装顺序。值可能是 secret，
    // 这里只进 hash，绝不写日志。
    let mut env: Vec<&(String, String)> = env.iter().collect();
    env.sort_by(|left, right| left.0.cmp(&right.0));
    for (key, value) in env {
        hasher.update(key.as_bytes());
        hasher.update(b"\0");
        hasher.update(value.as_bytes());
        hasher.update(b"\0");
    }

    // 文件顺序与 read_dir 无关：按相对路径排序后再入 hash。
    let mut manifest: Vec<&AssetManifestEntry> = manifest.iter().collect();
    manifest.sort_by(|left, right| left.relative.cmp(&right.relative));
    for entry in manifest {
        hasher.update(entry.relative.as_bytes());
        hasher.update(b"\0");
        hasher.update(entry.size.to_le_bytes());
        hasher.update(entry.mtime_ns.to_le_bytes());
    }
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len() * 2);
    for byte in digest {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// 缓存是否仍然有效：同一工作区、同一签名、且未超过 TTL。
///
/// 边界按 `elapsed < ttl` 判定：正好 30s 视为过期（与 dsalpha 的严格小于一致）。
fn cache_is_fresh(
    cache: &AssetSyncCache,
    workspace_id: &str,
    signature: &str,
    now_ms: u64,
    ttl: Duration,
) -> bool {
    let ttl_ms = u64::try_from(ttl.as_millis()).unwrap_or(u64::MAX);
    cache.workspace_id == workspace_id
        && cache.signature == signature
        && now_ms.saturating_sub(cache.synced_at_ms) < ttl_ms
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// 读缓存。404（没有）和损坏的 JSON 都当作"没有缓存"——缓存是优化，
/// 不能让它把 create 卡死；没有缓存时走保守路径（不覆盖沙箱）。
async fn read_asset_sync_cache(
    exec: &DaytonaExecServer,
    path: &str,
) -> Result<Option<AssetSyncCache>, ExecError> {
    match exec.read_file(path, &SandboxPolicy::DangerFullAccess).await {
        Ok(body) => Ok(serde_json::from_str(&body).ok()),
        Err(ExecError::Sandbox {
            kind: SandboxFailureKind::Gone,
            ..
        }) => Ok(None),
        Err(err) => Err(err),
    }
}

async fn write_asset_sync_cache(
    exec: &DaytonaExecServer,
    path: &str,
    cache: &AssetSyncCache,
) -> Result<(), ExecError> {
    let body =
        serde_json::to_string(cache).map_err(|err| fatal(format!("序列化同步缓存失败: {err}")))?;
    exec.write_file(path, &body, &SandboxPolicy::DangerFullAccess)
        .await
}

/// 宿主工作区根在沙箱里的路径：`<root>/<目录名>`。
///
/// 一个工作区一台沙箱（`roostbot-ws-<id>`），所以目录名不会在沙箱里撞车。
/// 目录名只保留可安全放进路径的字符，其余替换成 `_`。
#[must_use]
pub fn sandbox_workspace_path(root: &str, host_root: &Path) -> String {
    let raw = host_root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let dir: String = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-') {
                ch
            } else {
                '_'
            }
        })
        .collect();
    let dir = if dir.is_empty() || dir == "." || dir == ".." {
        "workspace".to_owned()
    } else {
        dir
    };
    sandbox_join(root, &dir)
}

/// toolbox exec 的默认超时是 10 秒（`ExecuteRequest.timeout` 的说明，见
/// `daytona_toolbox_api_client/models/execute_request.py:35`），我们自己按请求给。
const TOOLBOX_EXEC_GRACE_MS: u64 = 2_000;
const READY_POLL_INTERVAL: Duration = Duration::from_millis(500);

fn fatal(message: impl Into<String>) -> ExecError {
    ExecError::Sandbox {
        kind: SandboxFailureKind::Fatal,
        message: message.into(),
    }
}

// ---------------------------------------------------------------- 错误映射

/// HTTP 状态 + 响应体 → 失败分类。**不看裸数字文案**，只看状态码与几个已知措辞。
///
/// 与 dsalpha 的语义对齐（`providers/daytona.py:236-267`、`daytona_secrets.py:67-118`）：
/// - 404 → `Gone`（机器没了）；
/// - 429 / 5xx → `Transient`；
/// - 503 里的 "host recovers" → `HostUnavailable`（宿主在恢复，机器还在）；
/// - "host refused" / "host lost" → `HostLost`（换一台重建）；
/// - 其余 4xx → `Fatal`。
///
/// 顺序：**先判 404**（"不存在"最确定），再看宿主措辞，最后看状态码。
#[must_use]
pub fn classify_failure(status: u16, message: &str) -> SandboxFailureKind {
    if status == 404 {
        return SandboxFailureKind::Gone;
    }
    let lower = message.to_ascii_lowercase();
    if lower.contains("host recovers")
        || lower.contains("host is unavailable")
        || lower.contains("host unavailable")
    {
        return SandboxFailureKind::HostUnavailable;
    }
    if lower.contains("host refused")
        || lower.contains("host lost")
        || lower.contains("host is gone")
    {
        return SandboxFailureKind::HostLost;
    }
    match status {
        429 | 500..=599 => SandboxFailureKind::Transient,
        _ => SandboxFailureKind::Fatal,
    }
}

/// 一条非 2xx 响应 → 带分类的 `ExecError`。
#[must_use]
pub fn http_error(status: u16, body: &str) -> ExecError {
    ExecError::Sandbox {
        kind: classify_failure(status, body),
        message: format!("daytona HTTP {status}: {}", body.trim()),
    }
}

/// 传输层失败：连不上是 `HostUnavailable`（宿主/代理问题），其余算 `Transient`。
#[must_use]
pub fn transport_error(err: &reqwest::Error) -> ExecError {
    let kind = if err.is_connect() || err.is_timeout() {
        SandboxFailureKind::HostUnavailable
    } else {
        SandboxFailureKind::Transient
    };
    ExecError::Sandbox {
        kind,
        message: format!("daytona 传输失败: {err}"),
    }
}

// ---------------------------------------------------------------- 状态映射

/// Daytona 的沙箱状态（`daytona_api_client/models/sandbox_state.py:29-52`，25 个值）
/// → 我们的 5 个。
///
/// `paused` 视同 `Stopped`（可恢复）；`error`/`build_failed` 视同 `Gone`
/// （dsalpha 的 `recover_from_error` 先看 `recoverable`，这里不做恢复编排）。
#[must_use]
pub fn state_from_str(raw: &str) -> SandboxState {
    match raw.to_ascii_lowercase().as_str() {
        "creating" | "starting" | "restoring" | "resuming" | "pulling_snapshot"
        | "pending_build" | "building_snapshot" | "snapshotting" | "forking" | "resizing" => {
            SandboxState::Starting
        }
        "started" | "running" => SandboxState::Ready,
        "stopped" | "paused" | "pausing" | "stopping" | "destroying" => SandboxState::Stopped,
        "archived" | "archiving" => SandboxState::Archived,
        // destroyed / error / build_failed / unknown / 任何没见过的新状态。
        _ => SandboxState::Gone,
    }
}

/// `GET /sandbox/{id}` 的响应 → 状态（`state` 字段，见 `models/sandbox.py:59`）。
#[must_use]
pub fn state_from_value(value: &Value) -> SandboxState {
    value
        .get("state")
        .and_then(Value::as_str)
        .map_or(SandboxState::Gone, state_from_str)
}

/// `GET /sandbox/{name}` 的响应里取出 `(id, state)`；没有 id 就当没查到。
fn existing_sandbox(value: &Value) -> Option<(&str, SandboxState)> {
    let id = value.get("id").and_then(Value::as_str)?;
    Some((id, state_from_value(value)))
}

// ---------------------------------------------------------------- 请求体

/// Daytona 的沙箱名：与 docker 容器名同一套（`roostbot-ws-<12>`），方便两边日志对照。
#[must_use]
pub fn sandbox_name(workspace_id: &str) -> String {
    crate::docker::container_name(workspace_id)
}

/// 把 tier 的默认资源 / 派生 snapshot 名并进 spec（issue #97 P0）。
///
/// - 显式 `spec.image` 优先；
/// - 配置了 `ROOSTBOT_DAYTONA_SNAPSHOT` 时它优先于按 tier+recipe 派生的名字；
/// - 只填空，不覆盖控制面明确要的镜像。
///
/// **不把 `TierResources` 填进 `spec.cpus/memory_mb`**：tier 的语义是一档一份
/// snapshot，资源已经烘进那份 snapshot。hosted Daytona v0.148.0 的 create
/// controller 在没有 `buildInfo` 时拒绝任何 cpu/gpu/memory/disk
/// （`sandbox.controller.ts:281-291`），而带 snapshot 的 create 更不能发资源——
/// 这正是 #145。只有完全没有 snapshot 的 create 才会发 spec 里的资源
/// （见 [`create_body`]）。
#[must_use]
pub fn apply_tier(
    mut spec: SandboxSpec,
    tier: Option<SandboxTier>,
    configured_snapshot: Option<&str>,
) -> SandboxSpec {
    if let Some(tier) = tier
        && spec.image.is_none()
        && configured_snapshot.is_none()
    {
        // tier 必然对应一份 snapshot：派生名字，资源跟着 snapshot 走。
        spec.image = Some(default_snapshot_name(tier));
    }
    spec
}

/// `POST /sandbox` 的网络放行清单（`CreateSandbox.domainAllowList` /
/// `networkAllowList`，都是**逗号分隔的字符串**：
/// `daytona_api_client/models/create_sandbox.py:44-45`）。
///
/// **只有部分 Daytona 计划允许**在创建时指定白名单；受限 tier（组织默认
/// 「limited network egress」，只放行 Daytona 自带的白名单域名）会直接给
/// `400 Network access is restricted…`。这里**既不预判计划能力、也不吞错误**：
/// 响应体原文由 [`http_error`] 原样写进 `ExecError`，让调用方看到 Daytona 的措辞。
///
/// 两个字段都是 `None` = 请求体里不出现该键（旧行为：走 Daytona 默认网络策略）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NetworkAllowlist {
    /// `domainAllowList`：逗号分隔域名（`ROOSTBOT_DAYTONA_DOMAIN_ALLOWLIST`）。
    pub domains: Option<String>,
    /// `networkAllowList`：逗号分隔 CIDR（`ROOSTBOT_DAYTONA_NETWORK_ALLOWLIST`）。
    pub networks: Option<String>,
}

impl NetworkAllowlist {
    /// 直接从两个原始 env 值构造（各自归一化；空白/空项 → `None`）。
    #[must_use]
    pub fn from_raw(domains: Option<&str>, networks: Option<&str>) -> Self {
        Self {
            domains: normalize_allowlist(domains),
            networks: normalize_allowlist(networks),
        }
    }

    /// 两个清单都没有：请求体不带白名单字段。
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.domains.is_none() && self.networks.is_none()
    }
}

/// 归一化逗号清单：去空白、丢空项，全空 → `None`。
///
/// 写成 `a.com, b.com` 也照收：Daytona 只认逗号分隔字符串，多余空格会被它当成
/// 域名/网段的一部分（然后 400），所以在这里先收干净。
#[must_use]
pub fn normalize_allowlist(raw: Option<&str>) -> Option<String> {
    let entries: Vec<&str> = raw?
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .collect();
    if entries.is_empty() {
        None
    } else {
        Some(entries.join(","))
    }
}

/// `POST /sandbox` 的请求体（`CreateSandbox` 模型，字段见
/// `daytona_api_client/models/create_sandbox.py:37-54`）。
///
/// 注意单位：`memory` 是 **GB 整数**、`cpu` 是 **核数整数**、`autoStopInterval` 是分钟。
/// `sandbox`（snapshot）来自 `spec.image` 或 provider 的默认 snapshot。
///
/// **带 snapshot 时不发 cpu/memory**（#145）：Daytona v0.148.0 的
/// `sandbox.controller.ts:281-291` 在没有 `buildInfo` 时拒绝任何
/// cpu/gpu/memory/disk；资源必须烘进 snapshot。只有最终 snapshot 为空时才把
/// spec 的资源放进 body。
/// `allowlist` 非空时带上 `domainAllowList` / `networkAllowList`（issue #156）。
/// 只有部分 Daytona 计划允许；受限 tier 会在 `POST /sandbox` 回 400，响应体原文
/// 经 [`http_error`] 上报，不做任何改写或降级重试。
pub fn create_body(
    spec: &SandboxSpec,
    default_snapshot: Option<&str>,
    target: Option<&str>,
    allowlist: Option<&NetworkAllowlist>,
) -> Result<Value, ExecError> {
    if spec.workspace_id.trim().is_empty() {
        return Err(fatal("workspace_id 为空"));
    }
    let mut env = Map::new();
    for (key, value) in &spec.env {
        if key.is_empty() || key.contains('\0') {
            return Err(fatal(format!("环境变量名非法: {key:?}")));
        }
        if value.contains('\0') {
            return Err(fatal(format!("环境变量值含 NUL: {key}")));
        }
        env.insert(key.clone(), Value::String(value.clone()));
    }

    let mut body = Map::new();
    body.insert("name".to_owned(), json!(sandbox_name(&spec.workspace_id)));
    body.insert(
        "labels".to_owned(),
        json!({ "roostbot.workspace_id": spec.workspace_id }),
    );
    if !env.is_empty() {
        body.insert("env".to_owned(), Value::Object(env));
    }
    if let Some(snapshot) = spec.image.as_deref().or(default_snapshot) {
        if snapshot.trim().is_empty() {
            return Err(fatal("snapshot 为空"));
        }
        body.insert("snapshot".to_owned(), json!(snapshot));
    }
    // snapshot 非空时资源已经烘进镜像：Daytona 的 create controller 在缺少
    // `buildInfo` 时会直接拒绝 cpu/gpu/memory/disk（#145）。所以两者互斥。
    if spec.image.as_deref().or(default_snapshot).is_none() {
        if let Some(cpus) = spec.cpus {
            if !(cpus.is_finite() && cpus > 0.0) {
                return Err(fatal(format!("cpus 必须是正数: {cpus}")));
            }
            // Daytona 只收整数核；1.5 → 2（宁可多给，不要少给）。
            let cores = u32::try_from(cpus.ceil() as i64).unwrap_or(1).max(1);
            body.insert("cpu".to_owned(), json!(cores));
        }
        if let Some(memory_mb) = spec.memory_mb {
            if memory_mb == 0 {
                return Err(fatal("memory_mb 必须是正数"));
            }
            body.insert("memory".to_owned(), json!(memory_mb.div_ceil(1024)));
        }
    }
    if let Some(minutes) = spec.auto_stop_minutes {
        body.insert("autoStopInterval".to_owned(), json!(minutes));
    }
    if let Some(target) = target {
        body.insert("target".to_owned(), json!(target));
    }
    // 空清单 → 不发送字段（旧行为：Daytona 默认网络策略）。
    if let Some(allowlist) = allowlist {
        if let Some(domains) = allowlist.domains.as_deref() {
            body.insert("domainAllowList".to_owned(), json!(domains));
        }
        if let Some(networks) = allowlist.networks.as_deref() {
            body.insert("networkAllowList".to_owned(), json!(networks));
        }
    }
    Ok(Value::Object(body))
}

// ---------------------------------------------------------------- shell 引用

/// 把 argv 变成一个 POSIX shell 命令串（Daytona 的 exec 只收字符串）。
///
/// **每个元素都单独引用**：这样容器里的 shell 重新解析后得到的 argv 与
/// `ExecRequest.command` 完全一致，`;`、`$(...)`、空格都只是字面量。
/// 不做这件事（直接 `join(" ")`）等于把 argv 语义降级成 shell 字符串，
/// 是注入面。
pub fn shell_join(argv: &[String]) -> Result<String, ExecError> {
    if argv.is_empty() {
        return Err(fatal("argv 为空：没有可执行的程序"));
    }
    let mut command = String::new();
    for (index, arg) in argv.iter().enumerate() {
        if arg.contains('\0') {
            return Err(fatal(format!("argv[{index}] 含 NUL 字节")));
        }
        if index > 0 {
            command.push(' ');
        }
        command.push_str(&shell_quote(arg));
    }
    Ok(command)
}

fn shell_quote(arg: &str) -> String {
    const SAFE: [char; 10] = ['-', '_', '.', '/', ':', '=', ',', '+', '@', '~'];
    if !arg.is_empty()
        && arg
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || SAFE.contains(&ch))
    {
        return arg.to_owned();
    }
    format!("'{}'", arg.replace('\'', r"'\''"))
}

// ---------------------------------------------------------------- 响应解析

/// `POST /process/execute` 的响应（`ExecuteResponse`，见
/// `daytona_toolbox_api_client/models/execute_response.py:32-33`）。
///
/// 只有 `exitCode` 与 `result`：Daytona **不分开** stdout/stderr，
/// `result` 是两条流合并后的输出（dsalpha 的 `daytona_runtime.py:184-195` 同样处理）。
/// 如果将来 API 补了 `stderr` 字段，这里会用它。
#[must_use]
pub fn parse_exec_result(body: &Value, duration_ms: u64) -> ExecResult {
    let exit_code = body
        .get("exitCode")
        .and_then(Value::as_i64)
        .and_then(|code| i32::try_from(code).ok())
        .unwrap_or(0);
    ExecResult {
        exit_code,
        stdout: body
            .get("result")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        stderr: body
            .get("stderr")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        duration_ms,
        denial: None,
    }
}

/// URL 路径段编码（会话 / 命令 id 可能是任意字符串）。
///
/// 只放行 RFC 3986 unreserved；其余按 UTF-8 字节百分号编码。不引入
/// `urlencoding` 依赖——这里只需要一个方向。
fn path_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(*byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// toolbox `POST /env` 的响应 → 更新后的 env（可能是 `{env:{...}}` 或直接一个 map）。
#[must_use]
pub fn parse_env_update(value: &Value) -> EnvUpdate {
    let map = value.get("env").unwrap_or(value);
    let env = map
        .as_object()
        .map(|entries| {
            entries
                .iter()
                .filter_map(|(key, value)| {
                    value.as_str().map(|value| (key.clone(), value.to_owned()))
                })
                .collect()
        })
        .unwrap_or_default();
    EnvUpdate { env }
}

/// `GET /process/session` 的响应 → session id 列表。
///
/// 兼容数组项是字符串或对象（`sessionId` / `id` / `name`），也兼容外层包
/// `{sessions: [...]}` 的形状。
#[must_use]
pub fn parse_session_ids(value: &Value) -> Vec<String> {
    let items = value
        .get("sessions")
        .and_then(Value::as_array)
        .or_else(|| value.as_array());
    let Some(items) = items else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            item.as_str().map(ToOwned::to_owned).or_else(|| {
                ["sessionId", "session_id", "id", "name"]
                    .iter()
                    .find_map(|key| item.get(*key).and_then(Value::as_str))
                    .map(ToOwned::to_owned)
            })
        })
        .collect()
}

/// `SessionExecuteResponse` / `SessionCommand` → [`SessionCommand`]。
#[must_use]
pub fn parse_session_command(value: &Value) -> SessionCommand {
    let command_id = ["cmdId", "cmd_id", "commandId", "command_id", "id"]
        .iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .unwrap_or_default()
        .to_owned();
    let exit_code = ["exitCode", "exit_code"]
        .iter()
        .find_map(|key| value.get(*key).and_then(Value::as_i64))
        .and_then(|code| i32::try_from(code).ok());
    SessionCommand {
        command_id,
        output: value
            .get("output")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
        exit_code,
    }
}

/// `SessionCommandLogsResponse` → [`SessionLogs`]。
#[must_use]
pub fn parse_session_logs(value: &Value) -> SessionLogs {
    let string = |key: &str| {
        value
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    SessionLogs {
        output: string("output"),
        stdout: string("stdout"),
        stderr: string("stderr"),
    }
}

fn metric_number(value: &Value, keys: &[&str]) -> Option<f64> {
    keys.iter().find_map(|key| {
        let value = value.get(*key)?;
        value
            .as_f64()
            .or_else(|| value.as_str().and_then(|raw| raw.parse().ok()))
    })
}

fn metric_u64(value: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| {
        let value = value.get(*key)?;
        value
            .as_u64()
            .or_else(|| value.as_str().and_then(|raw| raw.parse().ok()))
    })
}

/// toolbox `GET /system/metrics` 的响应 → [`SandboxMetrics`]。
///
/// 字段名同时接受 camelCase（Daytona SDK 的 `cpuUsedPct` / `memUsed` /
/// `diskUsed`）与 snake_case；缺项保持 `None`，不填 0。
#[must_use]
pub fn parse_metrics(value: &Value) -> SandboxMetrics {
    let cpu_count = metric_u64(value, &["cpuCount", "cpu_count", "cpus", "nproc"])
        .and_then(|count| u32::try_from(count).ok());
    SandboxMetrics {
        cpu_count,
        cpu_used_percent: metric_number(value, &["cpuUsedPct", "cpu_used_pct", "cpu_percent"]),
        memory_total_bytes: metric_u64(value, &["memTotal", "mem_total", "memory_total_bytes"]),
        memory_used_bytes: metric_u64(value, &["memUsed", "mem_used", "memory_used_bytes"]),
        memory_cache_bytes: metric_u64(value, &["memCache", "mem_cache", "memory_cache_bytes"]),
        disk_total_bytes: metric_u64(value, &["diskTotal", "disk_total", "disk_total_bytes"]),
        disk_used_bytes: metric_u64(value, &["diskUsed", "disk_used", "disk_used_bytes"]),
        sampled_at: value
            .get("timestamp")
            .or_else(|| value.get("sampled_at"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned),
    }
}

/// `https://host[:port]/path` → `host`（去 userinfo / 端口）。
#[must_use]
pub fn host_from_url(raw: &str) -> Option<String> {
    let authority = raw.split_once("://").map_or(raw, |(_, rest)| rest);
    let authority = authority.split('/').next()?.rsplit('@').next()?;
    if authority.is_empty() {
        return None;
    }
    let host = authority
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
        .map_or_else(
            || authority.split(':').next().unwrap_or(authority),
            |(host, _)| host,
        );
    (!host.is_empty()).then(|| host.to_owned())
}

/// 控制面 `GET /sandbox/{id}` 里能拿到的 proxy 域名。
///
/// Daytona 的响应如果带 `toolboxProxyUrl` 就从中取 host；没有就退到配置的
/// 控制面 base URL（`app.daytona.io` 之类）。**不额外发请求**。
#[must_use]
pub fn proxy_domain_from_value(value: &Value, base_url: &str) -> Option<String> {
    for key in [
        "toolboxProxyUrl",
        "toolbox_proxy_url",
        "proxyDomain",
        "proxy_domain",
    ] {
        let Some(raw) = value.get(key).and_then(Value::as_str) else {
            continue;
        };
        if key.ends_with("Domain") || key.ends_with("domain") {
            return Some(raw.trim().to_owned()).filter(|domain| !domain.is_empty());
        }
        if let Some(host) = host_from_url(raw) {
            return Some(host);
        }
    }
    host_from_url(base_url)
}

/// toolbox 的 `/files` 响应（`daytona_toolbox_api_client/models/file_info.py:29-43`）→ 文件列表。
#[must_use]
pub fn parse_file_infos(value: &Value) -> Vec<FileInfo> {
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let path = item
                .get("path")
                .and_then(Value::as_str)
                .or_else(|| item.get("name").and_then(Value::as_str))?;
            Some(FileInfo {
                path: path.to_owned(),
                size: item.get("size").and_then(Value::as_u64).unwrap_or(0),
                is_dir: item.get("isDir").and_then(Value::as_bool).unwrap_or(false),
            })
        })
        .collect()
}

// ---------------------------------------------------------------- 客户端

/// Daytona 控制面 + toolbox 的极薄客户端。所有路径都在这里，测试用 `fake_http` 断言。
#[derive(Debug)]
pub struct DaytonaClient {
    http: reqwest::Client,
    base_url: String,
    api_key: String,
    /// 每台沙箱的 toolbox proxy URL（取一次缓存，issue #97 P2 连接复用）。
    toolbox_cache: Mutex<HashMap<String, String>>,
}

impl DaytonaClient {
    #[must_use]
    pub fn new(api_key: impl Into<String>, base_url: impl Into<String>) -> Self {
        // 连接复用（issue #97 P2）：一个进程只有一个 `DaytonaClient`，
        // 控制面 + toolbox 的所有请求共用这个连接池。显式配置 keep-alive /
        // 空闲回收 / 连接上限，避免每回合重新 TLS 握手，也避免默认池无限膨胀。
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(300))
            .connect_timeout(Duration::from_secs(15))
            .pool_idle_timeout(Duration::from_secs(90))
            .pool_max_idle_per_host(8)
            .tcp_keepalive(Duration::from_secs(60))
            .build()
            .unwrap_or_default();
        Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            api_key: api_key.into(),
            toolbox_cache: Mutex::new(HashMap::new()),
        }
    }

    /// 沙箱的 toolbox proxy URL（每台沙箱取一次，进程内缓存）。
    pub(crate) async fn toolbox_base_for(&self, id: &str) -> Result<String, ExecError> {
        if let Some(url) = self
            .toolbox_cache
            .lock()
            .ok()
            .and_then(|cache| cache.get(id).cloned())
        {
            return Ok(url);
        }
        let url = self.toolbox_proxy_url(id).await?;
        if let Ok(mut cache) = self.toolbox_cache.lock() {
            cache.insert(id.to_owned(), url.clone());
        }
        Ok(url)
    }

    /// `{toolbox}/{sandboxId}{path}`（路径拼接照 `toolbox_api_client_proxy.py:71-76`）。
    pub(crate) async fn toolbox_api(&self, id: &str, path: &str) -> Result<String, ExecError> {
        Ok(format!(
            "{}/{}{path}",
            self.toolbox_base_for(id).await?,
            path_segment(id)
        ))
    }

    /// 配置的控制面 base URL（元数据里的 `proxy_domain` 兜底）。
    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    /// 控制面地址：`{base}/sandbox/...`。
    fn api(&self, path: &str) -> String {
        format!("{}{path}", self.base_url)
    }

    pub(crate) fn request(&self, method: reqwest::Method, url: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, url)
            .header("Authorization", format!("Bearer {}", self.api_key))
            .header("Accept", "application/json")
    }

    pub(crate) async fn send(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<reqwest::Response, ExecError> {
        let response = request.send().await.map_err(|err| transport_error(&err))?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let code = status.as_u16();
        let body = response.text().await.unwrap_or_default();
        Err(http_error(code, &body))
    }

    pub(crate) async fn send_json(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<Value, ExecError> {
        let response = self.send(request).await?;
        if response.status() == reqwest::StatusCode::NO_CONTENT {
            return Ok(Value::Null);
        }
        let text = response.text().await.map_err(|err| transport_error(&err))?;
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).map_err(|err| ExecError::Sandbox {
            kind: SandboxFailureKind::Transient,
            message: format!("daytona 返回了无法解析的 JSON: {err}; body = {text}"),
        })
    }

    // 见 `daytona_api_client/api/sandbox_api.py:895-896`（POST /sandbox）。
    async fn create_sandbox(&self, body: Value) -> Result<Value, ExecError> {
        self.send_json(
            self.request(reqwest::Method::POST, &self.api("/sandbox"))
                .json(&body),
        )
        .await
    }

    // 见 `daytona_api_client/api/sandbox_api.py:4056-4057`（GET /sandbox/{sandboxIdOrName}）。
    pub(crate) async fn get_sandbox(&self, id: &str) -> Result<Value, ExecError> {
        self.send_json(self.request(reqwest::Method::GET, &self.api(&format!("/sandbox/{id}"))))
            .await
    }

    // 见 `daytona_api_client/api/sandbox_api.py:1762-1763`（DELETE /sandbox/{sandboxIdOrName}）。
    async fn delete_sandbox(&self, id: &str) -> Result<(), ExecError> {
        self.send(self.request(
            reqwest::Method::DELETE,
            &self.api(&format!("/sandbox/{id}")),
        ))
        .await
        .map(|_| ())
    }

    // 见 `daytona_api_client/api/sandbox_api.py:328-329`（POST /sandbox/{id}/archive）。
    async fn archive_sandbox(&self, id: &str) -> Result<(), ExecError> {
        self.send(self.request(
            reqwest::Method::POST,
            &self.api(&format!("/sandbox/{id}/archive")),
        ))
        .await
        .map(|_| ())
    }

    // 见 `daytona_api_client/api/sandbox_api.py:12848-12849`（POST /sandbox/{id}/stop）。
    async fn stop_sandbox(&self, id: &str) -> Result<(), ExecError> {
        self.send(self.request(
            reqwest::Method::POST,
            &self.api(&format!("/sandbox/{id}/stop")),
        ))
        .await
        .map(|_| ())
    }

    // 见 `daytona_api_client/api/sandbox_api.py:12557-12558`（POST /sandbox/{id}/start）。
    async fn start_sandbox(&self, id: &str) -> Result<(), ExecError> {
        self.send(self.request(
            reqwest::Method::POST,
            &self.api(&format!("/sandbox/{id}/start")),
        ))
        .await
        .map(|_| ())
    }

    // 见 `daytona_api_client/api/sandbox_api.py:11991-11992`（POST /sandbox/{id}/autostop/{interval}）。
    async fn set_autostop(&self, id: &str, minutes: u32) -> Result<(), ExecError> {
        self.send(self.request(
            reqwest::Method::POST,
            &self.api(&format!("/sandbox/{id}/autostop/{minutes}")),
        ))
        .await
        .map(|_| ())
    }

    // 见 `daytona_api_client/api/sandbox_api.py:7442-7443`（GET /sandbox/{id}/toolbox-proxy-url）。
    pub(crate) async fn toolbox_proxy_url(&self, id: &str) -> Result<String, ExecError> {
        let value = self
            .send_json(self.request(
                reqwest::Method::GET,
                &self.api(&format!("/sandbox/{id}/toolbox-proxy-url")),
            ))
            .await?;
        value
            .get("url")
            .and_then(Value::as_str)
            .map(|url| url.trim_end_matches('/').to_owned())
            .ok_or_else(|| ExecError::Sandbox {
                kind: SandboxFailureKind::Transient,
                message: format!("toolbox-proxy-url 响应缺 url 字段: {value}"),
            })
    }

    /// 端口预览：`GET /sandbox/{id}/ports/{port}/signed-preview-url`（**控制面**，不是 toolbox）。
    ///
    /// 响应形如 `{"url": "...", "expiresAt"?: "..."}`；签名 URL 已把访问 token
    /// 嵌进地址（Daytona 文档 "signed preview URL"），调用方不需要再设
    /// `x-daytona-preview-token` 头。上游若额外回 `token` 字段也照收不误。
    ///
    /// 上游没有这个能力（路由不存在 / 端口未开放 / 部署没启用 preview）时回
    /// **404 / 501**：返回 `Ok(None)`，由桌面层翻成 `DesktopError::Unavailable`。
    /// 这里不猜 URL——猜出来的地址会让前端显示一个永远连不上的 iframe。
    pub(crate) async fn signed_preview_url(
        &self,
        id: &str,
        port: u16,
    ) -> Result<Option<Value>, ExecError> {
        let response = self
            .request(
                reqwest::Method::GET,
                &self.api(&format!("/sandbox/{id}/ports/{port}/signed-preview-url")),
            )
            .send()
            .await
            .map_err(|err| transport_error(&err))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND
            || status == reqwest::StatusCode::NOT_IMPLEMENTED
        {
            return Ok(None);
        }
        if !status.is_success() {
            let code = status.as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(http_error(code, &body));
        }
        if status == reqwest::StatusCode::NO_CONTENT {
            return Ok(Some(Value::Null));
        }
        let text = response.text().await.map_err(|err| transport_error(&err))?;
        if text.trim().is_empty() {
            return Ok(Some(Value::Null));
        }
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|err| ExecError::Sandbox {
                kind: SandboxFailureKind::Transient,
                message: format!("daytona 返回了无法解析的 JSON: {err}; body = {text}"),
            })
    }

    /// toolbox `POST /env`（issue #97 P1）：`{set, unset, unsetValuePrefix}`。
    ///
    /// 只有**新启动**的进程/会话会继承更新后的 env；已在跑的命令保持旧环境
    /// （Daytona 的语义）。响应是更新后的完整 env map。
    async fn update_env(
        &self,
        id: &str,
        set: &[(String, String)],
        unset: &[String],
    ) -> Result<EnvUpdate, ExecError> {
        let mut body = Map::new();
        if !set.is_empty() {
            let mut values = Map::new();
            for (key, value) in set {
                if key.is_empty() || key.contains('\0') {
                    return Err(fatal(format!("环境变量名非法: {key:?}")));
                }
                if value.contains('\0') {
                    return Err(fatal(format!("环境变量值含 NUL: {key}")));
                }
                values.insert(key.clone(), Value::String(value.clone()));
            }
            body.insert("set".to_owned(), Value::Object(values));
        }
        if !unset.is_empty() {
            body.insert("unset".to_owned(), json!(unset));
        }
        let url = self.toolbox_api(id, "/env").await?;
        let value = self
            .send_json(self.request(reqwest::Method::POST, &url).json(&body))
            .await?;
        Ok(parse_env_update(&value))
    }

    // 会话端点（`daytona_toolbox_api_client/api/process_api.py`）。
    // 见 issue #97 P1：`POST /process/session`、`GET /process/session`、
    // `POST /process/session/{sessionId}/exec`、
    // `GET /process/session/{sessionId}/command/{commandId}[/logs]`、
    // `DELETE /process/session/{sessionId}`。
    async fn create_session(&self, id: &str, session_id: &str) -> Result<(), ExecError> {
        if session_id.trim().is_empty() {
            return Err(fatal("session_id 为空"));
        }
        let url = self.toolbox_api(id, "/process/session").await?;
        self.send(
            self.request(reqwest::Method::POST, &url)
                .json(&json!({ "sessionId": session_id })),
        )
        .await
        .map(|_| ())
    }

    async fn list_sessions(&self, id: &str) -> Result<Vec<String>, ExecError> {
        let url = self.toolbox_api(id, "/process/session").await?;
        let value = self
            .send_json(self.request(reqwest::Method::GET, &url))
            .await?;
        Ok(parse_session_ids(&value))
    }

    async fn delete_session(&self, id: &str, session_id: &str) -> Result<(), ExecError> {
        let path = format!("/process/session/{}", path_segment(session_id.trim()));
        let url = self.toolbox_api(id, &path).await?;
        // 会话已经不在了也算删好（幂等）。
        tolerate_gone(
            self.send(self.request(reqwest::Method::DELETE, &url))
                .await
                .map(|_| ()),
        )
    }

    async fn execute_session_command(
        &self,
        id: &str,
        session_id: &str,
        argv: &[String],
        run_async: bool,
    ) -> Result<SessionCommand, ExecError> {
        let command = shell_join(argv)?;
        let path = format!("/process/session/{}/exec", path_segment(session_id.trim()));
        let url = self.toolbox_api(id, &path).await?;
        let value = self
            .send_json(
                self.request(reqwest::Method::POST, &url)
                    .json(&json!({ "command": command, "runAsync": run_async })),
            )
            .await?;
        Ok(parse_session_command(&value))
    }

    async fn session_logs(
        &self,
        id: &str,
        session_id: &str,
        command_id: &str,
    ) -> Result<SessionLogs, ExecError> {
        let path = format!(
            "/process/session/{}/command/{}/logs",
            path_segment(session_id.trim()),
            path_segment(command_id.trim())
        );
        let url = self.toolbox_api(id, &path).await?;
        let value = self
            .send_json(self.request(reqwest::Method::GET, &url))
            .await?;
        Ok(parse_session_logs(&value))
    }

    async fn session_command(
        &self,
        id: &str,
        session_id: &str,
        command_id: &str,
    ) -> Result<SessionCommand, ExecError> {
        let path = format!(
            "/process/session/{}/command/{}",
            path_segment(session_id.trim()),
            path_segment(command_id.trim())
        );
        let url = self.toolbox_api(id, &path).await?;
        let value = self
            .send_json(self.request(reqwest::Method::GET, &url))
            .await?;
        Ok(parse_session_command(&value))
    }

    /// toolbox `GET /system/metrics`（issue #97 P1，当前时刻采样）。
    async fn metrics(&self, id: &str) -> Result<SandboxMetrics, ExecError> {
        let url = self.toolbox_api(id, "/system/metrics").await?;
        let value = self
            .send_json(self.request(reqwest::Method::GET, &url))
            .await?;
        Ok(parse_metrics(&value))
    }
}

/// 幂等动词的 404：机器已经没了，动作的目的已经达成，不算失败。
fn tolerate_gone(result: Result<(), ExecError>) -> Result<(), ExecError> {
    match result {
        Err(ExecError::Sandbox {
            kind: SandboxFailureKind::Gone,
            ..
        }) => Ok(()),
        other => other,
    }
}

// ---------------------------------------------------------------- provider

/// 一个工作区的宿主根 ↔ 沙箱根。
///
/// 由 `create` 从 `SandboxSpec.mounts` 记录，`exec_server` / `map_path` 用同一份。
#[derive(Debug, Clone, PartialEq, Eq)]
struct WorkspaceMapping {
    sandbox_id: String,
    host_root: PathBuf,
    sandbox_root: String,
}

/// Daytona 托管的远端沙箱。
#[derive(Debug, Clone)]
pub struct DaytonaProvider {
    client: Arc<DaytonaClient>,
    snapshot: Option<String>,
    target: Option<String>,
    /// 资源档位；`None` = 不按档位派生资源/snapshot。
    tier: Option<SandboxTier>,
    /// 沙箱里工作区的根（`ROOSTBOT_DAYTONA_ROOT`，默认 `/home/workspace`）。
    root: String,
    /// 创建时带上的网络白名单（空 = 不发送，走 Daytona 默认策略）。
    allowlist: NetworkAllowlist,
    /// 已创建过的工作区映射（按宿主根去重；最长前缀优先）。
    mappings: Arc<Mutex<Vec<WorkspaceMapping>>>,
    /// 同一沙箱的种子初始化串行锁：并发 `create` 不会在初始化未完成时"成功"。
    seed_locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    /// 宿主不可用 / 瞬时失败持续多久后允许重建（issue #97 P1）。
    rebuild_after: Duration,
    /// 每台沙箱第一次看到宿主不可用 / 瞬时失败的时刻（错误恢复编排用）。
    host_unavailable_since: Arc<Mutex<HashMap<String, Instant>>>,
}

impl DaytonaProvider {
    #[must_use]
    pub fn new(api_key: impl Into<String>, base_url: impl Into<String>) -> Self {
        let base_url = base_url.into();
        let base_url = if base_url.trim().is_empty() {
            DEFAULT_DAYTONA_BASE_URL.to_owned()
        } else {
            base_url
        };
        Self {
            client: Arc::new(DaytonaClient::new(api_key, base_url)),
            snapshot: None,
            target: None,
            tier: None,
            root: DEFAULT_SANDBOX_ROOT.to_owned(),
            allowlist: NetworkAllowlist::default(),
            mappings: Arc::new(Mutex::new(Vec::new())),
            seed_locks: Arc::new(Mutex::new(HashMap::new())),
            rebuild_after: Duration::from_secs(10 * 60),
            host_unavailable_since: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 注入客户端（测试用：指向 `fake_http`）。
    #[must_use]
    pub fn with_client(client: Arc<DaytonaClient>) -> Self {
        Self {
            client,
            snapshot: None,
            target: None,
            tier: None,
            root: DEFAULT_SANDBOX_ROOT.to_owned(),
            allowlist: NetworkAllowlist::default(),
            mappings: Arc::new(Mutex::new(Vec::new())),
            seed_locks: Arc::new(Mutex::new(HashMap::new())),
            rebuild_after: Duration::from_secs(10 * 60),
            host_unavailable_since: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 宿主不可用 / 瞬时失败持续多久后允许重建（0 = 立即重建）。
    #[must_use]
    pub fn with_rebuild_after_minutes(mut self, minutes: u32) -> Self {
        self.rebuild_after = Duration::from_secs(u64::from(minutes) * 60);
        self
    }

    /// 默认 snapshot（`spec.image` 优先）。
    #[must_use]
    pub fn with_snapshot(mut self, snapshot: Option<String>) -> Self {
        self.snapshot = snapshot;
        self
    }

    #[must_use]
    pub fn with_target(mut self, target: Option<String>) -> Self {
        self.target = target;
        self
    }

    /// 资源档位（`ROOSTBOT_DAYTONA_TIER`）。
    #[must_use]
    pub fn with_tier(mut self, tier: Option<SandboxTier>) -> Self {
        self.tier = tier;
        self
    }

    /// 创建时带上的网络白名单（`ROOSTBOT_DAYTONA_DOMAIN_ALLOWLIST` /
    /// `ROOSTBOT_DAYTONA_NETWORK_ALLOWLIST`；空 = 不发送，旧行为）。
    #[must_use]
    pub fn with_allowlist(mut self, allowlist: NetworkAllowlist) -> Self {
        self.allowlist = allowlist;
        self
    }

    /// 沙箱里工作区的根目录（`ROOSTBOT_DAYTONA_ROOT`）。
    #[must_use]
    pub fn with_root(mut self, root: impl Into<String>) -> Self {
        let root = root.into();
        if !root.trim().is_empty() {
            root.trim().trim_end_matches('/').clone_into(&mut self.root);
        }
        self
    }

    /// 宿主工作区根 → 沙箱路径（不要求先 `create`）。
    #[must_use]
    pub fn workspace_path(&self, host_root: &Path) -> String {
        sandbox_workspace_path(&self.root, host_root)
    }

    fn remember_workspace(&self, sandbox_id: &str, host_root: &Path, sandbox_root: &str) {
        let Ok(mut mappings) = self.mappings.lock() else {
            return;
        };
        if let Some(existing) = mappings.iter_mut().find(|m| m.sandbox_id == sandbox_id) {
            existing.host_root = host_root.to_path_buf();
            sandbox_root.clone_into(&mut existing.sandbox_root);
        } else {
            mappings.push(WorkspaceMapping {
                sandbox_id: sandbox_id.to_owned(),
                host_root: host_root.to_path_buf(),
                sandbox_root: sandbox_root.to_owned(),
            });
        }
    }

    /// 取这个沙箱的种子初始化串行锁（进程内、按 sandbox id）。
    fn seed_lock(&self, sandbox_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self
            .seed_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Arc::clone(locks.entry(sandbox_id.to_owned()).or_default())
    }

    /// 沙箱 id → 已记录的工作区映射。
    fn mapping_for(&self, sandbox_id: &str) -> Option<WorkspaceMapping> {
        self.mappings
            .lock()
            .ok()?
            .iter()
            .find(|mapping| mapping.sandbox_id == sandbox_id)
            .cloned()
    }

    /// 记录宿主 → 沙箱的工作区映射；新沙箱时把宿主工作区当作**冷启动种子**
    /// 上传，复用沙箱时先确认它真的初始化完成。
    ///
    /// **只有本次 `create` 真的新建了沙箱才允许 seed**（issue #174，方案 A）：
    /// 复用/唤醒已有沙箱时，沙箱里的内容已经是权威——控制面重启后再次上传宿主
    /// 旧副本，会把用户在沙箱里新写/改过的文件覆盖掉。
    ///
    /// 初始化状态持久化在**沙箱内**（`seed-pending` / `seeded` 标记），所以
    /// 控制面重启也能识别"没种完"的沙箱并补种，而不是把空/半成品当权威
    /// （第 2 轮评审：上传失败且销毁失败、create 后崩溃两条路径）。
    async fn attach_workspace(
        &self,
        handle: &SandboxHandle,
        spec: &SandboxSpec,
        seed: bool,
    ) -> Result<(), ExecError> {
        let Some((host_root, _)) = spec.mounts.first() else {
            return Ok(());
        };
        let host_root = PathBuf::from(host_root);
        let sandbox_root = self.workspace_path(&host_root);
        // 映射每个进程都要重新记一次：`exec_server` / `map_path` 靠它把宿主路径
        // 换成沙箱路径；即使不 seed（复用已有沙箱）也不能省。
        self.remember_workspace(&handle.id, &host_root, &sandbox_root);
        let exec = DaytonaExecServer::new(Arc::clone(&self.client), handle.id.clone())
            .with_workspace(host_root.clone(), sandbox_root.clone());
        if seed {
            return self
                .seed_workspace(&exec, handle, &host_root, &sandbox_root, spec)
                .await;
        }
        self.ensure_workspace_initialized(&exec, handle, &host_root, &sandbox_root, spec)
            .await
    }

    /// 复用沙箱时确认初始化状态；只有明确"没种完/还是空的"才补种。
    ///
    /// 已初始化的沙箱走 [`Self::refresh_initialized_workspace`]：签名 + TTL 命中
    /// 直接跳过；不命中时只补宿主侧新增的文件，绝不覆盖沙箱里的权威内容。
    async fn ensure_workspace_initialized(
        &self,
        exec: &DaytonaExecServer,
        handle: &SandboxHandle,
        host_root: &Path,
        sandbox_root: &str,
        spec: &SandboxSpec,
    ) -> Result<(), ExecError> {
        let done = seed_state_path(sandbox_root, &handle.id, "done");
        if seed_marker_exists(exec, &done).await? {
            return self
                .refresh_initialized_workspace(exec, handle, host_root, sandbox_root, spec)
                .await;
        }
        let pending = seed_state_path(sandbox_root, &handle.id, "pending");
        if seed_marker_exists(exec, &pending).await? {
            tracing::warn!(
                sandbox = %handle.id,
                "上次种子上传没有完成，复用沙箱时补种"
            );
            return self
                .seed_workspace(exec, handle, host_root, sandbox_root, spec)
                .await;
        }
        // 无任何标记：可能是旧版本创建的沙箱（里面有内容，按权威保留），
        // 也可能是 create 成功后立刻崩溃（工作区是空的，需要补种）。
        // 只按"根目录是否为空"判定，避免覆盖旧沙箱里的文件。
        let empty = match exec.list(sandbox_root).await {
            // 只看"除了我们自己的 `.roostbot` 之外还有没有内容"：
            // 崩溃可能发生在写 pending 标记之前、`.roostbot` 目录刚建好之后。
            Ok(entries) => workspace_looks_empty(&entries),
            Err(ExecError::Sandbox {
                kind: SandboxFailureKind::Gone,
                ..
            }) => true,
            Err(err) => return Err(err),
        };
        if empty {
            tracing::info!(
                sandbox = %handle.id,
                "沙箱工作区为空且没有初始化标记，补种宿主种子"
            );
            return self
                .seed_workspace(exec, handle, host_root, sandbox_root, spec)
                .await;
        }
        // 旧沙箱：内容就是权威，只补一个"已完成初始化"标记，不上传。
        write_seed_marker(exec, &done, "adopted").await
    }

    /// 上传宿主种子并落 `seeded` 标记。失败时 best-effort 销毁沙箱；销毁失败
    /// 不要紧——`seed-pending` 标记还在，下次复用会重新补种。
    async fn seed_workspace(
        &self,
        exec: &DaytonaExecServer,
        handle: &SandboxHandle,
        host_root: &Path,
        sandbox_root: &str,
        spec: &SandboxSpec,
    ) -> Result<(), ExecError> {
        // 同一沙箱的并发 create 串行化：后到的调用要么看到 `seeded` 直接返回，
        // 要么等前一次失败后重新补种——绝不在前一次还没结束时报告成功
        // （第 3 轮评审：并发 create 不能交付未完成初始化的沙箱）。
        let lock = self.seed_lock(&handle.id);
        let _guard = lock.lock().await;
        let done = seed_state_path(sandbox_root, &handle.id, "done");
        if seed_marker_exists(exec, &done).await? {
            tracing::info!(
                sandbox = %handle.id,
                "并发 create 等待期间种子已完成，跳过上传（cached）"
            );
            return Ok(());
        }
        let pending = seed_state_path(sandbox_root, &handle.id, "pending");
        if let Err(err) = write_seed_marker(exec, &pending, "pending").await {
            self.cleanup_failed_seed(handle).await;
            return Err(err);
        }
        let report = match exec.upload_tree(host_root).await {
            Ok(report) => report,
            Err(err) => {
                self.cleanup_failed_seed(handle).await;
                return Err(err);
            }
        };
        if !report.skipped.is_empty() {
            // 不能静默丢：写一份清单进沙箱（文件工具/面板可读），同时 error 日志。
            tracing::error!(
                sandbox = %handle.id,
                skipped = report.skipped.len(),
                "冷启动种子跳过了部分宿主文件（超过种子上限）"
            );
            let body = format!(
                "宿主工作区有 {} 条文件没有进入沙箱（超过种子上限；最多逐条列出 {} 条）。\n\
                 这些文件在沙箱权威下不可见；宿主副本仍在。\n\
                 缩小工作区，或等支持流式上传后再迁移。\n\n{}",
                report.skipped.len(),
                UPLOAD_SKIP_REPORT_MAX,
                report.skipped.join("\n")
            );
            let report_path = seed_state_path(sandbox_root, &handle.id, "skipped.txt");
            if let Err(err) = exec
                .write_file(&report_path, &body, &SandboxPolicy::DangerFullAccess)
                .await
            {
                // 清单都写不下去就不能标 initialized——否则用户永远不知道少了什么。
                tracing::error!(sandbox = %handle.id, error = %err, "写种子跳过清单失败");
                self.cleanup_failed_seed(handle).await;
                return Err(err);
            }
        }
        if let Err(err) = write_seed_marker(exec, &done, "seeded").await {
            self.cleanup_failed_seed(handle).await;
            return Err(err);
        }
        remove_seed_marker(exec, &pending).await;
        let cache = AssetSyncCache {
            workspace_id: spec.workspace_id.clone(),
            signature: asset_signature(&spec.workspace_id, &spec.env, &report.manifest),
            synced_at_ms: now_unix_ms(),
            files: report
                .manifest
                .iter()
                .map(|entry| entry.relative.clone())
                .collect(),
        };
        // 缓存写不进去不影响"种子已完成"这一事实（done 标记才是正确性依据），
        // 只是下一次 create 会走保守路径（不覆盖沙箱）重新记基线。
        if let Err(err) = write_asset_sync_cache(
            exec,
            &asset_sync_cache_path(sandbox_root, &handle.id),
            &cache,
        )
        .await
        {
            tracing::warn!(sandbox = %handle.id, error = %err, "写资产同步缓存失败（下次会重建）");
        }
        tracing::info!(
            sandbox = %handle.id,
            host = %host_root.display(),
            files = report.uploaded,
            signature = %cache.signature,
            "daytona 沙箱已同步宿主工作区（冷启动种子，synced）"
        );
        Ok(())
    }

    /// 已初始化沙箱的同步检查（issue #215）。
    ///
    /// 判定顺序：
    /// 1. 缓存存在、工作区一致、签名一致且 `now - synced_at < 30s` → **cached**；
    /// 2. 否则（签名变化 / TTL 过期 / 无缓存）只把宿主侧**新增**的文件补进沙箱，
    ///    不覆盖沙箱里已有的文件（ADR 0030：沙箱是权威）；
    /// 3. 无缓存 / 租户不匹配的旧沙箱按"已采纳"处理：只记基线，不上传。
    async fn refresh_initialized_workspace(
        &self,
        exec: &DaytonaExecServer,
        handle: &SandboxHandle,
        host_root: &Path,
        sandbox_root: &str,
        spec: &SandboxSpec,
    ) -> Result<(), ExecError> {
        // 与种子共用一把锁：并发 create 只会有一次真正执行补缺失。
        let lock = self.seed_lock(&handle.id);
        let _guard = lock.lock().await;

        let started = Instant::now();
        let scan = scan_workspace(host_root);
        let signature = asset_signature(&spec.workspace_id, &spec.env, &scan.manifest);
        let cache_path = asset_sync_cache_path(sandbox_root, &handle.id);
        let cache = read_asset_sync_cache(exec, &cache_path).await?;
        let now = now_unix_ms();

        let Some(cache) = cache else {
            // 没有缓存：可能是 #215 之前创建的沙箱，也可能缓存被清掉。
            // 沙箱内容仍是权威——只记录基线，绝不 upload_tree。
            Self::record_asset_baseline(exec, &cache_path, spec, &signature, &scan, now).await;
            tracing::info!(
                sandbox = %handle.id,
                workspace = %spec.workspace_id,
                "资产同步基线已记录（无缓存，不覆盖沙箱，cached）"
            );
            return Ok(());
        };

        if cache.workspace_id != spec.workspace_id {
            // 租户隔离：不信任别的 workspace 留下的缓存，也绝不拿当前宿主覆盖沙箱。
            Self::record_asset_baseline(exec, &cache_path, spec, &signature, &scan, now).await;
            tracing::warn!(
                sandbox = %handle.id,
                workspace = %spec.workspace_id,
                cached_workspace = %cache.workspace_id,
                "资产同步缓存的工作区不匹配，已重建基线（cached）"
            );
            return Ok(());
        }

        if cache_is_fresh(&cache, &spec.workspace_id, &signature, now, ASSET_SYNC_TTL) {
            tracing::info!(
                sandbox = %handle.id,
                workspace = %spec.workspace_id,
                ttl_ms = ASSET_SYNC_TTL.as_millis() as u64,
                signature = %signature,
                "资产/技能签名未变，同步缓存命中（cached）"
            );
            return Ok(());
        }

        // 过期或签名变化：只补缺失。已有的文件一律不重传——它们可能是
        // 用户在沙箱里改过的新版本。
        let known: HashSet<&str> = cache.files.iter().map(String::as_str).collect();
        let missing: Vec<UploadFile> = scan
            .files
            .into_iter()
            .filter(|file| !known.contains(file.relative.as_str()))
            .collect();
        if !missing.is_empty() {
            exec.upload_files(&missing).await?;
        }
        let next = AssetSyncCache {
            workspace_id: spec.workspace_id.clone(),
            signature,
            synced_at_ms: now_unix_ms(),
            files: scan
                .manifest
                .iter()
                .map(|entry| entry.relative.clone())
                .collect(),
        };
        if let Err(err) = write_asset_sync_cache(exec, &cache_path, &next).await {
            tracing::warn!(sandbox = %handle.id, error = %err, "写资产同步缓存失败（下次会重试）");
        }
        tracing::info!(
            sandbox = %handle.id,
            workspace = %spec.workspace_id,
            uploaded = missing.len(),
            files = next.files.len(),
            duration_ms = started.elapsed().as_millis() as u64,
            signature = %next.signature,
            "资产/技能同步缓存失效，已执行同步（只补缺失，synced）"
        );
        Ok(())
    }

    /// 记录一份不上传任何内容的基线缓存（旧沙箱 / 租户不匹配）。
    async fn record_asset_baseline(
        exec: &DaytonaExecServer,
        cache_path: &str,
        spec: &SandboxSpec,
        signature: &str,
        scan: &WorkspaceScan,
        now_ms: u64,
    ) {
        let cache = AssetSyncCache {
            workspace_id: spec.workspace_id.clone(),
            signature: signature.to_owned(),
            synced_at_ms: now_ms,
            files: scan
                .manifest
                .iter()
                .map(|entry| entry.relative.clone())
                .collect(),
        };
        if let Err(err) = write_asset_sync_cache(exec, cache_path, &cache).await {
            tracing::warn!(error = %err, "写资产同步基线失败（下次会重试）");
        }
    }

    /// 种子失败后的清理：优先销毁没种完的沙箱；销毁失败时 `pending` 标记会让
    /// 下次复用走补种路径。
    async fn cleanup_failed_seed(&self, handle: &SandboxHandle) {
        if let Err(remove_err) = tolerate_gone(self.client.delete_sandbox(&handle.id).await) {
            tracing::warn!(
                sandbox = %handle.id,
                error = %remove_err,
                "种子上传失败后清理沙箱失败；下次 create 会按 pending 标记补种"
            );
        }
    }

    /// 轮询到 `Ready`。`Gone` 立刻失败；超时按 `Transient`（机器可能还在起）。
    async fn wait_ready(&self, id: &str, timeout_ms: u64) -> Result<SandboxState, ExecError> {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
        loop {
            let value = self.client.get_sandbox(id).await?;
            let state = state_from_value(&value);
            match state {
                SandboxState::Ready => return Ok(state),
                SandboxState::Gone => {
                    return Err(ExecError::Sandbox {
                        kind: SandboxFailureKind::Gone,
                        message: format!("sandbox {id} 启动后不可用（state = {value}）"),
                    });
                }
                _ => {}
            }
            if Instant::now() >= deadline {
                return Err(ExecError::Sandbox {
                    kind: SandboxFailureKind::Transient,
                    message: format!(
                        "等 sandbox {id} 就绪超时（{timeout_ms} ms，最后状态 {state:?}）"
                    ),
                });
            }
            tokio::time::sleep(READY_POLL_INTERVAL).await;
        }
    }
}

// ---------------------------------------------------------------- 能力实现（issue #97 P1）
//
// 每个能力都只持有 `Arc<DaytonaClient>`（恢复需要 provider 本身），由
// `SandboxProvider` 的访问点按需构造。能力 trait 定义在 `roostbot-exec`，
// local / docker / ssh 不需要实现自己没有的能力。

/// 二进制文件传输：toolbox `/files/download` ↔ `/files/upload-v2`。
#[derive(Debug)]
struct DaytonaFileTransfer {
    client: Arc<DaytonaClient>,
}

#[async_trait::async_trait]
impl FileTransferProvider for DaytonaFileTransfer {
    async fn read_file_bytes(
        &self,
        handle: &SandboxHandle,
        path: &str,
    ) -> Result<Vec<u8>, ExecError> {
        if path.is_empty() {
            return Err(fatal("路径为空"));
        }
        let url = self
            .client
            .toolbox_api(&handle.id, "/files/download")
            .await?;
        let response = self
            .client
            .send(
                self.client
                    .request(reqwest::Method::GET, &url)
                    .query(&[("path", path)]),
            )
            .await?;
        // `.bytes()` 不经过 UTF-8：截图 / zip / 二进制制品按原字节返回。
        let bytes = response
            .bytes()
            .await
            .map_err(|err| transport_error(&err))?;
        Ok(bytes.to_vec())
    }

    async fn write_file_bytes(
        &self,
        handle: &SandboxHandle,
        path: &str,
        bytes: &[u8],
        policy: &SandboxPolicy,
    ) -> Result<(), ExecError> {
        if path.is_empty() {
            return Err(fatal("路径为空"));
        }
        if !policy.allows_write(path) {
            return Err(ExecError::Denied(format!("当前沙箱策略不允许写 {path}")));
        }
        let url = self
            .client
            .toolbox_api(&handle.id, "/files/upload-v2")
            .await?;
        let form = reqwest::multipart::Form::new().part(
            "file",
            reqwest::multipart::Part::bytes(bytes.to_vec()).file_name("contents"),
        );
        self.client
            .send(
                self.client
                    .request(reqwest::Method::POST, &url)
                    .query(&[("path", path)])
                    .multipart(form),
            )
            .await
            .map(|_| ())
    }
}

/// 运行时 env 更新：toolbox `POST /env`。
#[derive(Debug)]
struct DaytonaEnv {
    client: Arc<DaytonaClient>,
}

#[async_trait::async_trait]
impl EnvProvider for DaytonaEnv {
    async fn update_env(
        &self,
        handle: &SandboxHandle,
        set: &[(String, String)],
        unset: &[String],
    ) -> Result<EnvUpdate, ExecError> {
        self.client.update_env(&handle.id, set, unset).await
    }
}

/// 长命令会话：toolbox `/process/session*`。
#[derive(Debug)]
struct DaytonaSessions {
    client: Arc<DaytonaClient>,
}

#[async_trait::async_trait]
impl SessionProvider for DaytonaSessions {
    async fn create_session(
        &self,
        handle: &SandboxHandle,
        session_id: &str,
    ) -> Result<(), ExecError> {
        self.client.create_session(&handle.id, session_id).await
    }

    async fn list_sessions(&self, handle: &SandboxHandle) -> Result<Vec<String>, ExecError> {
        self.client.list_sessions(&handle.id).await
    }

    async fn delete_session(
        &self,
        handle: &SandboxHandle,
        session_id: &str,
    ) -> Result<(), ExecError> {
        self.client.delete_session(&handle.id, session_id).await
    }

    async fn execute_session_command(
        &self,
        handle: &SandboxHandle,
        session_id: &str,
        argv: &[String],
        run_async: bool,
    ) -> Result<SessionCommand, ExecError> {
        self.client
            .execute_session_command(&handle.id, session_id, argv, run_async)
            .await
    }

    async fn session_logs(
        &self,
        handle: &SandboxHandle,
        session_id: &str,
        command_id: &str,
    ) -> Result<SessionLogs, ExecError> {
        self.client
            .session_logs(&handle.id, session_id, command_id)
            .await
    }

    async fn session_command(
        &self,
        handle: &SandboxHandle,
        session_id: &str,
        command_id: &str,
    ) -> Result<SessionCommand, ExecError> {
        self.client
            .session_command(&handle.id, session_id, command_id)
            .await
    }
}

/// 资源采样：toolbox `GET /system/metrics`（当前时刻）。
#[derive(Debug)]
struct DaytonaMetrics {
    client: Arc<DaytonaClient>,
}

#[async_trait::async_trait]
impl MetricsProvider for DaytonaMetrics {
    async fn metrics(&self, handle: &SandboxHandle) -> Result<SandboxMetrics, ExecError> {
        self.client.metrics(&handle.id).await
    }
}

/// 错误恢复编排：按失败分类决定"等一等"还是"换一台"。
#[derive(Debug)]
struct DaytonaRecovery {
    provider: DaytonaProvider,
}

impl DaytonaRecovery {
    /// 机器已经恢复/重建成功：清掉宿主不可用的计时。
    fn clear_host_unavailable(&self, handle: &SandboxHandle) {
        if let Ok(mut map) = self.provider.host_unavailable_since.lock() {
            map.remove(&handle.id);
        }
    }

    /// 换一台：旧机器 best-effort 销毁，再走一次 `create`（幂等）。
    ///
    /// `HostLost` 的旧机器可能还留作抢救（#43 的备份），但同名 create 要求
    /// 名字空闲；销毁失败就让错误上抛，调用方下一轮再试。
    async fn rebuild(
        &self,
        handle: &SandboxHandle,
        spec: SandboxSpec,
    ) -> Result<SandboxHandle, ExecError> {
        if let Err(err) = tolerate_gone(self.provider.client.delete_sandbox(&handle.id).await) {
            tracing::warn!(
                sandbox = %handle.id,
                error = %err,
                "错误恢复：销毁旧沙箱失败，继续尝试 create"
            );
        }
        let rebuilt = self.provider.create(spec).await?;
        self.clear_host_unavailable(handle);
        Ok(rebuilt)
    }
}

#[async_trait::async_trait]
impl RecoveryProvider for DaytonaRecovery {
    async fn recover(
        &self,
        handle: &SandboxHandle,
        spec: SandboxSpec,
    ) -> Result<SandboxHandle, ExecError> {
        match self.provider.state(handle).await {
            // 机器还活着：不折腾。
            Ok(SandboxState::Ready) => {
                self.clear_host_unavailable(handle);
                Ok(handle.clone())
            }
            // 睡着 / 归档 / 正在起：`create` 会唤醒或等就绪（可恢复，文件还在）。
            Ok(SandboxState::Starting | SandboxState::Stopped | SandboxState::Archived) => {
                let recovered = self.provider.create(spec).await?;
                self.clear_host_unavailable(handle);
                Ok(recovered)
            }
            // 名字可以复用：重建。
            Ok(SandboxState::Gone) => self.rebuild(handle, spec).await,
            Err(err) => {
                let kind = self.provider.classify_error(&err);
                if self.should_rebuild(handle, kind) {
                    self.rebuild(handle, spec).await
                } else {
                    Err(err)
                }
            }
        }
    }

    fn should_rebuild(&self, handle: &SandboxHandle, kind: SandboxFailureKind) -> bool {
        match kind {
            // 机器已经没了 / 宿主彻底丢失：没有"等一等"的意义。
            SandboxFailureKind::Gone | SandboxFailureKind::HostLost => true,
            // 宿主暂时不可用：持续超过阈值再换；第一次看到只记账。
            SandboxFailureKind::HostUnavailable => {
                let now = Instant::now();
                let Ok(mut seen) = self.provider.host_unavailable_since.lock() else {
                    return false;
                };
                let first = *seen.entry(handle.id.clone()).or_insert(now);
                self.provider.rebuild_after.is_zero()
                    || now.duration_since(first) >= self.provider.rebuild_after
            }
            // 限流 / 5xx / 参数错：先重试或找人，不换机器。
            SandboxFailureKind::Transient | SandboxFailureKind::Fatal => false,
        }
    }
}

#[async_trait::async_trait]
impl SandboxProvider for DaytonaProvider {
    fn kind(&self) -> SandboxProviderKind {
        SandboxProviderKind::Daytona
    }

    /// 与 `create` 同一套命名（`roostbot-ws-<12>`），不先查也能停机/查状态。
    fn handle_for(&self, workspace_id: &str) -> SandboxHandle {
        SandboxHandle::new(sandbox_name(workspace_id), SandboxProviderKind::Daytona)
    }

    /// 预览：**不实现**（显式 `None`）。
    ///
    /// Daytona 的预览地址在 Python SDK 的 `get_preview_url` 里，属于本仓库
    /// `docs/design/sandbox-providers.md` §5 明确不迁的能力（没有 Rust 端点抄写目标、
    /// 也没有前端 iframe 契约）。返回 `None` → HTTP 501 `preview_unsupported`，
    /// 而不是拼一个 `https://<port>-<id>.proxy.daytona.work` 猜出来的地址。
    fn preview(&self) -> Option<std::sync::Arc<dyn roostbot_ports::PreviewProvider>> {
        None
    }

    fn file_transfer(&self) -> Option<Arc<dyn FileTransferProvider>> {
        Some(Arc::new(DaytonaFileTransfer {
            client: Arc::clone(&self.client),
        }))
    }

    fn sessions(&self) -> Option<Arc<dyn SessionProvider>> {
        Some(Arc::new(DaytonaSessions {
            client: Arc::clone(&self.client),
        }))
    }

    fn env_update(&self) -> Option<Arc<dyn EnvProvider>> {
        Some(Arc::new(DaytonaEnv {
            client: Arc::clone(&self.client),
        }))
    }

    fn metrics(&self) -> Option<Arc<dyn MetricsProvider>> {
        Some(Arc::new(DaytonaMetrics {
            client: Arc::clone(&self.client),
        }))
    }

    fn recovery(&self) -> Option<Arc<dyn RecoveryProvider>> {
        Some(Arc::new(DaytonaRecovery {
            provider: self.clone(),
        }))
    }

    /// 宿主工作区根 → 沙箱路径。
    ///
    /// 用 `create` 记录下来的映射做**最长宿主前缀**匹配：工作区之外的宿主路径
    /// （工具临时文件、`/tmp/...`）返回 `None`，由调用方拒绝或告警。
    ///
    /// 注意：provider 级方法没有 `handle` 参数，多工作区下只做最长前缀消歧；
    /// 真正执行用的 [`DaytonaExecServer::map_path`] 绑定单一沙箱，语义更严格。
    fn map_path(&self, host: &Path) -> Option<String> {
        let mappings = self.mappings.lock().ok()?;
        mappings
            .iter()
            .filter(|mapping| host.starts_with(&mapping.host_root))
            .max_by_key(|mapping| mapping.host_root.as_os_str().len())
            .and_then(|mapping| map_workspace_path(&mapping.host_root, &mapping.sandbox_root, host))
    }

    /// 幂等：同名沙箱已存在就复用/唤醒，不再开第二台（与 docker 的固定容器名一致）。
    ///
    /// 这也是 `stop` 的"可恢复"落地的地方：`stop` 之后同一个 workspace 再 `create`，
    /// 会走 `POST /sandbox/{id}/start` 把它叫醒（归档的走 restore → restoring）。
    /// trait 里没有单独的 `start`/`resume` 动词，恢复语义由 `create` 承担。
    async fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle, ExecError> {
        let spec = apply_tier(spec, self.tier, self.snapshot.as_deref());
        // 空清单 = 不发送白名单字段（旧行为：Daytona 默认网络策略）。
        let allowlist = (!self.allowlist.is_empty()).then_some(&self.allowlist);
        let body = create_body(
            &spec,
            self.snapshot.as_deref(),
            self.target.as_deref(),
            allowlist,
        )?;
        let name = sandbox_name(&spec.workspace_id);

        // 先按名字查（API 的 `sandboxIdOrName` 两用，见 sandbox_api.py:4056）。
        let existing = match self.client.get_sandbox(&name).await {
            Ok(value) => Some(value),
            // 404 = 没有同名沙箱，正常新建。
            Err(ExecError::Sandbox {
                kind: SandboxFailureKind::Gone,
                ..
            }) => None,
            Err(err) => return Err(err),
        };
        if let Some((id, state)) = existing.as_ref().and_then(existing_sandbox) {
            let handle = SandboxHandle::new(id.to_owned(), SandboxProviderKind::Daytona);
            match state {
                SandboxState::Ready => {
                    // 已有沙箱：先确认初始化状态。已初始化就只记映射，**不上传**
                    // 宿主种子（沙箱内容才是权威）；没种完/还是空的才补种。
                    self.attach_workspace(&handle, &spec, false).await?;
                    return Ok(handle);
                }
                // 睡着/归档：叫醒它，文件还在；初始化状态检查同上。
                SandboxState::Stopped | SandboxState::Archived => {
                    self.client.start_sandbox(id).await?;
                    self.wait_ready(id, spec.ready_timeout_ms).await?;
                    self.attach_workspace(&handle, &spec, false).await?;
                    return Ok(handle);
                }
                // 正在起（可能是上一次 create 的余波）：等它，再确认初始化状态。
                SandboxState::Starting => {
                    self.wait_ready(id, spec.ready_timeout_ms).await?;
                    self.attach_workspace(&handle, &spec, false).await?;
                    return Ok(handle);
                }
                // 已经销毁：名字可以复用，继续新建。
                SandboxState::Gone => {}
            }
        }

        let value = self.client.create_sandbox(body).await?;
        let id = value
            .get("id")
            .and_then(Value::as_str)
            .ok_or_else(|| ExecError::Sandbox {
                kind: SandboxFailureKind::Transient,
                message: format!("create 响应缺 id: {value}"),
            })?
            .to_owned();
        let handle = SandboxHandle::new(id.clone(), SandboxProviderKind::Daytona);
        // create 返回 `starting` 是常态：等它真的能跑工具再交出去。
        if state_from_value(&value) != SandboxState::Ready {
            self.wait_ready(&id, spec.ready_timeout_ms).await?;
        }
        // 只有**这次真正新建**的沙箱才上传宿主种子（冷启动种子）。
        self.attach_workspace(&handle, &spec, true).await?;
        Ok(handle)
    }

    async fn state(&self, handle: &SandboxHandle) -> Result<SandboxState, ExecError> {
        match self.client.get_sandbox(&handle.id).await {
            Ok(value) => Ok(state_from_value(&value)),
            // 机器不存在是**状态**，不是错误：调用方要能据此决定重建。
            Err(ExecError::Sandbox {
                kind: SandboxFailureKind::Gone,
                ..
            }) => Ok(SandboxState::Gone),
            Err(err) => Err(err),
        }
    }

    /// 停：可恢复（`POST /sandbox/{id}/stop`）。已经没了也算停好（幂等）。
    async fn stop(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        tolerate_gone(self.client.stop_sandbox(&handle.id).await)
    }

    /// 归档：释放计算，只剩备份（`POST /sandbox/{id}/archive`）。
    async fn archive(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        tolerate_gone(self.client.archive_sandbox(&handle.id).await)
    }

    /// 销毁（`DELETE /sandbox/{id}`）。已经没了也算删好（幂等）。
    async fn remove(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        tolerate_gone(self.client.delete_sandbox(&handle.id).await)
    }

    async fn set_auto_stop(&self, handle: &SandboxHandle, minutes: u32) -> Result<(), ExecError> {
        self.client.set_autostop(&handle.id, minutes).await
    }

    /// Daytona 原始元数据 + 我们能稳定回答的运行时事实（issue #97 P2）。
    ///
    /// 在原对象上**追加**字段，不包裹、不覆盖供应商字段：`state` / `created_at`
    /// 等既有消费方（`roostbot-api` 的 `RuntimeFacts`、uptime）保持原样。
    async fn metadata(&self, handle: &SandboxHandle) -> Result<Value, ExecError> {
        let mut value = self.client.get_sandbox(&handle.id).await?;
        // 先在不可变借用下算好派生字段，再追加到原对象上。
        let snapshot = self
            .snapshot
            .clone()
            .or_else(|| self.tier.map(default_snapshot_name));
        let working_dir = self
            .mapping_for(&handle.id)
            .map_or_else(|| self.root.clone(), |mapping| mapping.sandbox_root);
        let proxy_domain = proxy_domain_from_value(&value, self.client.base_url());
        let Value::Object(map) = &mut value else {
            return Ok(value);
        };
        map.insert("provider".to_owned(), json!("daytona"));
        map.insert("sandbox_root".to_owned(), json!(self.root.as_str()));
        map.insert("fetch_working_dir".to_owned(), json!(working_dir));
        map.insert("image_prebuilt".to_owned(), json!(snapshot.is_some()));
        if let Some(snapshot) = snapshot {
            map.insert("snapshot".to_owned(), json!(snapshot));
        }
        if let Some(tier) = self.tier {
            map.insert("tier".to_owned(), json!(tier.as_str()));
        }
        if let Some(domain) = proxy_domain {
            map.insert("proxy_domain".to_owned(), json!(domain));
        }
        map.insert(
            "capabilities".to_owned(),
            json!({
                "file_transfer": true,
                "sessions": true,
                "env_update": true,
                "secrets_update": false,
                "metrics": true,
                "recovery": true,
            }),
        );
        Ok(value)
    }

    fn classify_error(&self, err: &ExecError) -> SandboxFailureKind {
        // 我们的错误在构造时就带了 kind（[`classify_failure`]），这里只补
        // 超时这类没有 HTTP 状态的失败。
        match err {
            ExecError::Timeout(_) => SandboxFailureKind::Transient,
            other => classify_exec_error(other),
        }
    }

    async fn exec_server(&self, handle: &SandboxHandle) -> Result<Arc<dyn ExecServer>, ExecError> {
        let mut server = DaytonaExecServer::new(Arc::clone(&self.client), handle.id.clone());
        if let Some(mapping) = self.mapping_for(&handle.id) {
            server = server.with_workspace(mapping.host_root, mapping.sandbox_root);
        }
        Ok(Arc::new(server))
    }
}

/// 一台 Daytona 沙箱里的执行器。
///
/// toolbox 的 base URL 每个沙箱不同，第一次用的时候取一次并缓存
/// （dsalpha 也是在 `Sandbox.__init__` 里取一次，见 `daytona/_sync/sandbox.py:213-215`）。
///
/// ## 路径映射（issue #32）
///
/// Daytona 容器里**没有**宿主工作区目录。所以执行器记住一对映射
/// （`host_root` → `sandbox_root`，见 [`DaytonaProvider::attach_workspace`]）：
///
/// - `cwd` / 文件路径在宿主工作区之内 → 换成沙箱内路径；
/// - 已经是沙箱内路径 → 原样使用；
/// - 其余宿主路径（工具临时文件等）→ `PathEscapes`，**不**把宿主路径塞给 toolbox
///   （那正是 `fork/exec /usr/bin/bash: no such file or directory` 的根因）；
/// - 没有配置映射（旧测试 / 直接构造）→ 原样透传，保持 docker 之前的语义。
#[derive(Debug)]
pub struct DaytonaExecServer {
    client: Arc<DaytonaClient>,
    sandbox_id: String,
    toolbox: Mutex<Option<String>>,
    host_root: Option<PathBuf>,
    sandbox_root: String,
    /// 已经 `mkdir -p` 过的目录：同一沙箱里每个目录只建一次。
    prepared_dirs: Mutex<HashSet<String>>,
}

impl DaytonaExecServer {
    #[must_use]
    pub fn new(client: Arc<DaytonaClient>, sandbox_id: impl Into<String>) -> Self {
        Self {
            client,
            sandbox_id: sandbox_id.into(),
            toolbox: Mutex::new(None),
            host_root: None,
            sandbox_root: DEFAULT_SANDBOX_ROOT.to_owned(),
            prepared_dirs: Mutex::new(HashSet::new()),
        }
    }

    /// 绑定宿主工作区根 → 沙箱工作区根。
    #[must_use]
    pub fn with_workspace(
        mut self,
        host_root: impl Into<PathBuf>,
        sandbox_root: impl Into<String>,
    ) -> Self {
        self.host_root = Some(host_root.into());
        self.sandbox_root = sandbox_root.into();
        self
    }

    /// `{toolboxProxyUrl}/{sandboxId}`。
    ///
    /// 拼法照 `daytona/internal/toolbox_api_client_proxy.py:71-76`：资源路径前面加 `/{sandboxId}`，
    /// host 换成 toolbox proxy。
    async fn toolbox_base(&self) -> Result<String, ExecError> {
        if let Some(url) = self.toolbox.lock().ok().and_then(|guard| guard.clone()) {
            return Ok(url);
        }
        let url = self.client.toolbox_proxy_url(&self.sandbox_id).await?;
        if let Ok(mut guard) = self.toolbox.lock() {
            *guard = Some(url.clone());
        }
        Ok(url)
    }

    fn toolbox_url(&self, base: &str, path: &str) -> String {
        format!("{base}/{}{path}", self.sandbox_id)
    }

    /// 宿主路径 → 沙箱路径。没有映射时原样返回（与旧行为一致）。
    fn resolve_path(&self, raw: &str) -> Result<String, ExecError> {
        if raw.is_empty() {
            return Err(fatal("路径为空"));
        }
        let Some(host_root) = self.host_root.as_deref() else {
            return Ok(raw.to_owned());
        };
        let path = Path::new(raw);
        if !path.is_absolute() {
            // 相对路径按沙箱工作区根解析（`run_command` 的 cwd 可能是 `src`）。
            return Ok(sandbox_join(&self.sandbox_root, raw));
        }
        if is_under(&self.sandbox_root, raw) {
            return Ok(raw.to_owned());
        }
        map_workspace_path(host_root, &self.sandbox_root, path).ok_or_else(|| {
            ExecError::PathEscapes(format!(
                "路径 {raw} 不在宿主工作区 {} 内，daytona 沙箱看不到它",
                host_root.display()
            ))
        })
    }

    /// 建目录（`mkdir -p`，每个目录只发一次）。映射后的 cwd 在沙箱里可能还不存在。
    async fn ensure_dir(&self, dir: &str) -> Result<(), ExecError> {
        let first = self
            .prepared_dirs
            .lock()
            .map(|mut dirs| dirs.insert(dir.to_owned()))
            .unwrap_or(false);
        if !first {
            return Ok(());
        }
        let argv = vec![
            "mkdir".to_owned(),
            "-p".to_owned(),
            "--".to_owned(),
            dir.to_owned(),
        ];
        let command = shell_join(&argv)?;
        let result = self.execute(command, None, &[], 30_000).await;
        match result {
            Ok(result) if result.exit_code == 0 => Ok(()),
            Ok(result) => {
                if let Ok(mut dirs) = self.prepared_dirs.lock() {
                    dirs.remove(dir);
                }
                Err(fatal(format!(
                    "创建沙箱目录 {dir} 失败（exit {}）: {}",
                    result.exit_code,
                    result.stdout.trim()
                )))
            }
            Err(err) => {
                if let Ok(mut dirs) = self.prepared_dirs.lock() {
                    dirs.remove(dir);
                }
                Err(err)
            }
        }
    }

    /// 真正发 `/process/execute`：不做路径映射、不建目录（`exec` / `ensure_dir` 的共同底层）。
    async fn execute(
        &self,
        command: String,
        cwd: Option<&str>,
        env: &[(String, String)],
        timeout_ms: u64,
    ) -> Result<ExecResult, ExecError> {
        let base = self.toolbox_base().await?;
        let mut body = Map::new();
        body.insert("command".to_owned(), Value::String(command));
        body.insert(
            "timeout".to_owned(),
            json!(timeout_ms.div_ceil(1000).max(1)),
        );
        if let Some(cwd) = cwd {
            body.insert("cwd".to_owned(), json!(cwd));
        }
        if !env.is_empty() {
            let mut envs = Map::new();
            for (key, value) in env {
                if key.is_empty() || key.contains('\0') {
                    return Err(fatal(format!("环境变量名非法: {key:?}")));
                }
                envs.insert(key.clone(), Value::String(value.clone()));
            }
            body.insert("envs".to_owned(), Value::Object(envs));
        }

        // 见 `daytona_toolbox_api_client/api/process_api.py:1962-1963`（POST /process/execute）。
        let url = self.toolbox_url(&base, "/process/execute");
        let started = Instant::now();
        let response = self
            .client
            .request(reqwest::Method::POST, &url)
            .json(&body)
            .send();
        // 比服务端的 timeout 多留一点：先让 Daytona 自己判 408，我们只兜底。
        let budget = Duration::from_millis(timeout_ms + TOOLBOX_EXEC_GRACE_MS);
        let response = match tokio::time::timeout(budget, response).await {
            Ok(Ok(response)) => response,
            Ok(Err(err)) => return Err(transport_error(&err)),
            Err(_) => return Err(ExecError::Timeout(timeout_ms)),
        };
        let duration_ms = started.elapsed().as_millis() as u64;
        let status = response.status();
        if !status.is_success() {
            let code = status.as_u16();
            let body = response.text().await.unwrap_or_default();
            return Err(http_error(code, &body));
        }
        let text = response.text().await.map_err(|err| transport_error(&err))?;
        let value: Value = serde_json::from_str(&text).map_err(|err| ExecError::Sandbox {
            kind: SandboxFailureKind::Transient,
            message: format!("process/execute 返回了无法解析的 JSON: {err}; body = {text}"),
        })?;
        Ok(parse_exec_result(&value, duration_ms))
    }

    /// 把宿主工作区目录树批量上传到沙箱工作区根（`/files/bulk-upload`）。
    ///
    /// 跳过 [`UPLOAD_SKIP_DIRS`]（`.git` / `node_modules` / `target` / `.agents`）；
    /// 超过单文件 / 总量 / 数量上限的文件**不会静默消失**——记进
    /// [`UploadReport::skipped`]，由调用方写进沙箱并记 error 日志。二进制按原字节上传。
    pub(crate) async fn upload_tree(&self, host_root: &Path) -> Result<UploadReport, ExecError> {
        let scan = scan_workspace(host_root);
        self.upload_files(&scan.files).await?;
        Ok(UploadReport {
            uploaded: scan.files.len(),
            skipped: scan.skipped,
            manifest: scan.manifest,
        })
    }

    /// 只上传给定文件集合（冷启动种子 / TTL 后的"只补缺失"共用）。
    async fn upload_files(&self, files: &[UploadFile]) -> Result<(), ExecError> {
        self.ensure_dir(&self.sandbox_root).await?;
        let base = self.toolbox_base().await?;
        let url = self.toolbox_url(&base, "/files/bulk-upload");
        for chunk in files.chunks(UPLOAD_BATCH_FILES) {
            let mut form = reqwest::multipart::Form::new();
            for (index, file) in chunk.iter().enumerate() {
                form = form.text(
                    format!("files[{index}].path"),
                    sandbox_join(&self.sandbox_root, &file.relative),
                );
                form = form.part(
                    format!("files[{index}].file"),
                    reqwest::multipart::Part::bytes(std::fs::read(&file.host_path).map_err(
                        |err| fatal(format!("读取 {} 失败: {err}", file.host_path.display())),
                    )?)
                    .file_name(file.relative.clone()),
                );
            }
            self.client
                .send(
                    self.client
                        .request(reqwest::Method::POST, &url)
                        .multipart(form),
                )
                .await?;
        }
        Ok(())
    }
}

/// 一次种子上传的结果。`skipped` 里的文件**没有进沙箱**（超过上限），
/// 调用方必须把它显式记录下来，不能静默丢。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct UploadReport {
    pub(crate) uploaded: usize,
    pub(crate) skipped: Vec<String>,
    /// 参与签名的清单（相对路径 / size / mtime）。
    pub(crate) manifest: Vec<AssetManifestEntry>,
}

/// 一次宿主工作区扫描的结果：要上传的文件、跳过的文件、签名清单。
struct WorkspaceScan {
    files: Vec<UploadFile>,
    skipped: Vec<String>,
    manifest: Vec<AssetManifestEntry>,
}

/// 收集要上传的文件（相对路径 + 宿主绝对路径）。
struct UploadFile {
    relative: String,
    host_path: PathBuf,
    size: u64,
    mtime_ns: u128,
}

/// 扫描宿主工作区（跳过规则与上传一致）。读不到的目录记进 `skipped`，
/// 不返回错误——与上传阶段的"尽力而为快照"语义一致。
fn scan_workspace(host_root: &Path) -> WorkspaceScan {
    let mut files = Vec::new();
    let mut skipped = Vec::new();
    {
        let mut scanner = UploadScanner {
            files: &mut files,
            total_bytes: 0,
            skipped: &mut skipped,
            total_limit_hit: false,
            skip_truncated: false,
        };
        let _ = scanner.walk(host_root, "");
    }
    let manifest = files
        .iter()
        .map(|file| AssetManifestEntry {
            relative: file.relative.clone(),
            size: file.size,
            mtime_ns: file.mtime_ns,
        })
        .collect();
    WorkspaceScan {
        files,
        skipped,
        manifest,
    }
}

struct UploadScanner<'a> {
    files: &'a mut Vec<UploadFile>,
    total_bytes: u64,
    skipped: &'a mut Vec<String>,
    /// 已经触达过一次总量上限：后面的文件不再尝试，但继续**逐条**记进清单。
    total_limit_hit: bool,
    /// 跳过清单超过上限，已经记过一条汇总。
    skip_truncated: bool,
}

impl UploadScanner<'_> {
    /// 记录一个没进沙箱的文件；超过清单上限后只记一条汇总并停止扫描。
    /// 返回 `false` = 清单已满，调用方应结束遍历。
    fn record_skip(&mut self, rel: &str, reason: &str) -> bool {
        if self.skipped.len() < UPLOAD_SKIP_REPORT_MAX {
            self.skipped.push(format!("{rel}（{reason}）"));
            return true;
        }
        if !self.skip_truncated {
            self.skip_truncated = true;
            self.skipped.push(format!(
                "（跳过的文件超过逐条列出上限 {UPLOAD_SKIP_REPORT_MAX} 条，其余未列出）"
            ));
        }
        false
    }

    fn walk(&mut self, dir: &Path, relative: &str) -> Result<(), ExecError> {
        let read_dir = match std::fs::read_dir(dir) {
            Ok(read_dir) => read_dir,
            Err(err) => {
                // 读不到的目录不能当作"已迁移"：显式记进跳过清单。
                self.record_skip(&dir.display().to_string(), &format!("目录不可读取: {err}"));
                return Ok(());
            }
        };
        let mut entries = Vec::new();
        for entry in read_dir {
            match entry {
                Ok(entry) => entries.push(entry),
                Err(err) => {
                    if !self.record_skip(
                        &dir.display().to_string(),
                        &format!("目录项不可读取: {err}"),
                    ) {
                        return Ok(());
                    }
                }
            }
        }
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            if self.skip_truncated && self.skipped.len() > UPLOAD_SKIP_REPORT_MAX {
                return Ok(());
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if UPLOAD_SKIP_DIRS.contains(&name.as_ref()) {
                continue;
            }
            let rel = if relative.is_empty() {
                name.into_owned()
            } else {
                format!("{relative}/{name}")
            };
            let Ok(file_type) = entry.file_type() else {
                if !self.record_skip(&rel, "无法读取文件类型") {
                    return Ok(());
                }
                continue;
            };
            if file_type.is_dir() {
                self.walk(&entry.path(), &rel)?;
                continue;
            }
            if !file_type.is_file() {
                // 符号链接等一律跳过：不让上传把宿主工作区之外的路径带进沙箱。
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                if !self.record_skip(&rel, "无法读取文件元数据") {
                    return Ok(());
                }
                continue;
            };
            let too_large = meta.len() > UPLOAD_MAX_FILE_BYTES;
            let too_many = self.files.len() >= UPLOAD_MAX_FILES;
            let too_much = self.total_limit_hit
                || self.total_bytes.saturating_add(meta.len()) > UPLOAD_MAX_TOTAL_BYTES;
            if too_large || too_many || too_much {
                let reason = if too_large {
                    format!(
                        "{} 字节，超过单文件种子上限 {UPLOAD_MAX_FILE_BYTES} 字节",
                        meta.len()
                    )
                } else if too_many {
                    format!("超过单次种子文件数上限 {UPLOAD_MAX_FILES} 个")
                } else {
                    format!("超过单次种子总量上限 {UPLOAD_MAX_TOTAL_BYTES} 字节")
                };
                if !self.record_skip(&rel, &reason) {
                    return Ok(());
                }
                if too_much && !self.total_limit_hit {
                    self.total_limit_hit = true;
                }
                continue;
            }
            self.total_bytes = self.total_bytes.saturating_add(meta.len());
            self.files.push(UploadFile {
                relative: rel,
                host_path: entry.path(),
                size: meta.len(),
                mtime_ns: meta
                    .modified()
                    .ok()
                    .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |elapsed| elapsed.as_nanos()),
            });
        }
        Ok(())
    }
}

fn is_under(root: &str, path: &str) -> bool {
    let root = root.trim_end_matches('/');
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// 沙箱内标记文件是否存在。`Gone`（404）算不存在，其它错误不猜、往上抛。
async fn seed_marker_exists(exec: &DaytonaExecServer, path: &str) -> Result<bool, ExecError> {
    match exec.read_file(path, &SandboxPolicy::DangerFullAccess).await {
        Ok(_) => Ok(true),
        Err(ExecError::Sandbox {
            kind: SandboxFailureKind::Gone,
            ..
        }) => Ok(false),
        Err(err) => Err(err),
    }
}

async fn write_seed_marker(
    exec: &DaytonaExecServer,
    path: &str,
    body: &str,
) -> Result<(), ExecError> {
    exec.write_file(path, body, &SandboxPolicy::DangerFullAccess)
        .await
}

/// 删标记只是收拾现场；删不掉也不影响正确性（`done` 优先于 `pending`）。
async fn remove_seed_marker(exec: &DaytonaExecServer, path: &str) {
    let request = ExecRequest {
        command: vec![
            "rm".to_owned(),
            "-f".to_owned(),
            "--".to_owned(),
            path.to_owned(),
        ],
        cwd: None,
        env: Vec::new(),
        timeout_ms: 30_000,
        policy: SandboxPolicy::DangerFullAccess,
    };
    if let Err(err) = exec.exec(request).await {
        tracing::debug!(error = %err, marker = %path, "清理种子标记失败（不影响正确性）");
    }
}

/// 沙箱工作区根是否"没有真实内容"：只有 `.roostbot` 时也算空。
///
/// `.roostbot` 里可能只有我们的种子标记（或崩溃前刚建出的空目录），不能因为
/// 它存在就把沙箱判成"有内容"而跳过补种。旧沙箱如果**只**有 PTC 的 `.roostbot`
/// 产物，也会被当成空——这些产物由宿主种子重传覆盖，不丢用户数据。
fn workspace_looks_empty(entries: &[FileInfo]) -> bool {
    entries.iter().all(|entry| {
        entry
            .path
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .is_none_or(|name| name == ".roostbot")
    })
}

#[async_trait::async_trait]
impl ExecServer for DaytonaExecServer {
    fn map_path(&self, host: &Path) -> Option<String> {
        self.host_root
            .as_deref()
            .and_then(|root| map_workspace_path(root, &self.sandbox_root, host))
    }

    async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
        let cwd = match request.cwd.as_deref() {
            None => None,
            Some("") => return Err(fatal("cwd 为空")),
            Some(raw) => {
                let mapped = self.resolve_path(raw)?;
                // 映射后的目录在沙箱里可能还不存在（宿主上新建的工作区 / 子目录）：
                // 每个目录先 `mkdir -p` 一次。没有映射时保持旧行为（docker 的挂载点
                // 由控制面创建）。
                if self.host_root.is_some() {
                    self.ensure_dir(&mapped).await?;
                }
                Some(mapped)
            }
        };
        let command = shell_join(&request.command)?;
        self.execute(command, cwd.as_deref(), &request.env, request.timeout_ms)
            .await
    }

    async fn read_file(&self, path: &str, _policy: &SandboxPolicy) -> Result<String, ExecError> {
        let path = self.resolve_path(path)?;
        let base = self.toolbox_base().await?;
        // 见 `daytona_toolbox_api_client/api/file_system_api.py:871-872`（GET /files/download）。
        let url = self.toolbox_url(&base, "/files/download");
        let response = self
            .client
            .send(
                self.client
                    .request(reqwest::Method::GET, &url)
                    .query(&[("path", path.as_str())]),
            )
            .await?;
        response.text().await.map_err(|err| transport_error(&err))
    }

    async fn write_file(
        &self,
        path: &str,
        contents: &str,
        policy: &SandboxPolicy,
    ) -> Result<(), ExecError> {
        let path = self.resolve_path(path)?;
        if !policy.allows_write(&path) {
            return Err(ExecError::Denied(format!("当前沙箱策略不允许写 {path}")));
        }
        if self.host_root.is_some()
            && let Some(parent) = path.rsplit_once('/').map(|(parent, _)| parent)
            && !parent.is_empty()
        {
            self.ensure_dir(parent).await?;
        }
        let base = self.toolbox_base().await?;
        // 见 `daytona_toolbox_api_client/api/file_system_api.py:3461-3462`
        // （POST /files/upload-v2，query `path`，multipart 字段名 `file`）。
        let url = self.toolbox_url(&base, "/files/upload-v2");
        let form = reqwest::multipart::Form::new().part(
            "file",
            reqwest::multipart::Part::bytes(contents.as_bytes().to_vec()).file_name("contents"),
        );
        self.client
            .send(
                self.client
                    .request(reqwest::Method::POST, &url)
                    .query(&[("path", path.as_str())])
                    .multipart(form),
            )
            .await
            .map(|_| ())
    }

    async fn list(&self, path: &str) -> Result<Vec<FileInfo>, ExecError> {
        let path = self.resolve_path(path)?;
        let base = self.toolbox_base().await?;
        // 见 `daytona_toolbox_api_client/api/file_system_api.py:1997-1998`（GET /files）。
        let url = self.toolbox_url(&base, "/files");
        let value = self
            .client
            .send_json(
                self.client
                    .request(reqwest::Method::GET, &url)
                    .query(&[("path", path.as_str()), ("depth", "1")]),
            )
            .await?;
        Ok(parse_file_infos(&value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fake_http::{FakeHttpServer, FakeResponse, RecordedRequest};

    fn spec() -> SandboxSpec {
        SandboxSpec {
            workspace_id: "ws-0123456789abcdef".to_owned(),
            image: Some("roostbot/snap:1".to_owned()),
            cpus: Some(1.5),
            memory_mb: Some(1536),
            env: vec![("A".to_owned(), "1".to_owned())],
            mounts: Vec::new(),
            auto_stop_minutes: Some(15),
            ready_timeout_ms: 5_000,
        }
    }

    fn provider(server: &FakeHttpServer) -> DaytonaProvider {
        DaytonaProvider::new("secret-key", server.base_url())
    }

    /// 稀疏文件：只设置长度，不真正占磁盘（测试种子的超限逻辑足够）。
    fn write_sparse(path: &Path, len: u64) {
        let file = std::fs::File::create(path).unwrap();
        file.set_len(len).unwrap();
    }

    fn manifest(entries: &[(&str, u64, u128)]) -> Vec<AssetManifestEntry> {
        entries
            .iter()
            .map(|(relative, size, mtime_ns)| AssetManifestEntry {
                relative: (*relative).to_owned(),
                size: *size,
                mtime_ns: *mtime_ns,
            })
            .collect()
    }

    /// 签名必须稳定（与 read_dir / env 拼装顺序无关），且对清单 / 配置 / 租户变化敏感。
    #[test]
    fn asset_signature_is_stable_and_sensitive_to_manifest_env_and_tenant() {
        let env_a = vec![("A".to_owned(), "1".to_owned())];
        let env_order = vec![
            ("B".to_owned(), "2".to_owned()),
            ("A".to_owned(), "1".to_owned()),
        ];
        let env_order_rev = vec![
            ("A".to_owned(), "1".to_owned()),
            ("B".to_owned(), "2".to_owned()),
        ];
        let entries = manifest(&[("src/main.rs", 10, 100), ("report.md", 5, 200)]);
        let entries_rev = manifest(&[("report.md", 5, 200), ("src/main.rs", 10, 100)]);

        let base = asset_signature("ws-1", &env_a, &entries);
        assert_eq!(
            base,
            asset_signature("ws-1", &env_a, &entries_rev),
            "与遍历顺序无关"
        );
        assert_eq!(
            asset_signature("ws-1", &env_order, &entries),
            asset_signature("ws-1", &env_order_rev, &entries),
            "env 顺序不影响签名"
        );

        assert_ne!(base, asset_signature("ws-2", &env_a, &entries), "租户隔离");
        assert_ne!(
            base,
            asset_signature("ws-1", &[("A".to_owned(), "2".to_owned())], &entries),
            "配置版本变化要换签名"
        );
        assert_ne!(
            base,
            asset_signature("ws-1", &env_a, &manifest(&[("src/main.rs", 11, 100)])),
            "文件大小变化"
        );
        assert_ne!(
            base,
            asset_signature("ws-1", &env_a, &manifest(&[("src/main.rs", 10, 101)])),
            "mtime 变化"
        );
        assert_ne!(
            base,
            asset_signature("ws-1", &env_a, &manifest(&[("new.md", 1, 1)])),
            "新增 manifest 条目"
        );
    }

    #[test]
    fn asset_cache_ttl_boundary_and_tenant_isolation() {
        let signature = "sig";
        let cache = AssetSyncCache {
            workspace_id: "ws-1".to_owned(),
            signature: signature.to_owned(),
            synced_at_ms: 1_000,
            files: vec!["a.txt".to_owned()],
        };
        let ttl = Duration::from_secs(30);

        assert!(cache_is_fresh(&cache, "ws-1", signature, 1_000, ttl));
        assert!(cache_is_fresh(
            &cache,
            "ws-1",
            signature,
            1_000 + 29_999,
            ttl
        ));
        // 正好 30s 视为过期（严格小于）。
        assert!(!cache_is_fresh(
            &cache,
            "ws-1",
            signature,
            1_000 + 30_000,
            ttl
        ));
        // 时钟回拨按"刚刚同步"处理，不因为负 elapsed 误判过期。
        assert!(cache_is_fresh(&cache, "ws-1", signature, 500, ttl));
        // 租户 / 签名不匹配永远不命中。
        assert!(!cache_is_fresh(&cache, "ws-2", signature, 1_000, ttl));
        assert!(!cache_is_fresh(&cache, "ws-1", "other", 1_000, ttl));
    }

    #[test]
    fn asset_sync_cache_path_is_per_sandbox_and_sanitized() {
        assert_eq!(
            asset_sync_cache_path("/home/workspace/test", "sb-1"),
            "/home/workspace/test/.roostbot/.asset-sync-sb-1.json"
        );
        assert_eq!(
            asset_sync_cache_path("/home/workspace/test", "../evil/id"),
            "/home/workspace/test/.roostbot/.asset-sync-.._evil_id.json",
            "sandbox id 不能拼出子路径"
        );
    }

    /// toolbox 的 base URL 只能等端口定下来才知道，因此从请求的 Host 头派生。
    fn toolbox_url(request: &RecordedRequest) -> String {
        let host = request.header("host").unwrap_or("127.0.0.1");
        format!("http://{host}/toolbox")
    }

    #[test]
    fn create_body_uses_documented_field_names_and_units() {
        let body = create_body(&spec(), None, Some("us-east-1"), None).unwrap();
        assert_eq!(body["name"], "roostbot-ws-ws-012345678");
        assert_eq!(body["snapshot"], "roostbot/snap:1");
        assert_eq!(body["env"]["A"], "1");
        assert_eq!(body["autoStopInterval"], 15);
        assert_eq!(body["target"], "us-east-1");
        // #145：带 snapshot 时资源必须烘进 snapshot，不能再发 cpu/memory
        // （Daytona controller 在无 buildInfo 时直接拒绝）。
        assert!(body.get("cpu").is_none(), "带 snapshot 不能发 cpu: {body}");
        assert!(
            body.get("memory").is_none(),
            "带 snapshot 不能发 memory: {body}"
        );
        assert_eq!(
            body["labels"]["roostbot.workspace_id"],
            json!(spec().workspace_id)
        );
    }

    /// #145 另一条路径：最终没有 snapshot 时才发资源，并保持单位换算。
    #[test]
    fn create_body_sends_resources_only_without_a_snapshot() {
        let mut spec = spec();
        spec.image = None;
        let body = create_body(&spec, None, None, None).unwrap();
        assert!(body.get("snapshot").is_none());
        // cpu 只收整数核：1.5 → 2。
        assert_eq!(body["cpu"], 2);
        // memory 只收 GB：1536 MiB → 2 GB。
        assert_eq!(body["memory"], 2);

        // 非法资源仍然在真正要发的时候校验。
        let mut bad = spec.clone();
        bad.cpus = Some(0.0);
        assert!(create_body(&bad, None, None, None).is_err());
        let mut bad = spec.clone();
        bad.memory_mb = Some(0);
        assert!(create_body(&bad, None, None, None).is_err());
    }

    #[test]
    fn create_body_prefers_spec_image_and_rejects_bad_env() {
        let mut spec = spec();
        spec.image = None;
        let body = create_body(&spec, Some("default-snap"), None, None).unwrap();
        assert_eq!(body["snapshot"], "default-snap");

        let mut bad = spec.clone();
        bad.env = vec![(String::new(), "x".to_owned())];
        assert!(create_body(&bad, None, None, None).is_err());
    }

    /// issue #156：不带白名单 = 旧行为（两个键都不出现）；带上就是逗号分隔字符串。
    #[test]
    fn create_body_sends_allowlists_only_when_configured() {
        let body = create_body(&spec(), None, None, None).unwrap();
        assert!(body.get("domainAllowList").is_none(), "{body}");
        assert!(body.get("networkAllowList").is_none(), "{body}");

        let empty = NetworkAllowlist::default();
        let body = create_body(&spec(), None, None, Some(&empty)).unwrap();
        assert!(body.get("domainAllowList").is_none(), "{body}");
        assert!(body.get("networkAllowList").is_none(), "{body}");

        let allowlist = NetworkAllowlist::from_raw(
            Some(" ptc.example.test , api.example.com "),
            Some("203.0.113.0/24, 10.0.0.0/8"),
        );
        let body = create_body(&spec(), None, None, Some(&allowlist)).unwrap();
        assert_eq!(body["domainAllowList"], "ptc.example.test,api.example.com");
        assert_eq!(body["networkAllowList"], "203.0.113.0/24,10.0.0.0/8");
    }

    /// env 解析：逗号清单归一化（去空白 / 丢空项），全空 → 不发送。
    #[test]
    fn allowlist_env_values_are_normalized_and_blank_means_absent() {
        assert_eq!(normalize_allowlist(None), None);
        assert_eq!(normalize_allowlist(Some("")), None);
        assert_eq!(normalize_allowlist(Some("  , ,  ")), None);
        assert_eq!(
            normalize_allowlist(Some("a.com,, b.com,")),
            Some("a.com,b.com".to_owned())
        );

        assert!(NetworkAllowlist::from_raw(None, Some(" ")).is_empty());
        let allowlist = NetworkAllowlist::from_raw(Some(" ptc.example.test "), None);
        assert_eq!(allowlist.domains.as_deref(), Some("ptc.example.test"));
        assert_eq!(allowlist.networks, None);
        assert!(!allowlist.is_empty());
    }

    /// 端到端（离网）：provider 配了白名单时，`POST /sandbox` 请求体带字段。
    #[tokio::test]
    async fn create_sends_the_network_allowlist_when_configured() {
        let server = FakeHttpServer::start(|request| {
            if request.method == "POST" && request.path_only() == "/sandbox" {
                FakeResponse::json(201, r#"{"id":"sb-net","state":"started"}"#)
            } else {
                FakeResponse::json(404, r#"{"message":"not found"}"#)
            }
        })
        .await
        .unwrap();

        let provider = provider(&server).with_allowlist(NetworkAllowlist::from_raw(
            Some("ptc.example.test"),
            Some("192.0.2.0/24"),
        ));
        let handle = provider.create(spec()).await.unwrap();
        assert_eq!(handle.id, "sb-net");

        let request = server.last_request().unwrap();
        assert_eq!(request.path_only(), "/sandbox");
        let body = request.json();
        assert_eq!(body["domainAllowList"], "ptc.example.test");
        assert_eq!(body["networkAllowList"], "192.0.2.0/24");
    }

    /// issue #156：受限 tier 拒绝白名单时，Daytona 的 400 原文必须**原样**上报。
    #[tokio::test]
    async fn create_surfaces_the_daytona_400_body_verbatim() {
        let server = FakeHttpServer::start(|request| {
            if request.method == "POST" && request.path_only() == "/sandbox" {
                FakeResponse::json(
                    400,
                    r#"{"message":"Network access is restricted for this organization"}"#,
                )
            } else {
                FakeResponse::json(404, r#"{"message":"not found"}"#)
            }
        })
        .await
        .unwrap();

        let err = provider(&server)
            .with_allowlist(NetworkAllowlist::from_raw(Some("ptc.example.test"), None))
            .create(spec())
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(message.contains("400"), "{message}");
        assert!(
            message.contains("Network access is restricted for this organization"),
            "{message}"
        );
    }

    #[test]
    fn state_strings_map_to_five_states() {
        for (raw, want) in [
            ("started", SandboxState::Ready),
            ("running", SandboxState::Ready),
            ("starting", SandboxState::Starting),
            ("restoring", SandboxState::Starting),
            ("paused", SandboxState::Stopped),
            ("stopped", SandboxState::Stopped),
            ("archived", SandboxState::Archived),
            ("archiving", SandboxState::Archived),
            ("destroyed", SandboxState::Gone),
            ("build_failed", SandboxState::Gone),
            ("something-new", SandboxState::Gone),
        ] {
            assert_eq!(state_from_str(raw), want, "state = {raw}");
        }
    }

    #[test]
    fn shell_join_keeps_argv_semantics() {
        let argv = |parts: &[&str]| parts.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            shell_join(&argv(&["sh", "-c", "echo hi; rm -rf /"])).unwrap(),
            "sh -c 'echo hi; rm -rf /'"
        );
        assert_eq!(
            shell_join(&argv(&["echo", "it's"])).unwrap(),
            r"echo 'it'\''s'"
        );
        assert_eq!(shell_join(&argv(&["echo", ""])).unwrap(), "echo ''");
        // 干净的 argv 不加引号，读起来就是原命令。
        assert_eq!(
            shell_join(&argv(&["git", "status", "--short"])).unwrap(),
            "git status --short"
        );
        assert!(shell_join(&[]).is_err());
    }

    #[test]
    fn exec_result_parses_exit_code_and_streams() {
        let result = parse_exec_result(&json!({"exitCode": 7, "result": "out"}), 12);
        assert_eq!(result.exit_code, 7);
        assert_eq!(result.stdout, "out");
        assert_eq!(result.stderr, "");
        assert_eq!(result.duration_ms, 12);

        // 缺 exitCode 视为成功（SDK 的 Option 语义），不报错。
        let result = parse_exec_result(&json!({"result": "ok"}), 1);
        assert_eq!(result.exit_code, 0);

        // API 目前没有 stderr；若将来有了，就照实映射。
        let result = parse_exec_result(
            &json!({"exitCode": 1, "result": "both", "stderr": "err"}),
            1,
        );
        assert_eq!(result.stderr, "err");
    }

    #[test]
    fn file_infos_parse_the_toolbox_shape() {
        let files = parse_file_infos(&json!([
            {"name": "a.txt", "path": "/w/a.txt", "size": 3, "isDir": false},
            {"name": "src", "isDir": true, "size": 0},
            {"bogus": true}
        ]));
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, "/w/a.txt");
        assert!(!files[0].is_dir);
        assert!(files[1].is_dir);
    }

    #[tokio::test]
    async fn create_sends_bearer_auth_and_the_documented_body() {
        let server = FakeHttpServer::start(|request| {
            if request.method == "POST" && request.path_only() == "/sandbox" {
                FakeResponse::json(
                    201,
                    r#"{"id":"sb-1","state":"started","toolboxProxyUrl":"http://x/toolbox"}"#,
                )
            } else {
                FakeResponse::json(404, r#"{"message":"unexpected"}"#)
            }
        })
        .await
        .unwrap();

        let handle = provider(&server).create(spec()).await.unwrap();
        assert_eq!(handle.id, "sb-1");
        assert_eq!(handle.provider, SandboxProviderKind::Daytona);

        let request = server.last_request().unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path_only(), "/sandbox");
        assert_eq!(request.header("authorization"), Some("Bearer secret-key"));
        let body = request.json();
        assert_eq!(body["snapshot"], "roostbot/snap:1");
        // #145：带 snapshot 时不能再发资源。
        assert!(body.get("cpu").is_none(), "{body}");
        assert!(body.get("memory").is_none(), "{body}");
        assert_eq!(body["autoStopInterval"], 15);
    }

    #[tokio::test]
    async fn exec_uses_the_toolbox_exec_endpoint_and_parses_the_result() {
        let server =
            FakeHttpServer::start(
                |request| match (request.method.as_str(), request.path_only()) {
                    ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                        FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                    }
                    ("POST", "/toolbox/sb-1/process/execute") => {
                        FakeResponse::json(200, r#"{"exitCode":7,"result":"partial output"}"#)
                    }
                    _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
                },
            )
            .await
            .unwrap();

        let handle = SandboxHandle::new("sb-1", SandboxProviderKind::Daytona);
        let exec = provider(&server).exec_server(&handle).await.unwrap();
        let result = exec
            .exec(ExecRequest {
                command: vec!["/bin/sh".to_owned(), "-c".to_owned(), "echo out".to_owned()],
                cwd: Some("/workspace".to_owned()),
                env: vec![("K".to_owned(), "v".to_owned())],
                timeout_ms: 1_500,
                policy: SandboxPolicy::DangerFullAccess,
            })
            .await
            .unwrap();
        assert_eq!(result.exit_code, 7);
        assert_eq!(result.stdout, "partial output");
        assert_eq!(result.stderr, "");

        let requests = server.requests();
        let exec_request = requests
            .iter()
            .find(|request| request.path_only() == "/toolbox/sb-1/process/execute")
            .unwrap();
        assert_eq!(exec_request.method, "POST");
        assert_eq!(
            exec_request.header("authorization"),
            Some("Bearer secret-key")
        );
        let body = exec_request.json();
        assert_eq!(body["command"], "/bin/sh -c 'echo out'");
        assert_eq!(body["cwd"], "/workspace");
        assert_eq!(body["envs"]["K"], "v");
        // 1500ms → 2 秒（向上取整，最小 1）。
        assert_eq!(body["timeout"], 2);
    }

    #[tokio::test]
    async fn exec_reports_a_gone_sandbox_from_the_toolbox_404() {
        let server = FakeHttpServer::start(|request| {
            if request.path_only() == "/sandbox/gone/toolbox-proxy-url" {
                FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
            } else {
                FakeResponse::json(404, r#"{"message":"sandbox not found"}"#)
            }
        })
        .await
        .unwrap();

        let handle = SandboxHandle::new("gone", SandboxProviderKind::Daytona);
        let provider = provider(&server);
        let exec = provider.exec_server(&handle).await.unwrap();
        let err = exec
            .exec(ExecRequest {
                command: vec!["true".to_owned()],
                cwd: None,
                env: Vec::new(),
                timeout_ms: 1_000,
                policy: SandboxPolicy::DangerFullAccess,
            })
            .await
            .unwrap_err();
        assert_eq!(provider.classify_error(&err), SandboxFailureKind::Gone);
    }

    #[tokio::test]
    async fn state_answers_gone_for_404_and_metadata_keeps_the_error() {
        let server = FakeHttpServer::start(|request| match request.path_only() {
            "/sandbox/alive" => FakeResponse::json(200, r#"{"id":"alive","state":"stopped"}"#),
            _ => FakeResponse::json(404, r#"{"message":"sandbox not found"}"#),
        })
        .await
        .unwrap();
        let provider = provider(&server);

        let alive = SandboxHandle::new("alive", SandboxProviderKind::Daytona);
        assert_eq!(provider.state(&alive).await.unwrap(), SandboxState::Stopped);
        assert_eq!(provider.metadata(&alive).await.unwrap()["state"], "stopped");

        let gone = SandboxHandle::new("gone", SandboxProviderKind::Daytona);
        assert_eq!(provider.state(&gone).await.unwrap(), SandboxState::Gone);
        let err = provider.metadata(&gone).await.unwrap_err();
        assert_eq!(provider.classify_error(&err), SandboxFailureKind::Gone);
    }

    #[tokio::test]
    async fn server_errors_are_transient_and_unreachable_hosts_are_host_unavailable() {
        let server = FakeHttpServer::start(|_| FakeResponse::json(500, r#"{"message":"boom"}"#))
            .await
            .unwrap();
        let provider = provider(&server);
        let handle = SandboxHandle::new("sb-1", SandboxProviderKind::Daytona);
        let err = provider.metadata(&handle).await.unwrap_err();
        assert_eq!(provider.classify_error(&err), SandboxFailureKind::Transient);

        // 端口 1 上没有服务：连接被拒 → HostUnavailable。
        let offline = DaytonaProvider::new("key", "http://127.0.0.1:1");
        let err = offline.state(&handle).await.unwrap_err();
        assert_eq!(
            offline.classify_error(&err),
            SandboxFailureKind::HostUnavailable
        );
    }

    #[tokio::test]
    async fn host_refused_start_becomes_host_lost() {
        let server = FakeHttpServer::start(|_| {
            FakeResponse::json(
                503,
                r#"{"message":"refused by host: the host refused to start the sandbox"}"#,
            )
        })
        .await
        .unwrap();
        let provider = provider(&server);
        let err = provider.create(spec()).await.unwrap_err();
        assert_eq!(provider.classify_error(&err), SandboxFailureKind::HostLost);

        // 同一类 503，但措辞是"host recovers"（dsalpha 的 HostUnavailable 语义）。
        assert_eq!(
            classify_failure(503, "the sandbox cannot start while its host recovers"),
            SandboxFailureKind::HostUnavailable
        );
        assert_eq!(
            classify_failure(429, "rate limited"),
            SandboxFailureKind::Transient
        );
        assert_eq!(
            classify_failure(400, "bad request"),
            SandboxFailureKind::Fatal
        );
    }

    #[tokio::test]
    async fn archive_stop_autostop_and_remove_hit_documented_endpoints() {
        let server = FakeHttpServer::start(|request| match request.path_only() {
            "/sandbox/sb-1" if request.method == "DELETE" => FakeResponse::json(200, "{}"),
            path if path.starts_with("/sandbox/sb-1") => FakeResponse::json(200, "{}"),
            _ => FakeResponse::json(404, "{}"),
        })
        .await
        .unwrap();
        let provider = provider(&server);
        let handle = SandboxHandle::new("sb-1", SandboxProviderKind::Daytona);

        provider.stop(&handle).await.unwrap();
        provider.archive(&handle).await.unwrap();
        provider.set_auto_stop(&handle, 30).await.unwrap();
        provider.remove(&handle).await.unwrap();

        let calls: Vec<(String, String)> = server
            .requests()
            .into_iter()
            .map(|request| (request.method.clone(), request.path_only().to_owned()))
            .collect();
        assert_eq!(
            calls,
            vec![
                ("POST".to_owned(), "/sandbox/sb-1/stop".to_owned()),
                ("POST".to_owned(), "/sandbox/sb-1/archive".to_owned()),
                ("POST".to_owned(), "/sandbox/sb-1/autostop/30".to_owned()),
                ("DELETE".to_owned(), "/sandbox/sb-1".to_owned()),
            ]
        );
    }

    #[tokio::test]
    async fn remove_and_stop_are_idempotent_when_the_sandbox_is_already_gone() {
        let server = FakeHttpServer::start(|_| FakeResponse::json(404, r#"{"message":"gone"}"#))
            .await
            .unwrap();
        let provider = provider(&server);
        let handle = SandboxHandle::new("sb-1", SandboxProviderKind::Daytona);
        assert!(provider.stop(&handle).await.is_ok());
        assert!(provider.remove(&handle).await.is_ok());
        // archive 同理（它也可能被重复调用）。
        assert!(provider.archive(&handle).await.is_ok());
        // 但 set_auto_stop 不是幂等动词：机器不在要报 Gone。
        let err = provider.set_auto_stop(&handle, 5).await.unwrap_err();
        assert_eq!(provider.classify_error(&err), SandboxFailureKind::Gone);
    }

    #[tokio::test]
    async fn create_resumes_a_stopped_sandbox_instead_of_opening_a_second_one() {
        let server =
            FakeHttpServer::start(
                |request| match (request.method.as_str(), request.path_only()) {
                    // 第一次按名字查到：停着的旧沙箱。
                    ("GET", "/sandbox/roostbot-ws-ws-012345678") => {
                        FakeResponse::json(200, r#"{"id":"sb-old","state":"stopped"}"#)
                    }
                    ("POST", "/sandbox/sb-old/start") => FakeResponse::json(200, "{}"),
                    ("GET", "/sandbox/sb-old") => {
                        FakeResponse::json(200, r#"{"id":"sb-old","state":"started"}"#)
                    }
                    _ => FakeResponse::json(404, "{}"),
                },
            )
            .await
            .unwrap();

        let handle = provider(&server).create(spec()).await.unwrap();
        assert_eq!(handle.id, "sb-old", "应复用同名沙箱，而不是新建");
        let calls: Vec<(String, String)> = server
            .requests()
            .iter()
            .map(|request| (request.method.clone(), request.path_only().to_owned()))
            .collect();
        assert_eq!(
            calls,
            vec![
                (
                    "GET".to_owned(),
                    "/sandbox/roostbot-ws-ws-012345678".to_owned()
                ),
                ("POST".to_owned(), "/sandbox/sb-old/start".to_owned()),
                ("GET".to_owned(), "/sandbox/sb-old".to_owned()),
            ],
            "create 必须：按名字查 → start → 等就绪，不能 POST /sandbox"
        );
    }

    #[tokio::test]
    async fn create_waits_for_starting_sandboxes() {
        let server = FakeHttpServer::start(|request| {
            if request.method == "POST" && request.path_only() == "/sandbox" {
                FakeResponse::json(201, r#"{"id":"sb-2","state":"starting"}"#)
            } else if request.path_only() == "/sandbox/sb-2" {
                FakeResponse::json(200, r#"{"id":"sb-2","state":"started"}"#)
            } else {
                FakeResponse::json(404, "{}")
            }
        })
        .await
        .unwrap();
        let handle = provider(&server).create(spec()).await.unwrap();
        assert_eq!(handle.id, "sb-2");
        assert!(
            server
                .requests()
                .iter()
                .any(|request| request.path_only() == "/sandbox/sb-2"),
            "create 必须轮询 GET /sandbox/{{id}} 直到 started"
        );
    }

    /// 工作区 spec：把宿主根挂进容器（daytona 用 mounts[0].0 做映射源）。
    fn spec_with_workspace(workspace_id: &str, host_root: &Path) -> SandboxSpec {
        SandboxSpec {
            workspace_id: workspace_id.to_owned(),
            mounts: vec![(
                host_root.to_string_lossy().into_owned(),
                "/workspace".to_owned(),
            )],
            ready_timeout_ms: 5_000,
            ..spec()
        }
    }

    fn daytona_client(server: &FakeHttpServer) -> Arc<DaytonaClient> {
        Arc::new(DaytonaClient::new("secret-key", server.base_url()))
    }

    #[test]
    fn workspace_path_uses_the_configured_root_and_the_workspace_dir_name() {
        assert_eq!(
            sandbox_workspace_path("/home/workspace", Path::new("/data/ws/user/report")),
            "/home/workspace/report"
        );
        assert_eq!(
            sandbox_workspace_path("/opt/roots/", Path::new("/data/ws/user/report")),
            "/opt/roots/report"
        );
        // 目录名里的奇怪字符不会拼出子路径（注入/意外都不要）。
        assert_eq!(
            sandbox_workspace_path("/home/workspace", Path::new("/data/ws/user/a b")),
            "/home/workspace/a_b"
        );
    }

    /// issue #32 的核心：宿主 cwd 必须映射成沙箱 cwd 再发出去。
    #[tokio::test]
    async fn exec_maps_the_host_cwd_to_the_sandbox_and_creates_the_dir_once() {
        let server =
            FakeHttpServer::start(
                |request| match (request.method.as_str(), request.path_only()) {
                    ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                        FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                    }
                    ("POST", "/toolbox/sb-1/process/execute") => {
                        FakeResponse::json(200, r#"{"exitCode":0,"result":""}"#)
                    }
                    _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
                },
            )
            .await
            .unwrap();

        let host_root = Path::new("/data/workspaces/user-dev-x/test");
        let exec = DaytonaExecServer::new(daytona_client(&server), "sb-1")
            .with_workspace(host_root, "/home/workspace/test");
        let request = ExecRequest {
            command: vec!["uname".to_owned(), "-a".to_owned()],
            cwd: Some(host_root.join("src").to_string_lossy().into_owned()),
            env: Vec::new(),
            timeout_ms: 1_000,
            policy: SandboxPolicy::DangerFullAccess,
        };
        exec.exec(request.clone()).await.unwrap();
        // 同一个 cwd 第二次执行不再 mkdir。
        exec.exec(request).await.unwrap();

        let bodies: Vec<serde_json::Value> = server
            .requests()
            .into_iter()
            .filter(|request| request.path_only() == "/toolbox/sb-1/process/execute")
            .map(|request| request.json())
            .collect();
        assert_eq!(
            bodies.len(),
            3,
            "第一次 exec: mkdir + uname；第二次 exec: 只 uname（mkdir 已缓存）"
        );
        assert_eq!(
            bodies[0]["command"], "mkdir -p -- /home/workspace/test/src",
            "映射后的目录必须先建出来"
        );
        assert_eq!(bodies[1]["cwd"], "/home/workspace/test/src");
        assert_eq!(bodies[2]["cwd"], "/home/workspace/test/src");
        for body in &bodies {
            let raw = body.to_string();
            assert!(
                !raw.contains("/data/workspaces"),
                "请求体里不能出现宿主路径: {raw}"
            );
        }
    }

    /// 工作区之外的宿主路径：拒绝，而不是把宿主路径塞给 toolbox。
    #[tokio::test]
    async fn exec_refuses_host_paths_outside_the_workspace() {
        let server = FakeHttpServer::start(|_| FakeResponse::json(500, "{}"))
            .await
            .unwrap();
        let exec = DaytonaExecServer::new(daytona_client(&server), "sb-1")
            .with_workspace("/data/workspaces/user/test", "/home/workspace/test");
        let err = exec
            .exec(ExecRequest {
                command: vec!["true".to_owned()],
                cwd: Some("/tmp/other".to_owned()),
                env: Vec::new(),
                timeout_ms: 1_000,
                policy: SandboxPolicy::DangerFullAccess,
            })
            .await
            .unwrap_err();
        assert!(matches!(err, ExecError::PathEscapes(_)), "{err:?}");
        assert!(server.requests().is_empty(), "拒绝发生在任何请求之前");
    }

    #[test]
    fn exec_server_map_path_maps_the_workspace_and_rejects_everything_else() {
        let client = Arc::new(DaytonaClient::new("key", "http://127.0.0.1:1"));
        let exec = DaytonaExecServer::new(client, "sb-1")
            .with_workspace("/data/workspaces/user/test", "/home/workspace/test");
        assert_eq!(
            exec.map_path(Path::new("/data/workspaces/user/test/src/a.rs")),
            Some("/home/workspace/test/src/a.rs".to_owned())
        );
        assert_eq!(exec.map_path(Path::new("/tmp/tool-cache/x")), None);
        // 没有映射的旧执行器：原样透传（docker / 旧测试的语义）。
        let bare = DaytonaExecServer::new(
            Arc::new(DaytonaClient::new("key", "http://127.0.0.1:1")),
            "sb-1",
        );
        assert_eq!(bare.map_path(Path::new("/workspace/a")), None);
    }

    /// 创建后把宿主工作区目录树批量上传；跳过 `.git` / `node_modules` / `target` /
    /// `.agents`，二进制按原字节上传；同一沙箱只同步一次。
    #[tokio::test]
    async fn create_uploads_the_workspace_tree_and_skips_noise_dirs() {
        let host = tempfile::tempdir().unwrap();
        let root = host.path().join("test");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("node_modules/pkg")).unwrap();
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::create_dir_all(root.join(".agents/workspace")).unwrap();
        std::fs::write(root.join("report.md"), "hello\n").unwrap();
        std::fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(root.join("node_modules/pkg/index.js"), "noise").unwrap();
        std::fs::write(root.join(".git/config"), "secret").unwrap();
        std::fs::write(root.join("target/debug/bin"), "noise").unwrap();
        std::fs::write(root.join(".agents/workspace/memory.md"), "local").unwrap();
        std::fs::write(root.join("blob.bin"), [0_u8, 1, 2, 0xFF, 0x00]).unwrap();

        let seeded = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seeded_handler = Arc::clone(&seeded);
        let server = FakeHttpServer::start(move |request| {
            match (request.method.as_str(), request.path_only()) {
                ("GET", "/sandbox/roostbot-ws-ws-012345678") => {
                    FakeResponse::json(404, r#"{"message":"not found"}"#)
                }
                ("POST", "/sandbox") => {
                    FakeResponse::json(201, r#"{"id":"sb-1","state":"started"}"#)
                }
                ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                    FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                }
                ("GET", "/toolbox/sb-1/files/download") => {
                    let is_done = request
                        .query()
                        .is_some_and(|query| query.contains(".seed-sb-1-done"));
                    if is_done && seeded_handler.load(std::sync::atomic::Ordering::SeqCst) {
                        FakeResponse::text(200, "seeded")
                    } else {
                        FakeResponse::json(404, r#"{"message":"not found"}"#)
                    }
                }
                ("POST", "/toolbox/sb-1/process/execute") => {
                    FakeResponse::json(200, r#"{"exitCode":0,"result":""}"#)
                }
                ("POST", "/toolbox/sb-1/files/bulk-upload") => FakeResponse::json(200, "{}"),
                ("POST", "/toolbox/sb-1/files/upload-v2") => {
                    if request
                        .query()
                        .is_some_and(|query| query.contains(".seed-sb-1-done"))
                    {
                        seeded_handler.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    FakeResponse::empty(200)
                }
                _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
            }
        })
        .await
        .unwrap();

        let provider = provider(&server);
        let spec = spec_with_workspace("ws-0123456789abcdef", &root);
        let handle = provider.create(spec.clone()).await.unwrap();
        assert_eq!(handle.id, "sb-1");
        // 幂等：第二次 create 不再上传。
        provider.create(spec).await.unwrap();

        let uploads: Vec<RecordedRequest> = server
            .requests()
            .into_iter()
            .filter(|request| request.path_only() == "/toolbox/sb-1/files/bulk-upload")
            .collect();
        assert_eq!(uploads.len(), 1, "同一沙箱只同步一次");

        let body = uploads[0].body_text();
        let dest = "/home/workspace/test";
        assert!(body.contains(&format!("{dest}/report.md")), "body = {body}");
        assert!(body.contains(&format!("{dest}/src/main.rs")));
        assert!(body.contains(&format!("{dest}/blob.bin")));
        assert!(!body.contains("node_modules"), "跳过大目录");
        assert!(!body.contains(".git/config"));
        assert!(!body.contains("target/debug"));
        assert!(!body.contains(".agents"), "记忆挂载点不在沙箱里上传");
        assert!(
            uploads[0]
                .body
                .windows(5)
                .any(|window| window == [0_u8, 1, 2, 0xFF, 0x00]),
            "二进制按原字节上传"
        );

        // provider 的映射与 exec_server 共用同一份记录。
        assert_eq!(
            provider.map_path(&root.join("src/main.rs")),
            Some(format!("{dest}/src/main.rs"))
        );
        assert_eq!(provider.map_path(Path::new("/tmp/x")), None);
    }

    /// issue #215：签名 + 30s TTL 缓存跨进程有效。
    ///
    /// 1. 首次 create 全量种子；
    /// 2. 新 provider（模拟控制面重启）在 TTL 内签名一致 → 不重传；
    /// 3. TTL 过期 + 宿主新增文件 → 只补缺失，不覆盖沙箱里已有的 `a.txt`。
    #[tokio::test]
    async fn asset_sync_cache_survives_restart_and_expires_on_ttl() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let host = tempfile::tempdir().unwrap();
        let root = host.path().join("test");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "from host\n").unwrap();

        let created = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));
        let cache: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        let bulks: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let created_handler = Arc::clone(&created);
        let done_handler = Arc::clone(&done);
        let cache_handler = Arc::clone(&cache);
        let bulks_handler = Arc::clone(&bulks);
        let server = FakeHttpServer::start(move |request| {
            match (request.method.as_str(), request.path_only()) {
                ("GET", "/sandbox/roostbot-ws-ws-012345678") => {
                    if created_handler.load(Ordering::SeqCst) {
                        FakeResponse::json(200, r#"{"id":"sb-1","state":"started"}"#)
                    } else {
                        FakeResponse::json(404, r#"{"message":"not found"}"#)
                    }
                }
                ("POST", "/sandbox") => {
                    created_handler.store(true, Ordering::SeqCst);
                    FakeResponse::json(201, r#"{"id":"sb-1","state":"started"}"#)
                }
                ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                    FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                }
                ("GET", "/toolbox/sb-1/files/download") => {
                    let query = request.query().unwrap_or_default();
                    if query.contains(".asset-sync-sb-1.json") {
                        match cache_handler.lock().unwrap().as_ref() {
                            Some(body) => FakeResponse::text(200, body.clone()),
                            None => FakeResponse::json(404, r#"{"message":"not found"}"#),
                        }
                    } else if query.contains(".seed-sb-1-done")
                        && done_handler.load(Ordering::SeqCst)
                    {
                        FakeResponse::text(200, "seeded")
                    } else {
                        FakeResponse::json(404, r#"{"message":"not found"}"#)
                    }
                }
                ("GET", "/toolbox/sb-1/files") => FakeResponse::json(200, "[]"),
                ("POST", "/toolbox/sb-1/process/execute") => {
                    FakeResponse::json(200, r#"{"exitCode":0,"result":""}"#)
                }
                ("POST", "/toolbox/sb-1/files/upload-v2") => {
                    let query = request.query().unwrap_or_default();
                    if query.contains(".seed-sb-1-done") {
                        done_handler.store(true, Ordering::SeqCst);
                    } else if query.contains(".asset-sync-sb-1.json") {
                        let body = request.body_text();
                        if let Some(start) = body.find("{\"workspace_id\"")
                            && let Some(end) = body.rfind('}')
                        {
                            *cache_handler.lock().unwrap() = Some(body[start..=end].to_owned());
                        }
                    }
                    FakeResponse::empty(200)
                }
                ("POST", "/toolbox/sb-1/files/bulk-upload") => {
                    bulks_handler.lock().unwrap().push(request.body_text());
                    FakeResponse::json(200, "{}")
                }
                _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
            }
        })
        .await
        .unwrap();

        let spec = spec_with_workspace("ws-0123456789abcdef", &root);
        provider(&server).create(spec.clone()).await.unwrap();
        let first = cache.lock().unwrap().clone().expect("首次种子必须写缓存");
        let first: Value = serde_json::from_str(&first).unwrap();
        assert_eq!(first["workspace_id"], "ws-0123456789abcdef");
        assert_eq!(first["files"], json!(["a.txt"]));
        assert_eq!(bulks.lock().unwrap().len(), 1, "首次 create 全量上传");

        // 模拟控制面重启：新 provider，进程内 state 全空；缓存只在沙箱里。
        provider(&server).create(spec.clone()).await.unwrap();
        assert_eq!(bulks.lock().unwrap().len(), 1, "签名一致且 TTL 内不能重传");

        // 把缓存时间戳改成很久以前（TTL 过期）；宿主新增 b.txt。
        {
            let mut stored = cache.lock().unwrap();
            let mut value: Value = serde_json::from_str(stored.as_ref().unwrap()).unwrap();
            value["synced_at_ms"] = json!(0);
            *stored = Some(value.to_string());
        }
        std::fs::write(root.join("b.txt"), "new asset\n").unwrap();

        provider(&server).create(spec).await.unwrap();
        let uploads = bulks.lock().unwrap();
        assert_eq!(uploads.len(), 2, "TTL 过期 + 签名变化要把缺失文件同步一次");
        assert!(uploads[1].contains("/home/workspace/test/b.txt"));
        assert!(
            !uploads[1].contains("/home/workspace/test/a.txt"),
            "只补缺失，不覆盖沙箱里已有的文件（ADR 0030）"
        );

        let refreshed: Value =
            serde_json::from_str(cache.lock().unwrap().as_ref().unwrap()).unwrap();
        assert_ne!(
            refreshed["signature"], first["signature"],
            "签名要随清单更新"
        );
        assert_eq!(
            refreshed["files"],
            json!(["a.txt", "b.txt"]),
            "缓存要记录完整清单"
        );
    }

    /// issue #215：同一沙箱并发 create 只能上传一次。
    #[tokio::test]
    async fn concurrent_creates_share_one_asset_upload() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let host = tempfile::tempdir().unwrap();
        let root = host.path().join("test");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("report.md"), "hello\n").unwrap();

        let done = Arc::new(AtomicBool::new(false));
        let bulks = Arc::new(AtomicUsize::new(0));
        let done_handler = Arc::clone(&done);
        let bulks_handler = Arc::clone(&bulks);
        let server = FakeHttpServer::start(move |request| {
            match (request.method.as_str(), request.path_only()) {
                // 两台并发 create 都看到"不存在"，各自 POST 拿到同一个 id。
                ("GET", "/sandbox/roostbot-ws-ws-012345678") => {
                    FakeResponse::json(404, r#"{"message":"not found"}"#)
                }
                ("POST", "/sandbox") => {
                    FakeResponse::json(201, r#"{"id":"sb-1","state":"started"}"#)
                }
                ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                    FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                }
                ("GET", "/toolbox/sb-1/files/download") => {
                    let is_done = request
                        .query()
                        .is_some_and(|query| query.contains(".seed-sb-1-done"));
                    if is_done && done_handler.load(Ordering::SeqCst) {
                        FakeResponse::text(200, "seeded")
                    } else {
                        FakeResponse::json(404, r#"{"message":"not found"}"#)
                    }
                }
                ("POST", "/toolbox/sb-1/process/execute") => {
                    FakeResponse::json(200, r#"{"exitCode":0,"result":""}"#)
                }
                ("POST", "/toolbox/sb-1/files/upload-v2") => {
                    if request
                        .query()
                        .is_some_and(|query| query.contains(".seed-sb-1-done"))
                    {
                        done_handler.store(true, Ordering::SeqCst);
                    }
                    FakeResponse::empty(200)
                }
                ("POST", "/toolbox/sb-1/files/bulk-upload") => {
                    bulks_handler.fetch_add(1, Ordering::SeqCst);
                    FakeResponse::json(200, "{}")
                }
                _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
            }
        })
        .await
        .unwrap();

        let provider = provider(&server);
        let spec = spec_with_workspace("ws-0123456789abcdef", &root);
        let (first, second) = tokio::join!(provider.create(spec.clone()), provider.create(spec));
        assert!(first.is_ok(), "{first:?}");
        assert!(second.is_ok(), "{second:?}");
        assert_eq!(
            bulks.load(Ordering::SeqCst),
            1,
            "每 sandbox 只能有一次 upload（并发 create 由 seed 锁 + done 标记去重）"
        );
    }

    /// issue #174：复用**已有**沙箱（控制面重启后的第一次 `create`）时，不能用
    /// 宿主种子覆盖沙箱内容——宿主只是冷启动种子，沙箱才是权威。
    #[tokio::test]
    async fn create_reuses_an_existing_sandbox_without_reseeding() {
        let host = tempfile::tempdir().unwrap();
        let root = host.path().join("test");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("from-host.txt"), "stale host copy").unwrap();

        let server =
            FakeHttpServer::start(
                |request| match (request.method.as_str(), request.path_only()) {
                    // 同名沙箱已经存在且 Ready（模拟控制面重启后第一次 create）。
                    ("GET", "/sandbox/roostbot-ws-ws-012345678") => FakeResponse::json(
                        200,
                        r#"{"id":"sb-1","state":"started","name":"roostbot-ws-ws-012345678"}"#,
                    ),
                    ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                        FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                    }
                    // 旧沙箱没有任何种子标记，但目录里有内容 → 内容即权威。
                    ("GET", "/toolbox/sb-1/files/download") => {
                        FakeResponse::json(404, r#"{"message":"not found"}"#)
                    }
                    ("GET", "/toolbox/sb-1/files") => FakeResponse::json(
                        200,
                        r#"[{"path":"/home/workspace/test/old.txt","size":3,"isDir":false}]"#,
                    ),
                    ("POST", "/toolbox/sb-1/process/execute") => {
                        FakeResponse::json(200, r#"{"exitCode":0,"result":""}"#)
                    }
                    ("POST", "/toolbox/sb-1/files/upload-v2") => FakeResponse::empty(200),
                    _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
                },
            )
            .await
            .unwrap();

        let provider = provider(&server);
        let spec = spec_with_workspace("ws-0123456789abcdef", &root);
        let handle = provider.create(spec).await.unwrap();
        assert_eq!(handle.id, "sb-1");

        assert!(
            !server
                .requests()
                .iter()
                .any(|request| request.path_only() == "/toolbox/sb-1/files/bulk-upload"),
            "复用已有沙箱不能重新上传宿主种子"
        );
        // 映射仍要记：重启后 exec_server / map_path 靠它把宿主路径换成沙箱路径。
        assert_eq!(
            provider.map_path(&root.join("from-host.txt")),
            Some("/home/workspace/test/from-host.txt".to_owned())
        );
    }

    /// 新建沙箱的种子上传失败：销毁这台没种完的沙箱（下次 create 重建），
    /// 而不是留一台空沙箱被当成权威。
    #[tokio::test]
    async fn seed_failure_removes_the_new_sandbox() {
        let host = tempfile::tempdir().unwrap();
        let root = host.path().join("test");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("report.md"), "hello\n").unwrap();

        let server =
            FakeHttpServer::start(
                |request| match (request.method.as_str(), request.path_only()) {
                    ("GET", "/sandbox/roostbot-ws-ws-012345678") => {
                        FakeResponse::json(404, r#"{"message":"not found"}"#)
                    }
                    ("POST", "/sandbox") => {
                        FakeResponse::json(201, r#"{"id":"sb-1","state":"started"}"#)
                    }
                    ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                        FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                    }
                    ("POST", "/toolbox/sb-1/process/execute") => {
                        FakeResponse::json(200, r#"{"exitCode":0,"result":""}"#)
                    }
                    ("POST", "/toolbox/sb-1/files/upload-v2") => FakeResponse::empty(200),
                    ("POST", "/toolbox/sb-1/files/bulk-upload") => {
                        FakeResponse::json(500, r#"{"message":"upload failed"}"#)
                    }
                    ("DELETE", "/sandbox/sb-1") => FakeResponse::json(200, "{}"),
                    _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
                },
            )
            .await
            .unwrap();

        let provider = provider(&server);
        let spec = spec_with_workspace("ws-0123456789abcdef", &root);
        let err = provider.create(spec).await.unwrap_err();
        assert!(
            matches!(err, ExecError::Sandbox { .. }),
            "种子上传失败要原样上报: {err:?}"
        );

        let deletes: Vec<RecordedRequest> = server
            .requests()
            .into_iter()
            .filter(|request| request.method == "DELETE" && request.path_only() == "/sandbox/sb-1")
            .collect();
        assert_eq!(deletes.len(), 1, "没种完的新沙箱必须被清理");
    }

    /// 复用一台**没有种子标记、工作区为空**的沙箱（create 成功后控制面崩溃）：
    /// 不能把空沙箱当权威，必须补种。
    #[tokio::test]
    async fn reuse_seeds_an_empty_sandbox_without_markers() {
        let host = tempfile::tempdir().unwrap();
        let root = host.path().join("test");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("report.md"), "hello\n").unwrap();

        let server =
            FakeHttpServer::start(
                |request| match (request.method.as_str(), request.path_only()) {
                    ("GET", "/sandbox/roostbot-ws-ws-012345678") => {
                        FakeResponse::json(200, r#"{"id":"sb-1","state":"started"}"#)
                    }
                    ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                        FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                    }
                    ("GET", "/toolbox/sb-1/files/download") => {
                        FakeResponse::json(404, r#"{"message":"not found"}"#)
                    }
                    ("GET", "/toolbox/sb-1/files") => FakeResponse::json(200, "[]"),
                    ("POST", "/toolbox/sb-1/process/execute") => {
                        FakeResponse::json(200, r#"{"exitCode":0,"result":""}"#)
                    }
                    ("POST", "/toolbox/sb-1/files/upload-v2") => FakeResponse::empty(200),
                    ("POST", "/toolbox/sb-1/files/bulk-upload") => FakeResponse::json(200, "{}"),
                    _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
                },
            )
            .await
            .unwrap();

        let provider = provider(&server);
        let spec = spec_with_workspace("ws-0123456789abcdef", &root);
        provider.create(spec).await.unwrap();
        let uploads = server
            .requests()
            .into_iter()
            .filter(|request| request.path_only() == "/toolbox/sb-1/files/bulk-upload")
            .count();
        assert_eq!(uploads, 1, "空沙箱没有初始化标记时必须补种");
    }

    /// 复用**旧版本创建、有内容、没有标记**的沙箱：内容即权威，不能拿宿主覆盖；
    /// 只补一个 "seeded" 标记。
    #[tokio::test]
    async fn reuse_adopts_a_pre_existing_sandbox_without_reseeding() {
        let host = tempfile::tempdir().unwrap();
        let root = host.path().join("test");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("stale-host.txt"), "stale").unwrap();

        let server =
            FakeHttpServer::start(
                |request| match (request.method.as_str(), request.path_only()) {
                    ("GET", "/sandbox/roostbot-ws-ws-012345678") => {
                        FakeResponse::json(200, r#"{"id":"sb-1","state":"started"}"#)
                    }
                    ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                        FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                    }
                    ("GET", "/toolbox/sb-1/files/download") => {
                        FakeResponse::json(404, r#"{"message":"not found"}"#)
                    }
                    ("GET", "/toolbox/sb-1/files") => FakeResponse::json(
                        200,
                        r#"[{"path":"/home/workspace/test/old.txt","size":3,"isDir":false}]"#,
                    ),
                    ("POST", "/toolbox/sb-1/process/execute") => {
                        FakeResponse::json(200, r#"{"exitCode":0,"result":""}"#)
                    }
                    ("POST", "/toolbox/sb-1/files/upload-v2") => FakeResponse::empty(200),
                    _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
                },
            )
            .await
            .unwrap();

        let provider = provider(&server);
        let spec = spec_with_workspace("ws-0123456789abcdef", &root);
        provider.create(spec).await.unwrap();

        let requests = server.requests();
        assert!(
            !requests
                .iter()
                .any(|request| request.path_only() == "/toolbox/sb-1/files/bulk-upload"),
            "有内容的旧沙箱不能被宿主种子覆盖"
        );
        assert!(
            requests.iter().any(|request| request.method == "POST"
                && request.path_only() == "/toolbox/sb-1/files/upload-v2"
                && request
                    .query()
                    .is_some_and(|query| query.contains(".seed-sb-1-done"))),
            "旧沙箱要补 done 标记（不能只靠探测请求）"
        );
    }

    /// 复用一台上次种到一半（有 `seed-pending`、没有 `seeded`）的沙箱：
    /// 必须重新上传，而不是把半成品当权威。
    #[tokio::test]
    async fn reuse_reseeds_an_unfinished_sandbox() {
        let host = tempfile::tempdir().unwrap();
        let root = host.path().join("test");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("report.md"), "hello\n").unwrap();

        let server =
            FakeHttpServer::start(
                |request| match (request.method.as_str(), request.path_only()) {
                    ("GET", "/sandbox/roostbot-ws-ws-012345678") => {
                        FakeResponse::json(200, r#"{"id":"sb-1","state":"started"}"#)
                    }
                    ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                        FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                    }
                    ("GET", "/toolbox/sb-1/files/download") => {
                        let is_done = request
                            .query()
                            .is_some_and(|query| query.contains(".seed-sb-1-done"));
                        if is_done {
                            FakeResponse::json(404, r#"{"message":"not found"}"#)
                        } else {
                            FakeResponse::text(200, "pending")
                        }
                    }
                    ("POST", "/toolbox/sb-1/process/execute") => {
                        FakeResponse::json(200, r#"{"exitCode":0,"result":""}"#)
                    }
                    ("POST", "/toolbox/sb-1/files/upload-v2") => FakeResponse::empty(200),
                    ("POST", "/toolbox/sb-1/files/bulk-upload") => FakeResponse::json(200, "{}"),
                    _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
                },
            )
            .await
            .unwrap();

        let provider = provider(&server);
        let spec = spec_with_workspace("ws-0123456789abcdef", &root);
        provider.create(spec).await.unwrap();
        let uploads = server
            .requests()
            .into_iter()
            .filter(|request| request.path_only() == "/toolbox/sb-1/files/bulk-upload")
            .count();
        assert_eq!(uploads, 1, "上次没种完的沙箱必须补种");
    }

    /// 第 2 轮评审要求：上传失败**且**销毁也失败后，下一次 create 必须按
    /// `seed-pending` 标记补种，不能直接返回未完成初始化的沙箱。
    #[tokio::test]
    async fn seed_failure_with_failed_cleanup_is_recovered_by_the_next_create() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let host = tempfile::tempdir().unwrap();
        let root = host.path().join("test");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("report.md"), "hello\n").unwrap();

        let gets = Arc::new(AtomicUsize::new(0));
        let bulks = Arc::new(AtomicUsize::new(0));
        let pending_written = Arc::new(AtomicUsize::new(0));
        let gets_handler = Arc::clone(&gets);
        let bulks_handler = Arc::clone(&bulks);
        let pending_handler = Arc::clone(&pending_written);
        let server = FakeHttpServer::start(move |request| {
            match (request.method.as_str(), request.path_only()) {
                ("GET", "/sandbox/roostbot-ws-ws-012345678") => {
                    let seen = gets_handler.fetch_add(1, Ordering::SeqCst);
                    if seen == 0 {
                        FakeResponse::json(404, r#"{"message":"not found"}"#)
                    } else {
                        FakeResponse::json(200, r#"{"id":"sb-1","state":"started"}"#)
                    }
                }
                ("POST", "/sandbox") => {
                    FakeResponse::json(201, r#"{"id":"sb-1","state":"started"}"#)
                }
                ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                    FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                }
                ("GET", "/toolbox/sb-1/files/download") => {
                    let query = request.query().unwrap_or_default();
                    let is_pending = query.contains(".seed-sb-1-pending");
                    if is_pending && pending_handler.load(Ordering::SeqCst) > 0 {
                        FakeResponse::text(200, "pending")
                    } else {
                        FakeResponse::json(404, r#"{"message":"not found"}"#)
                    }
                }
                // 工作区里有内容：如果恢复逻辑没看到 pending，就会误采纳旧沙箱。
                ("GET", "/toolbox/sb-1/files") => FakeResponse::json(
                    200,
                    r#"[{"path":"/home/workspace/test/old.txt","size":3,"isDir":false}]"#,
                ),
                ("POST", "/toolbox/sb-1/process/execute") => {
                    FakeResponse::json(200, r#"{"exitCode":0,"result":""}"#)
                }
                ("POST", "/toolbox/sb-1/files/upload-v2") => {
                    if request
                        .query()
                        .is_some_and(|query| query.contains(".seed-sb-1-pending"))
                    {
                        pending_handler.fetch_add(1, Ordering::SeqCst);
                    }
                    FakeResponse::empty(200)
                }
                ("POST", "/toolbox/sb-1/files/bulk-upload") => {
                    let seen = bulks_handler.fetch_add(1, Ordering::SeqCst);
                    if seen == 0 {
                        FakeResponse::json(500, r#"{"message":"upload failed"}"#)
                    } else {
                        FakeResponse::json(200, "{}")
                    }
                }
                // 清理也失败：沙箱留在原地，靠 seed-pending 标记恢复。
                ("DELETE", "/sandbox/sb-1") => {
                    FakeResponse::json(500, r#"{"message":"delete failed"}"#)
                }
                _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
            }
        })
        .await
        .unwrap();

        let provider = provider(&server);
        let spec = spec_with_workspace("ws-0123456789abcdef", &root);
        assert!(
            provider.create(spec.clone()).await.is_err(),
            "第一次种子上传失败必须报错"
        );
        // 第二次 create：同名沙箱还在，但 pending 标记让初始化流程继续补种。
        provider
            .create(spec)
            .await
            .expect("上一次没种完的沙箱应该能按 pending 标记恢复");
        assert_eq!(
            bulks.load(Ordering::SeqCst),
            2,
            "第二次 create 必须重新上传种子，而不是直接返回未初始化沙箱"
        );
    }

    /// 崩溃窗口：只建出了 `.roostbot` 目录（还没写任何标记）→ 仍判为空并补种。
    #[tokio::test]
    async fn reuse_seeds_when_only_the_marker_dir_exists() {
        let host = tempfile::tempdir().unwrap();
        let root = host.path().join("test");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("report.md"), "hello\n").unwrap();

        let server =
            FakeHttpServer::start(
                |request| match (request.method.as_str(), request.path_only()) {
                    ("GET", "/sandbox/roostbot-ws-ws-012345678") => {
                        FakeResponse::json(200, r#"{"id":"sb-1","state":"started"}"#)
                    }
                    ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                        FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                    }
                    ("GET", "/toolbox/sb-1/files/download") => {
                        FakeResponse::json(404, r#"{"message":"not found"}"#)
                    }
                    ("GET", "/toolbox/sb-1/files") => FakeResponse::json(
                        200,
                        r#"[{"path":"/home/workspace/test/.roostbot","size":0,"isDir":true}]"#,
                    ),
                    ("POST", "/toolbox/sb-1/process/execute") => {
                        FakeResponse::json(200, r#"{"exitCode":0,"result":""}"#)
                    }
                    ("POST", "/toolbox/sb-1/files/upload-v2") => FakeResponse::empty(200),
                    ("POST", "/toolbox/sb-1/files/bulk-upload") => FakeResponse::json(200, "{}"),
                    _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
                },
            )
            .await
            .unwrap();

        let provider = provider(&server);
        let spec = spec_with_workspace("ws-0123456789abcdef", &root);
        provider.create(spec).await.unwrap();
        let uploads = server
            .requests()
            .into_iter()
            .filter(|request| request.path_only() == "/toolbox/sb-1/files/bulk-upload")
            .count();
        assert_eq!(uploads, 1, "只有 .roostbot 目录的沙箱必须补种");
    }

    /// 并发 create：一个失败、一个成功时，成功的那个必须真的完成初始化。
    #[tokio::test]
    async fn concurrent_creates_never_leave_an_uninitialized_sandbox() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let host = tempfile::tempdir().unwrap();
        let root = host.path().join("test");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("report.md"), "hello\n").unwrap();

        let bulks = Arc::new(AtomicUsize::new(0));
        let bulks_handler = Arc::clone(&bulks);
        let server = FakeHttpServer::start(move |request| {
            match (request.method.as_str(), request.path_only()) {
                ("GET", "/sandbox/roostbot-ws-ws-012345678") => {
                    FakeResponse::json(404, r#"{"message":"not found"}"#)
                }
                ("POST", "/sandbox") => {
                    FakeResponse::json(201, r#"{"id":"sb-1","state":"started"}"#)
                }
                ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                    FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                }
                ("GET", "/toolbox/sb-1/files/download") => {
                    let is_done = request
                        .query()
                        .is_some_and(|query| query.contains(".seed-sb-1-done"));
                    if is_done {
                        FakeResponse::json(404, r#"{"message":"not found"}"#)
                    } else {
                        FakeResponse::text(200, "pending")
                    }
                }
                ("POST", "/toolbox/sb-1/process/execute") => {
                    FakeResponse::json(200, r#"{"exitCode":0,"result":""}"#)
                }
                ("POST", "/toolbox/sb-1/files/upload-v2") => FakeResponse::empty(200),
                ("POST", "/toolbox/sb-1/files/bulk-upload") => {
                    let seen = bulks_handler.fetch_add(1, Ordering::SeqCst);
                    if seen == 0 {
                        FakeResponse::json(500, r#"{"message":"upload failed"}"#)
                    } else {
                        FakeResponse::json(200, "{}")
                    }
                }
                ("DELETE", "/sandbox/sb-1") => {
                    FakeResponse::json(500, r#"{"message":"delete failed"}"#)
                }
                _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
            }
        })
        .await
        .unwrap();

        let provider = provider(&server);
        let spec = spec_with_workspace("ws-0123456789abcdef", &root);
        let (first, second) = tokio::join!(provider.create(spec.clone()), provider.create(spec));
        let ok = usize::from(first.is_ok()) + usize::from(second.is_ok());
        assert_eq!(
            ok, 1,
            "并发 create 里成功的那个必须完成初始化: {first:?} {second:?}"
        );
        assert_eq!(
            bulks.load(Ordering::SeqCst),
            2,
            "失败的 create 之后必须重新上传"
        );
    }

    /// 跳过清单写不下去时不能标记 initialized：否则用户永远不知道少了什么。
    #[tokio::test]
    async fn skipped_report_write_failure_leaves_the_sandbox_uninitialized() {
        let host = tempfile::tempdir().unwrap();
        let root = host.path().join("test");
        std::fs::create_dir_all(&root).unwrap();
        write_sparse(&root.join("big.bin"), 9 * 1024 * 1024);

        let server =
            FakeHttpServer::start(
                |request| match (request.method.as_str(), request.path_only()) {
                    ("GET", "/sandbox/roostbot-ws-ws-012345678") => {
                        FakeResponse::json(404, r#"{"message":"not found"}"#)
                    }
                    ("POST", "/sandbox") => {
                        FakeResponse::json(201, r#"{"id":"sb-1","state":"started"}"#)
                    }
                    ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                        FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                    }
                    ("POST", "/toolbox/sb-1/process/execute") => {
                        FakeResponse::json(200, r#"{"exitCode":0,"result":""}"#)
                    }
                    ("POST", "/toolbox/sb-1/files/upload-v2") => {
                        let is_report = request
                            .query()
                            .is_some_and(|query| query.contains(".seed-sb-1-skipped.txt"));
                        if is_report {
                            FakeResponse::json(500, r#"{"message":"report write failed"}"#)
                        } else {
                            FakeResponse::empty(200)
                        }
                    }
                    ("POST", "/toolbox/sb-1/files/bulk-upload") | ("DELETE", "/sandbox/sb-1") => {
                        FakeResponse::json(200, "{}")
                    }
                    _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
                },
            )
            .await
            .unwrap();

        let provider = provider(&server);
        let spec = spec_with_workspace("ws-0123456789abcdef", &root);
        assert!(
            provider.create(spec).await.is_err(),
            "跳过清单写不下去时种子必须失败"
        );
        assert!(
            !server
                .requests()
                .iter()
                .any(|request| request.method == "POST"
                    && request.path_only() == "/toolbox/sb-1/files/upload-v2"
                    && request
                        .query()
                        .is_some_and(|query| query.contains(".seed-sb-1-done"))),
            "不能写 done 标记（探测请求不算写入）"
        );
    }

    /// 扫描器对"单文件超限 / 总量超限"逐条记录，不再只写一条汇总。
    #[test]
    fn upload_scanner_enumerates_skips_for_size_and_total_limits() {
        let host = tempfile::tempdir().unwrap();
        let root = host.path().join("ws");
        std::fs::create_dir_all(&root).unwrap();
        write_sparse(&root.join("big.bin"), 9 * 1024 * 1024);
        for index in 0..10 {
            write_sparse(&root.join(format!("chunk{index}.bin")), 7 * 1024 * 1024);
        }

        let mut files = Vec::new();
        let mut skipped = Vec::new();
        let mut scanner = UploadScanner {
            files: &mut files,
            total_bytes: 0,
            skipped: &mut skipped,
            total_limit_hit: false,
            skip_truncated: false,
        };
        scanner.walk(&root, "").unwrap();

        assert!(
            skipped
                .iter()
                .any(|entry| entry.contains("big.bin") && entry.contains("单文件种子上限")),
            "单文件超限要逐条列出: {skipped:?}"
        );
        assert!(
            skipped
                .iter()
                .any(|entry| entry.contains("chunk9.bin") && entry.contains("总量上限")),
            "总量超限要列出具体文件: {skipped:?}"
        );
    }

    /// 扫描器对"文件数超限"逐条记录。
    #[test]
    fn upload_scanner_enumerates_skips_for_the_file_count_limit() {
        let host = tempfile::tempdir().unwrap();
        let root = host.path().join("ws");
        std::fs::create_dir_all(&root).unwrap();
        let total = UPLOAD_MAX_FILES + 2;
        for index in 0..total {
            std::fs::write(root.join(format!("f{index:04}.bin")), "").unwrap();
        }

        let mut files = Vec::new();
        let mut skipped = Vec::new();
        let mut scanner = UploadScanner {
            files: &mut files,
            total_bytes: 0,
            skipped: &mut skipped,
            total_limit_hit: false,
            skip_truncated: false,
        };
        scanner.walk(&root, "").unwrap();

        assert_eq!(files.len(), UPLOAD_MAX_FILES);
        assert!(
            skipped
                .iter()
                .any(|entry| entry.contains("f2000.bin") && entry.contains("文件数上限")),
            "文件数超限要列出具体文件: {skipped:?}"
        );
    }

    /// `read_file` / `write_file` / `list` 也走同一映射。
    #[tokio::test]
    async fn file_operations_map_host_paths_to_the_sandbox() {
        let server =
            FakeHttpServer::start(
                |request| match (request.method.as_str(), request.path_only()) {
                    ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                        FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                    }
                    ("GET", "/toolbox/sb-1/files/download") => FakeResponse::text(200, "contents"),
                    ("POST", "/toolbox/sb-1/files/upload-v2") => FakeResponse::empty(200),
                    ("GET", "/toolbox/sb-1/files") => FakeResponse::json(
                        200,
                        r#"[{"path":"/home/workspace/test/a.txt","size":1,"isDir":false}]"#,
                    ),
                    ("POST", "/toolbox/sb-1/process/execute") => {
                        FakeResponse::json(200, r#"{"exitCode":0,"result":""}"#)
                    }
                    _ => FakeResponse::json(404, "{}"),
                },
            )
            .await
            .unwrap();

        let exec = DaytonaExecServer::new(daytona_client(&server), "sb-1")
            .with_workspace("/data/workspaces/user/test", "/home/workspace/test");
        let policy = SandboxPolicy::DangerFullAccess;
        assert_eq!(
            exec.read_file("/data/workspaces/user/test/a.txt", &policy)
                .await
                .unwrap(),
            "contents"
        );
        exec.write_file("/data/workspaces/user/test/dir/new.txt", "x", &policy)
            .await
            .unwrap();
        let listed = exec.list("/data/workspaces/user/test").await.unwrap();
        assert_eq!(listed.len(), 1);

        let paths: Vec<String> = server
            .requests()
            .into_iter()
            .filter_map(|request| request.query().map(str::to_owned))
            .collect();
        assert!(
            paths
                .iter()
                .any(|q| q == "path=%2Fhome%2Fworkspace%2Ftest%2Fa.txt")
        );
        assert!(
            paths
                .iter()
                .any(|q| q == "path=%2Fhome%2Fworkspace%2Ftest%2Fdir%2Fnew.txt")
        );
        // 写文件前先建父目录。
        assert!(server.requests().iter().any(|request| request.path_only()
            == "/toolbox/sb-1/process/execute"
            && request.json()["command"] == "mkdir -p -- /home/workspace/test/dir"));
    }

    /// #145：tier 的资源烘进 snapshot，不再填进 `spec.cpus/memory_mb`，
    /// 因此 create body 里也不会出现 cpu/memory。
    #[test]
    fn tier_derives_the_snapshot_without_filling_create_resources() {
        let applied = apply_tier(
            SandboxSpec::new("ws-tier"),
            Some(SandboxTier::Performance),
            None,
        );
        assert_eq!(applied.cpus, None, "tier 资源只能烘进 snapshot");
        assert_eq!(applied.memory_mb, None);
        assert_eq!(
            applied.image.as_deref(),
            Some(default_snapshot_name(SandboxTier::Performance).as_str())
        );
        let body = create_body(&applied, None, None, None).unwrap();
        assert_eq!(
            body["snapshot"],
            json!(default_snapshot_name(SandboxTier::Performance))
        );
        assert!(body.get("cpu").is_none(), "{body}");
        assert!(body.get("memory").is_none(), "{body}");

        // 没有 tier：完全不动 spec（保持旧行为）。
        let untouched = apply_tier(SandboxSpec::new("ws-plain"), None, None);
        assert_eq!(untouched.cpus, None);
        assert_eq!(untouched.memory_mb, None);
        assert_eq!(untouched.image, None);
    }

    #[test]
    fn explicit_spec_and_configured_snapshot_win_over_tier() {
        let mut spec = SandboxSpec::new("ws-override");
        spec.cpus = Some(1.0);
        spec.memory_mb = Some(2048);
        spec.image = Some("my-snap:1".to_owned());
        let applied = apply_tier(spec, Some(SandboxTier::Max), Some("configured:1"));
        assert_eq!(
            applied.cpus,
            Some(1.0),
            "显式 CPU 保留（但带 snapshot 不发）"
        );
        assert_eq!(applied.memory_mb, Some(2048), "显式内存保留");
        assert_eq!(applied.image.as_deref(), Some("my-snap:1"), "显式镜像优先");

        // 只有配置的 snapshot：tier 不覆盖 snapshot，也不填资源。
        let applied = apply_tier(
            SandboxSpec::new("ws-config"),
            Some(SandboxTier::Standard),
            Some("configured:1"),
        );
        assert_eq!(applied.image, None, "create_body 会用 default_snapshot");
        assert_eq!(applied.cpus, None, "#145：带 snapshot 不填资源");
        assert_eq!(applied.memory_mb, None);
        let body = create_body(&applied, Some("configured:1"), None, None).unwrap();
        assert_eq!(body["snapshot"], "configured:1");
        assert!(body.get("cpu").is_none(), "{body}");
        assert!(body.get("memory").is_none(), "{body}");
    }

    // ------------------------------------------------------------ issue #97 P1

    fn handle(id: &str) -> SandboxHandle {
        SandboxHandle::new(id, SandboxProviderKind::Daytona)
    }

    /// 会话能力：五个动作都落到 toolbox 的文档端点，argv 仍是 argv 语义。
    #[tokio::test]
    async fn session_capability_hits_the_documented_toolbox_endpoints() {
        let server =
            FakeHttpServer::start(
                |request| match (request.method.as_str(), request.path_only()) {
                    ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                        FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                    }
                    ("POST", "/toolbox/sb-1/process/session") => FakeResponse::empty(201),
                    ("GET", "/toolbox/sb-1/process/session") => {
                        FakeResponse::json(200, r#"[{"sessionId":"sess/1"},{"id":"s2"}]"#)
                    }
                    ("POST", "/toolbox/sb-1/process/session/sess%2F1/exec") => {
                        FakeResponse::json(200, r#"{"cmdId":"cmd-1","exitCode":0}"#)
                    }
                    ("GET", "/toolbox/sb-1/process/session/sess%2F1/command/cmd-1/logs") => {
                        FakeResponse::json(
                            200,
                            r#"{"output":"done","stdout":"out","stderr":"err"}"#,
                        )
                    }
                    ("GET", "/toolbox/sb-1/process/session/sess%2F1/command/cmd-1") => {
                        FakeResponse::json(200, r#"{"cmdId":"cmd-1","exitCode":3}"#)
                    }
                    ("DELETE", "/toolbox/sb-1/process/session/sess%2F1") => {
                        FakeResponse::empty(204)
                    }
                    _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
                },
            )
            .await
            .unwrap();

        let target = handle("sb-1");
        let sessions = provider(&server).sessions().unwrap();
        sessions.create_session(&target, "sess/1").await.unwrap();
        assert_eq!(
            sessions.list_sessions(&target).await.unwrap(),
            vec!["sess/1".to_owned(), "s2".to_owned()]
        );
        let command = sessions
            .execute_session_command(
                &target,
                "sess/1",
                &["echo".to_owned(), "hi".to_owned()],
                true,
            )
            .await
            .unwrap();
        assert_eq!(command.command_id, "cmd-1");
        assert_eq!(command.exit_code, Some(0));

        let logs = sessions
            .session_logs(&target, "sess/1", "cmd-1")
            .await
            .unwrap();
        assert_eq!(
            logs,
            SessionLogs {
                output: "done".to_owned(),
                stdout: "out".to_owned(),
                stderr: "err".to_owned(),
            }
        );
        let status = sessions
            .session_command(&target, "sess/1", "cmd-1")
            .await
            .unwrap();
        assert_eq!(status.exit_code, Some(3));
        sessions.delete_session(&target, "sess/1").await.unwrap();

        let requests = server.requests();
        let create = requests
            .iter()
            .find(|request| {
                request.method == "POST" && request.path_only() == "/toolbox/sb-1/process/session"
            })
            .unwrap();
        assert_eq!(create.json()["sessionId"], "sess/1");
        let exec = requests
            .iter()
            .find(|request| request.path_only().ends_with("/exec"))
            .unwrap();
        assert_eq!(exec.json()["command"], "echo hi");
        assert_eq!(exec.json()["runAsync"], true);
        let delete = requests
            .iter()
            .find(|request| request.method == "DELETE")
            .unwrap();
        // session id 里的 `/` 必须编码，不能拼出额外的路径段。
        assert_eq!(delete.path_only(), "/toolbox/sb-1/process/session/sess%2F1");
    }

    /// 二进制传输：非 UTF-8 字节原样进出；写仍然过沙箱策略。
    #[tokio::test]
    async fn binary_file_transfer_keeps_raw_bytes_and_checks_policy() {
        let payload = vec![0x89, b'P', b'N', b'G', 0x00, 0xff, 0xfe];
        let read_payload = payload.clone();
        let server = FakeHttpServer::start(move |request| {
            match (request.method.as_str(), request.path_only()) {
                ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                    FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                }
                ("GET", "/toolbox/sb-1/files/download") => {
                    FakeResponse::bytes(200, read_payload.clone())
                }
                ("POST", "/toolbox/sb-1/files/upload-v2") => FakeResponse::empty(204),
                _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
            }
        })
        .await
        .unwrap();

        let target = handle("sb-1");
        let transfer = provider(&server).file_transfer().unwrap();
        let bytes = transfer
            .read_file_bytes(&target, "/home/workspace/a.png")
            .await
            .unwrap();
        assert_eq!(bytes, payload, "二进制必须按原字节返回");

        transfer
            .write_file_bytes(
                &target,
                "/home/workspace/b.bin",
                &payload,
                &SandboxPolicy::DangerFullAccess,
            )
            .await
            .unwrap();
        let upload = server
            .requests()
            .into_iter()
            .find(|request| request.path_only() == "/toolbox/sb-1/files/upload-v2")
            .unwrap();
        assert!(
            upload
                .body
                .windows(payload.len())
                .any(|window| window == payload.as_slice()),
            "multipart 里必须包含原始字节"
        );
        assert_eq!(upload.query(), Some("path=%2Fhome%2Fworkspace%2Fb.bin"));

        let denied = transfer
            .write_file_bytes(
                &target,
                "/home/workspace/c.bin",
                &payload,
                &SandboxPolicy::ReadOnly {
                    network_access: false,
                },
            )
            .await
            .unwrap_err();
        assert!(matches!(denied, ExecError::Denied(_)), "{denied:?}");
    }

    /// 运行时 env：toolbox `POST /env` 的 `{set, unset}`；secrets 明确拒绝。
    #[tokio::test]
    async fn env_update_uses_set_and_unset_and_refuses_platform_secrets() {
        let server =
            FakeHttpServer::start(
                |request| match (request.method.as_str(), request.path_only()) {
                    ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                        FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                    }
                    ("POST", "/toolbox/sb-1/env") => {
                        FakeResponse::json(200, r#"{"FOO":"bar","KEPT":"1"}"#)
                    }
                    _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
                },
            )
            .await
            .unwrap();

        let target = handle("sb-1");
        let env = provider(&server).env_update().unwrap();
        let update = env
            .update_env(
                &target,
                &[("FOO".to_owned(), "bar".to_owned())],
                &["OLD".to_owned()],
            )
            .await
            .unwrap();
        assert_eq!(
            update.env,
            vec![
                ("FOO".to_owned(), "bar".to_owned()),
                ("KEPT".to_owned(), "1".to_owned()),
            ]
        );

        let request = server.last_request().unwrap();
        assert_eq!(request.path_only(), "/toolbox/sb-1/env");
        assert_eq!(request.json()["set"]["FOO"], "bar");
        assert_eq!(request.json()["unset"][0], "OLD");

        // 平台 secrets 不走 provider（ADR 0011）。
        let err = env
            .update_secrets(&target, &[("SECRET".to_owned(), "x".to_owned())], &[])
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            ExecError::Sandbox {
                kind: SandboxFailureKind::Fatal,
                ..
            }
        ));
    }

    /// 指标：toolbox `/system/metrics` 的 camelCase 字段 → 规范化读数。
    #[tokio::test]
    async fn metrics_capability_parses_the_live_snapshot() {
        let server = FakeHttpServer::start(
            |request| match (request.method.as_str(), request.path_only()) {
                ("GET", "/sandbox/sb-1/toolbox-proxy-url") => {
                    FakeResponse::json(200, json!({"url": toolbox_url(request)}).to_string())
                }
                ("GET", "/toolbox/sb-1/system/metrics") => FakeResponse::json(
                    200,
                    r#"{"cpuCount":2,"cpuUsedPct":12.5,"memTotal":4096,"memUsed":1024,"memCache":256,"diskTotal":10000,"diskUsed":4000,"timestamp":"2026-12-01T00:00:00Z"}"#,
                ),
                _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
            },
        )
        .await
        .unwrap();

        let metrics = provider(&server)
            .metrics()
            .unwrap()
            .metrics(&handle("sb-1"))
            .await
            .unwrap();
        assert_eq!(metrics.cpu_count, Some(2));
        assert_eq!(metrics.cpu_used_percent, Some(12.5));
        assert_eq!(metrics.memory_total_bytes, Some(4096));
        assert_eq!(metrics.memory_used_bytes, Some(1024));
        assert_eq!(metrics.memory_cache_bytes, Some(256));
        assert_eq!(metrics.disk_used_bytes, Some(4000));
        assert_eq!(metrics.disk_free_bytes(), Some(6000));
        assert_eq!(metrics.sampled_at.as_deref(), Some("2026-12-01T00:00:00Z"));
    }

    /// 错误恢复：`Gone` → 销毁旧机器 + 重建；瞬时失败不换机器。
    #[tokio::test]
    async fn recovery_rebuilds_a_gone_sandbox_and_respects_the_threshold() {
        let server =
            FakeHttpServer::start(
                |request| match (request.method.as_str(), request.path_only()) {
                    ("GET", "/sandbox/sb-old") => {
                        FakeResponse::json(404, r#"{"message":"sandbox not found"}"#)
                    }
                    ("DELETE", "/sandbox/sb-old") => FakeResponse::empty(204),
                    // `create` 先按名字查：没有同名沙箱才新建。
                    ("GET", "/sandbox/roostbot-ws-ws-recover") => {
                        FakeResponse::json(404, r#"{"message":"not found"}"#)
                    }
                    ("POST", "/sandbox") => {
                        FakeResponse::json(201, r#"{"id":"sb-new","state":"started"}"#)
                    }
                    _ => FakeResponse::json(404, r#"{"message":"unexpected"}"#),
                },
            )
            .await
            .unwrap();

        let mut spec = SandboxSpec::new("ws-recover");
        spec.ready_timeout_ms = 500;
        let daytona = provider(&server);
        let recovery = daytona.recovery().unwrap();
        let rebuilt = recovery.recover(&handle("sb-old"), spec).await.unwrap();
        assert_eq!(rebuilt.id, "sb-new");
        let requests = server.requests();
        assert!(
            requests
                .iter()
                .any(|request| request.method == "DELETE"
                    && request.path_only() == "/sandbox/sb-old"),
            "重建前必须销毁旧沙箱: {requests:?}"
        );
        assert!(
            requests
                .iter()
                .any(|request| request.method == "POST" && request.path_only() == "/sandbox"),
            "必须重新 create: {requests:?}"
        );

        // 阈值：HostLost / Gone 立刻重建；HostUnavailable 需要持续到阈值；
        // 限流 / 参数错不动机器。
        let target = handle("sb-1");
        assert!(recovery.should_rebuild(&target, SandboxFailureKind::Gone));
        assert!(recovery.should_rebuild(&target, SandboxFailureKind::HostLost));
        assert!(!recovery.should_rebuild(&target, SandboxFailureKind::Transient));
        assert!(!recovery.should_rebuild(&target, SandboxFailureKind::Fatal));

        // 默认 10 分钟：第一次看到 HostUnavailable 只记账，不重建。
        let patient = daytona.recovery().unwrap();
        assert!(!patient.should_rebuild(&target, SandboxFailureKind::HostUnavailable));
        // 0 分钟 = 立即重建（运维/测试显式打开）。
        let eager_provider = provider(&server).with_rebuild_after_minutes(0);
        let eager = eager_provider.recovery().unwrap();
        assert!(eager.should_rebuild(&target, SandboxFailureKind::HostUnavailable));
    }

    /// P2：元数据在原对象上追加 proxy_domain / image_prebuilt / fetch_working_dir。
    #[tokio::test]
    async fn metadata_exposes_proxy_domain_and_image_facts_without_wrapping() {
        let server = FakeHttpServer::start(|request| {
            if request.method == "GET" && request.path_only() == "/sandbox/sb-1" {
                FakeResponse::json(
                    200,
                    r#"{"id":"sb-1","state":"started","created_at":"2026-01-01T00:00:00Z","toolboxProxyUrl":"https://proxy.example.test/toolbox"}"#,
                )
            } else {
                FakeResponse::json(404, r#"{"message":"not found"}"#)
            }
        })
        .await
        .unwrap();

        let provider = provider(&server)
            .with_tier(Some(SandboxTier::Max))
            .with_root("/home/workspace");
        let meta = provider.metadata(&handle("sb-1")).await.unwrap();
        // 供应商字段保持原样（uptime 等消费方不用改）。
        assert_eq!(meta["state"], "started");
        assert_eq!(meta["created_at"], "2026-01-01T00:00:00Z");
        assert_eq!(meta["provider"], "daytona");
        assert_eq!(meta["image_prebuilt"], true);
        assert_eq!(meta["tier"], "max");
        assert_eq!(meta["proxy_domain"], "proxy.example.test");
        assert_eq!(meta["fetch_working_dir"], "/home/workspace");
        assert!(
            meta["snapshot"]
                .as_str()
                .unwrap()
                .starts_with("roostbot-max-"),
            "{meta}"
        );
        assert_eq!(meta["capabilities"]["sessions"], true);
        assert_eq!(meta["capabilities"]["secrets_update"], false);
    }

    #[test]
    fn telemetry_metadata_and_session_parsers_are_shape_tolerant() {
        assert_eq!(
            host_from_url("https://user@proxy.example.test:8443/toolbox"),
            Some("proxy.example.test".to_owned())
        );
        assert_eq!(
            host_from_url("http://[::1]:8080/toolbox"),
            Some("::1".to_owned())
        );
        assert_eq!(host_from_url(""), None);

        let metrics = parse_metrics(&json!({
            "cpu_count": "4",
            "cpu_used_pct": "3.5",
            "mem_total": 100,
            "disk_used": 40,
        }));
        assert_eq!(metrics.cpu_count, Some(4));
        assert_eq!(metrics.cpu_used_percent, Some(3.5));
        assert_eq!(metrics.memory_total_bytes, Some(100));
        // 缺项保持 None，不补 0。
        assert_eq!(metrics.disk_total_bytes, None);
        assert_eq!(metrics.disk_free_bytes(), None);

        assert_eq!(
            parse_session_ids(&json!(["a", {"sessionId": "b"}, {"name": "c"}, {"x": 1}])),
            vec!["a".to_owned(), "b".to_owned(), "c".to_owned()]
        );
        assert_eq!(
            parse_session_command(&json!({"id": "cmd", "exit_code": 9})),
            SessionCommand {
                command_id: "cmd".to_owned(),
                output: None,
                exit_code: Some(9),
            }
        );
    }
}

//! 电脑产品层的服务：状态机、provider 调用、SSH、存储统计、文件备份与事件扇出。
//!
//! 分层：
//! - **存储**（`roostbot-store::computer`）：只读写事实，不碰 provider；
//! - **本模块**：唯一知道状态机（契约 §2.1）与"什么时候调 provider 的哪个动作"的地方；
//! - **路由**（`routes/computers.rs`）：只做 HTTP 形状，不写业务判断。
//!
//! 状态机（契约 §2.1）：
//!
//! ```text
//! creating → starting → running → stopping → stopped
//!     └──────────┴──────────┴──→ error ──→（只能由 reconnect / reinstall 离开）
//! ```
//!
//! `deleted` 是终态。**可启动集合** = `stopped` ∪ `creating`：`creating` 也算，因为
//! create 绑好沙箱后崩溃会停在 `creating`，必须还能被 start 拉起，否则机器永远卡死。
//!
//! # v1 能力限制（不夸大）
//!
//! - `storage.used_bytes` 只对 docker/daytona 之类能拿到 `ExecServer` 的机器统计
//!   （`du -sb <root_dir>`）；拿不到或非零退出码时返回 `null`，不是 0；
//! - `files-backup` **只复制文本文件**：`ExecServer::read_file` 返回的是字符串，
//!   二进制文件在 v1 无法无损备份（跳过并记在 manifest 里）。跨机器恢复（11b）没有做；
//! - SSH 探活只有 TCP 连接 + **客户端上报的** host key 指纹比对：服务端没有 SSH
//!   传输层实现（不引入 ssh 客户端 crate），**不读取真实 host key、不执行任何命令**；
//! - events 是**进程内**广播：多副本部署时 SSE 需要外部总线（v1 单副本）。

use std::collections::{HashMap, HashSet};
use std::net::ToSocketAddrs;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use base64::Engine as _;
use chrono::{DateTime, Utc};
use futures_util::Stream;
use roostbot_core::ComputerId;
use roostbot_db::{NewSandboxRun, SandboxRunRepo};
use roostbot_exec::{
    ExecError, ExecRequest, ExecServer, SandboxFailureKind, SandboxHandle, SandboxProvider,
    SandboxProviderKind, SandboxSpec, SandboxState,
};
use roostbot_policy::SandboxPolicy;
use roostbot_protocol::workspace::FIXED_STORAGE_BYTES;
use roostbot_sandbox::{DesktopError, DesktopRuntime};
use roostbot_store::{
    ComputerKind, ComputerRecord, ComputerStatus, ComputerStore, NewComputer, NewSshPairing,
    PrimaryOutcome, ResourceTier, SshClientKey, SshPairing, SshPairingStatus,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::error::ComputerError;
use crate::state::AppState;

// ---------------------------------------------------------------- 常量与能力表

/// 名字长度上限（契约 §3.2：1..255）。
pub const MAX_NAME_CHARS: usize = 255;
/// 机器内根目录默认值（契约 §2 的对象示例）。
pub const DEFAULT_ROOT_DIR: &str = "/home/agent";
/// 单次备份最多复制的文件数（防止远端目录不可控）。
const MAX_BACKUP_FILES: usize = 2_000;
/// 单文件上限：超过就跳过（v1 只备份文本，没有流式传输）。
const MAX_BACKUP_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// 备份递归深度上限。
const MAX_BACKUP_DEPTH: usize = 8;

/// always-on 配额。
///
/// **来源是假设**（契约 §2 只写"受配额限制"，计费与套餐在 `roost-console`）。
/// 接 console 后这几个常量换成从套餐配置读取，调用点不变。
/// `plan_tier` 的映射同样按假设：0 = free，1 = standard，>=2 = pro。
const ALWAYS_ON_QUOTA_FREE: usize = 0;
const ALWAYS_ON_QUOTA_STANDARD: usize = 1;
const ALWAYS_ON_QUOTA_PRO: usize = 3;

/// 每个 kind 支持的档位（契约 §2.3）。`ssh` 只有一档。
#[must_use]
pub fn tiers_for(kind: ComputerKind) -> &'static [ResourceTier] {
    const SSH: &[ResourceTier] = &[ResourceTier::Standard];
    const DOCKER: &[ResourceTier] = &[ResourceTier::Standard, ResourceTier::Performance];
    const DAYTONA: &[ResourceTier] = &[
        ResourceTier::Standard,
        ResourceTier::Performance,
        ResourceTier::Max,
    ];
    const E2B: &[ResourceTier] = &[
        ResourceTier::Standard,
        ResourceTier::Performance,
        ResourceTier::Max,
        ResourceTier::Xlarge,
    ];
    match kind {
        ComputerKind::Docker => DOCKER,
        ComputerKind::Daytona => DAYTONA,
        ComputerKind::E2b => E2B,
        ComputerKind::Ssh => SSH,
    }
}

/// 档位 → 资源 `(cpu、memory_mb、disk_gb)`。
///
/// **唯一来源**：创建规格（[`ComputerService::spec_for`]）与计费用量
/// （[`ComputerService::record_sandbox_closed`]）都从这里取，避免出现
/// “按 2 CPU 创建、按 4 CPU 上报”的两套数值（#231 review）。
///
/// standard / performance / max 沿用 `roostbot_sandbox::SandboxTier::resources()`
/// 的文档值；`xlarge` 是 E2B 的额外档位（max 的 2 倍）。
const fn tier_resources(tier: ResourceTier) -> (f32, u32, u32) {
    let (cpu, memory_mb, disk_gb) = match tier {
        ResourceTier::Standard => {
            let resources = roostbot_sandbox::SandboxTier::Standard.resources();
            (resources.cpu, resources.memory_mb, resources.disk_gb)
        }
        ResourceTier::Performance => {
            let resources = roostbot_sandbox::SandboxTier::Performance.resources();
            (resources.cpu, resources.memory_mb, resources.disk_gb)
        }
        ResourceTier::Max => {
            let resources = roostbot_sandbox::SandboxTier::Max.resources();
            (resources.cpu, resources.memory_mb, resources.disk_gb)
        }
        ResourceTier::Xlarge => {
            let resources = roostbot_sandbox::SandboxTier::Max.resources();
            (
                resources.cpu.saturating_mul(2),
                resources.memory_mb.saturating_mul(2),
                resources.disk_gb.saturating_mul(2),
            )
        }
    };
    (cpu as f32, memory_mb, disk_gb)
}

/// always-on 配额（见上面的假设说明）。
#[must_use]
pub const fn always_on_quota(plan_tier: u32) -> usize {
    match plan_tier {
        0 => ALWAYS_ON_QUOTA_FREE,
        1 => ALWAYS_ON_QUOTA_STANDARD,
        _ => ALWAYS_ON_QUOTA_PRO,
    }
}

// ---------------------------------------------------------------- 请求 / 响应形状

/// `POST /computers` 的请求体（契约 §3.2）。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CreateComputer {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub resource_tier: Option<String>,
    #[serde(default)]
    pub os_platform: Option<String>,
    #[serde(default)]
    pub os_image: Option<String>,
    #[serde(default)]
    pub region: Option<String>,
    /// 默认 true；只有 `kind=ssh` 允许关（契约 §3.2）。
    #[serde(default)]
    pub files_backup: Option<bool>,
    /// 创建时就开 always-on（契约 §3.2 的校验顺序里有"若请求就带"）。
    #[serde(default)]
    pub is_always_on: Option<bool>,
    /// `kind=ssh` 必填；其它 kind 传了要 400。
    #[serde(default)]
    pub ssh: Option<SshSpec>,
}

/// 自带机的连接信息（契约 §3.2）。
#[derive(Debug, Clone, Deserialize)]
pub struct SshSpec {
    pub host: String,
    #[serde(default = "default_ssh_port")]
    pub port: u16,
    pub username: String,
    /// 首次信任的 host key（`ssh-ed25519 AAAA...`）；之后不一致 → 409。
    pub host_key: String,
}

const fn default_ssh_port() -> u16 {
    22
}

/// 机器响应视图。
///
/// **刻意不含** `provider_ref` / `provider_config` / `platform_secret_version` /
/// `mcp_config_version` / `layout_version` / `artifacts`（契约 §2）。
#[derive(Debug, Clone, Serialize)]
pub struct ComputerView {
    pub id: ComputerId,
    /// dsalpha 的 `Computer.computer_id`：`id` 的别名（P2.1 形状契约）。
    /// 前端 `ComputersDialog` / `ComputerDetails` 只读 `computer_id`。
    /// `id` 保留给旧消费方，与 `WorkspaceView` 的 `workspace_id` 同一套做法。
    pub computer_id: ComputerId,
    pub owner_id: String,
    pub kind: ComputerKind,
    pub name: String,
    pub description: Option<String>,
    pub is_primary: bool,
    pub status: ComputerStatus,
    pub resource_tier: ResourceTier,
    pub is_always_on: bool,
    pub root_dir: String,
    pub os_platform: Option<String>,
    pub os_image: Option<String>,
    pub region: Option<String>,
    pub last_activity_at: Option<String>,
    pub stopped_at: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    // ---------------------------------------------------------------- P2.1 运行时字段
    /// 客户端可见的配置。`provider_config` 含凭据引用，**永不出响应**，
    /// 所以这里给空对象（= "没有可公开的配置"），不编内容。
    pub config: Value,
    /// 桌面状态。没有桌面能力（ssh / docker / 没有 computeruse 的 snapshot）是
    /// `null`，不是假的 `"off"`：前端只在 `off|starting|ready` 时给出电脑 tab。
    /// `off` = 有桌面但还没起来，`starting` = 机器或桌面在启动，`ready` = 可以接管。
    pub desktop_state: Option<&'static str>,
    /// 桌面传输方式。同上：没有桌面就没有传输方式 → `null`。
    pub desktop_transport: Option<String>,
    /// 机器架构（`uname -m`）。来自 provider 的 `metadata()`；拿不到 → `null`。
    pub arch: Option<String>,
    /// 系统与版本（"Ubuntu 24.04 LTS"）。同上。
    pub distro: Option<String>,
    /// 最近一次磁盘读数。provider metadata 没给完整读数 → `null`
    /// （**不由服务端现算**：`level` 是产品口径，见 `ComputerDiskView`）。
    pub disk: Option<ComputerDiskView>,
    /// 磁盘剩余字节。provider metadata 直接给的优先，否则取 `disk.free_bytes`；
    /// 两个都没有 → `null`。
    pub disk_free_bytes: Option<u64>,
}

/// 磁盘读数（前端 `ComputerDisk`）。
///
/// 五个字段**全部来自 provider metadata**：我们不在这里按剩余比例算
/// `level`（healthy/notice/warning/critical 的阈值是产品口径，不在本仓库里，
/// 自己拟一个等于编数据）。读数不全就整块 `null`。
#[derive(Debug, Clone, Serialize)]
pub struct ComputerDiskView {
    pub used_bytes: u64,
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub measured_at: String,
    pub level: String,
    /// 这次刷新失败，数字是上一份成功的读数。前端仍显示已用/总量。
    #[serde(skip_serializing_if = "is_false")]
    pub stale: bool,
}

impl ComputerDiskView {
    /// 只认**形状完整**的读数；少一个必需字段就返回 `None`（宁缺勿编）。
    fn from_metadata(disk: &Value) -> Option<Self> {
        let bytes = |key: &str| disk.get(key).and_then(Value::as_u64);
        let string = |key: &str| disk.get(key).and_then(Value::as_str);
        Some(Self {
            used_bytes: bytes("used_bytes")?,
            total_bytes: bytes("total_bytes")?,
            free_bytes: bytes("free_bytes")?,
            measured_at: string("measured_at")?.to_owned(),
            level: string("level")?.to_owned(),
            stale: disk.get("stale").and_then(Value::as_bool).unwrap_or(false),
        })
    }

    fn measured(used_bytes: u64, total_bytes: u64, free_bytes: u64) -> Self {
        Self {
            used_bytes,
            total_bytes,
            free_bytes,
            measured_at: now_rfc3339(),
            level: disk_level(free_bytes, total_bytes).to_owned(),
            stale: false,
        }
    }

    fn stale(mut self) -> Self {
        self.stale = true;
        self
    }
}

/// provider `metadata()` 里我们认得的运行时事实。缺什么就是 `None`。
#[derive(Debug, Clone, Default)]
struct RuntimeFacts {
    arch: Option<String>,
    distro: Option<String>,
    disk: Option<ComputerDiskView>,
    disk_free_bytes: Option<u64>,
}

impl RuntimeFacts {
    fn from_metadata(meta: &Value) -> Self {
        let string = |key: &str| {
            meta.get(key)
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let disk = meta.get("disk").and_then(ComputerDiskView::from_metadata);
        // 顶层 `disk_free_bytes` 优先；没有就从完整读数里取同一个事实。
        let disk_free_bytes = meta
            .get("disk_free_bytes")
            .and_then(Value::as_u64)
            .or_else(|| disk.as_ref().map(|disk| disk.free_bytes));
        Self {
            arch: string("arch"),
            distro: string("distro"),
            disk,
            disk_free_bytes,
        }
    }
}

impl ComputerView {
    #[must_use]
    pub fn of(record: &ComputerRecord) -> Self {
        Self {
            id: record.id,
            computer_id: record.id,
            owner_id: record.user_id.clone(),
            kind: record.kind,
            name: record.name.clone(),
            description: record.description.clone(),
            is_primary: record.is_primary,
            status: record.status,
            resource_tier: record.resource_tier,
            is_always_on: record.is_always_on,
            root_dir: record.root_dir.clone(),
            os_platform: record.os_platform.clone(),
            os_image: record.os_image.clone(),
            region: record.region.clone(),
            last_activity_at: record.last_activity_at.clone(),
            stopped_at: record.stopped_at.clone(),
            created_at: record.created_at.clone(),
            updated_at: record.updated_at.clone(),
            config: json!({}),
            desktop_state: None,
            desktop_transport: None,
            arch: None,
            distro: None,
            disk: None,
            disk_free_bytes: None,
        }
    }

    /// 填运行时读数（只有 `list` / `get` 会花这次 provider 往返，见
    /// [`ComputerService::view`]）。
    #[must_use]
    fn with_runtime(mut self, facts: RuntimeFacts) -> Self {
        self.arch = facts.arch;
        self.distro = facts.distro;
        self.disk = facts.disk;
        self.disk_free_bytes = facts.disk_free_bytes;
        self
    }

    #[must_use]
    fn with_desktop(mut self, facts: DesktopFacts) -> Self {
        self.desktop_state = facts.state;
        self.desktop_transport = facts.transport;
        self
    }
}

/// 主机器 / always-on 这类"只改一个开关"的请求体。
#[derive(Debug, Clone, Deserialize)]
pub struct AlwaysOnBody {
    pub enabled: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SpecBody {
    pub resource_tier: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PatchComputer {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
}

/// `POST /computers/ssh/pairings` 的请求体。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct CreatePairing {
    /// 绑定到已有机器时用它（host/port/username 从机器的 provider_config 取）。
    #[serde(default)]
    pub computer_id: Option<String>,
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub username: Option<String>,
    /// 首次信任的 host key；给了就计算并保存指纹。
    #[serde(default)]
    pub host_key: Option<String>,
}

/// `POST /computers/ssh/probe` / `pairings/{token}/connect` 的请求体。
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ProbeHost {
    #[serde(default)]
    pub host: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub host_key: Option<String>,
    /// 客户端已知的指纹；不一致 → 409 host_key_mismatch。
    #[serde(default)]
    pub expected_fingerprint: Option<String>,
}

// ---------------------------------------------------------------- 事件扇出

/// 一次状态迁移（SSE 帧的数据体，契约 §3.1）。
#[derive(Debug, Clone, Serialize)]
pub struct ComputerEvent {
    pub computer_id: String,
    /// 迁移前状态（新建时为 `creating`）。
    pub from: String,
    pub to: String,
    /// RFC 3339（UTC，毫秒）。
    pub at: String,
}

/// 进程内事件中心。
///
/// **不是持久化**：只把状态迁移实时推给当前订阅者。多副本部署需要一个总线
/// （v1 单副本，先不做；契约只要求 SSE 帧形状）。
#[derive(Debug, Default)]
struct EventHub {
    senders: Mutex<HashMap<ComputerId, broadcast::Sender<ComputerEvent>>>,
}

static EVENTS: LazyLock<EventHub> = LazyLock::new(EventHub::default);

impl EventHub {
    fn sender(&self, computer_id: ComputerId) -> broadcast::Sender<ComputerEvent> {
        let mut senders = self.senders.lock().expect("事件中心锁未被毒化");
        senders
            .entry(computer_id)
            .or_insert_with(|| broadcast::channel(64).0)
            .clone()
    }

    fn publish(&self, event: ComputerEvent, computer_id: ComputerId) {
        let sender = self.sender(computer_id);
        // 没有订阅者时 send 失败是正常的（SSE 不是持久队列）。
        let _ = sender.send(event);
    }
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

fn publish_event(computer_id: ComputerId, from: ComputerStatus, to: ComputerStatus) {
    let event = ComputerEvent {
        computer_id: computer_id.to_string(),
        from: from.as_str().to_owned(),
        to: to.as_str().to_owned(),
        at: now_rfc3339(),
    };
    EVENTS.publish(event, computer_id);
}

/// 订阅一台机器的状态迁移（路由层校验归属后调用）。
#[must_use]
pub fn subscribe_events(computer_id: ComputerId) -> broadcast::Receiver<ComputerEvent> {
    EVENTS.sender(computer_id).subscribe()
}

/// SSE 流的数据源：收到事件就渲染一帧。
pub fn event_stream(
    mut receiver: broadcast::Receiver<ComputerEvent>,
    telemetry: roostbot_telemetry::Telemetry,
) -> impl Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>> {
    async_stream::stream! {
        let mut guard = roostbot_telemetry::SseGuard::new(telemetry, "computers");
        loop {
            match receiver.recv().await {
                Ok(event) => {
                    let data = serde_json::to_string(&event).unwrap_or_else(|_| "{}".to_owned());
                    yield Ok(axum::response::sse::Event::default()
                        .event("status")
                        .data(data));
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "电脑 SSE 订阅者落后，已跳过若干帧");
                    guard.slow_consumer();
                }
                Err(broadcast::error::RecvError::Closed) => {
                    guard.disconnect("channel_closed");
                    break;
                }
            }
        }
    }
}

// ---------------------------------------------------------------- 服务

/// 运行时事实（arch/distro/disk）的单台采集上限。
///
/// 它只影响**列表/详情的附加字段**：超时就返回 null，绝不让一页列表被某台
/// 供应商的慢响应拖住。
const RUNTIME_FACTS_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(1_500);

pub struct ComputerService<'a> {
    state: &'a AppState,
}

impl<'a> ComputerService<'a> {
    #[must_use]
    pub fn new(state: &'a AppState) -> Self {
        Self { state }
    }

    fn store(&self) -> &Arc<dyn ComputerStore> {
        &self.state.stores.computers
    }

    // ------------------------------------------------------------ 列表 / 详情 / 改名 / 删除

    pub async fn list(&self, user_id: &str) -> Result<Vec<ComputerView>, ComputerError> {
        let records = self.store().list(user_id).await?;
        // **并行**采集运行时事实：原来逐台 await，N 台机器就是 N 个串行的 provider
        // 往返（docker inspect 是进程、daytona 是一次 HTTP），列表延迟随机器数线性涨。
        // 每台自己还有超时兜底（见 `runtime_facts`），所以最坏是一台慢、不是整页卡。
        let views =
            futures_util::future::join_all(records.iter().map(|record| self.view(record))).await;
        Ok(views)
    }

    pub async fn get(&self, user_id: &str, raw_id: &str) -> Result<ComputerView, ComputerError> {
        let computer = self.require(user_id, raw_id).await?;
        Ok(self.view(&computer).await)
    }

    /// 视图 + 运行时读数的**唯一**装配点。
    ///
    /// 只在 `list` / `get` 上采集：`arch` / `distro` / `disk` 要一次 provider
    /// 往返（docker 是本地 CLI、daytona 是一次 HTTP），塞进每个 mutation 响应会
    /// 让"改个名字"也去问供应商；前端在这两处读它，mutation 之后本来就会重新拉列表。
    async fn view(&self, computer: &ComputerRecord) -> ComputerView {
        let mut facts = self.runtime_facts(computer).await;
        // metadata 里没有磁盘时，对正在跑的机器读一次 `df`。读数有 30 秒缓存，
        // 失败留上一份并标 stale，不让列表因为一次 `df` 失败而空掉。
        if facts.disk.is_none()
            && let Some(disk) = self.disk_reading(computer).await
        {
            facts.disk_free_bytes = Some(disk.free_bytes);
            facts.disk = Some(disk);
        }
        let desktop = self.desktop_facts(computer).await;
        ComputerView::of(computer)
            .with_runtime(facts)
            .with_desktop(desktop)
    }

    /// 运行时事实。**问不到就是空**（`null`），绝不编：
    /// - `kind=ssh` 是用户自己的机器，服务端没有它的 provider；
    /// - 只有 `running` 的机器才有活的 provider 沙箱（停机后 vendor 那边查不到）；
    /// - provider 报错只记 debug 日志，不影响列表/详情的可用性。
    async fn runtime_facts(&self, computer: &ComputerRecord) -> RuntimeFacts {
        if computer.kind == ComputerKind::Ssh || computer.status != ComputerStatus::Running {
            return RuntimeFacts::default();
        }
        let Some(handle) = Self::handle_of(computer) else {
            return RuntimeFacts::default();
        };
        let Some(provider) = self.provider_for(computer.kind) else {
            return RuntimeFacts::default();
        };
        // 列表/详情不该被供应商拖住：超时就按"问不到"处理（字段 null）。
        match tokio::time::timeout(RUNTIME_FACTS_TIMEOUT, provider.metadata(&handle)).await {
            Ok(Ok(meta)) => RuntimeFacts::from_metadata(&meta),
            Ok(Err(error)) => {
                tracing::debug!(
                    computer = %computer.id,
                    %error,
                    "provider metadata 取不到，运行时字段按 null 返回"
                );
                RuntimeFacts::default()
            }
            Err(_) => {
                tracing::debug!(
                    computer = %computer.id,
                    timeout_ms = RUNTIME_FACTS_TIMEOUT.as_millis(),
                    "provider metadata 超时，运行时字段按 null 返回"
                );
                RuntimeFacts::default()
            }
        }
    }

    pub async fn patch(
        &self,
        user_id: &str,
        raw_id: &str,
        patch: PatchComputer,
    ) -> Result<ComputerView, ComputerError> {
        if patch.name.is_none() && patch.description.is_none() {
            return Err(ComputerError::BadRequest(
                "至少提供 name 或 description 之一".to_owned(),
            ));
        }
        let mut computer = self.require(user_id, raw_id).await?;
        if let Some(name) = patch.name {
            let name = name.trim().to_owned();
            validate_name(&name)?;
            // 名字用户内唯一：先查后写（契约 §7 没有 name 唯一索引，并发重复由接口兜底）。
            let siblings = self.store().list(user_id).await?;
            if siblings
                .iter()
                .any(|other| other.id != computer.id && other.name == name)
            {
                return Err(ComputerError::NameTaken(name));
            }
            computer.name = name;
        }
        if let Some(description) = patch.description {
            computer.description = Some(description);
        }
        let saved = self.store().update(&computer).await?;
        Ok(ComputerView::of(&saved))
    }

    pub async fn delete(&self, user_id: &str, raw_id: &str) -> Result<(), ComputerError> {
        let computer = self.require(user_id, raw_id).await?;
        let bound = self.store().bound_workspaces(computer.id).await?;
        if !bound.is_empty() {
            return Err(ComputerError::HasWorkspaces(
                bound.into_iter().map(|workspace| workspace.id).collect(),
            ));
        }

        // #231 review：先落关闭意图，软删成功后才把事实行落库（对 worker 可见）。
        // 软删失败时撤销意图，避免把仍在运行 / 仍然存在的区间报给 Console。
        let intent = match self.persist_close_intent(&computer, Utc::now()).await {
            Ok(intent) => intent,
            Err(()) => {
                return Err(ComputerError::StoreUnavailable(
                    "沙箱关闭用量无法落库，暂不删除".to_owned(),
                ));
            }
        };
        let deleted = match self.store().soft_delete(user_id, computer.id).await {
            Ok(deleted) => deleted,
            Err(error) => {
                if let Some(run) = &intent {
                    self.discard_close_intent(run).await;
                }
                return Err(error.into());
            }
        };
        if !deleted {
            if let Some(run) = &intent {
                self.discard_close_intent(run).await;
            }
            return Err(ComputerError::NotFound);
        }
        if let Some(run) = &intent {
            self.finish_close(&computer, run).await;
        }
        // 异步销毁供应商侧：先回应客户端，销毁失败只记日志（软删已经落库）。
        if let Some(handle) = Self::handle_of(&computer)
            && let Some(provider) = self.provider_for(computer.kind)
        {
            tokio::spawn(async move {
                if let Err(error) = provider.remove(&handle).await {
                    tracing::warn!(error = %error, "电脑软删后的 provider.remove 失败");
                }
            });
        }
        Ok(())
    }

    // ------------------------------------------------------------ 创建

    pub async fn create(
        &self,
        user_id: &str,
        body: CreateComputer,
    ) -> Result<ComputerView, ComputerError> {
        // `computers.user_id` 有外键指向 `users(id)`；开发态的 token 用户
        // （`user-<token>`）第一次请求时还不存在，先确保用户行，否则建机器
        // 会因外键失败变成 503 store_unavailable，连带建工作区也失败。
        self.state
            .stores
            .user
            .get_or_create(user_id)
            .await
            .map_err(|error| ComputerError::StoreUnavailable(error.to_string()))?;
        // 1) name（缺省给默认名；用户内唯一）
        let explicit_name = match body.name {
            Some(raw) => {
                let name = raw.trim().to_owned();
                validate_name(&name)?;
                Some(name)
            }
            None => None,
        };
        // 2) kind 必须在本部署可用列表里
        let kind = match body.kind.as_deref() {
            Some(raw) => ComputerKind::parse(raw)
                .ok_or_else(|| ComputerError::InvalidKind(raw.to_owned()))?,
            None => self.default_kind(),
        };
        if !self.kind_available(kind) {
            return Err(ComputerError::InvalidKind(kind.to_string()));
        }
        // 3) tier 必须被该 kind 支持
        let tier = match body.resource_tier.as_deref() {
            Some(raw) => ResourceTier::parse(raw).ok_or_else(|| Self::invalid_tier(raw, kind))?,
            None => ResourceTier::Standard,
        };
        if !tiers_for(kind).contains(&tier) {
            return Err(Self::invalid_tier(tier.as_str(), kind));
        }
        // 4) ssh 与 kind 匹配
        let ssh = validate_ssh_spec(body.ssh, kind)?;
        if body.files_backup == Some(false) && kind != ComputerKind::Ssh {
            return Err(ComputerError::BadRequest(
                "files_backup=false 只允许 kind=ssh（其它 kind 的文件在机器里，服务端要负责备份）"
                    .to_owned(),
            ));
        }
        // 5) always-on 配额（若请求就带）
        let want_always_on = body.is_always_on.unwrap_or(false);
        if want_always_on {
            self.check_always_on_quota(user_id, 1).await?;
        }

        let existing = self.store().list(user_id).await?;
        let name = explicit_name.unwrap_or_else(|| default_name(&existing));
        if existing.iter().any(|other| other.name == name) {
            return Err(ComputerError::NameTaken(name));
        }

        let provider_config = match (&ssh, kind) {
            (Some(ssh), ComputerKind::Ssh) => json!({
                "ssh": {
                    "host": ssh.host,
                    "port": ssh.port,
                    "username": ssh.username,
                    "host_key": ssh.host_key,
                    "host_key_fingerprint": host_key_fingerprint(&ssh.host_key),
                },
                "files_backup": body.files_backup.unwrap_or(true),
            }),
            _ => json!({}),
        };
        let root_dir = DEFAULT_ROOT_DIR.to_owned();
        let mut computer = self
            .store()
            .create(NewComputer {
                id: ComputerId::now(),
                user_id: user_id.to_owned(),
                kind,
                name,
                description: None,
                resource_tier: tier,
                is_always_on: want_always_on,
                os_platform: body
                    .os_platform
                    .clone()
                    .or_else(|| Some("linux".to_owned())),
                os_image: body.os_image.clone(),
                region: body.region.clone(),
                root_dir,
                provider_config,
            })
            .await?;

        if kind == ComputerKind::Ssh {
            // 自带机：状态由控制面记录，起不动 provider（连接走配对 + 探活）。
            let from = computer.status;
            computer.status = ComputerStatus::Running;
            computer.last_activity_at = Some(now_rfc3339());
            let saved = self.store().update(&computer).await?;
            if from != saved.status {
                publish_event(saved.id, from, saved.status);
            }
            return Ok(ComputerView::of(&saved));
        }

        // 6) 起沙箱：失败的账留在 error 行上（契约 §3.2「建行先落库」）。
        let provider =
            self.provider_for(kind)
                .ok_or_else(|| ComputerError::ProviderUnavailable {
                    computer_id: Some(computer.id.to_string()),
                })?;
        let spec = Self::spec_for(&computer);
        match provider.create(spec).await {
            Ok(handle) => {
                let from = computer.status;
                computer.status = ComputerStatus::Running;
                computer.provider_ref = Some(handle.id);
                computer.last_error = None;
                computer.last_activity_at = Some(now_rfc3339());
                mark_sandbox_started(&mut computer);
                let saved = self.store().update(&computer).await?;
                if from != saved.status {
                    publish_event(saved.id, from, saved.status);
                }
                Ok(ComputerView::of(&saved))
            }
            Err(error) => {
                let from = computer.status;
                computer.status = ComputerStatus::Error;
                computer.last_error = Some(error.to_string());
                let saved = self.store().update(&computer).await?;
                if from != saved.status {
                    publish_event(saved.id, from, saved.status);
                }
                Err(self.provider_error(saved.id, saved.resource_tier, &error))
            }
        }
    }

    /// 这台机器里的执行器（控制面命令用；迁移的源/目标都走它）。
    ///
    /// `provider.create` 是幂等的：机器没起来就顺手拉起来，已起来就复用。
    pub async fn exec_server_for(
        &self,
        computer: &ComputerRecord,
    ) -> Result<Arc<dyn ExecServer>, ComputerError> {
        let provider =
            self.provider_for(computer.kind)
                .ok_or_else(|| ComputerError::ProviderUnavailable {
                    computer_id: Some(computer.id.to_string()),
                })?;
        let handle = provider
            .create(Self::spec_for(computer))
            .await
            .map_err(|error| self.provider_error(computer.id, computer.resource_tier, &error))?;
        provider
            .exec_server(&handle)
            .await
            .map_err(|error| self.provider_error(computer.id, computer.resource_tier, &error))
    }

    /// 确保机器在跑（迁移的目标机）；起不来按 503 `provider_unavailable` 报。
    pub async fn ensure_running(
        &self,
        user_id: &str,
        computer_id: ComputerId,
    ) -> Result<ComputerRecord, ComputerError> {
        let computer = self
            .store()
            .get(user_id, computer_id)
            .await?
            .ok_or(ComputerError::NotFound)?;
        if computer.status == ComputerStatus::Running {
            return Ok(computer);
        }
        if !computer.status.can_start() {
            return Err(ComputerError::InvalidState {
                current: computer.status.as_str().to_owned(),
                action: "start",
            });
        }
        self.start(user_id, &computer_id.to_string()).await?;
        self.store()
            .get(user_id, computer_id)
            .await?
            .ok_or(ComputerError::NotFound)
    }

    // ------------------------------------------------------------ 生命周期

    pub async fn start(&self, user_id: &str, raw_id: &str) -> Result<ComputerView, ComputerError> {
        let mut computer = self.require(user_id, raw_id).await?;
        if !computer.status.can_start() {
            return Err(ComputerError::InvalidState {
                current: computer.status.as_str().to_owned(),
                action: "start",
            });
        }
        if computer.kind == ComputerKind::Ssh {
            computer.last_activity_at = Some(now_rfc3339());
            self.transition(&mut computer, ComputerStatus::Running)
                .await?;
            return Ok(ComputerView::of(&computer));
        }

        self.transition(&mut computer, ComputerStatus::Starting)
            .await?;
        let provider =
            self.provider_for(computer.kind)
                .ok_or_else(|| ComputerError::ProviderUnavailable {
                    computer_id: Some(computer.id.to_string()),
                })?;
        let spec = Self::spec_for(&computer);
        match provider.create(spec).await {
            Ok(handle) => {
                computer.provider_ref = Some(handle.id);
                computer.last_error = None;
                computer.last_activity_at = Some(now_rfc3339());
                mark_sandbox_started(&mut computer);
                self.transition(&mut computer, ComputerStatus::Running)
                    .await?;
                Ok(ComputerView::of(&computer))
            }
            Err(error) => {
                computer.last_error = Some(error.to_string());
                self.transition(&mut computer, ComputerStatus::Error)
                    .await?;
                Err(self.provider_error(computer.id, computer.resource_tier, &error))
            }
        }
    }

    pub async fn stop(&self, user_id: &str, raw_id: &str) -> Result<ComputerView, ComputerError> {
        let mut computer = self.require(user_id, raw_id).await?;
        // `error` 只能由 reconnect / reinstall 离开（契约 §2.1）。
        if !matches!(
            computer.status,
            ComputerStatus::Creating | ComputerStatus::Starting | ComputerStatus::Running
        ) {
            return Err(ComputerError::InvalidState {
                current: computer.status.as_str().to_owned(),
                action: "stop",
            });
        }
        self.transition(&mut computer, ComputerStatus::Stopping)
            .await?;

        if let Some(handle) = Self::handle_of(&computer)
            && let Some(provider) = self.provider_for(computer.kind)
            && let Err(error) = provider.stop(&handle).await
        {
            computer.last_error = Some(error.to_string());
            self.transition(&mut computer, ComputerStatus::Error)
                .await?;
            return Err(self.provider_error(computer.id, computer.resource_tier, &error));
        }
        // #231：停机 = 这段沙箱用量结束。先写关闭意图（worker 可补写），
        // 意图写失败只告警，不拦停机（停机是用户动作）。
        if matches!(
            computer.status,
            ComputerStatus::Stopping | ComputerStatus::Running
        ) {
            self.record_sandbox_closed(&computer, Utc::now()).await;
        }
        computer.stopped_at = Some(now_rfc3339());
        self.transition(&mut computer, ComputerStatus::Stopped)
            .await?;
        Ok(ComputerView::of(&computer))
    }

    pub async fn reconnect(
        &self,
        user_id: &str,
        raw_id: &str,
    ) -> Result<ComputerView, ComputerError> {
        let mut computer = self.require(user_id, raw_id).await?;
        if computer.kind == ComputerKind::Ssh {
            computer.last_error = None;
            self.transition(&mut computer, ComputerStatus::Running)
                .await?;
            return Ok(ComputerView::of(&computer));
        }
        let Some(handle) = Self::handle_of(&computer) else {
            // 没有 provider_ref = 从没绑上沙箱。保持 error，让 reinstall 重建。
            computer.last_error = Some("没有 provider_ref，无法探活".to_owned());
            let _ = self.save(&mut computer).await;
            return Err(ComputerError::ProviderUnavailable {
                computer_id: Some(computer.id.to_string()),
            });
        };
        let provider =
            self.provider_for(computer.kind)
                .ok_or_else(|| ComputerError::ProviderUnavailable {
                    computer_id: Some(computer.id.to_string()),
                })?;
        match provider.state(&handle).await {
            Ok(SandboxState::Gone) => {
                computer.last_error = Some("provider 报告沙箱已不存在（Gone）".to_owned());
                self.transition(&mut computer, ComputerStatus::Error)
                    .await?;
                Err(ComputerError::ProviderUnavailable {
                    computer_id: Some(computer.id.to_string()),
                })
            }
            Ok(_state) => {
                computer.last_error = None;
                computer.last_activity_at = Some(now_rfc3339());
                // #231 review：只有此前确实 stop 过（`stopped_at` 非空）才是新一段
                // 运行，才重写起跑时刻与资源快照。探活到仍在运行的实例（Docker 对
                // 运行中的容器也回 Ready）必须保留原起点，否则那段用量会被截掉。
                if computer.stopped_at.take().is_some() {
                    mark_sandbox_started(&mut computer);
                }
                self.transition(&mut computer, ComputerStatus::Running)
                    .await?;
                Ok(ComputerView::of(&computer))
            }
            Err(error) => {
                computer.last_error = Some(error.to_string());
                self.transition(&mut computer, ComputerStatus::Error)
                    .await?;
                Err(self.provider_error(computer.id, computer.resource_tier, &error))
            }
        }
    }

    pub async fn reinstall(
        &self,
        user_id: &str,
        raw_id: &str,
    ) -> Result<ComputerView, ComputerError> {
        let mut computer = self.require(user_id, raw_id).await?;
        if computer.kind == ComputerKind::Ssh {
            return Err(ComputerError::InvalidState {
                current: computer.status.as_str().to_owned(),
                action: "reinstall",
            });
        }
        let provider =
            self.provider_for(computer.kind)
                .ok_or_else(|| ComputerError::ProviderUnavailable {
                    computer_id: Some(computer.id.to_string()),
                })?;

        // 旧 provider_ref 记进 provider_config.history（契约 §5.1：旧值不覆盖，便于仲裁）。
        let old_ref = computer.provider_ref.clone();
        // #231 review：先落关闭意图，再调 provider.remove。这样 remove 成功后进程
        // 退出 / 事实行写入失败仍有待补写的用量；意图都写不进去（数据库不可用）
        // 就中止重建，避免旧区间账单静默消失。
        if !self.record_sandbox_closed(&computer, Utc::now()).await {
            return Err(ComputerError::StoreUnavailable(
                "沙箱关闭用量无法落库，暂不重建".to_owned(),
            ));
        }
        if let Some(handle) = Self::handle_of(&computer)
            && let Err(error) = provider.remove(&handle).await
        {
            // 已经没了也算删好（Gone 是状态不是错误）；其余失败保留线索继续重建。
            tracing::warn!(error = %error, computer_id = %computer.id, "reinstall 前 remove 失败");
        }
        if let Some(old_ref) = old_ref {
            push_provider_history(&mut computer.provider_config, &old_ref);
        }
        self.transition(&mut computer, ComputerStatus::Starting)
            .await?;

        let spec = Self::spec_for(&computer);
        match provider.create(spec).await {
            Ok(handle) => {
                computer.provider_ref = Some(handle.id);
                computer.last_error = None;
                computer.last_activity_at = Some(now_rfc3339());
                mark_sandbox_started(&mut computer);
                self.transition(&mut computer, ComputerStatus::Running)
                    .await?;
                Ok(ComputerView::of(&computer))
            }
            Err(error) => {
                computer.last_error = Some(error.to_string());
                self.transition(&mut computer, ComputerStatus::Error)
                    .await?;
                Err(self.provider_error(computer.id, computer.resource_tier, &error))
            }
        }
    }

    /// 改档位：**停机后生效**。返回 `{resource_tier, applies_at}`。
    pub async fn spec(
        &self,
        user_id: &str,
        raw_id: &str,
        body: SpecBody,
    ) -> Result<Value, ComputerError> {
        let mut computer = self.require(user_id, raw_id).await?;
        let tier = ResourceTier::parse(&body.resource_tier)
            .ok_or_else(|| Self::invalid_tier(&body.resource_tier, computer.kind))?;
        if !tiers_for(computer.kind).contains(&tier) {
            return Err(Self::invalid_tier(tier.as_str(), computer.kind));
        }
        computer.resource_tier = tier;
        let applies_at = matches!(
            computer.status,
            ComputerStatus::Stopped | ComputerStatus::Creating | ComputerStatus::Error
        )
        .then(now_rfc3339);
        let saved = self.save(&mut computer).await?;
        Ok(json!({
            "resource_tier": saved.resource_tier,
            "applies_at": applies_at,
            "note": if applies_at.is_some() {
                "下一次 start 生效"
            } else {
                "停机后生效（当前机器正在运行）"
            },
        }))
    }

    pub async fn always_on(
        &self,
        user_id: &str,
        raw_id: &str,
        body: AlwaysOnBody,
    ) -> Result<ComputerView, ComputerError> {
        let computer = self.require(user_id, raw_id).await?;
        if body.enabled && !computer.is_always_on {
            self.check_always_on_quota(user_id, 1).await?;
        }
        let updated = self
            .store()
            .set_always_on(user_id, computer.id, body.enabled)
            .await?;
        Ok(ComputerView::of(&updated))
    }

    /// CAS 切换主机器：`Claimed` → 200；`AlreadyPrimary` → 409 `primary_conflict`。
    pub async fn make_primary(
        &self,
        user_id: &str,
        raw_id: &str,
    ) -> Result<ComputerView, ComputerError> {
        let computer = self.require(user_id, raw_id).await?;
        match self.store().make_primary(user_id, computer.id).await? {
            PrimaryOutcome::Claimed(record) => Ok(ComputerView::of(&record)),
            PrimaryOutcome::AlreadyPrimary => Err(ComputerError::PrimaryConflict),
            PrimaryOutcome::NotFound => Err(ComputerError::NotFound),
        }
    }

    // ------------------------------------------------------------ providers / storage / backup

    /// 本部署可用的 kind 与能力位。`available` 来自 provider 注册表；
    /// `ssh` 是产品能力（自带机，不需要 provider 生命周期）。
    pub fn providers(&self) -> Value {
        let supported = self
            .state
            .sandbox
            .as_ref()
            .map_or_else(Vec::new, |sandbox| sandbox.supported_kinds());
        let views: Vec<Value> = [
            ComputerKind::Docker,
            ComputerKind::Daytona,
            ComputerKind::E2b,
            ComputerKind::Ssh,
        ]
        .into_iter()
        .filter(|kind| Self::kind_available_with(*kind, &supported))
        .map(|kind| {
            json!({
                "kind": kind.as_str(),
                "available": true,
                "supports_desktop": kind == ComputerKind::Daytona && self.state.desktop.is_some(),
                "tiers": tiers_for(kind).iter().map(|tier| tier.as_str()).collect::<Vec<_>>(),
            })
        })
        .collect();
        json!({
            "providers": views,
            "default_kind": self.default_kind().as_str(),
        })
    }

    /// 磁盘读数 + 按工作区分摊。
    ///
    /// 形状对齐前端 `ComputerStorage`（`disk` / `workspaces` / `other_bytes` /
    /// `live`），并保留旧的 `used_bytes` / `quota_bytes`。`live: false` 表示
    /// 机器没在跑，或这次测量失败、返回的是上一份读数（`disk.stale`）。
    pub async fn storage(&self, user_id: &str, raw_id: &str) -> Result<Value, ComputerError> {
        let computer = self.require(user_id, raw_id).await?;
        let used_bytes = self.used_bytes(&computer).await;
        let running =
            computer.status == ComputerStatus::Running && computer.kind != ComputerKind::Ssh;
        if !running {
            let disk = match recall_disk(computer.id, Instant::now()) {
                DiskRecall::Fresh(disk) | DiskRecall::Expired(disk) => Some(disk),
                DiskRecall::Miss => None,
            };
            return Ok(storage_body(used_bytes, disk, Vec::new(), 0, false));
        }

        let disk = match self.probe_df(&computer).await {
            Some(disk) => {
                store_disk(computer.id, disk.clone());
                Some(disk)
            }
            None => match recall_disk(computer.id, Instant::now()) {
                DiskRecall::Fresh(disk) | DiskRecall::Expired(disk) => Some(disk.stale()),
                DiskRecall::Miss => None,
            },
        };

        let (workspaces, summed, failed) = self.workspace_usage(&computer).await;
        let other = disk
            .as_ref()
            .map_or(0, |disk| disk.used_bytes.saturating_sub(summed));
        let live = disk.as_ref().is_some_and(|disk| !disk.stale) && !failed;
        Ok(storage_body(used_bytes, disk, workspaces, other, live))
    }

    /// 立刻备份工作区文件，返回 `{backup_id, path, bytes}`。
    ///
    /// 限制：只复制**文本文件**（`ExecServer::read_file` 返回字符串），单文件 5 MiB、
    /// 最多 2000 个文件；二进制文件跳过并写进 manifest。
    pub async fn files_backup(&self, user_id: &str, raw_id: &str) -> Result<Value, ComputerError> {
        let computer = self.require(user_id, raw_id).await?;
        if computer.kind == ComputerKind::Ssh {
            return Err(ComputerError::BadRequest(
                "kind=ssh 是用户自己的机器，服务端不备份它的文件".to_owned(),
            ));
        }
        let handle =
            Self::handle_of(&computer).ok_or_else(|| ComputerError::ProviderUnavailable {
                computer_id: Some(computer.id.to_string()),
            })?;
        let provider =
            self.provider_for(computer.kind)
                .ok_or_else(|| ComputerError::ProviderUnavailable {
                    computer_id: Some(computer.id.to_string()),
                })?;
        let exec = provider
            .exec_server(&handle)
            .await
            .map_err(|error| self.provider_error(computer.id, computer.resource_tier, &error))?;

        let workspaces = self.store().bound_workspaces(computer.id).await?;
        let stamp = Utc::now().format("%Y%m%dT%H%M%S%.3fZ").to_string();
        let backup_id = format!("{stamp}-{}", &Uuid::now_v7().to_string()[..8]);
        let backup_dir = self
            .state
            .settings
            .data_dir
            .join("backups")
            .join(computer.id.to_string())
            .join(&backup_id);
        tokio::fs::create_dir_all(&backup_dir)
            .await
            .map_err(|error| ComputerError::StoreUnavailable(error.to_string()))?;

        let policy = SandboxPolicy::ReadOnly {
            network_access: false,
        };
        let mut bytes = 0u64;
        let mut file_count = 0usize;
        let mut copied = Vec::new();
        for workspace in &workspaces {
            let Some(dir_name) = workspace.dir_name.as_deref() else {
                continue;
            };
            let source = format!(
                "{}/{}",
                computer.root_dir.trim_end_matches('/'),
                dir_name.trim_start_matches('/')
            );
            let destination = backup_dir.join(dir_name);
            copy_tree(
                exec.as_ref(),
                &source,
                &destination,
                &policy,
                &mut bytes,
                &mut file_count,
            )
            .await;
            copied.push(json!({
                "workspace_id": workspace.id,
                "dir_name": dir_name,
                "source": source,
            }));
        }

        let manifest = json!({
            "computer_id": computer.id,
            "created_at": now_rfc3339(),
            "root_dir": computer.root_dir,
            "files": file_count,
            "bytes": bytes,
            "workspaces": copied,
            "limits": {
                "text_only": true,
                "max_files": MAX_BACKUP_FILES,
                "max_file_bytes": MAX_BACKUP_FILE_BYTES,
                "max_depth": MAX_BACKUP_DEPTH,
            },
        });
        let manifest_bytes = serde_json::to_vec_pretty(&manifest)
            .map_err(|error| ComputerError::StoreUnavailable(error.to_string()))?;
        tokio::fs::write(backup_dir.join("manifest.json"), &manifest_bytes)
            .await
            .map_err(|error| ComputerError::StoreUnavailable(error.to_string()))?;
        bytes = bytes.saturating_add(manifest_bytes.len() as u64);

        Ok(json!({
            "backup_id": backup_id,
            "path": backup_dir.to_string_lossy(),
            "bytes": bytes,
            "files": file_count,
        }))
    }

    // ------------------------------------------------------------ SSH

    /// `GET /computers/ssh/key`：用户的客户端公钥（幂等；私钥永不回显）。
    pub async fn ssh_key(&self, user_id: &str) -> Result<Value, ComputerError> {
        let key = self.ensure_ssh_key(user_id).await?;
        let public_key = key.public_key.clone();
        Ok(json!({
            "public_key": public_key,
            "fingerprint": key.fingerprint,
            "authorized_keys_command": format!(
                "mkdir -p ~/.ssh && chmod 700 ~/.ssh && echo '{public_key}' >> ~/.ssh/authorized_keys && chmod 600 ~/.ssh/authorized_keys"
            ),
            "created_at": key.created_at,
        }))
    }

    async fn ensure_ssh_key(&self, user_id: &str) -> Result<SshClientKey, ComputerError> {
        if let Some(stored) = self.store().get_ssh_key(user_id).await? {
            return Ok(stored.view);
        }
        let generated = generate_ssh_key()?;
        let sealed = self
            .state
            .secrets
            .seal(&generated.private_key_pem)
            .map_err(|error| ComputerError::StoreUnavailable(error.to_string()))?;
        let key = self
            .store()
            .put_ssh_key(
                user_id,
                &sealed,
                &generated.fingerprint,
                &generated.public_key,
            )
            .await?;
        Ok(key)
    }

    /// `POST /computers/ssh/pairings`：一次性 token，15 分钟过期。
    pub async fn create_pairing(
        &self,
        user_id: &str,
        body: CreatePairing,
    ) -> Result<Value, ComputerError> {
        let mut payload = json!({});
        let mut host_fingerprint: Option<String> = None;
        if let Some(host_key) = body
            .host_key
            .as_deref()
            .filter(|key| !key.trim().is_empty())
        {
            host_fingerprint = Some(host_key_fingerprint(host_key));
            payload["host_key"] = json!(host_key);
        }
        if let Some(raw_id) = body.computer_id.as_deref() {
            let computer = self.require(user_id, raw_id).await?;
            if computer.kind != ComputerKind::Ssh {
                return Err(ComputerError::BadRequest(
                    "只有 kind=ssh 的机器有 SSH 连接信息".to_owned(),
                ));
            }
            let ssh = computer
                .provider_config
                .get("ssh")
                .cloned()
                .ok_or_else(|| ComputerError::StoreUnavailable("机器缺少 ssh 配置".to_owned()))?;
            payload["computer_id"] = json!(computer.id);
            payload["host"] = ssh.get("host").cloned().unwrap_or(Value::Null);
            payload["port"] = ssh.get("port").cloned().unwrap_or(Value::Null);
            payload["username"] = ssh.get("username").cloned().unwrap_or(Value::Null);
            if host_fingerprint.is_none() {
                host_fingerprint = ssh
                    .get("host_key_fingerprint")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
            }
        } else {
            let host = body
                .host
                .as_deref()
                .map(str::trim)
                .filter(|host| !host.is_empty())
                .ok_or_else(|| {
                    ComputerError::InvalidSshSpec("host 必填（或提供 computer_id）".to_owned())
                })?;
            payload["host"] = json!(host);
            payload["port"] = json!(body.port.unwrap_or(default_ssh_port()));
            payload["username"] = json!(body.username.unwrap_or_default());
        }

        let token = Uuid::new_v4().simple().to_string();
        let expires_at = (Utc::now() + chrono::Duration::minutes(15))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let pairing = self
            .store()
            .create_pairing(NewSshPairing {
                token,
                user_id: user_id.to_owned(),
                payload,
                expires_at,
            })
            .await?;
        let host_fingerprint = host_fingerprint.or_else(|| pairing.host_fingerprint.clone());
        Ok(pairing_view(&pairing, host_fingerprint.as_deref()))
    }

    /// `GET /computers/ssh/pairings/{token}`：查询配对状态（过期会被懒标记）。
    pub async fn get_pairing(&self, user_id: &str, token: &str) -> Result<Value, ComputerError> {
        let pairing = self.require_pairing(user_id, token).await?;
        Ok(pairing_view(&pairing, pairing.host_fingerprint.as_deref()))
    }

    /// `POST /computers/ssh/pairings/{token}/connect`：确认连接。
    ///
    /// 服务端只做 TCP 探活 + 客户端上报 host key 的指纹比对（见模块文档的限制）。
    pub async fn connect_pairing(
        &self,
        user_id: &str,
        token: &str,
        body: ProbeHost,
    ) -> Result<Value, ComputerError> {
        let pairing = self.require_pairing(user_id, token).await?;
        if pairing.status != SshPairingStatus::Pending {
            return Err(ComputerError::InvalidState {
                current: pairing.status.as_str().to_owned(),
                action: "connect",
            });
        }

        let actual = body
            .host_key
            .as_deref()
            .filter(|key| !key.trim().is_empty())
            .map(host_key_fingerprint);
        if let (Some(expected), Some(actual)) =
            (pairing.host_fingerprint.as_deref(), actual.as_deref())
            && expected != actual
        {
            return Err(ComputerError::HostKeyMismatch {
                expected: Some(expected.to_owned()),
                actual: Some(actual.to_owned()),
            });
        }

        let host = pairing
            .payload
            .get("host")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let port = pairing
            .payload
            .get("port")
            .and_then(Value::as_u64)
            .and_then(|port| u16::try_from(port).ok())
            .unwrap_or_else(default_ssh_port);
        if host.is_empty() || !tcp_probe(host, port).await {
            return Err(ComputerError::ProviderUnavailable { computer_id: None });
        }

        let updated = self
            .store()
            .update_pairing(
                user_id,
                token,
                SshPairingStatus::Connected,
                actual.as_deref(),
            )
            .await?
            .ok_or(ComputerError::PairingNotFound)?;
        Ok(pairing_view(&updated, updated.host_fingerprint.as_deref()))
    }

    /// `POST /computers/ssh/probe`：只探活，不建机器、不执行命令。
    pub async fn probe(&self, body: ProbeHost) -> Result<Value, ComputerError> {
        let host = body
            .host
            .as_deref()
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .ok_or_else(|| ComputerError::InvalidSshSpec("host 必填".to_owned()))?;
        let port = body.port.unwrap_or_else(default_ssh_port);
        let actual = body
            .host_key
            .as_deref()
            .filter(|key| !key.trim().is_empty())
            .map(host_key_fingerprint);
        if let (Some(expected), Some(actual)) =
            (body.expected_fingerprint.as_deref(), actual.as_deref())
            && expected != actual
        {
            return Err(ComputerError::HostKeyMismatch {
                expected: Some(expected.to_owned()),
                actual: Some(actual.to_owned()),
            });
        }
        let reachable = tcp_probe(host, port).await;
        Ok(json!({
            "reachable": reachable,
            "host": host,
            "port": port,
            "host_fingerprint": actual,
            "note": "v1 只做 TCP 连接与客户端上报 host key 的指纹比对，不读取真实 host key、不执行命令",
        }))
    }

    /// `GET /computers/{id}/ssh`：连接信息（**不含私钥**，也不含 host_key 原文）。
    pub async fn computer_ssh(&self, user_id: &str, raw_id: &str) -> Result<Value, ComputerError> {
        let computer = self.require(user_id, raw_id).await?;
        if computer.kind != ComputerKind::Ssh {
            return Err(ComputerError::BadRequest(
                "只有 kind=ssh 的机器有 SSH 连接信息".to_owned(),
            ));
        }
        let ssh = computer
            .provider_config
            .get("ssh")
            .ok_or_else(|| ComputerError::StoreUnavailable("机器缺少 ssh 配置".to_owned()))?;
        Ok(json!({
            "host": ssh.get("host").cloned().unwrap_or(Value::Null),
            "port": ssh.get("port").cloned().unwrap_or(Value::Null),
            "username": ssh.get("username").cloned().unwrap_or(Value::Null),
            "fingerprint": ssh.get("host_key_fingerprint").cloned().unwrap_or(Value::Null),
        }))
    }

    // ------------------------------------------------------------ 内部助手

    async fn require(&self, user_id: &str, raw_id: &str) -> Result<ComputerRecord, ComputerError> {
        let id: ComputerId = raw_id.parse().map_err(|_| ComputerError::NotFound)?;
        self.store()
            .get(user_id, id)
            .await?
            .ok_or(ComputerError::NotFound)
    }

    async fn require_pairing(
        &self,
        user_id: &str,
        token: &str,
    ) -> Result<SshPairing, ComputerError> {
        let pairing = self
            .store()
            .get_pairing(user_id, token)
            .await?
            .ok_or(ComputerError::PairingNotFound)?;
        if pairing.status == SshPairingStatus::Pending && pairing_expired(&pairing) {
            self.store()
                .update_pairing(user_id, token, SshPairingStatus::Expired, None)
                .await?;
            return Err(ComputerError::PairingExpired);
        }
        Ok(pairing)
    }

    /// 状态迁移 + 落库 + 事件。`from == to` 时只落库不发事件。
    async fn transition(
        &self,
        computer: &mut ComputerRecord,
        to: ComputerStatus,
    ) -> Result<(), ComputerError> {
        let from = computer.status;
        computer.status = to;
        let saved = self.store().update(computer).await?;
        *computer = saved;
        if from != to {
            publish_event(computer.id, from, to);
        }
        Ok(())
    }

    async fn save(&self, computer: &mut ComputerRecord) -> Result<ComputerRecord, ComputerError> {
        let saved = self.store().update(computer).await?;
        *computer = saved.clone();
        Ok(saved)
    }

    /// 组装这段关闭事实：资源取**开始时的快照**（旧行回退当前档位），
    /// 起跑时刻取 `provider_config.sandbox_started_at`（缺失时用 `ended_at`）。
    fn closed_run(
        computer: &ComputerRecord,
        handle: &SandboxHandle,
        ended_at: DateTime<Utc>,
    ) -> NewSandboxRun {
        let (tier, cpu, memory_gb, disk_gb) = sandbox_resources_snapshot(computer)
            .unwrap_or_else(|| current_sandbox_resources(computer.resource_tier));
        let started_at = sandbox_started_at(computer).unwrap_or(ended_at);
        NewSandboxRun {
            sandbox_id: handle.id.clone(),
            user_id: computer.user_id.clone(),
            provider: handle.provider.as_str().to_owned(),
            cpu,
            memory_gb,
            disk_gb,
            started_at,
            ended_at,
            tier,
        }
    }

    /// 先把关闭事实写成 durable 意图（worker 从这张表补写 `sandbox_runs`）。
    ///
    /// `Ok(None)` = 无需记录（ssh / 没有 handle / 没有数据库）；`Err(())` = 数据库
    /// 不可用，调用方决定是否中止这次生命周期操作。
    async fn persist_close_intent(
        &self,
        computer: &ComputerRecord,
        ended_at: DateTime<Utc>,
    ) -> Result<Option<NewSandboxRun>, ()> {
        if computer.kind == ComputerKind::Ssh {
            return Ok(None);
        }
        let Some(handle) = Self::handle_of(computer) else {
            return Ok(None);
        };
        let Some(pool) = self.state.db.as_ref() else {
            tracing::debug!(
                computer = %computer.id,
                "没有数据库，沙箱用量不落库（worker 无从上报）"
            );
            return Ok(None);
        };
        let run = Self::closed_run(computer, &handle, ended_at);
        match SandboxRunRepo::insert_close_intent(pool, &run).await {
            Ok(_) => Ok(Some(run)),
            Err(error) => {
                tracing::error!(
                    computer = %computer.id,
                    sandbox = run.sandbox_id,
                    error = %error,
                    "沙箱关闭意图落库失败（数据库不可用？）：这段用量没有可重试记录"
                );
                Err(())
            }
        }
    }

    /// 意图写好后把事实行落库；失败则保留意图，worker 每轮补写。
    async fn finish_close(&self, computer: &ComputerRecord, run: &NewSandboxRun) {
        let Some(pool) = self.state.db.as_ref() else {
            return;
        };
        match SandboxRunRepo::insert_closed(pool, run).await {
            Ok(_) => {
                if let Err(error) = SandboxRunRepo::delete_close_intent(pool, run).await {
                    tracing::warn!(
                        computer = %computer.id,
                        sandbox = run.sandbox_id,
                        error = %error,
                        "沙箱关闭事实已落库，但删除关闭意图失败（worker 会幂等重试）"
                    );
                }
                tracing::info!(
                    computer = %computer.id,
                    provider = run.provider,
                    sandbox = run.sandbox_id,
                    "沙箱已关闭，用量已落库等待上报"
                );
            }
            Err(error) => tracing::warn!(
                computer = %computer.id,
                sandbox = run.sandbox_id,
                error = %error,
                "沙箱关闭事实落库失败（不拦停机）；关闭意图已保留，worker 会补写"
            ),
        }
    }

    /// 撤销还没变成事实行的关闭意图。
    ///
    /// delete 软删失败时用：电脑仍然存在 / 在运行，这段区间不能对 worker 可见，
    /// 否则会被当成已关闭事实上报。
    async fn discard_close_intent(&self, run: &NewSandboxRun) {
        let Some(pool) = self.state.db.as_ref() else {
            return;
        };
        if let Err(error) = SandboxRunRepo::delete_close_intent(pool, run).await {
            tracing::warn!(
                sandbox = run.sandbox_id,
                error = %error,
                "回滚关闭意图失败（worker 可能把未删除的区间补写成事实）"
            );
        }
    }

    /// #231：把一次沙箱关闭写成 `sandbox_runs` 一行，交给 worker 上报。
    ///
    /// **先写关闭意图、再写事实行**（#231 review）：事实行插入失败（或进程在
    /// provider.stop 之后退出）时，`sandbox_close_intents` 里的意图仍会被 worker
    /// 补写，不会只剩一行日志。
    ///
    /// 返回 `false` = 连关闭意图都没落库（数据库不可用）；调用方按自己的语义处理。
    async fn record_sandbox_closed(
        &self,
        computer: &ComputerRecord,
        ended_at: DateTime<Utc>,
    ) -> bool {
        match self.persist_close_intent(computer, ended_at).await {
            Ok(Some(run)) => {
                self.finish_close(computer, &run).await;
                true
            }
            Ok(None) => true,
            Err(()) => false,
        }
    }

    fn handle_of(computer: &ComputerRecord) -> Option<SandboxHandle> {
        computer.provider_ref.as_ref().map(|provider_ref| {
            SandboxHandle::new(provider_ref.clone(), sandbox_kind(computer.kind))
        })
    }

    fn spec_for(computer: &ComputerRecord) -> SandboxSpec {
        let (cpus, memory_mb, _disk_gb) = tier_resources(computer.resource_tier);
        let mut spec = SandboxSpec::new(computer.id.to_string());
        spec.image.clone_from(&computer.os_image);
        spec.cpus = Some(cpus);
        spec.memory_mb = Some(memory_mb);
        spec
    }

    fn provider_for(&self, kind: ComputerKind) -> Option<Arc<dyn SandboxProvider>> {
        let kind = sandbox_kind(kind);
        let sandbox = self.state.sandbox.as_ref()?;
        if let Some(provider) = sandbox.provider_for(kind) {
            return Some(provider);
        }
        // 单个 provider（测试里的假实现）只能回答自己那一种：回退到默认 provider。
        (sandbox.kind() == kind).then(|| Arc::clone(sandbox))
    }

    fn kind_available(&self, kind: ComputerKind) -> bool {
        self.state
            .sandbox
            .as_ref()
            .is_some_and(|sandbox| Self::kind_available_with(kind, &sandbox.supported_kinds()))
    }

    fn kind_available_with(kind: ComputerKind, supported: &[SandboxProviderKind]) -> bool {
        match kind {
            // 自带机是产品能力：不需要 provider 生命周期，连接走配对 + 探活（契约 §3.4）。
            ComputerKind::Ssh => true,
            other => supported.contains(&sandbox_kind(other)),
        }
    }

    fn default_kind(&self) -> ComputerKind {
        let kind = self
            .state
            .sandbox
            .as_ref()
            .map_or(SandboxProviderKind::Docker, |sandbox| sandbox.kind());
        match kind {
            SandboxProviderKind::Docker => ComputerKind::Docker,
            SandboxProviderKind::Daytona => ComputerKind::Daytona,
            // local / e2b / ssh：v1 的产品默认是 docker（总是被注册表构造出来）。
            SandboxProviderKind::Local | SandboxProviderKind::E2b | SandboxProviderKind::Ssh => {
                ComputerKind::Docker
            }
        }
    }

    fn invalid_tier(tier: &str, kind: ComputerKind) -> ComputerError {
        ComputerError::InvalidTier {
            tier: tier.to_owned(),
            kind: kind.to_string(),
            supported: tiers_for(kind)
                .iter()
                .map(|supported| supported.as_str())
                .collect(),
        }
    }

    /// always-on 配额检查。`extra` 是"本次请求还要再加几台"（创建时 = 1）。
    async fn check_always_on_quota(
        &self,
        user_id: &str,
        extra: usize,
    ) -> Result<(), ComputerError> {
        let plan_tier = crate::tier::plan_tier_for_user(self.state, user_id).await;
        let limit = always_on_quota(plan_tier);
        let used = self.store().count_always_on(user_id).await?;
        if used.saturating_add(extra) > limit {
            return Err(ComputerError::AlwaysOnQuota {
                limit,
                used,
                plan_tier,
            });
        }
        Ok(())
    }

    /// 列表上的磁盘读数。缓存 30 秒；过期了先交旧值（标 stale）并在后台刷新，
    /// 不让 `df` 拖住整页。第一次没有缓存时最多等 [`DISK_PROBE_TIMEOUT`]。
    async fn disk_reading(&self, computer: &ComputerRecord) -> Option<ComputerDiskView> {
        if !measures_disk(computer) {
            return None;
        }
        match recall_disk(computer.id, Instant::now()) {
            DiskRecall::Fresh(disk) => Some(disk),
            DiskRecall::Expired(disk) => {
                self.spawn_disk_refresh(computer.clone());
                Some(disk.stale())
            }
            DiskRecall::Miss => {
                match tokio::time::timeout(DISK_PROBE_TIMEOUT, self.probe_df(computer)).await {
                    Ok(Some(disk)) => {
                        store_disk(computer.id, disk.clone());
                        Some(disk)
                    }
                    _ => None,
                }
            }
        }
    }

    fn spawn_disk_refresh(&self, computer: ComputerRecord) {
        let id = computer.id;
        {
            let Ok(mut inflight) = DISK_REFRESHING.lock() else {
                return;
            };
            if !inflight.insert(id) {
                return;
            }
        }
        let state = self.state.clone();
        tokio::spawn(async move {
            let service = ComputerService::new(&state);
            if let Some(disk) = service.probe_df(&computer).await {
                store_disk(id, disk);
            }
            if let Ok(mut inflight) = DISK_REFRESHING.lock() {
                inflight.remove(&id);
            }
        });
    }

    async fn probe_df(&self, computer: &ComputerRecord) -> Option<ComputerDiskView> {
        let stdout = self
            .exec_stdout(computer, vec!["df".into(), "-kP".into(), "/".into()], 5_000)
            .await?;
        let (used, total, free) = parse_df_k(&stdout)?;
        Some(ComputerDiskView::measured(used, total, free))
    }

    /// 每个工作区目录的 `du -sb`。某个目录读失败不编 0，整次标失败，调用方保留磁盘读数。
    async fn workspace_usage(&self, computer: &ComputerRecord) -> (Vec<Value>, u64, bool) {
        let Ok(bound) = self.store().bound_workspaces(computer.id).await else {
            return (Vec::new(), 0, true);
        };
        let mut rows = Vec::new();
        let mut summed = 0u64;
        let mut failed = false;
        for workspace in bound {
            let Some(dir) = workspace_dir_name(workspace.dir_name.as_deref()) else {
                continue;
            };
            let path = format!(
                "{}/{}",
                computer.root_dir.trim_end_matches('/'),
                dir.trim_start_matches('/')
            );
            match self
                .exec_stdout(computer, vec!["du".into(), "-sb".into(), path], 10_000)
                .await
                .as_deref()
                .and_then(parse_du_bytes)
            {
                Some(bytes) => {
                    summed = summed.saturating_add(bytes);
                    rows.push(json!({
                        "workspace_id": workspace.id,
                        "name": dir,
                        "dir_name": dir,
                        "bytes": bytes,
                    }));
                }
                None => failed = true,
            }
        }
        (rows, summed, failed)
    }

    async fn exec_stdout(
        &self,
        computer: &ComputerRecord,
        command: Vec<String>,
        timeout_ms: u64,
    ) -> Option<String> {
        let handle = Self::handle_of(computer)?;
        let provider = self.provider_for(computer.kind)?;
        let exec = provider.exec_server(&handle).await.ok()?;
        let result = exec
            .exec(ExecRequest {
                command,
                cwd: None,
                env: Vec::new(),
                timeout_ms,
                policy: SandboxPolicy::ReadOnly {
                    network_access: false,
                },
            })
            .await
            .ok()?;
        (result.exit_code == 0).then_some(result.stdout)
    }

    /// 桌面是否可接管。只对 Daytona 问运行时：docker/local 的实现恒不可用，
    /// ssh 没有服务端桌面。问不到就不填 transport，页面不放可点的死按钮。
    async fn desktop_facts(&self, computer: &ComputerRecord) -> DesktopFacts {
        if computer.kind != ComputerKind::Daytona {
            return DesktopFacts::none();
        }
        let Some(runtime) = self.state.desktop.clone() else {
            return DesktopFacts::none();
        };
        match computer.status {
            ComputerStatus::Starting | ComputerStatus::Creating => DesktopFacts::known("starting"),
            ComputerStatus::Running => self.probe_desktop(computer, runtime.as_ref()).await,
            _ => match recall_desktop(computer.id, Instant::now()) {
                DesktopRecall::Unsupported => DesktopFacts::none(),
                DesktopRecall::Unknown
                | DesktopRecall::Fresh { .. }
                | DesktopRecall::Expired { .. } => DesktopFacts::known("off"),
            },
        }
    }

    async fn probe_desktop(
        &self,
        computer: &ComputerRecord,
        runtime: &dyn DesktopRuntime,
    ) -> DesktopFacts {
        let Some(handle) = Self::handle_of(computer) else {
            return DesktopFacts::none();
        };
        let recalled = recall_desktop(computer.id, Instant::now());
        if let DesktopRecall::Fresh { active } = recalled {
            return DesktopFacts::known(if active { "ready" } else { "off" });
        }
        match tokio::time::timeout(DISK_PROBE_TIMEOUT, runtime.status(&handle)).await {
            Ok(Ok(status)) => {
                store_desktop(computer.id, true, status.active);
                DesktopFacts::known(if status.active { "ready" } else { "off" })
            }
            Ok(Err(DesktopError::Unavailable(_))) => {
                store_desktop(computer.id, false, false);
                DesktopFacts::none()
            }
            _ => match recalled {
                DesktopRecall::Expired {
                    supported: true,
                    active,
                }
                | DesktopRecall::Fresh { active } => {
                    DesktopFacts::known(if active { "ready" } else { "off" })
                }
                _ => DesktopFacts::none(),
            },
        }
    }

    async fn used_bytes(&self, computer: &ComputerRecord) -> Option<u64> {
        let handle = Self::handle_of(computer)?;
        let provider = self.provider_for(computer.kind)?;
        let exec = provider.exec_server(&handle).await.ok()?;
        let request = ExecRequest {
            command: vec!["du".to_owned(), "-sb".to_owned(), computer.root_dir.clone()],
            cwd: None,
            env: Vec::new(),
            timeout_ms: 10_000,
            policy: SandboxPolicy::ReadOnly {
                network_access: false,
            },
        };
        let result = exec.exec(request).await.ok()?;
        if result.exit_code != 0 {
            return None;
        }
        result
            .stdout
            .split_whitespace()
            .next()
            .and_then(|raw| raw.parse::<u64>().ok())
    }

    /// provider 失败 → 契约错误码。
    ///
    /// 高档位（非 standard）遇到 `Fatal` 按契约 §2.3 报 `insufficient_capacity`
    /// （**不降级**）；其它失败一律 `provider_unavailable`。这是 v1 的映射假设：
    /// provider 没有单独的"容量不足"分类。
    fn provider_error(
        &self,
        computer_id: ComputerId,
        tier: ResourceTier,
        error: &ExecError,
    ) -> ComputerError {
        // 契约 §2.3：高档位扩不出来**不能降级**，宁可让 start 失败并报容量不足。
        if tier != ResourceTier::Standard
            && self
                .state
                .sandbox
                .as_ref()
                .is_some_and(|sandbox| sandbox.classify_error(error) == SandboxFailureKind::Fatal)
        {
            ComputerError::InsufficientCapacity
        } else {
            ComputerError::ProviderUnavailable {
                computer_id: Some(computer_id.to_string()),
            }
        }
    }
}

fn sandbox_kind(kind: ComputerKind) -> SandboxProviderKind {
    match kind {
        ComputerKind::Docker => SandboxProviderKind::Docker,
        ComputerKind::Daytona => SandboxProviderKind::Daytona,
        ComputerKind::E2b => SandboxProviderKind::E2b,
        ComputerKind::Ssh => SandboxProviderKind::Ssh,
    }
}

fn validate_name(name: &str) -> Result<(), ComputerError> {
    if name.is_empty() || name.chars().count() > MAX_NAME_CHARS {
        return Err(ComputerError::BadRequest(format!(
            "name 长度必须在 1..{MAX_NAME_CHARS} 之间"
        )));
    }
    Ok(())
}

fn default_name(existing: &[ComputerRecord]) -> String {
    const BASE: &str = "我的机器";
    if !existing.iter().any(|computer| computer.name == BASE) {
        return BASE.to_owned();
    }
    let mut index = 2;
    loop {
        let candidate = format!("{BASE} {index}");
        if !existing.iter().any(|computer| computer.name == candidate) {
            return candidate;
        }
        index += 1;
    }
}

/// ssh 字段与 kind 的匹配校验（契约 §3.2）。
fn validate_ssh_spec(
    ssh: Option<SshSpec>,
    kind: ComputerKind,
) -> Result<Option<SshSpec>, ComputerError> {
    if ssh.is_some() && kind != ComputerKind::Ssh {
        return Err(ComputerError::InvalidSshSpec(
            "ssh 字段只在 kind=ssh 时允许；其它 kind 请删掉 ssh".to_owned(),
        ));
    }
    let Some(ssh) = ssh else {
        if kind == ComputerKind::Ssh {
            return Err(ComputerError::InvalidSshSpec(
                "kind=ssh 必须提供 ssh{host,port,username,host_key}".to_owned(),
            ));
        }
        return Ok(None);
    };
    if ssh.host.trim().is_empty() {
        return Err(ComputerError::InvalidSshSpec(
            "ssh.host 不能为空".to_owned(),
        ));
    }
    if ssh.username.trim().is_empty() {
        return Err(ComputerError::InvalidSshSpec(
            "ssh.username 不能为空".to_owned(),
        ));
    }
    if ssh.host_key.trim().is_empty() {
        return Err(ComputerError::InvalidSshSpec(
            "ssh.host_key 不能为空（首次信任）".to_owned(),
        ));
    }
    if ssh.port == 0 {
        return Err(ComputerError::InvalidSshSpec(
            "ssh.port 必须在 1..65535".to_owned(),
        ));
    }
    Ok(Some(ssh))
}

/// 在 `provider_config` 里记下这次沙箱起跑时刻与**资源快照**（#231）。
///
/// 计费按“这段运行开始时实际拿到的档位/资源”结算，而不是按关闭时的当前配置：
/// 运行中改档位（`spec`）只对下一次启动生效，不能影响上一段区间的账单。
/// `provider_config` 是内部列，不会出现在任何响应里；旧行缺这些键时
/// [`sandbox_started_at`] / [`sandbox_resources_snapshot`] 会回退到既有行为。
fn mark_sandbox_started(computer: &mut ComputerRecord) {
    let tier = computer.resource_tier;
    let (cpu, memory_mb, disk_gb) = tier_resources(tier);
    // 已经开始新一段运行：`stopped_at` 只表示“上一段已关闭”。如果不清掉，
    // 之后的 reconnect 会把仍在运行的实例误判成新一段并重写起跑时刻。
    computer.stopped_at = None;
    if let Some(config) = computer.provider_config.as_object_mut() {
        config.insert(
            "sandbox_started_at".to_owned(),
            Value::String(now_rfc3339()),
        );
        config.insert(
            "sandbox_tier".to_owned(),
            Value::String(tier.as_str().to_owned()),
        );
        config.insert(
            "sandbox_resources".to_owned(),
            json!({
                "cpu": f64::from(cpu),
                "memory_gb": f64::from(memory_mb) / 1024.0,
                "disk_gb": disk_gb,
            }),
        );
    }
    if let Some(started_at) = computer
        .provider_config
        .get("sandbox_started_at")
        .and_then(Value::as_str)
        .map(str::to_owned)
    {
        tracing::debug!(computer = %computer.id, started_at, "记录沙箱起跑时刻");
    }
}

/// 这段运行开始时的档位/资源快照（`mark_sandbox_started` 写进 `provider_config`）。
///
/// 解析失败（旧行 / 手工改库）返回 `None`，调用方回退到当前档位。
fn sandbox_resources_snapshot(computer: &ComputerRecord) -> Option<(String, f64, f64, i32)> {
    let config = computer.provider_config.as_object()?;
    let tier = config.get("sandbox_tier")?.as_str()?.to_owned();
    let resources = config.get("sandbox_resources")?.as_object()?;
    let cpu = resources.get("cpu")?.as_f64()?;
    let memory_gb = resources.get("memory_gb")?.as_f64()?;
    let disk_gb = i32::try_from(resources.get("disk_gb")?.as_i64()?).ok()?;
    Some((tier, cpu, memory_gb, disk_gb))
}

/// 没有资源快照的旧行：按当前档位折算（与创建规格同一套数值）。
fn current_sandbox_resources(tier: ResourceTier) -> (String, f64, f64, i32) {
    let (cpu, memory_mb, disk_gb) = tier_resources(tier);
    (
        tier.as_str().to_owned(),
        f64::from(cpu),
        f64::from(memory_mb) / 1024.0,
        i32::try_from(disk_gb).unwrap_or(i32::MAX),
    )
}

/// 沙箱起跑时刻：优先 `provider_config.sandbox_started_at`，旧行回退到
/// `last_activity_at`，最后才用 `created_at`。解析失败返回 `None`（调用方用
/// `ended_at` 兜底，秒数按 0 计，不伪造一段长用量）。
fn sandbox_started_at(computer: &ComputerRecord) -> Option<DateTime<Utc>> {
    computer
        .provider_config
        .get("sandbox_started_at")
        .and_then(Value::as_str)
        .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
        .map(|at| at.with_timezone(&Utc))
        .or_else(|| {
            computer
                .last_activity_at
                .as_deref()
                .and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
                .map(|at| at.with_timezone(&Utc))
        })
        .or_else(|| {
            DateTime::parse_from_rfc3339(&computer.created_at)
                .ok()
                .map(|at| at.with_timezone(&Utc))
        })
}

fn push_provider_history(config: &mut Value, old_ref: &str) {
    let object = config
        .as_object_mut()
        .expect("provider_config 建行时一定是对象");
    let history = object
        .entry("history")
        .or_insert_with(|| Value::Array(Vec::new()));
    if let Some(entries) = history.as_array_mut() {
        entries.push(json!({
            "provider_ref": old_ref,
            "replaced_at": now_rfc3339(),
        }));
    }
}

fn pairing_expired(pairing: &SshPairing) -> bool {
    DateTime::parse_from_rfc3339(&pairing.expires_at)
        .is_ok_and(|expires_at| Utc::now() >= expires_at.with_timezone(&Utc))
}

fn pairing_view(pairing: &SshPairing, host_fingerprint: Option<&str>) -> Value {
    json!({
        "token": pairing.token,
        "status": pairing.status,
        "host": pairing.payload.get("host").cloned().unwrap_or(Value::Null),
        "port": pairing.payload.get("port").cloned().unwrap_or(Value::Null),
        "username": pairing.payload.get("username").cloned().unwrap_or(Value::Null),
        "host_fingerprint": host_fingerprint,
        "expires_at": pairing.expires_at,
        "created_at": pairing.created_at,
    })
}

// ---------------------------------------------------------------- SSH 密钥材料

/// 生成好的一把客户端密钥。
struct GeneratedSshKey {
    /// OpenSSH 格式（`ssh-ed25519 AAAA...`），可以给用户。
    public_key: String,
    /// `SHA256:<base64>`，与 `ssh-keygen -l` 同形。
    fingerprint: String,
    /// 私钥（PKCS#8 PEM）。**只用来封存，绝不回显**。
    private_key_pem: String,
}

fn generate_ssh_key() -> Result<GeneratedSshKey, ComputerError> {
    use base64::engine::general_purpose::STANDARD;
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair as _};

    let rng = SystemRandom::new();
    let pkcs8 = Ed25519KeyPair::generate_pkcs8(&rng)
        .map_err(|_| ComputerError::StoreUnavailable("生成 Ed25519 密钥失败".to_owned()))?;
    let key_pair = Ed25519KeyPair::from_pkcs8(pkcs8.as_ref())
        .map_err(|_| ComputerError::StoreUnavailable("解析 Ed25519 密钥失败".to_owned()))?;
    let public = key_pair.public_key().as_ref();

    let mut blob = Vec::with_capacity(4 + 11 + 4 + public.len());
    push_ssh_string(&mut blob, b"ssh-ed25519");
    push_ssh_string(&mut blob, public);
    let public_key = format!("ssh-ed25519 {}", STANDARD.encode(&blob));
    let fingerprint = ssh_fingerprint(&blob);
    let private_key_pem = format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
        STANDARD.encode(pkcs8.as_ref())
    );

    Ok(GeneratedSshKey {
        public_key,
        fingerprint,
        private_key_pem,
    })
}

fn push_ssh_string(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&u32::try_from(bytes.len()).unwrap_or(u32::MAX).to_be_bytes());
    out.extend_from_slice(bytes);
}

fn ssh_fingerprint(blob: &[u8]) -> String {
    use base64::engine::general_purpose::STANDARD_NO_PAD;
    let digest = Sha256::digest(blob);
    format!("SHA256:{}", STANDARD_NO_PAD.encode(digest))
}

/// host key → 指纹。
///
/// 接受 `ssh-ed25519 AAAA...`（按 OpenSSH blob 算）或已是 `SHA256:...` 的指纹；
/// 无法解析时把原串当 blob 算——**不假装读到了真实的 host key**。
fn host_key_fingerprint(host_key: &str) -> String {
    let host_key = host_key.trim();
    if host_key.starts_with("SHA256:") {
        return host_key.to_owned();
    }
    if let Some(encoded) = host_key.split_whitespace().nth(1)
        && let Ok(blob) = base64::engine::general_purpose::STANDARD.decode(encoded)
    {
        return ssh_fingerprint(&blob);
    }
    ssh_fingerprint(host_key.as_bytes())
}

// ---------------------------------------------------------------- TCP 探活

/// 只做 TCP 连接（3s 超时），**不执行任何命令、不做 SSH 握手**。
async fn tcp_probe(host: &str, port: u16) -> bool {
    let target = format!("{host}:{port}");
    tokio::task::spawn_blocking(move || {
        let Ok(addresses) = target.to_socket_addrs() else {
            return false;
        };
        addresses.into_iter().any(|address| {
            std::net::TcpStream::connect_timeout(&address, Duration::from_secs(3)).is_ok()
        })
    })
    .await
    .unwrap_or(false)
}

// ---------------------------------------------------------------- 工作区文件复制

/// 递归复制一个工作区目录下的**文本文件**。
///
/// 显式栈而不是递归 async fn：避免给递归 future 装箱。
/// 限制见 [`ComputerService::files_backup`] 的文档。
async fn copy_tree(
    exec: &dyn ExecServer,
    source: &str,
    destination: &std::path::Path,
    policy: &SandboxPolicy,
    bytes: &mut u64,
    files: &mut usize,
) {
    let mut stack = vec![(source.to_owned(), destination.to_path_buf(), 0usize)];
    while let Some((current, target, depth)) = stack.pop() {
        if depth > MAX_BACKUP_DEPTH {
            continue;
        }
        let entries = match exec.list(&current).await {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(path = %current, error = %error, "备份时列目录失败，跳过");
                continue;
            }
        };
        for entry in entries {
            if *files >= MAX_BACKUP_FILES {
                return;
            }
            if entry.is_dir {
                let relative = relative_to(&entry.path, source);
                if relative.is_empty() {
                    continue;
                }
                stack.push((entry.path.clone(), target.join(&relative), depth + 1));
                continue;
            }
            if entry.size > MAX_BACKUP_FILE_BYTES {
                continue;
            }
            let relative = relative_to(&entry.path, source);
            if relative.is_empty() || relative.starts_with("..") {
                continue;
            }
            let file_path = target.join(&relative);
            if let Some(parent) = file_path.parent()
                && tokio::fs::create_dir_all(parent).await.is_err()
            {
                continue;
            }
            // `read_file` 返回 String：二进制/不可读文件在 v1 备份不了，直接跳过。
            if let Ok(contents) = exec.read_file(&entry.path, policy).await
                && tokio::fs::write(&file_path, contents.as_bytes())
                    .await
                    .is_ok()
            {
                *bytes = bytes.saturating_add(contents.len() as u64);
                *files += 1;
            }
        }
    }
}

/// 列表/详情上的一次 `df` 最长等多久。超时按没量到处理，不拖住整页。
const DISK_PROBE_TIMEOUT: Duration = Duration::from_millis(1_500);

/// 磁盘读数的新鲜期。过期后列表先交旧值，刷新放到后台。
const DISK_TTL: Duration = Duration::from_secs(30);

struct CachedDisk {
    at: Instant,
    disk: ComputerDiskView,
}

struct CachedDesktop {
    at: Instant,
    supported: bool,
    active: bool,
}

static DISK_CACHE: LazyLock<Mutex<HashMap<ComputerId, CachedDisk>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static DISK_REFRESHING: LazyLock<Mutex<HashSet<ComputerId>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));
static DESKTOP_CACHE: LazyLock<Mutex<HashMap<ComputerId, CachedDesktop>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

enum DiskRecall {
    Fresh(ComputerDiskView),
    Expired(ComputerDiskView),
    Miss,
}

enum DesktopRecall {
    Fresh { active: bool },
    Expired { supported: bool, active: bool },
    Unsupported,
    Unknown,
}

struct DesktopFacts {
    state: Option<&'static str>,
    transport: Option<String>,
}

impl DesktopFacts {
    fn none() -> Self {
        Self {
            state: None,
            transport: None,
        }
    }

    /// 有桌面能力。transport 用本仓库已经接通的截图 WS（`screenshot`），
    /// 不是 noVNC。前端 `DesktopTransport` 认这个名字。
    fn known(state: &'static str) -> Self {
        Self {
            state: Some(state),
            transport: Some(crate::desktop::DESKTOP_TRANSPORT.to_owned()),
        }
    }
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde skip_serializing_if 要 `&bool`
fn is_false(value: &bool) -> bool {
    !*value
}

fn measures_disk(computer: &ComputerRecord) -> bool {
    computer.kind != ComputerKind::Ssh && computer.status == ComputerStatus::Running
}

fn recall_disk(id: ComputerId, now: Instant) -> DiskRecall {
    let Ok(guard) = DISK_CACHE.lock() else {
        return DiskRecall::Miss;
    };
    let Some(hit) = guard.get(&id) else {
        return DiskRecall::Miss;
    };
    let disk = hit.disk.clone();
    if now.saturating_duration_since(hit.at) < DISK_TTL {
        DiskRecall::Fresh(disk)
    } else {
        DiskRecall::Expired(disk)
    }
}

fn store_disk(id: ComputerId, disk: ComputerDiskView) {
    if let Ok(mut guard) = DISK_CACHE.lock() {
        guard.insert(
            id,
            CachedDisk {
                at: Instant::now(),
                disk,
            },
        );
    }
}

fn recall_desktop(id: ComputerId, now: Instant) -> DesktopRecall {
    let Ok(guard) = DESKTOP_CACHE.lock() else {
        return DesktopRecall::Unknown;
    };
    let Some(hit) = guard.get(&id) else {
        return DesktopRecall::Unknown;
    };
    let fresh = now.saturating_duration_since(hit.at) < DISK_TTL;
    if !hit.supported {
        return if fresh {
            DesktopRecall::Unsupported
        } else {
            DesktopRecall::Expired {
                supported: false,
                active: false,
            }
        };
    }
    if fresh {
        DesktopRecall::Fresh { active: hit.active }
    } else {
        DesktopRecall::Expired {
            supported: true,
            active: hit.active,
        }
    }
}

fn store_desktop(id: ComputerId, supported: bool, active: bool) {
    if let Ok(mut guard) = DESKTOP_CACHE.lock() {
        guard.insert(
            id,
            CachedDesktop {
                at: Instant::now(),
                supported,
                active,
            },
        );
    }
}

fn storage_body(
    used_bytes: Option<u64>,
    disk: Option<ComputerDiskView>,
    workspaces: Vec<Value>,
    other_bytes: u64,
    live: bool,
) -> Value {
    let stale = disk.as_ref().is_some_and(|disk| disk.stale);
    json!({
        "used_bytes": used_bytes,
        "quota_bytes": FIXED_STORAGE_BYTES,
        "breakdown": Value::Null,
        "disk": disk,
        "workspaces": workspaces,
        "other_bytes": other_bytes,
        "live": live,
        "stale": stale,
    })
}

/// `df -kP` 的数据行 → `(used, total, free)` 字节。
///
/// POSIX 列是 `Filesystem 1024-blocks Used Available Capacity Mounted`。
/// `du` 的 `4096\t/path` 对不上这四列，返回 `None`（不把 du 的字节数当成磁盘总量）。
fn parse_df_k(stdout: &str) -> Option<(u64, u64, u64)> {
    for line in stdout.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 4 {
            continue;
        }
        let (Ok(blocks), Ok(used), Ok(free)) = (
            cols[1].parse::<u64>(),
            cols[2].parse::<u64>(),
            cols[3].parse::<u64>(),
        ) else {
            continue;
        };
        if blocks == 0 {
            continue;
        }
        return Some((
            used.saturating_mul(1024),
            blocks.saturating_mul(1024),
            free.saturating_mul(1024),
        ));
    }
    None
}

/// `du -sb` 第一列是字节。
fn parse_du_bytes(stdout: &str) -> Option<u64> {
    stdout.split_whitespace().next()?.parse().ok()
}

/// 工作区目录名只允许一段相对路径，避免 `du` 被 `..` 带到机器根之外。
fn workspace_dir_name(raw: Option<&str>) -> Option<&str> {
    let dir = raw?.trim();
    // 先看原始字符串：`trim_matches('/')` 会把 `/abs` 收成 `abs`，绝对路径就漏过去了。
    if dir.is_empty() || dir.contains("..") || dir.contains('/') || dir.contains('\\') {
        return None;
    }
    Some(dir)
}

/// 剩余空间分档。前端只映射颜色，不再自己算。
///
/// 绝对值与占比取更严重的一档：512MiB / 5% 几乎写不进去（critical），
/// 2GiB / 10% 该提醒换规格（warning），5GiB / 20% 只在进度条上标一下（notice）。
fn disk_level(free_bytes: u64, total_bytes: u64) -> &'static str {
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    // 用整数比较，避免 u64→f64 丢掉精度。free/total < percent/100。
    let below = |percent: u128| {
        total_bytes > 0 && u128::from(free_bytes) * 100 < percent * u128::from(total_bytes)
    };
    if free_bytes < 512 * MIB || below(5) {
        "critical"
    } else if free_bytes < 2 * GIB || below(10) {
        "warning"
    } else if free_bytes < 5 * GIB || below(20) {
        "notice"
    } else {
        "healthy"
    }
}

fn relative_to(path: &str, root: &str) -> String {
    path.strip_prefix(root).map_or_else(
        || path.trim_start_matches('/').to_owned(),
        |rest| rest.trim_start_matches('/').to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// provider 真的给了读数：四个运行时字段都填上。
    #[test]
    fn runtime_facts_read_arch_distro_and_disk() {
        let facts = RuntimeFacts::from_metadata(&json!({
            "provider": "fake",
            "arch": "x86_64",
            "distro": "Ubuntu 24.04 LTS",
            "disk": {
                "used_bytes": 1024,
                "total_bytes": 4096,
                "free_bytes": 3072,
                "measured_at": "2026-01-01T00:00:00.000Z",
                "level": "healthy",
            },
            "disk_free_bytes": 3072,
        }));
        assert_eq!(facts.arch.as_deref(), Some("x86_64"));
        assert_eq!(facts.distro.as_deref(), Some("Ubuntu 24.04 LTS"));
        let disk = facts.disk.expect("完整读数应保留");
        assert_eq!(disk.used_bytes, 1024);
        assert_eq!(disk.total_bytes, 4096);
        assert_eq!(disk.free_bytes, 3072);
        assert_eq!(disk.level, "healthy");
        assert_eq!(facts.disk_free_bytes, Some(3072));
    }

    /// 没有运行时读数的 provider（docker / daytona 的 metadata 就是这个形状）：
    /// **全是 null，不编**。
    #[test]
    fn runtime_facts_stay_null_when_metadata_has_none() {
        let facts = RuntimeFacts::from_metadata(&json!({ "provider": "docker", "id": "x" }));
        assert!(facts.arch.is_none());
        assert!(facts.distro.is_none());
        assert!(facts.disk.is_none());
        assert!(facts.disk_free_bytes.is_none());
    }

    /// 读数不全（缺 level / 缺 measured_at）→ 整块 null：宁可没有，也不要一个
    /// 前端读不了的类型。顶层的 `disk_free_bytes` 仍然照给。
    #[test]
    fn incomplete_disk_reading_is_dropped_not_patched() {
        let facts = RuntimeFacts::from_metadata(&json!({
            "disk": { "used_bytes": 1, "total_bytes": 2, "free_bytes": 1 },
            "disk_free_bytes": 1,
        }));
        assert!(facts.disk.is_none(), "缺 measured_at/level 的读数不该出现");
        assert_eq!(
            facts.disk_free_bytes,
            Some(1),
            "顶层读数与 disk 是独立的两个事实"
        );
    }

    /// `disk_free_bytes` 缺省时从完整读数里取同一个事实，不重复编。
    #[test]
    fn disk_free_bytes_falls_back_to_the_disk_reading() {
        let facts = RuntimeFacts::from_metadata(&json!({
            "disk": {
                "used_bytes": 1,
                "total_bytes": 4,
                "free_bytes": 3,
                "measured_at": "2026-01-01T00:00:00.000Z",
                "level": "notice",
            },
        }));
        assert_eq!(facts.disk_free_bytes, Some(3));
    }

    /// 空串不算事实（provider 常把"不知道"写成空串）。
    #[test]
    fn empty_strings_are_treated_as_missing() {
        let facts = RuntimeFacts::from_metadata(&json!({ "arch": "", "distro": "" }));
        assert!(facts.arch.is_none());
        assert!(facts.distro.is_none());
    }

    #[test]
    fn df_posix_line_becomes_bytes_and_du_output_does_not() {
        let stdout = "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                      overlay 102400 20480 81920 20% /\n";
        let (used, total, free) = parse_df_k(stdout).expect("df 行");
        assert_eq!(used, 20_480 * 1024);
        assert_eq!(total, 102_400 * 1024);
        assert_eq!(free, 81_920 * 1024);
        assert!(parse_df_k("4096\t/home/agent\n").is_none());
        assert_eq!(parse_du_bytes("4096\t/home/agent\n"), Some(4096));
    }

    #[test]
    fn disk_level_uses_the_tighter_of_free_bytes_and_ratio() {
        let gib = 1024u64 * 1024 * 1024;
        assert_eq!(disk_level(100 * gib, 200 * gib), "healthy");
        // 4GiB / 30GiB ≈ 13%：绝对剩余进 notice，占比还没到 warning。
        assert_eq!(disk_level(4 * gib, 30 * gib), "notice");
        // 1.5GiB / 20GiB = 7.5%：字节和占比都是 warning，还没到 critical。
        assert_eq!(disk_level(3 * gib / 2, 20 * gib), "warning");
        assert_eq!(disk_level(100 * 1024 * 1024, 100 * gib), "critical");
        // 占比低于 5% 直接 critical，即使绝对剩余看起来还有一点。
        assert_eq!(disk_level(10 * 1024 * 1024, 100 * 1024 * 1024), "critical");
    }

    #[test]
    fn workspace_dir_name_rejects_traversal() {
        assert_eq!(workspace_dir_name(Some("research")), Some("research"));
        assert!(workspace_dir_name(Some("../etc")).is_none());
        assert!(workspace_dir_name(Some("/abs")).is_none());
        assert!(workspace_dir_name(Some("a/b")).is_none());
    }

    fn computer_with_tier(tier: ResourceTier) -> ComputerRecord {
        ComputerRecord {
            id: ComputerId::now(),
            user_id: "user-billing-test".to_owned(),
            kind: ComputerKind::Docker,
            provider_ref: Some("sb-1".to_owned()),
            name: "test".to_owned(),
            description: None,
            is_primary: false,
            status: ComputerStatus::Running,
            resource_tier: tier,
            is_always_on: false,
            os_platform: None,
            os_image: None,
            region: None,
            root_dir: DEFAULT_ROOT_DIR.to_owned(),
            provider_config: json!({}),
            last_error: None,
            last_activity_at: None,
            stopped_at: None,
            created_at: "2026-01-01T00:00:00.000Z".to_owned(),
            updated_at: "2026-01-01T00:00:00.000Z".to_owned(),
        }
    }

    /// 浮点比较按容差（clippy::float_cmp 不接受 `assert_eq!(f64, …)`）。
    fn assert_close(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() < 1e-9,
            "期望 {expected}，实际 {actual}"
        );
    }

    /// #231 review：创建规格与计费上报必须用同一份档位解析结果。
    #[test]
    fn tier_resources_are_the_single_source_for_create_and_billing() {
        for (tier, cpu, memory_mb, disk_gb) in [
            (ResourceTier::Standard, 2.0, 4_096, 10),
            (ResourceTier::Performance, 4.0, 8_192, 20),
            (ResourceTier::Max, 8.0, 16_384, 40),
            (ResourceTier::Xlarge, 16.0, 32_768, 80),
        ] {
            let (actual_cpu, actual_memory_mb, actual_disk_gb) = tier_resources(tier);
            assert!(
                (actual_cpu - cpu).abs() < f32::EPSILON,
                "{tier:?} cpu 期望 {cpu}，实际 {actual_cpu}"
            );
            assert_eq!(actual_memory_mb, memory_mb, "{tier:?} memory_mb");
            assert_eq!(actual_disk_gb, disk_gb, "{tier:?} disk_gb");
        }

        // `spec_for` 用同一函数，不再出现“按 2 CPU 创建、按 4 CPU 上报”。
        let computer = computer_with_tier(ResourceTier::Performance);
        let spec = ComputerService::spec_for(&computer);
        assert!((spec.cpus.expect("cpu") - 4.0).abs() < f32::EPSILON);
        assert_eq!(spec.memory_mb, Some(8_192));
    }

    /// #231 review：资源快照冻结在运行开始；运行中改档位不影响上一段账单。
    #[test]
    fn sandbox_resources_snapshot_is_frozen_until_the_next_start() {
        let mut computer = computer_with_tier(ResourceTier::Performance);
        mark_sandbox_started(&mut computer);
        let snapshot = sandbox_resources_snapshot(&computer).expect("开始时的资源快照");
        assert_eq!(snapshot.0, "performance");
        assert_close(snapshot.1, 4.0);
        assert_close(snapshot.2, 8.0);
        assert_eq!(snapshot.3, 20);

        // PATCH spec 只改 resource_tier，不重写快照（下一次 start 才生效）。
        computer.resource_tier = ResourceTier::Max;
        let still = sandbox_resources_snapshot(&computer).expect("旧快照");
        assert_eq!(
            still.0, snapshot.0,
            "运行中改档位不能改写这段运行开始时的档位快照"
        );
        assert_close(still.1, snapshot.1);
        assert_close(still.2, snapshot.2);
        assert_eq!(still.3, snapshot.3);

        // 下一次开始（新建 / start / 真正的 resume）才刷新。
        computer.stopped_at = Some("2026-01-01T00:00:00.000Z".to_owned());
        mark_sandbox_started(&mut computer);
        let refreshed = sandbox_resources_snapshot(&computer).expect("新快照");
        assert_eq!(refreshed.0, "max");
        assert_close(refreshed.1, 8.0);
        assert_close(refreshed.2, 16.0);
        assert_eq!(refreshed.3, 40);
        assert!(
            computer.stopped_at.is_none(),
            "新一段运行开始后必须清掉上一段的 stopped_at，否则 reconnect 会重写起跑时刻"
        );
    }

    /// 旧行没有快照时回退到当前档位，数值与创建规格一致。
    #[test]
    fn missing_snapshot_falls_back_to_current_tier() {
        let computer = computer_with_tier(ResourceTier::Standard);
        assert!(sandbox_resources_snapshot(&computer).is_none());
        let (tier, cpu, memory_gb, disk_gb) = current_sandbox_resources(computer.resource_tier);
        assert_eq!(tier, "standard");
        assert!((cpu - 2.0).abs() < f64::EPSILON);
        assert!((memory_gb - 4.0).abs() < f64::EPSILON);
        assert_eq!(disk_gb, 10);
    }
}

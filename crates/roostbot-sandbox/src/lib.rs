//! 沙箱 provider 实现：`docker` / `daytona` / `local`。
//!
//! 接口分两层，都在 `roostbot-exec` 里：
//!
//! | 层 | trait | 谁调 | 回答什么 |
//! |---|---|---|---|
//! | 机器生命周期 | [`SandboxProvider`] | 控制面 | 开/停/归档/销毁/分类失败 |
//! | 机器内执行 | [`ExecServer`] | 工具层 | 跑命令、读写文件 |
//!
//! 本 crate 只做实现与选择（[`ProviderRegistry::from_settings`]），不含任何策略判断
//! 之外的决定 —— 什么时候开停机是控制面的事。
//!
//! 迁移自 dsalpha（`src/ptc_agent/core/sandbox/`），取舍见
//! `docs/design/sandbox-providers.md`。**没有**迁：桌面（RFB/novnc）、浏览器、
//! preview URL、磁盘/CPU 指标、后台会话、snapshot 编排、平台密钥。

pub mod daytona;
pub mod desktop;
pub mod docker;
/// 测试支撑：起在本机端口的假 Daytona 服务（回放响应 + 记录请求）。
/// 只在测试里用，生产路径不要引用。
pub mod fake_http;
pub mod local;
pub mod snapshot;
pub mod ssh;

mod observability;

use std::collections::BTreeMap;
use std::env;
use std::sync::Arc;

use roostbot_telemetry::Telemetry;
use thiserror::Error;

use crate::observability::{Observation, ObservedProvider};

pub use daytona::{DEFAULT_SANDBOX_ROOT, ROOT_ENV, sandbox_workspace_path};
pub use desktop::{
    DEFAULT_DESKTOP_PORT, DESKTOP_PORT_ENV, DesktopError, DesktopInput, DesktopRegistry,
    DesktopRuntime, DesktopStatus, MouseButton, desktop_runtime_from_env,
};
pub use local::allow_local_exec_from_env;

/// 本地开发逃生门：**完全放开沙箱**（文件、命令、审批）。
///
/// 只在 `ROOSTBOT_ENV=dev|local|test` 且显式设置
/// `ROOSTBOT_UNSAFE_FULL_ACCESS=1` 时生效。它会：
/// - 把工作区 `access` 映射成 `DangerFullAccess`（可读写宿主任意路径、可出网）；
/// - 让 local provider 跳过 `ExecPolicy`（连 shell 元字符也放行）；
/// - 清空审批守卫（工具与动作都不再问人）。
///
/// **生产禁止设置**；名字里的 `UNSAFE` 是字面意思。
#[must_use]
pub fn unsafe_full_access_from_env() -> bool {
    let enabled = matches!(
        std::env::var("ROOSTBOT_UNSAFE_FULL_ACCESS")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase()),
        Some(ref value) if matches!(value.as_str(), "1" | "true" | "yes")
    );
    if !enabled {
        return false;
    }
    matches!(
        std::env::var("ROOSTBOT_ENV")
            .ok()
            .map(|value| value.trim().to_ascii_lowercase())
            .as_deref(),
        Some("dev" | "local" | "test")
    )
}
pub use roostbot_ports::{
    EnvProvider, EnvUpdate, ExecError, ExecRequest, ExecResult, ExecServer, FileInfo,
    FileTransferProvider, MetricsProvider, PreviewProvider, PreviewUrl, RecoveryProvider,
    SandboxFailureKind, SandboxHandle, SandboxMetrics, SandboxProvider, SandboxProviderKind,
    SandboxSpec, SandboxState, SessionCommand, SessionLogs, SessionProvider, classify_exec_error,
};
pub use snapshot::{
    ImageRecipe, SandboxTier, TierResources, V1_RECIPE, default_snapshot_name, image_identity,
};
pub use ssh::{SshProvider, SshSettings};

/// 默认镜像。真部署要换成带 runner 的工作区镜像（见 `docs/design/sandbox-providers.md`）。
pub const DEFAULT_IMAGE: &str = "debian:bookworm-slim";

/// 当前配置的 Daytona 沙箱工作区根（`ROOSTBOT_DAYTONA_ROOT`，默认 `/home/workspace`）。
///
/// 控制面算 `default_cwd` 时用它；与 [`SandboxSettings::from_env`] 读同一个变量。
#[must_use]
pub fn daytona_root_from_env() -> String {
    non_empty(ROOT_ENV).unwrap_or_else(|| DEFAULT_SANDBOX_ROOT.to_owned())
}

/// Daytona 控制面默认地址（`daytona/_sync/daytona.py:142`，`DAYTONA_API_URL` 的默认值）。
pub const DEFAULT_DAYTONA_BASE_URL: &str = "https://app.daytona.io/api";

// ---------------------------------------------------------------- 配置

/// 一个部署的沙箱配置。对应配置文件的 `sandbox:` 段：
///
/// ```yaml
/// sandbox:
///   provider: daytona      # docker | daytona | local
///   docker: { image: ..., cpus: 1.0, memory_mb: 1024 }
///   daytona: { api_key: ..., base_url: ..., snapshot: ..., root: /home/workspace }
///   allow_local_exec: false
/// ```
///
/// 环境变量覆盖同名项（[`SandboxSettings::from_env`]）。
#[derive(Debug, Clone, PartialEq)]
pub struct SandboxSettings {
    /// 配置原文，由 [`ProviderRegistry::from_settings`] 解析。
    /// 故意不在这里解析：配置里写错名字要在启动时**报错**，不能静默回退到 docker。
    pub provider: String,
    pub docker: DockerSettings,
    pub daytona: DaytonaSettings,
    /// 用户自己的机器（issue #76）。host 为空 = 未配置。
    pub ssh: SshSettings,
    /// 本机执行的**总开关**，默认关。只给自托管/开发用。
    pub allow_local_exec: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DockerSettings {
    /// docker CLI 的名字或绝对路径。
    pub binary: String,
    pub image: String,
    pub cpus: Option<f32>,
    pub memory_mb: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaytonaSettings {
    /// `ROOSTBOT_DAYTONA_API_KEY`。只以 `Authorization: Bearer` 出现，不落日志。
    pub api_key: String,
    /// `ROOSTBOT_DAYTONA_BASE_URL`。测试靠它指向 `fake_http`。
    pub base_url: String,
    /// 从哪个 snapshot 起。`None` 用 Daytona 的默认镜像。
    pub snapshot: Option<String>,
    /// Daytona target（region）。
    pub target: Option<String>,
    /// `ROOSTBOT_DAYTONA_TIER`：standard / performance / max。
    /// 一档一份 snapshot；资源只在 snapshot 里定（hosted Daytona 不能 resize）。
    pub tier: Option<SandboxTier>,
    /// 沙箱里工作区的根目录（`ROOSTBOT_DAYTONA_ROOT`，默认 `/home/workspace`）。
    ///
    /// 宿主工作区 `…/workspaces/<owner>/<dir>` 会被映射到这里（`<root>/<dir>`）；
    /// 容器里没有宿主路径，见 `docs/design/sandbox-providers.md` §9。
    pub root: String,
    /// 桌面 VNC 端口（`ROOSTBOT_DAYTONA_DESKTOP_PORT`，默认 6080）。
    ///
    /// `None` = 不声明桌面能力。预览走 Daytona 控制面的端口预览端点；
    /// toolbox 没有 `/computeruse/preview` 路由（#146）。
    pub desktop_port: Option<u16>,
    /// `ROOSTBOT_DAYTONA_DOMAIN_ALLOWLIST`：创建时放行的域名（逗号分隔 →
    /// `domainAllowList`，issue #156）。`None` = 不发送字段（旧行为）。
    ///
    /// 只有部分 Daytona 计划允许；受限 tier 会 400，原文上报不吞。
    pub domain_allowlist: Option<String>,
    /// `ROOSTBOT_DAYTONA_NETWORK_ALLOWLIST`：创建时放行的 CIDR（逗号分隔 →
    /// `networkAllowList`，issue #156）。`None` = 不发送字段（旧行为）。
    pub network_allowlist: Option<String>,
    /// `ROOSTBOT_DAYTONA_REBUILD_AFTER_MINUTES`：宿主不可用 / 瞬时失败持续多久
    /// 后允许重建（issue #97 P1，默认 10 分钟；0 = 立即重建）。
    pub rebuild_after_minutes: u32,
}

impl DaytonaSettings {
    /// 把两个原始 env 值并进设置（`from_env` 与单测共用，避免测试里改进程环境：
    /// edition 2024 的 `set_var` 是 `unsafe`，本 crate `unsafe_code = "forbid"`）。
    ///
    /// 空白 / 只有逗号 → `None`，即**不发送**白名单字段（旧行为）。
    fn apply_allowlist_env(&mut self, domain: Option<&str>, network: Option<&str>) {
        self.domain_allowlist = daytona::normalize_allowlist(domain);
        self.network_allowlist = daytona::normalize_allowlist(network);
    }
}

impl Default for SandboxSettings {
    fn default() -> Self {
        Self {
            provider: "docker".to_owned(),
            docker: DockerSettings {
                binary: "docker".to_owned(),
                image: DEFAULT_IMAGE.to_owned(),
                cpus: None,
                memory_mb: None,
            },
            ssh: SshSettings::default(),
            daytona: DaytonaSettings {
                api_key: String::new(),
                base_url: DEFAULT_DAYTONA_BASE_URL.to_owned(),
                snapshot: None,
                target: None,
                tier: None,
                root: DEFAULT_SANDBOX_ROOT.to_owned(),
                desktop_port: Some(desktop::DEFAULT_DESKTOP_PORT),
                domain_allowlist: None,
                network_allowlist: None,
                rebuild_after_minutes: 10,
            },
            allow_local_exec: false,
        }
    }
}

/// `provider` 取这个值 = 不注册任何执行面。
pub const NO_PROVIDER: &str = "none";

impl SandboxSettings {
    /// 从环境变量读。空白视为未配置（同 `roostbot-core` 的约定）。
    #[must_use]
    pub fn from_env() -> Self {
        let mut settings = Self::default();
        // **空白 = 这个部署没有执行面**（文档承诺的语义）。之前 `non_empty` 把空白
        // 当"未配置"，于是保留默认 `docker`——docker CLI 卡死时整个回合会挂在
        // overlay 刷新里。显式写空（`ROOSTBOT_SANDBOX_PROVIDER=`）现在真的关掉执行面。
        match std::env::var("ROOSTBOT_SANDBOX_PROVIDER") {
            Ok(value) if value.trim().is_empty() => {
                NO_PROVIDER.clone_into(&mut settings.provider);
            }
            Ok(value) => value.trim().clone_into(&mut settings.provider),
            Err(_) => {}
        }
        if let Some(value) = non_empty("ROOSTBOT_SANDBOX_IMAGE") {
            settings.docker.image = value;
        }
        if let Some(value) = non_empty("ROOSTBOT_DOCKER_BINARY") {
            settings.docker.binary = value;
        }
        if let Some(value) = non_empty("ROOSTBOT_SANDBOX_CPUS").and_then(|raw| raw.parse().ok()) {
            settings.docker.cpus = Some(value);
        }
        if let Some(value) =
            non_empty("ROOSTBOT_SANDBOX_MEMORY_MB").and_then(|raw| raw.parse().ok())
        {
            settings.docker.memory_mb = Some(value);
        }
        if let Some(value) = non_empty("ROOSTBOT_DAYTONA_API_KEY") {
            settings.daytona.api_key = value;
        }
        if let Some(value) = non_empty("ROOSTBOT_DAYTONA_BASE_URL") {
            settings.daytona.base_url = value;
        }
        if let Some(value) = non_empty("ROOSTBOT_DAYTONA_SNAPSHOT") {
            settings.daytona.snapshot = Some(value);
        }
        if let Some(value) = non_empty("ROOSTBOT_DAYTONA_TARGET") {
            settings.daytona.target = Some(value);
        }
        if let Some(value) = non_empty("ROOSTBOT_DAYTONA_TIER") {
            if let Ok(tier) = value.parse::<SandboxTier>() {
                settings.daytona.tier = Some(tier);
            } else {
                tracing::warn!(
                    value,
                    "未知的 ROOSTBOT_DAYTONA_TIER（standard/performance/max），忽略"
                );
            }
        }
        if let Some(value) = non_empty(ROOT_ENV) {
            value
                .trim_end_matches('/')
                .clone_into(&mut settings.daytona.root);
        }
        // 桌面端口：空白显式关闭桌面（`transports()` 返回空）；非法值告警后保留默认。
        match std::env::var(desktop::DESKTOP_PORT_ENV) {
            Ok(value) if value.trim().is_empty() => settings.daytona.desktop_port = None,
            Ok(value) => match value.trim().parse::<u16>() {
                Ok(port) if port > 0 => settings.daytona.desktop_port = Some(port),
                _ => tracing::warn!(
                    value,
                    "非法的 ROOSTBOT_DAYTONA_DESKTOP_PORT（1..=65535），忽略"
                ),
            },
            Err(_) => {}
        }
        // 网络白名单（issue #156）：空白 / 只有逗号 = 不发送，保持旧行为。
        settings.daytona.apply_allowlist_env(
            non_empty(daytona::DOMAIN_ALLOWLIST_ENV).as_deref(),
            non_empty(daytona::NETWORK_ALLOWLIST_ENV).as_deref(),
        );
        // 错误恢复阈值（issue #97 P1）：非法值告警后保留默认。
        if let Some(value) = non_empty(daytona::REBUILD_AFTER_ENV) {
            if let Ok(minutes) = value.parse::<u32>() {
                settings.daytona.rebuild_after_minutes = minutes;
            } else {
                tracing::warn!(
                    value,
                    "非法的 ROOSTBOT_DAYTONA_REBUILD_AFTER_MINUTES（整数分钟），忽略"
                );
            }
        }
        settings.ssh = SshSettings::from_env();
        settings.allow_local_exec = matches!(
            non_empty("ROOSTBOT_ALLOW_LOCAL_EXEC").as_deref(),
            Some("1" | "true" | "TRUE" | "yes")
        );
        settings
    }
}

/// 读环境变量，空白视为未配置。
fn non_empty(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

// ---------------------------------------------------------------- registry

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RegistryError {
    #[error("未知的 sandbox provider: {0:?}（可选 docker / daytona / local）")]
    UnknownProvider(String),
    /// 名字对但缺关键配置：宁可不启动，也不要在第一次开机器时才发现。
    #[error("provider {provider} 缺少配置: {missing}")]
    MissingConfig {
        provider: &'static str,
        missing: &'static str,
    },
    /// P2/P3 的名字先能被配置解析出来，但要明确"还没实现"。
    #[error("provider {0} 尚未实现（规划中）")]
    NotImplemented(SandboxProviderKind),
}

/// PATH 里能否找到这个可执行文件（绝对路径就直接看文件）。
fn binary_on_path(binary: &str) -> bool {
    if binary.contains('/') {
        return std::path::Path::new(binary).is_file();
    }
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| {
            let candidate = dir.join(binary);
            candidate.is_file()
        })
    })
}

/// 按配置构造好的 provider 集合。
///
/// 控制面从 `default_provider()` 拿机器生命周期；工具层永远只拿到 `ExecServer`。
/// 其它 provider 也一并构造（配了 key 的 daytona、打开开关的 local），
/// 便于一个部署里按工作区切后端，而不必改配置重启。
#[derive(Debug, Clone)]
pub struct ProviderRegistry {
    default: Arc<dyn SandboxProvider>,
    providers: BTreeMap<SandboxProviderKind, Arc<dyn SandboxProvider>>,
    /// `with_telemetry` 之后各 provider 外面包的观测层状态；`None` = 未接入（全 no-op）。
    observation: Option<Arc<Observation>>,
}

impl ProviderRegistry {
    pub fn from_settings(settings: &SandboxSettings) -> Result<Self, RegistryError> {
        let requested: SandboxProviderKind = settings
            .provider
            .parse()
            .map_err(|()| RegistryError::UnknownProvider(settings.provider.clone()))?;

        let mut providers: BTreeMap<SandboxProviderKind, Arc<dyn SandboxProvider>> =
            BTreeMap::new();

        // 机器规格页会把 `providers()` 里列出的 kind 当成"可用"；docker CLI 不在
        // PATH 时把它列出去，用户点"创建"只会拿到 503 provider_unavailable。
        // 构造期就按 PATH 探测，缺了就不注册（选中 docker 时下面会报清晰的启动错误）。
        if binary_on_path(&settings.docker.binary) {
            let docker: Arc<dyn SandboxProvider> = Arc::new(
                docker::DockerProvider::new(&settings.docker.image)
                    .with_binary(&settings.docker.binary)
                    .with_resources(settings.docker.cpus, settings.docker.memory_mb),
            );
            providers.insert(SandboxProviderKind::Docker, docker);
        }

        if !settings.daytona.api_key.trim().is_empty() {
            let daytona: Arc<dyn SandboxProvider> = Arc::new(
                daytona::DaytonaProvider::new(
                    settings.daytona.api_key.clone(),
                    settings.daytona.base_url.clone(),
                )
                .with_snapshot(settings.daytona.snapshot.clone())
                .with_target(settings.daytona.target.clone())
                .with_tier(settings.daytona.tier)
                .with_root(settings.daytona.root.clone())
                .with_rebuild_after_minutes(settings.daytona.rebuild_after_minutes)
                .with_allowlist(daytona::NetworkAllowlist::from_raw(
                    settings.daytona.domain_allowlist.as_deref(),
                    settings.daytona.network_allowlist.as_deref(),
                )),
            );
            providers.insert(SandboxProviderKind::Daytona, daytona);
        }

        if settings.allow_local_exec {
            let mut local = local::LocalProvider::enabled();
            if unsafe_full_access_from_env() {
                local = local.with_exec_policy(roostbot_policy::ExecPolicy::allow_all());
            }
            let local: Arc<dyn SandboxProvider> = Arc::new(local);
            providers.insert(SandboxProviderKind::Local, local);
        }

        if settings.ssh.configured() {
            let ssh: Arc<dyn SandboxProvider> =
                Arc::new(ssh::SshProvider::new(settings.ssh.clone()));
            providers.insert(SandboxProviderKind::Ssh, ssh);
        }

        // 被选中的那个必须真的能构造：缺配置就在启动时报错。
        match requested {
            SandboxProviderKind::Daytona
                if !providers.contains_key(&SandboxProviderKind::Daytona) =>
            {
                return Err(RegistryError::MissingConfig {
                    provider: "daytona",
                    missing: "ROOSTBOT_DAYTONA_API_KEY",
                });
            }
            SandboxProviderKind::Local if !providers.contains_key(&SandboxProviderKind::Local) => {
                return Err(RegistryError::MissingConfig {
                    provider: "local",
                    missing: "ROOSTBOT_ALLOW_LOCAL_EXEC=1",
                });
            }
            SandboxProviderKind::Docker
                if !providers.contains_key(&SandboxProviderKind::Docker) =>
            {
                return Err(RegistryError::MissingConfig {
                    provider: "docker",
                    missing: "docker CLI 不在 PATH（或 ROOSTBOT_DOCKER_BIN 指向的文件不存在）",
                });
            }
            SandboxProviderKind::Ssh if !providers.contains_key(&SandboxProviderKind::Ssh) => {
                return Err(RegistryError::MissingConfig {
                    provider: "ssh",
                    missing: "ROOSTBOT_SSH_HOST",
                });
            }
            SandboxProviderKind::E2b => {
                return Err(RegistryError::NotImplemented(requested));
            }
            _ => {}
        }

        let default = providers
            .get(&requested)
            .cloned()
            .ok_or(RegistryError::NotImplemented(requested))?;
        Ok(Self {
            default,
            providers,
            observation: None,
        })
    }

    /// 接入指标句柄：给注册表里每个 provider 包一层可观测装饰器。
    ///
    /// 打点内容见 [`crate::observability`]：`sandbox_acquire_seconds`、
    /// `sandbox_leases_active`、`sandbox_errors_total`，以及执行面的
    /// `sandbox.exec` span。默认（不调用本方法 / [`Telemetry::disabled`]）全部 no-op。
    ///
    /// 生产接线点：`apps/server` 的 `ProviderRegistry::from_settings(..)?.with_telemetry(..)`。
    /// 幂等：重复调用返回已装饰的注册表，不会套两层 span/指标。
    #[must_use]
    pub fn with_telemetry(mut self, telemetry: Telemetry) -> Self {
        if self.observation.is_some() {
            return self;
        }
        let observation = Arc::new(Observation::new(telemetry));
        // 注意：`default` 与 `providers` 里的同一个 provider 是两个 Arc（from_settings
        // 先 insert 再 clone），所以先包 map、再从 map 取包装后的 default。
        self.providers = self
            .providers
            .into_iter()
            .map(|(kind, provider)| {
                let observed: Arc<dyn SandboxProvider> =
                    Arc::new(ObservedProvider::new(provider, Arc::clone(&observation)));
                (kind, observed)
            })
            .collect();
        let default_kind = self.default.kind();
        if let Some(default) = self.providers.get(&default_kind).cloned() {
            self.default = default;
        }
        self.observation = Some(observation);
        self
    }

    /// 配置里选中的那个 provider。控制面只调它。
    #[must_use]
    pub fn default_provider(&self) -> &Arc<dyn SandboxProvider> {
        &self.default
    }

    #[must_use]
    pub fn get(&self, kind: SandboxProviderKind) -> Option<&Arc<dyn SandboxProvider>> {
        self.providers.get(&kind)
    }

    /// 这个部署里可用的 provider（含默认）。
    #[must_use]
    pub fn kinds(&self) -> Vec<SandboxProviderKind> {
        self.providers.keys().copied().collect()
    }
}

/// 注册表本身就是一个"默认 provider 门面"：控制面只拿到一个
/// `Arc<dyn SandboxProvider>` 时，生命周期动作落到配置选中的 provider，
/// 而"这个部署有哪些 kind / 按 kind 取后端"由注册表回答。
///
/// 这样 API 状态里只需要一个 `Arc<dyn SandboxProvider>` 字段，不必再暴露注册表类型
/// （`docs/design/api-modularization.md`：新模块尽量只加一个字段）。
#[async_trait::async_trait]
impl SandboxProvider for ProviderRegistry {
    fn kind(&self) -> SandboxProviderKind {
        self.default.kind()
    }

    fn handle_for(&self, workspace_id: &str) -> SandboxHandle {
        self.default.handle_for(workspace_id)
    }

    fn preview(&self) -> Option<Arc<dyn roostbot_ports::sandbox::PreviewProvider>> {
        self.default.preview()
    }

    fn file_transfer(&self) -> Option<Arc<dyn roostbot_ports::FileTransferProvider>> {
        self.default.file_transfer()
    }

    fn sessions(&self) -> Option<Arc<dyn roostbot_ports::SessionProvider>> {
        self.default.sessions()
    }

    fn env_update(&self) -> Option<Arc<dyn roostbot_ports::EnvProvider>> {
        self.default.env_update()
    }

    fn metrics(&self) -> Option<Arc<dyn roostbot_ports::MetricsProvider>> {
        self.default.metrics()
    }

    fn recovery(&self) -> Option<Arc<dyn roostbot_ports::RecoveryProvider>> {
        self.default.recovery()
    }

    fn map_path(&self, host: &std::path::Path) -> Option<String> {
        self.default.map_path(host)
    }

    async fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle, ExecError> {
        self.default.create(spec).await
    }

    async fn state(&self, handle: &SandboxHandle) -> Result<SandboxState, ExecError> {
        self.default.state(handle).await
    }

    async fn stop(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        self.default.stop(handle).await
    }

    async fn archive(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        self.default.archive(handle).await
    }

    async fn remove(&self, handle: &SandboxHandle) -> Result<(), ExecError> {
        self.default.remove(handle).await
    }

    async fn set_auto_stop(&self, handle: &SandboxHandle, minutes: u32) -> Result<(), ExecError> {
        self.default.set_auto_stop(handle, minutes).await
    }

    async fn metadata(&self, handle: &SandboxHandle) -> Result<serde_json::Value, ExecError> {
        self.default.metadata(handle).await
    }

    fn classify_error(&self, err: &ExecError) -> SandboxFailureKind {
        self.default.classify_error(err)
    }

    async fn exec_server(&self, handle: &SandboxHandle) -> Result<Arc<dyn ExecServer>, ExecError> {
        self.default.exec_server(handle).await
    }

    fn supported_kinds(&self) -> Vec<SandboxProviderKind> {
        self.kinds()
    }

    fn provider_for(&self, kind: SandboxProviderKind) -> Option<Arc<dyn SandboxProvider>> {
        self.get(kind).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn daytona_settings() -> SandboxSettings {
        SandboxSettings {
            provider: "daytona".to_owned(),
            daytona: DaytonaSettings {
                api_key: "test-key".to_owned(),
                base_url: "http://127.0.0.1:1".to_owned(),
                snapshot: None,
                target: None,
                tier: None,
                root: DEFAULT_SANDBOX_ROOT.to_owned(),
                desktop_port: Some(DEFAULT_DESKTOP_PORT),
                domain_allowlist: None,
                network_allowlist: None,
                rebuild_after_minutes: 10,
            },
            ..SandboxSettings::default()
        }
    }

    /// issue #156：两个 env 值 → `DaytonaSettings`（逗号归一化；空白 = 不发送）。
    #[test]
    fn daytona_allowlist_env_parses_into_settings() {
        let mut daytona = SandboxSettings::default().daytona;
        daytona.apply_allowlist_env(
            Some(" ptc.example.test , api.example.com "),
            Some("203.0.113.0/24, 10.0.0.0/8"),
        );
        assert_eq!(
            daytona.domain_allowlist.as_deref(),
            Some("ptc.example.test,api.example.com")
        );
        assert_eq!(
            daytona.network_allowlist.as_deref(),
            Some("203.0.113.0/24,10.0.0.0/8")
        );

        // 空白 / 只有逗号 = 不发送（旧行为）。
        daytona.apply_allowlist_env(Some(" , "), Some(""));
        assert_eq!(daytona.domain_allowlist, None);
        assert_eq!(daytona.network_allowlist, None);
    }

    /// issue #156：settings → registry → provider → `POST /sandbox` 请求体。
    #[tokio::test]
    async fn registry_forwards_the_allowlist_into_the_create_body() {
        use crate::fake_http::{FakeHttpServer, FakeResponse};

        let server = FakeHttpServer::start(|request| {
            if request.method == "POST" && request.path_only() == "/sandbox" {
                FakeResponse::json(201, r#"{"id":"sb-net","state":"started"}"#)
            } else {
                FakeResponse::json(404, r#"{"message":"not found"}"#)
            }
        })
        .await
        .unwrap();

        let mut settings = daytona_settings();
        settings.daytona.base_url = server.base_url();
        settings
            .daytona
            .apply_allowlist_env(Some("ptc.example.test"), Some("203.0.113.0/24"));
        let registry = ProviderRegistry::from_settings(&settings).unwrap();
        registry
            .default_provider()
            .create(SandboxSpec::new("ws-allowlist"))
            .await
            .unwrap();

        let body = server.last_request().unwrap().json();
        assert_eq!(body["domainAllowList"], "ptc.example.test");
        assert_eq!(body["networkAllowList"], "203.0.113.0/24");
    }

    #[test]
    fn registry_selects_the_configured_provider() {
        let registry = ProviderRegistry::from_settings(&daytona_settings()).unwrap();
        assert_eq!(
            registry.default_provider().kind(),
            SandboxProviderKind::Daytona,
            "配置 provider: daytona 时默认 provider 必须是 Daytona"
        );
        // docker 也构造好了（一个部署可以按工作区切后端），但没有 local。
        assert!(registry.get(SandboxProviderKind::Docker).is_some());
        assert!(registry.get(SandboxProviderKind::Local).is_none());
        assert_eq!(
            registry.kinds(),
            vec![SandboxProviderKind::Docker, SandboxProviderKind::Daytona]
        );
    }

    #[test]
    fn registry_registers_ssh_only_when_host_is_configured() {
        let mut settings = SandboxSettings {
            provider: "ssh".to_owned(),
            ..SandboxSettings::default()
        };
        assert_eq!(
            ProviderRegistry::from_settings(&settings).unwrap_err(),
            RegistryError::MissingConfig {
                provider: "ssh",
                missing: "ROOSTBOT_SSH_HOST",
            }
        );

        settings.ssh.host = "example.com".to_owned();
        settings.ssh.user = "alice".to_owned();
        let registry = ProviderRegistry::from_settings(&settings).unwrap();
        assert_eq!(registry.default_provider().kind(), SandboxProviderKind::Ssh);
        assert!(registry.get(SandboxProviderKind::Ssh).is_some());
    }

    #[test]
    fn registry_rejects_unknown_and_unimplemented_providers() {
        let mut settings = SandboxSettings {
            provider: "kubernetes".to_owned(),
            ..SandboxSettings::default()
        };
        assert_eq!(
            ProviderRegistry::from_settings(&settings).unwrap_err(),
            RegistryError::UnknownProvider("kubernetes".to_owned())
        );

        settings.provider = "e2b".to_owned();
        assert!(matches!(
            ProviderRegistry::from_settings(&settings).unwrap_err(),
            RegistryError::NotImplemented(SandboxProviderKind::E2b)
        ));
    }

    #[test]
    fn registry_fails_fast_when_the_selected_provider_lacks_config() {
        let mut settings = SandboxSettings {
            provider: "daytona".to_owned(),
            ..SandboxSettings::default()
        };
        assert_eq!(
            ProviderRegistry::from_settings(&settings).unwrap_err(),
            RegistryError::MissingConfig {
                provider: "daytona",
                missing: "ROOSTBOT_DAYTONA_API_KEY",
            }
        );

        // local 同理：没开总开关就不允许选它。
        settings.provider = "local".to_owned();
        assert_eq!(
            ProviderRegistry::from_settings(&settings).unwrap_err(),
            RegistryError::MissingConfig {
                provider: "local",
                missing: "ROOSTBOT_ALLOW_LOCAL_EXEC=1",
            }
        );
    }

    #[test]
    fn docker_is_the_default_provider() {
        let registry = ProviderRegistry::from_settings(&SandboxSettings::default()).unwrap();
        assert_eq!(
            registry.default_provider().kind(),
            SandboxProviderKind::Docker
        );
    }
}

#[cfg(test)]
mod availability_tests {
    use super::*;

    #[test]
    fn docker_with_missing_binary_is_not_registered() {
        let mut settings = SandboxSettings::from_env();
        settings.provider = "local".to_owned();
        settings.allow_local_exec = true;
        settings.docker.binary = "/nonexistent/docker-binary-for-test".to_owned();
        let registry = ProviderRegistry::from_settings(&settings).expect("local 仍应可用");
        assert_eq!(registry.supported_kinds(), vec![SandboxProviderKind::Local]);
    }

    #[test]
    fn requesting_missing_docker_is_a_clear_startup_error() {
        let mut settings = SandboxSettings::from_env();
        settings.provider = "docker".to_owned();
        settings.docker.binary = "/nonexistent/docker-binary-for-test".to_owned();
        let err = ProviderRegistry::from_settings(&settings).expect_err("应当报错");
        assert!(matches!(
            err,
            RegistryError::MissingConfig {
                provider: "docker",
                ..
            }
        ));
    }
}

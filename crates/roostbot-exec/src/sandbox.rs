//! 沙箱的**机器生命周期**：创建、查状态、停、归档、销毁，以及"拿到这台机器里的执行器"。
//!
//! 与 [`crate::ExecServer`]（**机器内怎么执行**）是两层，故意分开：
//!
//! - `SandboxProvider` 只回答"这台机器在不在、还活着吗、能不能放掉"，
//!   调用方是控制面（它决定开停机、算钱）。
//! - `ExecServer` 只回答"在这台机器里跑一条命令 / 读写一个文件"，
//!   调用方是工具层（它不知道也不关心机器是 docker 还是 daytona）。
//!
//! dsalpha 把两件事塞进一个 `SandboxRuntime`（约 30 个方法：start/stop/delete/exec/
//! 文件 I/O/会话/预览/桌面/指标/密钥…）。这里不照搬，理由见
//! `docs/design/sandbox-providers.md`：工具层只需要 4 个方法，控制面只需要 8 个，
//! 合成一个接口会让每个新 provider 都被迫实现它根本不支持的桌面/预览/指标，
//! 也让"换执行后端"和"换机器"耦合在一起。
//!
//! 生命周期只到这四件事为止，**不包含**：桌面/RFB、浏览器、preview URL、磁盘指标、
//! 后台会话（session）。这些在 dsalpha 里各有几十行，且只有部分 provider 支持；
//! 需要时按"能力 trait"另加（`desktop::DesktopProvider` 之类），不要把主接口撑大。

use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::{ExecError, ExecServer};

/// 宿主路径 → 沙箱路径：`host_root` 之下的相对部分拼到 `sandbox_root`。
///
/// 只做纯字符串拼接，不碰文件系统：映射必须可测、可解释。`host` 不在
/// `host_root` 之下（或含非 UTF-8 分量）时返回 `None`，由调用方决定拒绝还是告警。
#[must_use]
pub fn map_workspace_path(host_root: &Path, sandbox_root: &str, host: &Path) -> Option<String> {
    let relative = host.strip_prefix(host_root).ok()?;
    let relative = relative.to_str()?;
    Some(sandbox_join(sandbox_root, relative))
}

/// 沙箱路径拼接（沙箱一律 POSIX；不走 `std::path::Path` 以免在 Windows 控制面上拼出 `\`）。
#[must_use]
pub fn sandbox_join(base: &str, relative: &str) -> String {
    let base = base.trim_end_matches('/');
    let relative = relative.trim_start_matches('/');
    if relative.is_empty() {
        return if base.is_empty() {
            "/".to_owned()
        } else {
            base.to_owned()
        };
    }
    if base.is_empty() {
        return format!("/{relative}");
    }
    format!("{base}/{relative}")
}

/// 提供沙箱的后端。新增一个 provider = 新增一个枚举值 + 一个实现。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxProviderKind {
    /// 宿主进程（自托管 / 开发）。默认禁用。
    Local,
    /// 本机 docker daemon 上的容器。
    Docker,
    /// Daytona 托管的远端沙箱（REST）。
    Daytona,
    /// e2b（P2，未实现）。
    E2b,
    /// 用户自己带的一台机器（P3，未实现）。
    Ssh,
}

impl SandboxProviderKind {
    /// 配置里写的名字（`provider: daytona`）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Docker => "docker",
            Self::Daytona => "daytona",
            Self::E2b => "e2b",
            Self::Ssh => "ssh",
        }
    }
}

impl std::fmt::Display for SandboxProviderKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for SandboxProviderKind {
    type Err = ();

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "local" => Ok(Self::Local),
            "docker" => Ok(Self::Docker),
            "daytona" => Ok(Self::Daytona),
            "e2b" => Ok(Self::E2b),
            "ssh" => Ok(Self::Ssh),
            _ => Err(()),
        }
    }
}

/// 要一台什么样的机器。字段全部可选，由 provider 决定哪些真正生效
/// （例如 Daytona 的 cpu/memory 只能在 snapshot 里定，本机 docker 可以逐个容器设）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SandboxSpec {
    /// 工作区 id。provider 用它派生稳定的机器名（docker：`roostbot-ws-<前 12 位>`），
    /// 从而让 `create` 可重入。
    pub workspace_id: String,
    /// 镜像 / snapshot 名。`None` 用 provider 的默认镜像。
    #[serde(default)]
    pub image: Option<String>,
    #[serde(default)]
    pub cpus: Option<f32>,
    #[serde(default)]
    pub memory_mb: Option<u32>,
    /// 显式注入的环境变量（**不继承**宿主环境）。
    #[serde(default)]
    pub env: Vec<(String, String)>,
    /// 挂载：(宿主路径, 容器内路径)。远端 provider 不支持时忽略。
    #[serde(default)]
    pub mounts: Vec<(String, String)>,
    /// 空闲自动停机分钟数。`None` 表示用 provider 默认。
    #[serde(default)]
    pub auto_stop_minutes: Option<u32>,
    /// 等到 `Ready` 的最长时间。超时按 `Transient` 处理（机器可能还在起来）。
    pub ready_timeout_ms: u64,
}

impl SandboxSpec {
    /// 只钉工作区 id 与默认的就绪超时；其余留空。
    #[must_use]
    pub fn new(workspace_id: impl Into<String>) -> Self {
        Self {
            workspace_id: workspace_id.into(),
            image: None,
            cpus: None,
            memory_mb: None,
            env: Vec::new(),
            mounts: Vec::new(),
            auto_stop_minutes: None,
            ready_timeout_ms: 120_000,
        }
    }
}

/// 一台已经存在的机器。`id` 对 docker 是容器名，对 daytona 是 sandbox id。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SandboxHandle {
    pub id: String,
    pub provider: SandboxProviderKind,
}

impl SandboxHandle {
    #[must_use]
    pub fn new(id: impl Into<String>, provider: SandboxProviderKind) -> Self {
        Self {
            id: id.into(),
            provider,
        }
    }
}

/// 机器状态。故意比 Daytona 的 25 个状态窄：控制面只需要知道
/// "能不能用"（Ready）、"在起来"（Starting）、"睡着但可恢复"（Stopped）、
/// "放了计算只剩备份"（Archived）、"没了"（Gone）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxState {
    Starting,
    Ready,
    Stopped,
    Archived,
    Gone,
}

/// 一次失败的**含义**，而不是它的措辞。
///
/// 照 dsalpha 的 `SandboxFailureKind`（`runtime.py:107`），但只留生命周期用得上的四类
/// 加一个兜底：dsalpha 的 `PATH_ABSENT` 属于文件层，不属于机器层。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxFailureKind {
    /// 传输/限流/5xx：同一个 handle 重试可能成功。**不要**重建机器。
    Transient,
    /// 机器不在了（404 / destroyed）。重建，文件从备份恢复。
    Gone,
    /// 机器的宿主暂时拒绝（503 "host recovers"）：再等等，机器和文件都还在。
    HostUnavailable,
    /// 宿主丢失太久，必须换一台重建；旧机器不删，留作抢救的可能。
    HostLost,
    /// 重试没有意义（4xx、参数错、镜像不存在…）。要人看。
    Fatal,
}

impl SandboxFailureKind {
    /// 稳定的 label 取值（`sandbox_errors_total{kind}` 用，固定小写集合）。
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Transient => "transient",
            Self::Gone => "gone",
            Self::HostUnavailable => "host_unavailable",
            Self::HostLost => "host_lost",
            Self::Fatal => "fatal",
        }
    }
}

/// 一个可以直接访问的预览地址。
///
/// v1 只回答"哪个 URL + 什么时候过期"：代理、鉴权、鉴权头都不在这里
/// （`docs/design/sandbox-providers.md` §5 明确不做 preview proxy）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewUrl {
    pub url: String,
    /// `None` = 没有过期概念（本机 docker 的端口映射）。
    #[serde(default)]
    pub expires_at: Option<String>,
}

/// 预览能力的**能力 trait**（可选实现，不撑大 [`SandboxProvider`]）。
///
/// 照 `sandbox.rs` 顶部的约定：桌面 / 预览 / 指标这类"只有部分 provider 支持"的
/// 动作按能力 trait 加，主接口只留一个 `preview()` 取用点。
#[async_trait::async_trait]
pub trait PreviewProvider: Send + Sync + std::fmt::Debug {
    /// 端口对应的 URL。
    ///
    /// `Ok(None)` = **这个 provider（或这台机器）不支持预览**：调用方必须返回
    /// 501 `preview_unsupported`，不能拼一个看起来像真的 URL。
    async fn preview_url(
        &self,
        handle: &SandboxHandle,
        port: u16,
    ) -> Result<Option<PreviewUrl>, ExecError>;
}

/// 生命周期后端。
///
/// 在 `crates/roostbot-sandbox` 里由 `ProviderRegistry` 实现（默认 provider 门面），
/// 批次 11 的 `ComputerService` 也走它。
///
/// **只有控制面调它**；工具层拿到的是 [`Self::exec_server`] 的返回值（`ExecServer`），
/// 因此新增 provider 永远不需要改工具代码。
#[async_trait::async_trait]
pub trait SandboxProvider: Send + Sync + std::fmt::Debug {
    fn kind(&self) -> SandboxProviderKind;

    /// 由 `workspace_id` 派生这台机器的 handle。
    ///
    /// 与 `create` 用**同一套命名规则**（docker：`roostbot-ws-<前 12 位>`），
    /// 因此控制面不必先 `create` 才能查状态 / 停机 / 要预览地址，
    /// 也不必为此维护一张 `sandboxes` 表（表留到批次 11 与 computers 合并）。
    fn handle_for(&self, workspace_id: &str) -> SandboxHandle;

    /// 预览能力。默认 `None`：provider 不支持 → HTTP 501 `preview_unsupported`。
    fn preview(&self) -> Option<Arc<dyn PreviewProvider>> {
        None
    }

    /// 宿主工作区路径 → 这台 provider 里的路径。
    ///
    /// 与 [`crate::ExecServer::map_path`] 同一语义：默认 `None` = 不做映射
    /// （docker 用同路径 bind mount，local 直接跑在宿主上）。远端 provider 覆盖
    /// 它；映射不了（宿主临时文件、工作区之外的路径）时返回 `None`。
    fn map_path(&self, _host: &Path) -> Option<String> {
        None
    }

    /// 创建机器。**幂等**：同一 `spec.workspace_id` 重复调用复用同一台机器
    /// （docker 靠固定容器名，daytona 由实现决定）。
    async fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle, ExecError>;

    /// 机器不存在是**状态** `Gone`，不是错误：调用方要能据此决定重建，
    /// 而不是把一次正常的"它没了"当成传输故障去重试。
    async fn state(&self, handle: &SandboxHandle) -> Result<SandboxState, ExecError>;

    /// 停机，**可恢复**：文件与配置都留着，再来一个回合能重新起来。
    async fn stop(&self, handle: &SandboxHandle) -> Result<(), ExecError>;

    /// 归档：释放计算，只留备份，恢复要走 provider 的 restore。
    async fn archive(&self, handle: &SandboxHandle) -> Result<(), ExecError>;

    /// 销毁：机器与它的卷一起没。**不可恢复**。
    async fn remove(&self, handle: &SandboxHandle) -> Result<(), ExecError>;

    /// 设置空闲自动停机分钟数（0 = 关闭，用于 always-on）。
    ///
    /// provider 没有这个能力时**必须返回明确错误**（`Fatal`），不要静默成功 ——
    /// 静默成功会让控制面以为 idle 有兜底，实际机器永远开着。
    async fn set_auto_stop(&self, handle: &SandboxHandle, minutes: u32) -> Result<(), ExecError>;

    /// provider 自己的元数据（cpu/memory/镜像/创建时间/原生状态…），给诊断与计费用。
    async fn metadata(&self, handle: &SandboxHandle) -> Result<serde_json::Value, ExecError>;

    /// 把失败翻译成"该怎么办"。实现里禁止匹配 `ExecError` 的文案来决定机器生死：
    /// 文案会变，状态码不会。
    fn classify_error(&self, err: &ExecError) -> SandboxFailureKind;

    /// 拿到这台机器里的执行器。工具层只认这个返回值。
    ///
    /// **不做就绪探测**：`create` 已经等到 `Ready`，这里再查一次只是多一次
    /// provider 往返（docker 是本地 CLI，daytona 是一次 HTTP）。机器真的不在，
    /// 第一条 `exec` 会给出明确失败。
    async fn exec_server(&self, handle: &SandboxHandle) -> Result<Arc<dyn ExecServer>, ExecError>;

    /// 本部署里可用的 provider 种类。控制面的 `GET /computers/providers`
    /// 从它取"哪些 kind 能建机器"，**不要在 API 层写死一张表**。
    ///
    /// 默认只有自己；`roostbot-sandbox` 的 `ProviderRegistry` 覆盖成注册表里的全部。
    fn supported_kinds(&self) -> Vec<SandboxProviderKind> {
        vec![self.kind()]
    }

    /// 按 `kind` 取一个 provider（控制面按 `computer.kind` 选后端）。
    ///
    /// 默认返回 `None`：单个 provider 只能回答自己那一种；注册表覆盖本方法。
    /// 调用方在 `None` 时应回退到默认 provider（当 `kind == self.kind()`）。
    fn provider_for(&self, _kind: SandboxProviderKind) -> Option<Arc<dyn SandboxProvider>> {
        None
    }
}

/// 三个 provider 共用的错误分类：`ExecError` 里带的 [`SandboxFailureKind`] 直接用，
/// 其余按"能不能重试"归并。
///
/// 这是 trait 方法 [`SandboxProvider::classify_error`] 的默认材料：provider 只需要在
/// **构造错误时**把状态码翻成 kind（见 `roostbot-sandbox` 的 daytona 实现）。
#[must_use]
pub fn classify_exec_error(err: &ExecError) -> SandboxFailureKind {
    match err {
        ExecError::Sandbox { kind, .. } => *kind,
        ExecError::Timeout(_) | ExecError::Unavailable(_) => SandboxFailureKind::Transient,
        ExecError::Denied(_) | ExecError::PathEscapes(_) => SandboxFailureKind::Fatal,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn provider_kind_round_trips_through_config_names() {
        for kind in [
            SandboxProviderKind::Local,
            SandboxProviderKind::Docker,
            SandboxProviderKind::Daytona,
            SandboxProviderKind::E2b,
            SandboxProviderKind::Ssh,
        ] {
            assert_eq!(kind.as_str().parse::<SandboxProviderKind>(), Ok(kind));
            // 配置大小写不敏感：`provider: Daytona` 也认。
            assert_eq!(
                kind.as_str().to_ascii_uppercase().parse(),
                Ok(kind),
                "大小写不该影响解析"
            );
        }
        assert!("kubernetes".parse::<SandboxProviderKind>().is_err());
    }

    #[test]
    fn spec_serializes_with_defaults_for_omitted_fields() {
        let spec = SandboxSpec::new("ws-1");
        let json = serde_json::to_string(&spec).unwrap();
        assert!(json.contains("\"workspace_id\":\"ws-1\""), "json = {json}");
        // 旧报文只有 workspace_id 时也能读。
        let parsed: SandboxSpec =
            serde_json::from_str(r#"{"workspace_id":"ws-2","ready_timeout_ms":1000}"#).unwrap();
        assert_eq!(parsed.image, None);
        assert!(parsed.mounts.is_empty());
        assert_eq!(parsed.ready_timeout_ms, 1000);
    }

    #[test]
    fn workspace_paths_map_by_prefix_without_touching_the_filesystem() {
        let host = Path::new("/data/workspaces/user/report");
        assert_eq!(
            map_workspace_path(host, "/home/workspace/report", &host.join("src/a.rs")),
            Some("/home/workspace/report/src/a.rs".to_owned())
        );
        // 工作区根本身 → 沙箱根。
        assert_eq!(
            map_workspace_path(host, "/home/workspace/report", host),
            Some("/home/workspace/report".to_owned())
        );
        // 前缀必须按路径分量判断：`/report2` 不是 `/report` 的子路径。
        assert_eq!(
            map_workspace_path(
                host,
                "/home/workspace/report",
                Path::new("/data/workspaces/user/report2/x")
            ),
            None
        );
        assert_eq!(
            map_workspace_path(host, "/home/workspace/report", Path::new("/tmp/x")),
            None
        );
        assert_eq!(
            sandbox_join("/home/workspace/", "a/b"),
            "/home/workspace/a/b"
        );
        assert_eq!(sandbox_join("/home/workspace", ""), "/home/workspace");
    }

    #[test]
    fn classify_falls_back_by_retryability() {
        assert_eq!(
            classify_exec_error(&ExecError::Timeout(10)),
            SandboxFailureKind::Transient
        );
        assert_eq!(
            classify_exec_error(&ExecError::Unavailable("boom".to_owned())),
            SandboxFailureKind::Transient
        );
        assert_eq!(
            classify_exec_error(&ExecError::Denied("no".to_owned())),
            SandboxFailureKind::Fatal
        );
        assert_eq!(
            classify_exec_error(&ExecError::PathEscapes("/etc".to_owned())),
            SandboxFailureKind::Fatal
        );
    }
}

//! 沙箱接线的共用助手：从环境变量选 provider、把工作区映射成一台机器、
//! 拿到回合用的 `ExecServer`，以及把 `ExecError` 翻成 HTTP 错误。
//!
//! 三层分工（`docs/design/sandbox-providers.md`）：
//!
//! | 层 | 谁 | 认识什么 |
//! |---|---|---|
//! | 控制面（`routes::sandbox`） | HTTP handler | `SandboxProvider`：开/停/查/预览 |
//! | 执行面（`run_command`） | 工具 | `ExecServer`：跑命令 |
//! | 本模块 | 两边的粘合 | 工作区 → spec / handle / exec_server |
//!
//! **开关只有一个**：`ROOSTBOT_SANDBOX_PROVIDER`。空白 = 这个部署没有执行面：
//! 6 条 HTTP 返回 503 `sandbox_not_configured`、`run_command` 不注册。
//! 不给一个"必然失败"的工具，比让模型反复撞墙好。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use async_trait::async_trait;
use roostbot_core::{ThreadId, WorkspaceId};
use roostbot_policy::SandboxPolicy;
use roostbot_ports::{
    ExecError, ExecRequest, ExecResult, ExecServer, FileInfo, SandboxHandle, SandboxProvider,
    SandboxProviderKind, SandboxSpec,
};
use roostbot_sandbox::{ProviderRegistry, SandboxSettings};
use serde_json::json;

use crate::error::ApiError;
use crate::state::AppState;

/// 执行面总开关。
pub const PROVIDER_ENV: &str = "ROOSTBOT_SANDBOX_PROVIDER";

/// 本部署的执行面是不是**直接落在宿主上**（`local`）。
///
/// 审批的名单收敛依赖这个判定（`docs/design/permissions.md` §2）：
///
/// - 沙箱面（docker / daytona / 未配置）：`run_command` / `execute_code`
///   的边界由 sandbox policy 兜底，**不**在默认审批名单里；
/// - 本地面：命令直接作用在宿主上，没有隔离边界，必须逐次点头。
///
/// 判定两条：
/// 1. 注入了 `state.exec`（测试 / 本地单机）——它就是宿主执行器；
/// 2. provider 是 `Local` **且** `ROOSTBOT_ALLOW_LOCAL_EXEC=1` 生效
///    （配置成 local 但开关没开 = 执行面不可用，不该因此把命令当成"已隔离"）。
#[must_use]
pub fn is_local_exec_surface(state: &AppState) -> bool {
    if state.exec.is_some() {
        return true;
    }
    state
        .sandbox
        .as_ref()
        .is_some_and(|provider| provider.kind() == SandboxProviderKind::Local)
        && roostbot_sandbox::allow_local_exec_from_env()
}

/// PTC 控制面 RPC 的传输方式（issue #105）。
///
/// 远端 provider 的沙箱不在控制面的网络命名空间里：脚本眼里的 `127.0.0.1`
/// 是沙箱自己，回环桥**永远**连不上（daytona 实测 `Connection refused`）。
/// 判定放在这里而不是工具层：provider 是什么只有这一个来源。
///
/// 为什么 docker 仍算回环：容器与 daemon 同宿主，`--network host` / host-gateway
/// 都能到控制面的回环地址；远端隧道另说，那不是这一版的事。
#[must_use]
pub fn ptc_rpc_transport(state: &AppState) -> roostbot_tools::RpcTransport {
    use roostbot_tools::RpcTransport;

    // 注入了宿主执行器（测试 / 单机）＝ 脚本就在控制面这台机器上。
    if state.exec.is_some() {
        return RpcTransport::Loopback;
    }
    match state.sandbox.as_ref().map(|provider| provider.kind()) {
        Some(
            SandboxProviderKind::Daytona | SandboxProviderKind::E2b | SandboxProviderKind::Ssh,
        ) => RpcTransport::Remote,
        Some(SandboxProviderKind::Local | SandboxProviderKind::Docker) | None => {
            RpcTransport::Loopback
        }
    }
}

/// 远端 provider 是否**持有工作区内容**：真时宿主目录只是冷启动种子。
///
/// 目前只有 daytona 同时具备「`create` 时宿主 → 沙箱上行同步 + 路径映射」
/// （`docs/design/sandbox-providers.md` §9）：它一旦起来，用户在文件面板写、
/// 回合里的文件工具写、`run_command` 看到的必须是**同一棵沙箱里的树**
/// （issue #174 的"三套视图"）。因此 HTTP 文件面与回合内文件工具必须用
/// 这里返回的 kind 去构造同一个 `SandboxFs` 默认后端，不能各写各的。
///
/// 排除项都是有意的：
/// - `state.exec`（测试 / local 单机）= 执行器就在控制面宿主上，宿主就是权威；
/// - docker 用 bind mount，宿主与容器是同一份文件；
/// - local 直接在宿主上跑；
/// - e2b 未实现；ssh 的远端工作区同步另算（§12），不在本判定里冒充。
#[must_use]
pub fn remote_workspace_authority(state: &AppState) -> Option<SandboxProviderKind> {
    if state.exec.is_some() {
        return None;
    }
    let kind = state.sandbox.as_ref()?.kind();
    (kind == SandboxProviderKind::Daytona).then_some(kind)
}

/// 工作区在**宿主上**的根目录（local 的 cwd / PTC 产物对比 / publish 边界都用它）。
///
/// 读不到工作区（`Err`）返回 `None`；`Ok(None)` 按旧布局回退到"只有 id"的路径，
/// 与 `turn_exec` 的历史行为一致。
pub async fn workspace_host_root(
    state: &AppState,
    workspace_id: WorkspaceId,
) -> Option<std::path::PathBuf> {
    let (owner_id, dir_name) = workspace_parts(state, workspace_id).await?;
    Some(state.workspace_root_parts(workspace_id, &owner_id, &dir_name))
}

/// 工作区的归属信息（`owner_id` + 目录名）：宿主路径的唯一来源。
///
/// 读不到工作区时返回 `None`（调用方退回旧布局）；`Ok(None)` 用空串，
/// 与 `AppState::workspace_root_parts` 的回退一致（不编第二个根目录）。
async fn workspace_parts(state: &AppState, workspace_id: WorkspaceId) -> Option<(String, String)> {
    match state.stores.workspace.get(workspace_id).await {
        Ok(Some(workspace)) => Some((workspace.owner_id, workspace.dir_name)),
        Ok(None) => Some((String::new(), String::new())),
        Err(err) => {
            tracing::warn!(%workspace_id, error = %err, "读工作区失败，无法确定宿主根目录");
            None
        }
    }
}

/// 按环境变量构造 provider。`None` = 未配置（或配置无效）。
///
/// 配置无效时**不**静默回退到 docker：一个拼错的名字应该表现为"执行面关闭 +
/// error 日志"，而不是悄悄用了另一台机器。
#[must_use]
pub fn provider_from_env() -> Option<Arc<dyn SandboxProvider>> {
    let configured = std::env::var(PROVIDER_ENV)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())?;
    let settings = SandboxSettings::from_env();
    match ProviderRegistry::from_settings(&settings) {
        Ok(registry) => Some(Arc::clone(registry.default_provider())),
        Err(err) => {
            tracing::error!(
                provider = %configured,
                error = %err,
                "沙箱 provider 配置无效，执行面关闭（6 条 sandbox 接口将返回 503）"
            );
            None
        }
    }
}

/// 取 provider；未配置 → 503 `sandbox_not_configured`。
pub fn require(state: &AppState) -> Result<&Arc<dyn SandboxProvider>, ApiError> {
    state.sandbox.as_ref().ok_or_else(|| {
        ApiError::service_unavailable_with(json!({
            "code": "sandbox_not_configured",
            "hint": format!("设置 {PROVIDER_ENV}=docker|daytona|local 后重启；本地执行还要 ROOSTBOT_ALLOW_LOCAL_EXEC=1"),
        }))
    })
}

/// 工作区 → 建机器用的 spec。
///
/// 工作区根目录挂到容器里的 [`WORKSPACE_MOUNT`]：命令默认在那里跑，
/// `cd x && npm test` 才有意义。
///
/// 远端 provider（daytona）不用这个挂载点做执行，而是把 `mounts[0].0`
/// （宿主工作区根）当作**路径映射与上传的来源**，映射到
/// `<ROOSTBOT_DAYTONA_ROOT>/<dir>`，见 `docs/design/sandbox-providers.md` §9。
pub fn spec_for(
    state: &AppState,
    workspace_id: WorkspaceId,
    owner_id: &str,
    dir_name: &str,
) -> SandboxSpec {
    let root = state.workspace_root_parts(workspace_id, owner_id, dir_name);
    SandboxSpec {
        mounts: vec![(
            root.to_string_lossy().into_owned(),
            roostbot_tools::exec::workspace_mount_from_env(),
        )],
        ..SandboxSpec::new(workspace_id.to_string())
    }
}

/// 这台工作区的机器（幂等：`create` 会复用/唤醒同名机器）。
pub async fn ensure_workspace(
    state: &AppState,
    workspace_id: WorkspaceId,
    owner_id: &str,
    dir_name: &str,
) -> Result<SandboxHandle, ApiError> {
    let provider = Arc::clone(require(state)?);
    crate::routes::workspaces::ensure_dir(&state.workspace_root_parts(
        workspace_id,
        owner_id,
        dir_name,
    ))?;
    provider
        .create(spec_for(state, workspace_id, owner_id, dir_name))
        .await
        .map_err(exec_api_error)
}

/// 不先起机器也能拿到 handle（查状态 / 停机 / 预览用）。
pub fn handle_for(state: &AppState, workspace_id: WorkspaceId) -> Result<SandboxHandle, ApiError> {
    let provider = require(state)?;
    Ok(provider.handle_for(&workspace_id.to_string()))
}

/// 命令的默认工作目录。
///
/// local provider 直接在宿主上跑：宿主看到的是真实路径；docker 看到的是 bind mount
/// 的挂载点；daytona 容器里**没有**宿主路径，工作区被同步到
/// `<ROOSTBOT_DAYTONA_ROOT>/<工作区目录名>`（issue #32）。
#[must_use]
pub fn default_cwd(provider: SandboxProviderKind, host_root: &Path) -> String {
    match provider {
        // 宿主路径：local 直接在宿主上跑。
        SandboxProviderKind::Local => host_root.to_string_lossy().into_owned(),
        SandboxProviderKind::Daytona => roostbot_sandbox::sandbox_workspace_path(
            &roostbot_sandbox::daytona_root_from_env(),
            host_root,
        ),
        // docker 的 bind mount 与（未实现的）e2b/ssh 都按远端语义用挂载点。
        SandboxProviderKind::Docker | SandboxProviderKind::E2b | SandboxProviderKind::Ssh => {
            roostbot_tools::exec::workspace_mount_from_env()
        }
    }
}

/// 工作区的执行器 + 默认 cwd。
///
/// 控制面（`sandbox/packages`）与工具层（`run_command`）用同一条路径拿执行器：
/// 谁都不自己拼容器名。
pub async fn exec_for_workspace(
    state: &AppState,
    workspace_id: WorkspaceId,
    owner_id: &str,
    dir_name: &str,
) -> Result<(Arc<dyn ExecServer>, String), ApiError> {
    let provider = Arc::clone(require(state)?);
    let root = state.workspace_root_parts(workspace_id, owner_id, dir_name);
    crate::routes::workspaces::ensure_dir(&root)?;
    let cwd = default_cwd(provider.kind(), &root);
    let handle = provider
        .create(spec_for(state, workspace_id, owner_id, dir_name))
        .await
        .map_err(exec_api_error)?;
    let server = provider
        .exec_server(&handle)
        .await
        .map_err(exec_api_error)?;
    Ok((server, cwd))
}

/// 回合里用的执行器（`run_command` / `execute_code` 的 `server`）。
#[derive(Debug, Clone)]
pub struct TurnExec {
    pub server: Arc<dyn ExecServer>,
    /// 沙箱里工作区的路径（local = 宿主路径，容器 = 挂载点）。
    pub cwd: String,
    /// 控制面看得见的工作区根目录。
    ///
    /// PTC 在它下面写 `.roostbot/{runs,sdk}`、并在运行前后对比 mtime 得出产物清单；
    /// 容器 / 远端 provider 靠挂载或同步让这个目录与沙箱里的 `cwd` 对应。
    pub workspace_root: PathBuf,
}

/// 为一条线程解析执行器；`None` = **这个部署没有配置执行面**。
///
/// 解析顺序：
/// 1. `AppState.exec`（测试注入、local 单机）；
/// 2. 线程所属工作区的沙箱（docker / daytona）。
///
/// # 为什么不在装配期把机器起来（T8/D）
///
/// 工具表是模型 prompt 前缀的一部分：`run_command` 从表里出现/消失会让**整段
/// 前缀失效**。所以注册只看"**这个部署/这个工作区配置了执行面**"，不看"沙箱
/// 此刻是否活着"：
///
/// - 配置了但机器没起来 → 工具仍在表里，调用时才解析执行器，失败按契约回
///   `sandbox_not_ready`（[`LazySandboxExec`]）；
/// - 没有配置（`state.sandbox` 与 `state.exec` 都为空）→ 返回 `None`，不注册。
///
/// 只有"读线程失败"这种**装配期不可恢复**的情况仍然返回 `None`（起跑方已经
/// 落过这条线程，正常路径不会走到）。
pub async fn turn_exec(state: &AppState, thread_id: ThreadId) -> Option<TurnExec> {
    if state.sandbox.is_none() && state.exec.is_none() {
        return None;
    }

    // 工作区决定默认 cwd（local 用宿主路径），所以两条路都要读一次线程。
    let thread = match state.stores.thread.load_thread(thread_id).await {
        Ok(thread) => thread?,
        Err(err) => {
            tracing::warn!(%thread_id, error = %err, "读线程失败，本回合不注册 run_command");
            return None;
        }
    };
    let workspace_id = thread.workspace_id;
    // issue #190 第 5 条：子代理在自己的目录里跑命令（`.subagents/<name>`）。
    // 与文件工具用的是同一个字段（`settings.metadata.subagent.dir`），所以
    // `run_command` 的 cwd 与 `read_file` 的根永远一致。
    let sub_dir = thread
        .settings
        .metadata
        .as_ref()
        .and_then(|meta| meta.subagent.as_ref())
        .map(|meta| meta.dir.trim().to_owned())
        .filter(|dir| !dir.is_empty());
    // owner + 目录名决定宿主路径（新布局按用户隔离）；读不到工作区时退回旧布局，
    // 与 `AppState::workspace_root_parts` 的回退一致（不编第二个根目录）。
    let (owner_id, dir_name) = workspace_parts(state, workspace_id)
        .await
        .unwrap_or_default();
    let host_root = state.workspace_root_parts(workspace_id, &owner_id, &dir_name);
    // 子代理的宿主根是工作区根再往下一层；工作区根本身仍要留着（沙箱挂载按它算）。
    let scoped_root = match sub_dir.as_deref() {
        Some(sub_dir) => {
            let root = host_root.join(sub_dir);
            // 目录不存在时命令会以"cwd 不存在"失败，比悄悄落回工作区根更难查。
            let _ = crate::routes::workspaces::ensure_dir(&root);
            root
        }
        None => host_root.clone(),
    };

    if let Some(server) = state.exec.clone() {
        // overlay 触发点：回合开始前（幂等：生成指纹没变就只读一次账本）。
        crate::mcp_overlay::refresh_best_effort(state, workspace_id).await;
        return Some(TurnExec {
            server,
            cwd: scoped_root.to_string_lossy().into_owned(),
            workspace_root: scoped_root,
        });
    }

    // 配置了 provider：注册**惰性执行器**。机器在第一次真正执行时才起，
    // 失败不让工具从表里消失（否则沙箱抖动会打断整段 prompt 前缀）。
    let provider = state.sandbox.as_ref()?;
    // 远端 provider 的映射走"工作区在容器里的路径 + 子目录"，与
    // `routes::workspaces::scoped_default_backend` 同一个算法（两处必须一致）。
    let cwd = match sub_dir.as_deref() {
        Some(sub_dir) => format!(
            "{}/{}",
            default_cwd(provider.kind(), &host_root).trim_end_matches('/'),
            sub_dir.trim_start_matches('/')
        ),
        None => default_cwd(provider.kind(), &host_root),
    };
    crate::mcp_overlay::refresh_best_effort(state, workspace_id).await;
    Some(TurnExec {
        server: lazy_exec_server(state, workspace_id, owner_id, dir_name),
        cwd,
        workspace_root: scoped_root,
    })
}

/// 惰性执行器：机器在**第一次真正执行**时才起（注册期只绑定工作区）。
///
/// 回合内的 `run_command` / 文件工具共用它：文件工具需要把相对路径映射到沙箱，
/// 但不能在装配工具表时就把机器拉起来。
#[must_use]
pub fn lazy_exec_server(
    state: &AppState,
    workspace_id: WorkspaceId,
    owner_id: String,
    dir_name: String,
) -> Arc<dyn ExecServer> {
    Arc::new(LazySandboxExec {
        state: state.clone(),
        workspace_id,
        owner_id,
        dir_name,
    })
}

/// 惰性执行器：注册时只绑定"工作区 + 部署配置"，执行时才起机器。
///
/// 失败统一翻成 [`ExecError::Unavailable`]（文案带稳定的 `sandbox_not_ready`），
/// 由工具层落成模型可见的工具错误——与 `execute_code` 的契约 §8 code 一致。
/// 这样"沙箱从可用变不可用"只影响**这一次调用**，不影响工具表与后续前缀。
struct LazySandboxExec {
    state: AppState,
    workspace_id: WorkspaceId,
    owner_id: String,
    dir_name: String,
}

// `AppState` 不实现 `Debug`（它持有连接池与一堆 trait object），而 `ExecServer`
// 要求 `Debug`；这里只打印诊断需要的工作区 id。
impl std::fmt::Debug for LazySandboxExec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazySandboxExec")
            .field("workspace_id", &self.workspace_id)
            .finish_non_exhaustive()
    }
}

impl LazySandboxExec {
    /// 解析真实执行器；失败把 HTTP 侧的错误折成执行层错误。
    ///
    /// 这里**不加** `sandbox_not_ready` 前缀：工具层（`run_command` /
    /// `execute_code`）会统一加，重复拼会得到双前缀。
    async fn resolve(&self) -> Result<(Arc<dyn ExecServer>, String), ExecError> {
        exec_for_workspace(
            &self.state,
            self.workspace_id,
            &self.owner_id,
            &self.dir_name,
        )
        .await
        .map_err(|err| ExecError::Unavailable(err.to_string()))
    }
}

#[async_trait]
impl ExecServer for LazySandboxExec {
    /// 同步委托给 provider 的映射表。
    ///
    /// 映射由 `create` 记录（daytona / ssh），所以**机器没起来之前返回 `None`**；
    /// 工具层第一次写文件/执行把机器拉起来之后就能拿到映射（PTC 用它判断
    /// "宿主工作区是不是沙箱视角"，issue #158）。
    fn map_path(&self, host: &Path) -> Option<String> {
        self.state.sandbox.as_ref()?.map_path(host)
    }

    async fn exec(&self, request: ExecRequest) -> Result<ExecResult, ExecError> {
        let (server, _) = self.resolve().await?;
        server.exec(request).await
    }

    async fn read_file(&self, path: &str, policy: &SandboxPolicy) -> Result<String, ExecError> {
        let (server, _) = self.resolve().await?;
        server.read_file(path, policy).await
    }

    async fn write_file(
        &self,
        path: &str,
        contents: &str,
        policy: &SandboxPolicy,
    ) -> Result<(), ExecError> {
        let (server, _) = self.resolve().await?;
        server.write_file(path, contents, policy).await
    }

    async fn list(&self, path: &str) -> Result<Vec<FileInfo>, ExecError> {
        let (server, _) = self.resolve().await?;
        server.list(path).await
    }
}

/// 引擎的工具超时：必须**严格大于**交棒等待上限。
///
/// 否则引擎的 `timeout` 会在工具内部到达等待上限之前把整个工具 future 丢掉：
/// 命令还在沙箱里跑，但没人写 `command_jobs`、没人收口，模型只看到一个 `Timeout`。
/// 留 60 秒给"审批 → 执行 → 交棒"的收尾。
#[must_use]
pub fn engine_tool_timeout(command_wait: std::time::Duration) -> std::time::Duration {
    command_wait + std::time::Duration::from_secs(60)
}

/// provider 错误 → HTTP。文案里可能带宿主路径/容器名（诊断需要），不额外拼路径。
pub fn exec_api_error(err: ExecError) -> ApiError {
    match err {
        ExecError::Denied(reason) => ApiError::forbidden_with(json!({
            "code": "exec_denied",
            "message": reason,
        })),
        ExecError::PathEscapes(reason) => ApiError::bad_request_with(json!({
            "code": "path_invalid",
            "reason": reason,
        })),
        ExecError::Timeout(ms) => ApiError::service_unavailable_with(json!({
            "code": "sandbox_timeout",
            "timeout_ms": ms,
        })),
        ExecError::Unavailable(message) => ApiError::service_unavailable_with(json!({
            "code": "sandbox_unavailable",
            "message": message,
        })),
        ExecError::Sandbox { kind, message } => ApiError::service_unavailable_with(json!({
            "code": "sandbox_unavailable",
            "kind": kind,
            "message": message,
        })),
    }
}

#[cfg(test)]
mod tests {
    use roostbot_tools::WORKSPACE_MOUNT;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use async_trait::async_trait;
    use roostbot_core::{Env, Settings, ThreadId, WorkspaceId};
    use roostbot_policy::SandboxPolicy;
    use roostbot_ports::{
        ExecError, ExecRequest, ExecResult, FileInfo, SandboxFailureKind, SandboxHandle,
        SandboxProviderKind, SandboxState,
    };
    use roostbot_protocol::Thread;
    use roostbot_protocol::item::ThreadSettings;

    use super::*;
    use crate::state::AppStateBuilder;

    fn settings() -> Settings {
        Settings {
            env: Env::Dev,
            addr: "127.0.0.1:0".to_owned(),
            log_filter: "info".to_owned(),
            database_url: None,
            db_max_connections: 1,
            market_base_url: None,
            market_disabled: false,
            integrations: roostbot_core::IntegrationSettings::default(),
            data_dir: std::env::temp_dir().join(format!("roostbot-api-sbx-{}", std::process::id())),
            jwks_url: None,
            jwt_audience: "authenticated".to_owned(),
            service_token: None,
        }
    }

    /// 只回答"跑过几条命令"的执行器。
    #[derive(Debug, Default)]
    struct CountingExec {
        calls: AtomicUsize,
    }

    #[async_trait]
    impl ExecServer for CountingExec {
        async fn exec(&self, _request: ExecRequest) -> Result<ExecResult, ExecError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Ok(ExecResult {
                exit_code: 0,
                stdout: "ok\n".to_owned(),
                stderr: String::new(),
                duration_ms: 1,
                denial: None,
            })
        }

        async fn read_file(
            &self,
            _path: &str,
            _policy: &SandboxPolicy,
        ) -> Result<String, ExecError> {
            Err(ExecError::Unavailable("n/a".to_owned()))
        }

        async fn write_file(
            &self,
            _path: &str,
            _contents: &str,
            _policy: &SandboxPolicy,
        ) -> Result<(), ExecError> {
            Err(ExecError::Unavailable("n/a".to_owned()))
        }

        async fn list(&self, _path: &str) -> Result<Vec<FileInfo>, ExecError> {
            Err(ExecError::Unavailable("n/a".to_owned()))
        }
    }

    /// 只用于让 `require(&state)` 有东西返回；本文件不测它的生命周期。
    #[derive(Debug)]
    struct StubProvider;

    #[async_trait]
    impl SandboxProvider for StubProvider {
        fn kind(&self) -> SandboxProviderKind {
            SandboxProviderKind::Docker
        }

        fn handle_for(&self, workspace_id: &str) -> SandboxHandle {
            SandboxHandle::new(workspace_id.to_owned(), SandboxProviderKind::Docker)
        }

        async fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle, ExecError> {
            Ok(SandboxHandle::new(
                spec.workspace_id,
                SandboxProviderKind::Docker,
            ))
        }

        async fn state(&self, _handle: &SandboxHandle) -> Result<SandboxState, ExecError> {
            Ok(SandboxState::Ready)
        }

        async fn stop(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
            Ok(())
        }

        async fn archive(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
            Err(ExecError::Sandbox {
                kind: SandboxFailureKind::Fatal,
                message: "stub".to_owned(),
            })
        }

        async fn remove(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
            Ok(())
        }

        async fn set_auto_stop(
            &self,
            _handle: &SandboxHandle,
            _minutes: u32,
        ) -> Result<(), ExecError> {
            Err(ExecError::Sandbox {
                kind: SandboxFailureKind::Fatal,
                message: "stub".to_owned(),
            })
        }

        async fn metadata(&self, _handle: &SandboxHandle) -> Result<serde_json::Value, ExecError> {
            Ok(serde_json::json!({}))
        }

        fn classify_error(&self, err: &ExecError) -> SandboxFailureKind {
            roostbot_ports::classify_exec_error(err)
        }

        async fn exec_server(
            &self,
            _handle: &SandboxHandle,
        ) -> Result<Arc<dyn ExecServer>, ExecError> {
            Ok(Arc::new(CountingExec::default()))
        }
    }

    async fn state_with_thread(builder: AppStateBuilder) -> (AppState, ThreadId, WorkspaceId) {
        let state = builder.build();
        let thread_id = ThreadId::now();
        let workspace_id = WorkspaceId::now();
        state
            .stores
            .thread
            .create(
                Thread {
                    id: thread_id,
                    bot_id: None,
                    workspace_id,
                    title: None,
                    parent_thread_id: None,
                    settings: ThreadSettings::default(),
                    updated_at: String::new(),
                },
                "user-1",
            )
            .await
            .unwrap();
        (state, thread_id, workspace_id)
    }

    /// 14：没配置执行面 → `turn_exec` 返回 None → 引擎里**没有** `run_command` / `execute_code`。
    ///
    /// 注册逻辑只有一处（`spawn_run`：`if let Some(exec) = turn_exec(..)`），
    /// 所以这里的 None 就等于"agent 看不到这个工具"。
    #[tokio::test]
    async fn run_command_is_not_registered_without_a_provider() {
        let builder = AppState::builder(settings(), None).without_sandbox();
        let (state, thread_id, _) = state_with_thread(builder).await;
        assert!(
            super::turn_exec(&state, thread_id).await.is_none(),
            "没 provider 时不能注册 run_command（那会是个必然失败的工具）"
        );
    }

    /// 注入了执行器（测试 / local 单机）→ 有工具，cwd 是宿主上的工作区根目录。
    #[tokio::test]
    async fn injected_exec_server_enables_the_tool() {
        let builder =
            AppState::builder(settings(), None).with_exec(Arc::new(CountingExec::default()));
        let (state, thread_id, workspace_id) = state_with_thread(builder).await;
        let exec = super::turn_exec(&state, thread_id)
            .await
            .expect("注入执行器后必须有工具");
        assert_eq!(
            exec.cwd,
            state
                .workspace_root_parts(workspace_id, "", "")
                .to_string_lossy(),
            "local/注入路径用宿主工作区目录"
        );
        assert_eq!(
            exec.workspace_root,
            state.workspace_root_parts(workspace_id, "", ""),
            "PTC 的落盘与产物对比用宿主工作区根目录"
        );
    }

    /// 配了 provider 但没有注入执行器 → 走 provider 的 `exec_server`，cwd 用容器挂载点。
    #[tokio::test]
    async fn sandbox_provider_supplies_the_exec_server() {
        let builder = AppState::builder(settings(), None).with_sandbox(Arc::new(StubProvider));
        let (state, thread_id, _) = state_with_thread(builder).await;
        let exec = super::turn_exec(&state, thread_id)
            .await
            .expect("配了 provider 就应该有工具");
        assert_eq!(
            exec.cwd, WORKSPACE_MOUNT,
            "容器里的命令要在工作区挂载点里跑"
        );
    }

    /// 可切换"机器起不起得来"的 provider：`ready=false` 时 `create` 直接失败。
    #[derive(Debug)]
    struct FlakyProvider {
        ready: AtomicBool,
    }

    impl FlakyProvider {
        fn new(ready: bool) -> Self {
            Self {
                ready: AtomicBool::new(ready),
            }
        }
    }

    #[async_trait]
    impl SandboxProvider for FlakyProvider {
        fn kind(&self) -> SandboxProviderKind {
            SandboxProviderKind::Docker
        }

        fn handle_for(&self, workspace_id: &str) -> SandboxHandle {
            SandboxHandle::new(workspace_id.to_owned(), SandboxProviderKind::Docker)
        }

        async fn create(&self, spec: SandboxSpec) -> Result<SandboxHandle, ExecError> {
            if self.ready.load(Ordering::SeqCst) {
                Ok(SandboxHandle::new(
                    spec.workspace_id,
                    SandboxProviderKind::Docker,
                ))
            } else {
                Err(ExecError::Unavailable(
                    "docker daemon unreachable".to_owned(),
                ))
            }
        }

        async fn state(&self, _handle: &SandboxHandle) -> Result<SandboxState, ExecError> {
            Ok(SandboxState::Ready)
        }

        async fn stop(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
            Ok(())
        }

        async fn archive(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
            Ok(())
        }

        async fn remove(&self, _handle: &SandboxHandle) -> Result<(), ExecError> {
            Ok(())
        }

        async fn set_auto_stop(
            &self,
            _handle: &SandboxHandle,
            _minutes: u32,
        ) -> Result<(), ExecError> {
            Ok(())
        }

        async fn metadata(&self, _handle: &SandboxHandle) -> Result<serde_json::Value, ExecError> {
            Ok(serde_json::json!({}))
        }

        fn classify_error(&self, err: &ExecError) -> SandboxFailureKind {
            roostbot_ports::classify_exec_error(err)
        }

        async fn exec_server(
            &self,
            _handle: &SandboxHandle,
        ) -> Result<Arc<dyn ExecServer>, ExecError> {
            Ok(Arc::new(CountingExec::default()))
        }
    }

    /// T8/D：**沙箱从可用变不可用，工具表不变**。
    ///
    /// 旧行为是 `turn_exec` 在 `exec_for_workspace` 失败时返回 `None` →
    /// `run_command` / `execute_code` 从工具表里消失 → 整段 prompt 前缀失效。
    /// 现在注册只看"配置了执行面"，失败只影响**调用**（回 `sandbox_not_ready`）。
    #[tokio::test]
    async fn sandbox_flapping_keeps_the_tool_table_and_reports_sandbox_not_ready() {
        use roostbot_agent::tool::{Tool, ToolCtx};
        use roostbot_tools::RunCommand;

        let provider = Arc::new(FlakyProvider::new(true));
        let provider_dyn: Arc<dyn SandboxProvider> = provider.clone();
        let builder = AppState::builder(settings(), None).with_sandbox(provider_dyn);
        let (state, thread_id, _) = state_with_thread(builder).await;

        let ready = super::turn_exec(&state, thread_id)
            .await
            .expect("配置了执行面就必须注册工具（机器此刻活着）");
        let ready_tool = RunCommand::new(
            Arc::clone(&ready.server),
            roostbot_policy::ExecPolicy::default(),
            std::time::Duration::from_secs(5),
        )
        .with_default_cwd(ready.cwd.clone());
        let ready_spec = serde_json::to_string(&ready_tool.spec()).expect("可序列化");

        // 沙箱挂了。
        provider.ready.store(false, Ordering::SeqCst);
        let down = super::turn_exec(&state, thread_id)
            .await
            .expect("沙箱抖动不能让工具从表里消失（否则整段前缀失效）");
        assert_eq!(down.cwd, ready.cwd, "cwd 由部署配置决定，不依赖机器状态");
        let down_tool = RunCommand::new(
            Arc::clone(&down.server),
            roostbot_policy::ExecPolicy::default(),
            std::time::Duration::from_secs(5),
        )
        .with_default_cwd(down.cwd.clone());
        assert_eq!(
            serde_json::to_string(&down_tool.spec()).expect("可序列化"),
            ready_spec,
            "工具签名（prompt 前缀的一部分）必须逐字节相同"
        );

        // 调用才失败，并且带契约里的稳定 code。
        let ctx = ToolCtx {
            thread_id,
            run_id: roostbot_core::RunId::now(),
            call_id: "call-1".to_owned(),
            turn_id: None,
            preapproved: false,
        };
        let err = down_tool
            .call(&ctx, serde_json::json!({ "command": "ls" }))
            .await
            .expect_err("机器没起来时调用必须失败");
        assert!(
            err.to_string().contains("sandbox_not_ready"),
            "错误里要有稳定 code，实际: {err}"
        );
    }

    /// issue #32：daytona 的默认 cwd 必须是沙箱内路径，不能是宿主路径。
    #[test]
    fn daytona_default_cwd_is_a_sandbox_path() {
        let host = Path::new("/tmp/roostbot-daytona-data/workspaces/user-dev-x/test");
        let cwd = super::default_cwd(SandboxProviderKind::Daytona, host);
        assert_eq!(cwd, "/home/workspace/test");
        assert!(
            !cwd.contains("roostbot-daytona-data"),
            "不能回宿主路径: {cwd}"
        );

        // docker 仍然用 bind mount 的挂载点；local 仍然用宿主路径。
        assert_eq!(
            super::default_cwd(SandboxProviderKind::Docker, host),
            WORKSPACE_MOUNT
        );
        assert_eq!(
            super::default_cwd(SandboxProviderKind::Local, host),
            host.to_string_lossy()
        );
    }

    /// 引擎的工具超时必须比交棒等待上限长，否则交棒永远没有机会发生
    /// （`run_command` 会先被引擎的 timeout 带走）。
    #[test]
    fn engine_tool_timeout_exceeds_the_handoff_wait() {
        let wait = std::time::Duration::from_secs(300);
        assert!(super::engine_tool_timeout(wait) > wait);
        assert_eq!(
            super::engine_tool_timeout(wait),
            std::time::Duration::from_secs(360)
        );
    }

    /// 未配置时控制面统一 503 + 机器可读的 code。
    #[test]
    fn missing_provider_maps_to_503_sandbox_not_configured() {
        let state = AppState::builder(settings(), None)
            .without_sandbox()
            .build();
        let Err(err) = super::require(&state) else {
            panic!("没 provider 时 require 必须报错");
        };
        assert_eq!(err.status(), axum::http::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(err.detail_json()["code"], "sandbox_not_configured");
    }

    /// 工作区 → spec：挂载点固定，工作区 id 决定机器名。
    #[test]
    fn spec_mounts_the_workspace_at_the_well_known_path() {
        let state = AppState::builder(settings(), None)
            .without_sandbox()
            .build();
        let workspace_id = WorkspaceId::now();
        let spec = super::spec_for(&state, workspace_id, "", "");
        assert_eq!(spec.workspace_id, workspace_id.to_string());
        assert_eq!(
            spec.mounts,
            vec![(
                state
                    .workspace_root_parts(workspace_id, "", "")
                    .to_string_lossy()
                    .into_owned(),
                WORKSPACE_MOUNT.to_owned()
            )]
        );
    }
}

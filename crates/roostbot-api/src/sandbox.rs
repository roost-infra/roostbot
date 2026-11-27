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

use roostbot_core::{ThreadId, WorkspaceId};
use roostbot_exec::{
    ExecError, ExecServer, SandboxHandle, SandboxProvider, SandboxProviderKind, SandboxSpec,
};
use roostbot_sandbox::{ProviderRegistry, SandboxSettings};
use roostbot_tools::WORKSPACE_MOUNT;
use serde_json::json;

use crate::error::ApiError;
use crate::state::AppState;

/// 执行面总开关。
pub const PROVIDER_ENV: &str = "ROOSTBOT_SANDBOX_PROVIDER";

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
/// `cd x && npm test` 才有意义。远端 provider 忽略 mounts（文件在远端机器上）。
pub fn spec_for(state: &AppState, workspace_id: WorkspaceId) -> SandboxSpec {
    let root = state.workspace_root(workspace_id);
    SandboxSpec {
        mounts: vec![(
            root.to_string_lossy().into_owned(),
            WORKSPACE_MOUNT.to_owned(),
        )],
        ..SandboxSpec::new(workspace_id.to_string())
    }
}

/// 这台工作区的机器（幂等：`create` 会复用/唤醒同名机器）。
pub async fn ensure_workspace(
    state: &AppState,
    workspace_id: WorkspaceId,
) -> Result<SandboxHandle, ApiError> {
    let provider = Arc::clone(require(state)?);
    crate::routes::workspaces::ensure_dir(&state.workspace_root(workspace_id))?;
    provider
        .create(spec_for(state, workspace_id))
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
/// local provider 直接在宿主上跑：宿主看到的是真实路径；容器/远端看到的是挂载点。
#[must_use]
pub fn default_cwd(provider: SandboxProviderKind, host_root: &Path) -> String {
    match provider {
        // 宿主路径：local 直接在宿主上跑。
        SandboxProviderKind::Local => host_root.to_string_lossy().into_owned(),
        // 容器与远端机器（含未实现的 e2b/ssh —— 真要起来也是远端语义）看到的是挂载点。
        SandboxProviderKind::Docker
        | SandboxProviderKind::Daytona
        | SandboxProviderKind::E2b
        | SandboxProviderKind::Ssh => WORKSPACE_MOUNT.to_owned(),
    }
}

/// 工作区的执行器 + 默认 cwd。
///
/// 控制面（`sandbox/packages`）与工具层（`run_command`）用同一条路径拿执行器：
/// 谁都不自己拼容器名。
pub async fn exec_for_workspace(
    state: &AppState,
    workspace_id: WorkspaceId,
) -> Result<(Arc<dyn ExecServer>, String), ApiError> {
    let provider = Arc::clone(require(state)?);
    let root = state.workspace_root(workspace_id);
    crate::routes::workspaces::ensure_dir(&root)?;
    let cwd = default_cwd(provider.kind(), &root);
    let handle = provider
        .create(spec_for(state, workspace_id))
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

/// 为一条线程解析执行器；`None` = 不注册 `run_command`。
///
/// 解析顺序：
/// 1. `AppState.exec`（测试注入、local 单机）；
/// 2. 线程所属工作区的沙箱（docker / daytona）。
///
/// 任一步失败都返回 `None` 并 `warn`：**不要把注定失败的工具广告给模型**。
pub async fn turn_exec(state: &AppState, thread_id: ThreadId) -> Option<TurnExec> {
    if state.sandbox.is_none() && state.exec.is_none() {
        return None;
    }

    // 工作区决定默认 cwd（local 用宿主路径），所以两条路都要读一次线程。
    let workspace_id = match state.stores.thread.load(thread_id).await {
        Ok(stored) => match stored.thread {
            Some(thread) => thread.workspace_id,
            None => return None,
        },
        Err(err) => {
            tracing::warn!(%thread_id, error = %err, "读线程失败，本回合不注册 run_command");
            return None;
        }
    };
    let host_root = state.workspace_root(workspace_id);

    if let Some(server) = state.exec.clone() {
        // overlay 触发点：回合开始前（幂等：生成指纹没变就只读一次账本）。
        crate::mcp_overlay::refresh_best_effort(state, workspace_id).await;
        return Some(TurnExec {
            server,
            cwd: host_root.to_string_lossy().into_owned(),
            workspace_root: host_root,
        });
    }

    match exec_for_workspace(state, workspace_id).await {
        Ok((server, cwd)) => {
            // overlay 触发点：回合开始前（幂等：指纹没变就只读一次账本）。
            crate::mcp_overlay::refresh_best_effort(state, workspace_id).await;
            Some(TurnExec {
                server,
                cwd,
                workspace_root: host_root,
            })
        }
        Err(err) => {
            tracing::warn!(
                %workspace_id,
                error = %err,
                "起沙箱/拿执行器失败，本回合不注册 run_command"
            );
            None
        }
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use roostbot_core::{Env, Settings, ThreadId, WorkspaceId};
    use roostbot_exec::{
        ExecError, ExecRequest, ExecResult, FileInfo, SandboxFailureKind, SandboxHandle,
        SandboxProviderKind, SandboxState,
    };
    use roostbot_policy::SandboxPolicy;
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
            roostbot_exec::classify_exec_error(err)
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
            state.workspace_root(workspace_id).to_string_lossy(),
            "local/注入路径用宿主工作区目录"
        );
        assert_eq!(
            exec.workspace_root,
            state.workspace_root(workspace_id),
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
        let spec = super::spec_for(&state, workspace_id);
        assert_eq!(spec.workspace_id, workspace_id.to_string());
        assert_eq!(
            spec.mounts,
            vec![(
                state
                    .workspace_root(workspace_id)
                    .to_string_lossy()
                    .into_owned(),
                WORKSPACE_MOUNT.to_owned()
            )]
        );
    }
}

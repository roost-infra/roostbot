//! 安装器：**两次往返**。
//!
//! 第一趟把所有生成物写进沙箱（本地 provider 直接写宿主目录；docker/daytona 走
//! [`ExecServer::write_file`]）；第二趟跑一次 [`crate::reconcile`] 的脚本，在
//! 沙箱内、一把 flock 里合并账本、清扫、重建链接、戳版本。
//!
//! 幂等：账本里记着上一次安装的生成指纹（`generation`）。指纹没变就不上传、
//! 不对账——回合开始前的触发点因此可以每回合调用而几乎零成本。

use std::path::PathBuf;
use std::sync::Arc;

use roostbot_exec::{ExecError, ExecRequest, ExecServer};
use roostbot_policy::SandboxPolicy;
use serde::Serialize;
use thiserror::Error;

use crate::layout::OverlayLayout;
use crate::plan::{OverlayPlan, build_plan};
use crate::reconcile::{RECONCILE_TIMEOUT_MS, argv, parse_report, python};
use crate::spec::{ExcludedTools, McpServerSpec};

/// 安装失败的原因。
#[derive(Debug, Error)]
pub enum OverlayError {
    #[error("写 overlay 文件失败: {0}")]
    Io(#[from] std::io::Error),
    #[error("写沙箱文件失败: {0}")]
    Exec(#[from] ExecError),
    #[error("reconcile 失败: {0}")]
    Reconcile(String),
    /// 控制面读配置失败（存储层错误）；生成器本身不碰存储，这个变体是接线的需要。
    #[error("读 MCP 配置失败: {0}")]
    Store(String),
}

/// overlay 落在哪儿。
///
/// 两种目标不是"本地快捷方式 / 远端主路径"：local provider 是自托管的正式形态，
/// 直写宿主目录比 `python3 -c` 之外再绕一层 `docker exec` 更少出错；远端
/// provider 的工作区在容器里，只能通过 [`ExecServer`] 触达。
#[derive(Clone)]
pub enum OverlayTarget {
    /// local provider：宿主上的工作区根目录。
    Local { root: PathBuf },
    /// docker / daytona：沙箱内的工作区根目录 + 执行器。
    Remote {
        server: Arc<dyn ExecServer>,
        /// 沙箱里的工作区根（`/workspace`）。
        sandbox_root: String,
        /// reconcile 的 cwd（与 `sandbox_root` 相同）。
        cwd: String,
        /// 写文件时用的沙箱策略（与 `ExecServer::write_file` 的既有约定一致）。
        policy: SandboxPolicy,
    },
}

impl std::fmt::Debug for OverlayTarget {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local { root } => formatter
                .debug_struct("OverlayTarget::Local")
                .field("root", root)
                .finish(),
            Self::Remote {
                sandbox_root, cwd, ..
            } => formatter
                .debug_struct("OverlayTarget::Remote")
                .field("sandbox_root", sandbox_root)
                .field("cwd", cwd)
                .finish(),
        }
    }
}

impl OverlayTarget {
    /// local provider 的目标。
    #[must_use]
    pub fn local(root: impl Into<PathBuf>) -> Self {
        Self::Local { root: root.into() }
    }

    /// docker / daytona 的目标。
    #[must_use]
    pub fn remote(
        server: Arc<dyn ExecServer>,
        sandbox_root: impl Into<String>,
        cwd: impl Into<String>,
        policy: SandboxPolicy,
    ) -> Self {
        Self::Remote {
            server,
            sandbox_root: sandbox_root.into(),
            cwd: cwd.into(),
            policy,
        }
    }

    /// 工作区根（POSIX 形态，沙箱里或 local 宿主上）。
    #[must_use]
    pub fn root(&self) -> String {
        match self {
            Self::Local { root } => root.to_string_lossy().into_owned(),
            Self::Remote { sandbox_root, .. } => sandbox_root.clone(),
        }
    }

    /// 是否本地目标（测试 / 日志用）。
    #[must_use]
    pub const fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }

    /// 目标的一句话描述（日志用）。
    #[must_use]
    pub fn label(&self) -> &'static str {
        match self {
            Self::Local { .. } => "local",
            Self::Remote { .. } => "sandbox",
        }
    }

    /// 第一趟：写一个生成物。
    async fn write(&self, path: &str, contents: &str) -> Result<(), OverlayError> {
        match self {
            Self::Local { .. } => {
                if let Some(parent) = std::path::Path::new(path).parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                tokio::fs::write(path, contents).await?;
                Ok(())
            }
            Self::Remote { server, policy, .. } => server
                .write_file(path, contents, policy)
                .await
                .map_err(OverlayError::Exec),
        }
    }

    /// 读账本（幂等判断）；读不到 = 没装过，按需要安装处理。
    async fn read_ledger(&self, path: &str) -> Option<String> {
        match self {
            Self::Local { .. } => tokio::fs::read_to_string(path).await.ok(),
            Self::Remote { server, policy, .. } => server.read_file(path, policy).await.ok(),
        }
    }

    /// 目标上是否存在某个文件（"全禁用且从没装过"的早退判断）。
    pub async fn exists(&self, path: &str) -> bool {
        match self {
            Self::Local { .. } => tokio::fs::metadata(path).await.is_ok(),
            Self::Remote { server, policy, .. } => server.read_file(path, policy).await.is_ok(),
        }
    }

    /// 第二趟：跑沙箱内 reconcile，返回脚本 stdout。
    async fn reconcile(&self, args_path: &str) -> Result<String, OverlayError> {
        let command = argv(args_path);
        match self {
            Self::Local { root } => {
                let mut process = tokio::process::Command::new(&command[0]);
                process
                    .args(&command[1..])
                    .current_dir(root)
                    // 与 PTC 一致：不继承控制面环境，只给 PATH（解释器与 python3
                    // 自带的子进程都需要它）。
                    .env_clear()
                    .env(
                        "PATH",
                        std::env::var("PATH").unwrap_or_else(|_| {
                            "/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin".to_owned()
                        }),
                    );
                let output = tokio::time::timeout(
                    std::time::Duration::from_millis(RECONCILE_TIMEOUT_MS),
                    process.output(),
                )
                .await
                .map_err(|_| OverlayError::Reconcile("reconcile 超时".to_owned()))??;
                if !output.status.success() {
                    return Err(OverlayError::Reconcile(format!(
                        "reconcile 退出码 {:?}: {}",
                        output.status.code(),
                        String::from_utf8_lossy(&output.stderr).trim()
                    )));
                }
                Ok(String::from_utf8_lossy(&output.stdout).into_owned())
            }
            Self::Remote {
                server,
                cwd,
                policy,
                ..
            } => {
                let result = server
                    .exec(ExecRequest {
                        command,
                        cwd: Some(cwd.clone()),
                        // 容器自带 PATH；显式传空 = 不改容器环境。
                        env: Vec::new(),
                        timeout_ms: RECONCILE_TIMEOUT_MS,
                        policy: policy.clone(),
                    })
                    .await?;
                if result.exit_code != 0 {
                    return Err(OverlayError::Reconcile(format!(
                        "reconcile 退出码 {}: {}",
                        result.exit_code,
                        result.stderr.trim()
                    )));
                }
                Ok(result.stdout)
            }
        }
    }
}

/// 一次安装的结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum InstallOutcome {
    /// 真装了一次（两次往返都跑了）。
    Installed(crate::reconcile::ReconcileReport),
    /// 生成指纹没变：没上传、没对账。
    Skipped { config_version: u64 },
}

impl InstallOutcome {
    /// 报告里的版本（两种结果都有）。
    #[must_use]
    pub const fn config_version(&self) -> u64 {
        match self {
            Self::Installed(report) => report.config_version,
            Self::Skipped { config_version } => *config_version,
        }
    }
}

/// 安装一个工作区的 overlay（生成计划 + 两次往返）。
///
/// `excluded` 是 `binding=direct` 的工具集：它们不生成 wrapper（T1 合并后由绑定层
/// 填充；本批次调用点传空集，见 [`ExcludedTools`]）。
///
/// # Errors
/// 写文件、sandbox exec、脚本对账任一失败都返回 [`OverlayError`]；失败时并集与
/// 账本保持安装前的状态（脚本只在全部动作成功后写账本）。
pub async fn install(
    target: &OverlayTarget,
    workspace_id: &str,
    servers: &[McpServerSpec],
    excluded: &ExcludedTools,
) -> Result<InstallOutcome, OverlayError> {
    let layout = OverlayLayout::new(target.root());
    let plan = build_plan(layout, workspace_id, servers, excluded);
    install_plan(target, plan).await
}

/// 用已构建的计划安装（测试里可以只构建计划做纯断言）。
///
/// # Errors
/// 同 [`install`]。
pub async fn install_plan(
    target: &OverlayTarget,
    plan: OverlayPlan,
) -> Result<InstallOutcome, OverlayError> {
    let ledger_path = plan.layout.union_ledger();
    if let Some(raw) = target.read_ledger(&ledger_path).await
        && let Ok(ledger) = serde_json::from_str::<serde_json::Value>(&raw)
    {
        let same = ledger
            .get("generation")
            .and_then(|generation| generation.get(&plan.claim))
            .and_then(serde_json::Value::as_str)
            == Some(plan.digest.as_str());
        if same {
            let config_version = ledger
                .get("config_version")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0);
            tracing::debug!(
                workspace = %plan.workspace_id,
                config_version,
                "MCP overlay 指纹未变，跳过两次往返"
            );
            return Ok(InstallOutcome::Skipped { config_version });
        }
    }

    // 第一趟：批量写生成物。
    tracing::debug!(
        target = target.label(),
        files = plan.uploads.len(),
        servers = plan.server_names.len(),
        "上传 MCP overlay 生成物"
    );
    for file in &plan.uploads {
        target.write(&file.path, &file.contents).await?;
    }
    let args = plan.reconcile_args(&plan.digest);
    let args_path = plan.layout.args_path();
    target
        .write(
            &args_path,
            &serde_json::to_string(&args).map_err(|err| {
                OverlayError::Reconcile(format!("reconcile 参数序列化失败: {err}"))
            })?,
        )
        .await?;

    // 第二趟：沙箱内 reconcile（flock 里合并账本 / 清扫 / 链接 / 戳版本）。
    let stdout = target.reconcile(&args_path).await?;
    let report = parse_report(&stdout).map_err(OverlayError::Reconcile)?;
    tracing::info!(
        target = target.label(),
        workspace = %plan.workspace_id,
        union_version = report.union_version,
        config_version = report.config_version,
        union_servers = report.union_servers.len(),
        orphaned = report.orphaned.len(),
        swept = report.swept.len(),
        "MCP overlay 已安装"
    );
    Ok(InstallOutcome::Installed(report))
}

/// 本地目标的便捷构造：直接给工作区根目录。
#[must_use]
pub fn python_available() -> bool {
    std::process::Command::new(python())
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

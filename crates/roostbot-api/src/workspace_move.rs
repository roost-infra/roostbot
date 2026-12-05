//! 工作区跨电脑迁移的**执行器**（`POST /workspaces/{id}/move` 之后由 worker 跑）。
//!
//! 端点是"接单"：先落一行 `workspace_moves`、再把 job 写进 `jobs`，202 返回行；
//! 真正的搬运在这里。**幂等**靠 move 行 + CAS：
//!
//! ```text
//! claimed ──claim──▶ copying ──begin_commit──▶ committing ──finish_commit──▶ done
//!                     │                          │
//!                     ├─ cancel / 失败 ─▶ cancelled / failed（清理目标临时目录，源不动）
//! ```
//!
//! - `claim_move` 是 CAS：`claimed → copying`，或 `copying` 超过租约才允许接管。
//!   两个 worker 同时拿到同一条 job 时只有一个能推进；
//! - 提交前重读 phase：取消只发生在 `committing` 之前；进入 `committing` 后
//!   `cancel` 回 409 `not_cancellable`，runner 照常完成（或者 lease 过期后由
//!   重试按 `workspace.computer_id == target` 直接收口）；
//! - 失败/取消只删**目标**的临时目录，源机目录一直不动；提交成功后才删源目录。
//!
//! 数据通道：`tar` + base64。`ExecServer` 只有文本 I/O（`stdout: String`），
//! 没有二进制 stdin/流式传输，所以先 `tar -cf - | base64` 拿到文本，再写进目标机
//! 的临时文件、`base64 -d | tar -x` 解开。校验用两份统计（文件数 + 字节数）。
//! 这是 v1 的简化：大目录会占内存，跨 provider 的目录语义（daemon 侧挂载点）也
//! 没有统一——见 `docs/design/workspace-binding.md`。
//!
//! `jobs` 的 kind 是 [`JOB_KIND`]；`apps/worker` 消费。runner 崩溃后 job 的
//! lease 过期会被重新认领，`claim_move` 的 stale 判定保证不并发搬同一份目录。

use roostbot_core::ComputerId;
use roostbot_policy::SandboxPolicy;
use roostbot_ports::{ExecRequest, ExecResult, ExecServer};
use roostbot_protocol::Workspace;
use roostbot_store::{ComputerRecord, ComputerStatus, WorkspaceMove, WorkspaceMovePhase};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::computers::ComputerService;
use crate::state::AppState;

/// `jobs.kind`：消费一条工作区迁移。
pub const JOB_KIND: &str = "workspace_move";

/// runner 的租约（秒）。大于正常一次迁移的间隔，小于 job 的 5 次退避窗口。
///
/// 与 `apps/worker` 的 `LEASE` 同一个量级；一个 runner 崩溃后，另一个 worker 在
/// 这个窗口之后才允许接管（`claim_move` 的 stale 条件）。
pub const RUN_LEASE_SECS: i64 = 120;

/// 单条控制面命令的超时（打包大目录可能很久）。
const EXEC_TIMEOUT_MS: u64 = 10 * 60 * 1000;

/// 迁移行对外的 JSON 形状（与 `workspace_moves` 的列一一对应）。
#[must_use]
pub fn view(item: &WorkspaceMove) -> Value {
    json!({
        "move_id": item.id,
        "workspace_id": item.workspace_id,
        "user_id": item.user_id,
        "source_computer_id": item.source_computer_id.map(|id| id.to_string()),
        "target_computer_id": item.target_computer_id.to_string(),
        "phase": item.phase.as_str(),
        "error_code": item.error_code,
        "created_at": item.created_at,
        "updated_at": item.updated_at,
    })
}

/// 失败原因（`error_code`，前端/运维按码分支）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Abort {
    /// 源机器拿不到执行器（不存在 / 没有 provider）。
    SourceUnavailable,
    /// 目标机器起不来 / 拿不到执行器。
    TargetUnavailable,
    /// 打包、解包或校验失败。
    CopyFailed,
    /// 校验（文件数/字节数）不一致。
    VerifyFailed,
    /// 工作区已经不是这个源（并发改动）。
    SourceChanged,
    /// 工作区没有绑定电脑（控制面本地，不可迁移）。
    WorkspaceNotBound,
    /// 工作区有在跑的回合。
    WorkspaceBusy,
    /// 工作区行没了。
    WorkspaceNotFound,
}

impl Abort {
    const fn code(self) -> &'static str {
        match self {
            Self::SourceUnavailable => "source_unavailable",
            Self::TargetUnavailable => "target_unavailable",
            Self::CopyFailed => "copy_failed",
            Self::VerifyFailed => "verify_failed",
            Self::SourceChanged => "source_changed",
            Self::WorkspaceNotBound => "workspace_not_bound",
            Self::WorkspaceBusy => "workspace_busy",
            Self::WorkspaceNotFound => "workspace_not_found",
        }
    }
}

/// 跑一次迁移。`Ok(())` = 已收口（done/failed/cancelled 都算）；`Err` = 存储故障，
/// 交给 worker 的退避重试。
pub async fn run(state: &AppState, move_id: Uuid) -> Result<(), String> {
    let Some(item) = load(state, move_id).await? else {
        tracing::warn!(%move_id, "迁移行不存在，跳过");
        return Ok(());
    };
    match item.phase {
        WorkspaceMovePhase::Done => return Ok(()),
        // 失败/取消：runner 可能死在复制中途，顺手清掉目标机的临时目录（尽力而为）。
        WorkspaceMovePhase::Failed | WorkspaceMovePhase::Cancelled => {
            cleanup_terminal(state, &item).await;
            return Ok(());
        }
        WorkspaceMovePhase::Committing => return finalize_committing(state, &item).await,
        WorkspaceMovePhase::Claimed | WorkspaceMovePhase::Copying => {}
    }
    // CAS：抢到才搬。抢不到 = 另一个 runner 在搬，或已被取消。
    let Some(item) = state
        .stores
        .workspace
        .claim_move(move_id, RUN_LEASE_SECS)
        .await
        .map_err(|err| err.to_string())?
    else {
        tracing::info!(%move_id, "迁移已被其它 runner 认领或已取消");
        return Ok(());
    };
    let Some(workspace) = workspace_of(state, item.workspace_id).await? else {
        return fail(state, &item, Abort::WorkspaceNotFound).await;
    };
    if workspace.computer_id != item.source_computer_id {
        return fail(state, &item, Abort::SourceChanged).await;
    }
    let Some(source_computer_id) = item.source_computer_id else {
        return fail(state, &item, Abort::WorkspaceNotBound).await;
    };
    if state
        .stores
        .thread
        .workspace_has_running_run(workspace.id)
        .await
        .map_err(|err| err.to_string())?
    {
        return fail(state, &item, Abort::WorkspaceBusy).await;
    }

    let service = ComputerService::new(state);
    let Some(source) = computer(state, &item.user_id, source_computer_id).await? else {
        return fail(state, &item, Abort::SourceUnavailable).await;
    };
    let Some(target) = computer(state, &item.user_id, item.target_computer_id).await? else {
        return fail(state, &item, Abort::TargetUnavailable).await;
    };
    // 目标机先起来；起不来 = failed target_unavailable（源不动）。
    let Ok(target) = service.ensure_running(&item.user_id, target.id).await else {
        return fail(state, &item, Abort::TargetUnavailable).await;
    };
    if target.status != ComputerStatus::Running {
        return fail(state, &item, Abort::TargetUnavailable).await;
    }
    let source_exec = match service.exec_server_for(&source).await {
        Ok(exec) => exec,
        Err(error) => {
            tracing::warn!(%move_id, error = ?error, "源机器拿不到执行器");
            return fail(state, &item, Abort::SourceUnavailable).await;
        }
    };
    let target_exec = match service.exec_server_for(&target).await {
        Ok(exec) => exec,
        Err(error) => {
            tracing::warn!(%move_id, error = ?error, "目标机器拿不到执行器");
            return fail(state, &item, Abort::TargetUnavailable).await;
        }
    };

    let dir_name = dir_name_of(&workspace);
    let paths = Paths {
        source_root: source.root_dir.clone(),
        target_root: target.root_dir.clone(),
        dir_name: dir_name.clone(),
        staging: staging_name(&dir_name, move_id),
    };
    tracing::info!(
        %move_id,
        workspace = %workspace.id,
        source = %source.id,
        target = %target.id,
        dir = %dir_name,
        "开始迁移工作区目录"
    );

    // 1) 源端统计（先取，后面与目标端比对）
    let source_stats = match stats(&*source_exec, &paths.source_dir()).await {
        Ok(measured) => measured,
        Err(abort) => {
            cleanup_target(&*target_exec, &paths).await;
            return fail(state, &item, abort).await;
        }
    };
    // 2) 打包：tar -cf - | base64
    let archive = match exec(&*source_exec, &archive_argv(&paths), EXEC_TIMEOUT_MS).await {
        Ok(result) if result.exit_code == 0 => result,
        _ => {
            cleanup_target(&*target_exec, &paths).await;
            return fail(state, &item, Abort::SourceUnavailable).await;
        }
    };
    if archive.stdout.trim().is_empty() {
        cleanup_target(&*target_exec, &paths).await;
        return fail(state, &item, Abort::CopyFailed).await;
    }
    // 3) 目标端：清临时目录 → 写 base64 → 解包
    if copy_to_target(&*target_exec, &paths, &archive.stdout)
        .await
        .is_err()
    {
        cleanup_target(&*target_exec, &paths).await;
        return fail(state, &item, Abort::CopyFailed).await;
    }
    // 4) 校验：文件数 + 字节数
    let target_stats = stats(&*target_exec, &paths.staged_payload()).await;
    if target_stats.as_ref().ok() != Some(&source_stats) {
        tracing::warn!(
            %move_id,
            source = ?source_stats,
            target = ?target_stats,
            "迁移校验不一致"
        );
        cleanup_target(&*target_exec, &paths).await;
        return fail(state, &item, Abort::VerifyFailed).await;
    }
    // 5) 取消窗口：committing 之前重读 phase（cancel 端点改的就是这一行）。
    match load(state, move_id).await? {
        Some(current) if current.phase == WorkspaceMovePhase::Cancelled => {
            cleanup_target(&*target_exec, &paths).await;
            tracing::info!(%move_id, "复制阶段被取消，已清理目标临时目录");
            return Ok(());
        }
        Some(current) if current.phase != WorkspaceMovePhase::Copying => {
            cleanup_target(&*target_exec, &paths).await;
            return Ok(());
        }
        Some(_) => {}
        None => {
            cleanup_target(&*target_exec, &paths).await;
            return Ok(());
        }
    }
    // 6) 进入提交窗口（此后 cancel 回 409）。
    if state
        .stores
        .workspace
        .begin_commit(move_id)
        .await
        .map_err(|err| err.to_string())?
        .is_none()
    {
        cleanup_target(&*target_exec, &paths).await;
        return Ok(());
    }
    // 7) 落盘：目标临时目录 → 正式目录（同名旧目录按"上一次失败的自己"覆盖）。
    if promote(&*target_exec, &paths).await.is_err() {
        cleanup_target(&*target_exec, &paths).await;
        return fail(state, &item, Abort::CopyFailed).await;
    }
    // 8) 提交：同一事务更新 computer_id + move 置 done。
    let committed = state
        .stores
        .workspace
        .finish_commit(move_id, workspace.id, item.target_computer_id)
        .await
        .map_err(|err| err.to_string())?;
    if !committed {
        // 极端竞态：committing 之后行被改掉（正常路径下不可能，cancel 会拒绝）。
        cleanup_target(&*target_exec, &paths).await;
        return Ok(());
    }
    // 9) 提交成功后才删源目录。失败只记日志：数据已经在目标机，源残留由 GC 处理。
    remove_dir(&*source_exec, &paths.source_dir()).await;
    tracing::info!(%move_id, workspace = %workspace.id, target = %target.id, "迁移完成");
    Ok(())
}

/// 终态行：清掉可能残留的目标临时目录（幂等；找不到机器就跳过）。
async fn cleanup_terminal(state: &AppState, item: &WorkspaceMove) {
    let Some(workspace) = workspace_of(state, item.workspace_id).await.ok().flatten() else {
        return;
    };
    let Some(target) = computer(state, &item.user_id, item.target_computer_id)
        .await
        .ok()
        .flatten()
    else {
        return;
    };
    // 只对在跑的目标机清理：`exec_server_for` 会顺手拉起停机/出错的机器，
    // 为了清一个临时目录启动一台机器是反向的因果（残留目录交给人工/后续 GC）。
    if target.status != ComputerStatus::Running {
        return;
    }
    let Ok(target_exec) = ComputerService::new(state).exec_server_for(&target).await else {
        return;
    };
    let paths = Paths {
        source_root: String::new(),
        target_root: target.root_dir.clone(),
        dir_name: dir_name_of(&workspace),
        staging: staging_name(&dir_name_of(&workspace), item.id),
    };
    cleanup_target(&*target_exec, &paths).await;
}

/// 已有 move 停/挂在 `committing`：完成或收口（幂等重试）。
async fn finalize_committing(state: &AppState, item: &WorkspaceMove) -> Result<(), String> {
    let Some(workspace) = workspace_of(state, item.workspace_id).await? else {
        return fail(state, item, Abort::WorkspaceNotFound).await;
    };
    if workspace.computer_id == Some(item.target_computer_id) {
        // 已经提交过：删源目录（可能上次没删干净），把行收口。
        if let Some(source_computer_id) = item.source_computer_id
            && let Some(source) = computer(state, &item.user_id, source_computer_id).await?
            && let Ok(exec) = ComputerService::new(state).exec_server_for(&source).await
        {
            remove_dir(
                &*exec,
                &source_dir(&source.root_dir, &dir_name_of(&workspace)),
            )
            .await;
        }
        let _ = state
            .stores
            .workspace
            .finish_move(item.id, WorkspaceMovePhase::Done, None)
            .await
            .map_err(|err| err.to_string())?;
        return Ok(());
    }
    // 没提交：把目标临时目录推到正式位置，再重试提交。
    let Some(target) = computer(state, &item.user_id, item.target_computer_id).await? else {
        return fail(state, item, Abort::TargetUnavailable).await;
    };
    let Ok(target_exec) = ComputerService::new(state).exec_server_for(&target).await else {
        return fail(state, item, Abort::TargetUnavailable).await;
    };
    let paths = Paths {
        source_root: String::new(),
        target_root: target.root_dir.clone(),
        dir_name: dir_name_of(&workspace),
        staging: staging_name(&dir_name_of(&workspace), item.id),
    };
    let staged = paths.staged_dir();
    let exists = exec(
        &*target_exec,
        &shell("test -d \"$1\"", &[&staged]),
        EXEC_TIMEOUT_MS,
    )
    .await
    .is_ok_and(|result| result.exit_code == 0);
    if exists {
        if promote(&*target_exec, &paths).await.is_err() {
            cleanup_target(&*target_exec, &paths).await;
            return fail(state, item, Abort::CopyFailed).await;
        }
    } else {
        // 没有临时目录：要么上一次已经放到正式位置（继续提交），要么什么都没搬成。
        let final_exists = exec(
            &*target_exec,
            &shell("test -d \"$1\"", &[&paths.target_dir()]),
            EXEC_TIMEOUT_MS,
        )
        .await
        .is_ok_and(|result| result.exit_code == 0);
        if !final_exists {
            return fail(state, item, Abort::VerifyFailed).await;
        }
    }
    let committed = state
        .stores
        .workspace
        .finish_commit(item.id, workspace.id, item.target_computer_id)
        .await
        .map_err(|err| err.to_string())?;
    if !committed {
        cleanup_target(&*target_exec, &paths).await;
        return Ok(());
    }
    Ok(())
}

async fn fail(state: &AppState, item: &WorkspaceMove, abort: Abort) -> Result<(), String> {
    tracing::warn!(
        move_id = %item.id,
        workspace = %item.workspace_id,
        code = abort.code(),
        "迁移失败"
    );
    state
        .stores
        .workspace
        .finish_move(item.id, WorkspaceMovePhase::Failed, Some(abort.code()))
        .await
        .map_err(|err| err.to_string())?;
    Ok(())
}

async fn load(state: &AppState, move_id: Uuid) -> Result<Option<WorkspaceMove>, String> {
    state
        .stores
        .workspace
        .get_move(move_id)
        .await
        .map_err(|err| err.to_string())
}

async fn workspace_of(
    state: &AppState,
    workspace_id: roostbot_core::WorkspaceId,
) -> Result<Option<Workspace>, String> {
    state
        .stores
        .workspace
        .get(workspace_id)
        .await
        .map_err(|err| err.to_string())
}

async fn computer(
    state: &AppState,
    user_id: &str,
    computer_id: ComputerId,
) -> Result<Option<ComputerRecord>, String> {
    state
        .stores
        .computers
        .get(user_id, computer_id)
        .await
        .map_err(|err| err.to_string())
}

/// 工作区目录名：旧行（空）按 id 处理，与 `AppState::workspace_root` 同一套回退。
fn dir_name_of(workspace: &Workspace) -> String {
    if workspace.dir_name.is_empty() {
        workspace.id.to_string()
    } else {
        workspace.dir_name.clone()
    }
}

fn source_dir(root_dir: &str, dir_name: &str) -> String {
    format!(
        "{}/{}",
        root_dir.trim_end_matches('/'),
        dir_name.trim_start_matches('/')
    )
}

/// 迁移涉及的三条路径（都相对电脑根目录）。
struct Paths {
    source_root: String,
    target_root: String,
    dir_name: String,
    /// 目标临时目录名：`<dir_name>.move-<move_id>`。
    staging: String,
}

impl Paths {
    fn source_dir(&self) -> String {
        source_dir(&self.source_root, &self.dir_name)
    }

    fn staged_dir(&self) -> String {
        source_dir(&self.target_root, &self.staging)
    }

    /// 解包后目录在临时目录里的位置（tar 保留原来的相对名）。
    fn staged_payload(&self) -> String {
        format!(
            "{}/{}",
            self.staged_dir().trim_end_matches('/'),
            self.dir_name
        )
    }

    fn target_dir(&self) -> String {
        source_dir(&self.target_root, &self.dir_name)
    }

    fn staging_root(&self) -> String {
        source_dir(&self.target_root, &self.staging)
    }

    fn archive_file(&self) -> String {
        source_dir(&self.target_root, &format!("{}.tar.b64", self.staging))
    }

    /// 源机上的临时 tar（`base64` 从文件读；失败会被 `set -e` 抓住）。
    fn source_archive_file(&self) -> String {
        source_dir(&self.source_root, &format!("{}.tar", self.staging))
    }
}

fn shell(script: &str, positional: &[&str]) -> Vec<String> {
    let mut argv = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        script.to_owned(),
        "sh".to_owned(),
    ];
    argv.extend(positional.iter().map(|arg| (*arg).to_owned()));
    argv
}

async fn exec(
    server: &dyn ExecServer,
    command: &[String],
    timeout_ms: u64,
) -> Result<ExecResult, String> {
    server
        .exec(ExecRequest {
            command: command.to_vec(),
            cwd: None,
            env: Vec::new(),
            timeout_ms,
            policy: SandboxPolicy::DangerFullAccess,
        })
        .await
        .map_err(|err| err.to_string())
}

/// 源端打包：先落一个临时 tar（`set -e` 能抓住 tar 失败），再 base64 到 stdout。
fn archive_argv(paths: &Paths) -> Vec<String> {
    shell(
        "set -e; f=\"$3\"; trap 'rm -f \"$f\"' EXIT; cd \"$1\" && tar -cf \"$f\" -- \"$2\"; base64 < \"$f\"",
        &[
            &paths.source_root,
            &paths.dir_name,
            &paths.source_archive_file(),
        ],
    )
}

/// 目标端：清临时目录 → 写 base64 文件 → 解包。
async fn copy_to_target(
    server: &dyn ExecServer,
    paths: &Paths,
    archive_b64: &str,
) -> Result<(), ()> {
    let staging = paths.staging_root();
    let prepared = exec(
        server,
        &shell("rm -rf \"$1\" && mkdir -p \"$1\"", &[&staging]),
        EXEC_TIMEOUT_MS,
    )
    .await
    .map_err(|_| ())?;
    if prepared.exit_code != 0 {
        return Err(());
    }
    let archive_file = paths.archive_file();
    server
        .write_file(&archive_file, archive_b64, &SandboxPolicy::DangerFullAccess)
        .await
        .map_err(|_| ())?;
    let decoded = exec(
        server,
        &shell(
            // BSD base64 只从 stdin / `-i` 读，不接受位置参数；先解成临时 tar，
            // 再解包。`set -e` 因此能抓到 base64 的失败（管道里抓不到）。
            "set -e; t=\"$2/.payload.tar\"; base64 -d < \"$1\" > \"$t\"; tar -C \"$2\" -xf \"$t\"; rm -f \"$1\" \"$t\"",
            &[&archive_file, &staging],
        ),
        EXEC_TIMEOUT_MS,
    )
    .await
    .map_err(|_| ())?;
    if decoded.exit_code != 0 {
        return Err(());
    }
    Ok(())
}

/// 目标端"临时目录 → 正式目录"：同名旧目录是上一次失败的自己，覆盖。
async fn promote(server: &dyn ExecServer, paths: &Paths) -> Result<(), ()> {
    let result = exec(
        server,
        &shell(
            "set -e; rm -rf \"$1\" && mv \"$2\" \"$1\" && rm -rf \"$3\"",
            &[
                &paths.target_dir(),
                &paths.staged_payload(),
                &paths.staging_root(),
            ],
        ),
        EXEC_TIMEOUT_MS,
    )
    .await
    .map_err(|_| ())?;
    if result.exit_code != 0 {
        Err(())
    } else {
        Ok(())
    }
}

async fn cleanup_target(server: &dyn ExecServer, paths: &Paths) {
    let _ = exec(
        server,
        &shell(
            "rm -rf \"$1\" \"$2\"",
            &[&paths.staging_root(), &paths.archive_file()],
        ),
        EXEC_TIMEOUT_MS,
    )
    .await;
}

async fn remove_dir(server: &dyn ExecServer, dir: &str) {
    let _ = exec(server, &shell("rm -rf \"$1\"", &[dir]), EXEC_TIMEOUT_MS).await;
}

/// `(文件数, 总字节数)`：`find -type f` 计数 + 串接所有文件字节计数。
///
/// 用 `find ... -exec cat {} + | wc -c` 而不是逐文件 `wc`：二进制安全、0 个文件也
/// 不会挂（`find` 没有文件时根本不启动 `cat`）。
async fn stats(server: &dyn ExecServer, dir: &str) -> Result<(u64, u64), Abort> {
    let result = exec(
        server,
        &shell(
            "set -e; n=$(find \"$1\" -type f | wc -l); b=$(find \"$1\" -type f -exec cat {} + | wc -c); printf '%s %s' \"$n\" \"$b\"",
            &[dir],
        ),
        EXEC_TIMEOUT_MS,
    )
    .await
    .map_err(|_| Abort::CopyFailed)?;
    if result.exit_code != 0 {
        return Err(Abort::SourceUnavailable);
    }
    let mut parts = result.stdout.split_whitespace();
    let files = parts.next().and_then(|raw| raw.parse::<u64>().ok());
    let bytes = parts.next().and_then(|raw| raw.parse::<u64>().ok());
    match (files, bytes) {
        (Some(files), Some(bytes)) => Ok((files, bytes)),
        _ => Err(Abort::VerifyFailed),
    }
}

/// 供测试断言路径拼接（与执行器的规则同一份）。
#[must_use]
pub fn staging_name(dir_name: &str, move_id: Uuid) -> String {
    format!("{dir_name}.move-{move_id}")
}

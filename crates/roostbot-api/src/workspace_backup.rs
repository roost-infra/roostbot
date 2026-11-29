//! 工作区文件备份：**manifest + 内容寻址 blob**（issue #20）。
//!
//! 语义照 dsalpha 的 `persistence/backup.py`，但落点是本仓库已有的
//! `WorkspaceFilesStore`（清单）与 [`roostbot_store::BlobStore`]（字节）：
//!
//! 1. **增量**：扫描时先比 `size + mtime_ns`，命中的路径直接复用清单里的
//!    sha256（不再读文件）；不命中才读字节、算摘要、写 blob。
//! 2. **去重**：blob 的键就是 sha256，同内容只存一份；清单行仍然每个路径一行。
//! 3. **可重试**：blob 写失败的行以 `backed_up = false` 落下（保住 size/mtime/sha
//!    这份事实），下一次 sync 会重试；`backup-status` 把它报成 `modified`。
//! 4. **保守 prune**：只有"扫描完整（没有读错误）且恢复没中断"时才删清单里
//!    多出来的行。恢复失败留下的缺口与被用户删除长得一样，猜错代价是唯一
//!    一份记录。
//! 5. **恢复选择**：目录整块不见了（清单非空）时置 `restore_offered_at`；
//!    `restore-choice` 的 `snapshot` 把 blob 写回，`empty_folder` 只消费标记
//!    并让下一次 sync 跟着空目录 prune。
//!
//! 路径安全：清单路径一律**相对工作区根**、分隔符 `/`；扫描不跟随符号链接，
//! 恢复时逐级建目录并拒绝任何符号链接成分（详见 [`ensure_safe_dir`]）。
//!
//! 单文件上限默认 32 MiB（`ROOSTBOT_WORKSPACE_BACKUP_MAX_FILE_BYTES` 可调，
//! `0` = 不限制）。超限文件不写 blob、不写新行（旧行保留），在响应的
//! `unsaved` 里以 `too_large` 出现。
//!
//! 并发：`sync` 先拿工作区扫描租约（[`SCAN_LEASE_SECS`]），拿不到直接 409
//! `backup_in_progress`；`status` 只读，不拿锁。

use std::collections::{BTreeMap, HashMap};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use roostbot_core::WorkspaceId;
use roostbot_core::hash::sha256_hex;
use roostbot_store::{
    BlobStore, NewWorkspaceFile, WorkspaceBackupState, WorkspaceFile, WorkspaceFilesStore,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::error::ApiError;

/// 单文件上限的环境变量。
pub const MAX_FILE_BYTES_ENV: &str = "ROOSTBOT_WORKSPACE_BACKUP_MAX_FILE_BYTES";
/// 单文件上限默认值（32 MiB）。
pub const DEFAULT_MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// 扫描租约 TTL（秒）。进程崩了，租约到期自动放行。
///
/// 10 分钟：一份清单几万个文件的扫描远小于这个数；调大只会让崩溃后的
/// "备份进行中"多挂一会儿。
pub const SCAN_LEASE_SECS: u64 = 600;
/// 单个清单路径的字节上限。超过就不进清单（`path_too_long`，永久失败）：
/// 路径本身在文件系统上可能存在，但记录它会让一行坏数据拖垮整批 upsert。
const MAX_MANIFEST_PATH_BYTES: usize = 1024;
/// 扫描时任意深度跳过的目录名。
///
/// `.agents` / `.roboroot` 是本部署的内部目录（记忆挂载点 / 运行期状态），
/// 其余是依赖树、构建产物与解释器缓存——都能由"重跑安装"再生成，
/// 存进备份只会挤占空间。`.git` 同理：对象库通常比工作树大一个数量级。
pub const EXCLUDED_DIRS: &[&str] = &[
    ".agents",
    ".roboroot",
    ".git",
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    ".cache",
    ".next",
    ".nuxt",
    ".pytest_cache",
    ".mypy_cache",
    ".ruff_cache",
];
/// 跳过的文件名（系统垃圾文件，恢复回去也没有意义）。
pub const EXCLUDED_BASENAMES: &[&str] = &[".DS_Store", "Thumbs.db"];
/// 跳过的后缀（解释器字节码，能重新生成）。
pub const EXCLUDED_SUFFIXES: &[&str] = &[".pyc", ".pyo"];

/// 一次备份的大小限制。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupLimits {
    /// `None` = 不限制（env 显式写 0）。
    pub max_file_bytes: Option<u64>,
}

impl BackupLimits {
    #[must_use]
    pub const fn new(max_file_bytes: u64) -> Self {
        Self {
            max_file_bytes: Some(max_file_bytes),
        }
    }

    /// 不限制单文件大小（status 扫描用：它只比 size/mtime，不搬字节）。
    #[must_use]
    pub const fn unlimited() -> Self {
        Self {
            max_file_bytes: None,
        }
    }

    /// 从环境变量读；非法值退回默认（只 warn，不影响启动）。
    #[must_use]
    pub fn from_env() -> Self {
        let Some(raw) = std::env::var(MAX_FILE_BYTES_ENV)
            .ok()
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
        else {
            return Self::new(DEFAULT_MAX_FILE_BYTES);
        };
        match raw.parse::<u64>() {
            Ok(0) => Self::unlimited(),
            Ok(bytes) => Self::new(bytes),
            Err(_) => {
                tracing::warn!(
                    value = %raw,
                    default = DEFAULT_MAX_FILE_BYTES,
                    "备份单文件上限不是整数，改用默认值"
                );
                Self::new(DEFAULT_MAX_FILE_BYTES)
            }
        }
    }
}

// ---------------------------------------------------------------- 扫描

/// 扫描到的一个普通文件（相对工作区根）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanEntry {
    pub path: String,
    pub size_bytes: u64,
    pub mtime_ns: i64,
}

/// 扫描问题。`reason` 用同步的永久/可重试分类：
/// `too_large` / `path_too_long` 是永久，`unreadable` 是可重试。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanIssue {
    pub path: String,
    pub reason: &'static str,
    pub size_bytes: Option<u64>,
}

/// 一次扫描的结果。
#[derive(Debug, Default)]
pub struct ScanOutcome {
    /// 可备份的文件（不超过单文件上限）。
    pub entries: Vec<ScanEntry>,
    /// 超过单文件上限的文件（仍在目录里；用于报告与保护旧清单行）。
    pub oversized: Vec<ScanEntry>,
    /// 读不了 / 路径太长的条目。
    pub issues: Vec<ScanIssue>,
    /// 工作区根目录不存在（整块没了）。
    pub root_missing: bool,
    /// 目录读取 / 元数据读取失败的次数。> 0 时**不允许 prune**。
    pub read_errors: u32,
}

impl ScanOutcome {
    /// 供状态分类使用的全部文件（含超限文件——它们也是用户文件）。
    pub fn all_files(&self) -> impl Iterator<Item = &ScanEntry> {
        self.entries.iter().chain(self.oversized.iter())
    }
}

/// 扫描 `root` 下的普通文件。**不跟随符号链接**。
#[must_use]
pub fn scan_workspace(root: &Path, limits: BackupLimits) -> ScanOutcome {
    let mut outcome = ScanOutcome::default();
    match std::fs::metadata(root) {
        Ok(metadata) if metadata.is_dir() => {}
        Ok(_) => {
            outcome.read_errors = 1;
            outcome.issues.push(ScanIssue {
                path: ".".to_owned(),
                reason: "unreadable",
                size_bytes: None,
            });
            return outcome;
        }
        Err(err) if err.kind() == ErrorKind::NotFound => {
            outcome.root_missing = true;
            return outcome;
        }
        Err(_) => {
            outcome.read_errors = 1;
            outcome.issues.push(ScanIssue {
                path: ".".to_owned(),
                reason: "unreadable",
                size_bytes: None,
            });
            return outcome;
        }
    }
    walk_dir(root, root, "", limits, &mut outcome);
    outcome
}

fn walk_dir(
    root: &Path,
    dir: &Path,
    prefix: &str,
    limits: BackupLimits,
    outcome: &mut ScanOutcome,
) {
    let read_dir = match std::fs::read_dir(dir) {
        Ok(read_dir) => read_dir,
        Err(err) => {
            // 根目录在 metadata 之后被删：按"整块没了"处理；子目录读失败是
            // 真错误，必须阻止 prune。
            if err.kind() == ErrorKind::NotFound && dir == root {
                outcome.root_missing = true;
            } else {
                outcome.read_errors += 1;
                outcome.issues.push(ScanIssue {
                    path: if prefix.is_empty() {
                        ".".to_owned()
                    } else {
                        prefix.to_owned()
                    },
                    reason: "unreadable",
                    size_bytes: None,
                });
            }
            return;
        }
    };
    let mut entries: Vec<_> = read_dir.flatten().collect();
    entries.sort_by_key(std::fs::DirEntry::file_name);

    for entry in entries {
        let Ok(file_type) = entry.file_type() else {
            outcome.read_errors += 1;
            continue;
        };
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            outcome.read_errors += 1;
            outcome.issues.push(ScanIssue {
                path: if prefix.is_empty() {
                    "<非 UTF-8 文件名>".to_owned()
                } else {
                    format!("{prefix}/<非 UTF-8 文件名>")
                },
                reason: "unreadable",
                size_bytes: None,
            });
            continue;
        };
        if EXCLUDED_BASENAMES.contains(&name)
            || EXCLUDED_SUFFIXES
                .iter()
                .any(|suffix| name.ends_with(suffix))
        {
            continue;
        }
        let path = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };

        if file_type.is_dir() {
            if EXCLUDED_DIRS.contains(&name) {
                continue;
            }
            walk_dir(root, &entry.path(), &path, limits, outcome);
        } else if file_type.is_file() {
            // 符号链接 / socket / fifo 一律跳过：不跟随链接就不会把工作区外的
            // 内容备份进来，恢复时也不会写出工作区。
            if path.len() > MAX_MANIFEST_PATH_BYTES {
                outcome.issues.push(ScanIssue {
                    path,
                    reason: "path_too_long",
                    size_bytes: None,
                });
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                outcome.read_errors += 1;
                outcome.issues.push(ScanIssue {
                    path,
                    reason: "unreadable",
                    size_bytes: None,
                });
                continue;
            };
            let scanned = ScanEntry {
                size_bytes: metadata.len(),
                mtime_ns: mtime_ns(&metadata),
                path,
            };
            if limits
                .max_file_bytes
                .is_some_and(|cap| scanned.size_bytes > cap)
            {
                outcome.oversized.push(scanned);
            } else {
                outcome.entries.push(scanned);
            }
        }
    }
}

fn mtime_ns(metadata: &std::fs::Metadata) -> i64 {
    metadata
        .modified()
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_nanos()).unwrap_or(i64::MAX)
        })
}

// ---------------------------------------------------------------- 同步

/// 一个没备份成功的文件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsavedFile {
    pub path: String,
    /// `too_large` / `path_too_long` / `unreadable` / `failed` / `changed`。
    pub reason: &'static str,
    pub size_bytes: Option<u64>,
}

impl UnsavedFile {
    /// 下一次 sync 还能救回来 = 不是永久失败。
    #[must_use]
    pub fn retryable(&self) -> bool {
        !matches!(self.reason, "too_large" | "path_too_long")
    }
}

/// 一次 sync 的结果（路由层映射成响应体）。
#[derive(Debug, Default)]
pub struct SyncOutcome {
    pub synced: u64,
    pub skipped: u64,
    pub deleted: u64,
    pub errors: u32,
    pub oversized: u32,
    pub total_size: u64,
    pub max_file_bytes: Option<u64>,
    pub unsaved: Vec<UnsavedFile>,
    /// 目录整块不见（或恢复选择还挂着），这一趟什么都没做。
    pub held: bool,
}

/// 增量备份一个工作区。
///
/// 拿不到扫描租约返回 409 `backup_in_progress`；租约无论成败都会尝试释放
/// （释放失败只记日志：租约 TTL 会兜底）。
pub async fn sync(
    workspace_id: WorkspaceId,
    root: &Path,
    store: &dyn WorkspaceFilesStore,
    blobs: &dyn BlobStore,
    limits: BackupLimits,
) -> Result<SyncOutcome, ApiError> {
    let token = Uuid::now_v7().to_string();
    if !store
        .claim_backup_scan(workspace_id, &token, SCAN_LEASE_SECS)
        .await?
    {
        return Err(ApiError::conflict_with(serde_json::json!({
            "code": "backup_in_progress",
            "message": "这个工作区已有一次备份在扫描",
        })));
    }
    let outcome = sync_locked(workspace_id, root, store, blobs, limits).await;
    if let Err(err) = store.release_backup_scan(workspace_id, &token).await {
        tracing::warn!(%workspace_id, error = %err, "释放备份扫描租约失败");
    }
    outcome
}

async fn sync_locked(
    workspace_id: WorkspaceId,
    root: &Path,
    store: &dyn WorkspaceFilesStore,
    blobs: &dyn BlobStore,
    limits: BackupLimits,
) -> Result<SyncOutcome, ApiError> {
    let manifest = store.list_files(workspace_id).await?;
    let state = store.backup_state(workspace_id).await?;
    let manifest_size: u64 = manifest.iter().map(|row| row.size_bytes).sum();
    let held = SyncOutcome {
        total_size: manifest_size,
        max_file_bytes: limits.max_file_bytes,
        held: true,
        ..SyncOutcome::default()
    };

    let root_exists = std::fs::metadata(root).is_ok();
    if !manifest.is_empty() {
        // 目录整块没了：清单一行的意义就是"这些文件还能要回来"，
        // 所以置恢复选择而不是把行 prune 掉。
        if !root_exists {
            store.offer_restore(workspace_id).await?;
            return Ok(held);
        }
        // 选择还没做：这一趟不能拿空目录去 prune。
        if state.restore_offered_at.is_some() {
            return Ok(held);
        }
    }
    if !root_exists {
        // 空工作区的目录还没建：没有清单可对账。
        return Ok(held);
    }

    let scan = scan_workspace(root, limits);
    if scan.root_missing {
        return Ok(held);
    }
    let manifest_by_path: BTreeMap<String, WorkspaceFile> = manifest
        .into_iter()
        .map(|row| (row.path.clone(), row))
        .collect();

    let mut outcome = SyncOutcome {
        max_file_bytes: limits.max_file_bytes,
        ..SyncOutcome::default()
    };
    let mut rows: Vec<NewWorkspaceFile> = Vec::new();
    let mut active: Vec<String> = Vec::with_capacity(scan.entries.len());
    let mut read_errors = scan.read_errors;

    for issue in &scan.issues {
        outcome.unsaved.push(UnsavedFile {
            path: issue.path.clone(),
            reason: issue.reason,
            size_bytes: issue.size_bytes,
        });
    }

    for entry in &scan.entries {
        active.push(entry.path.clone());
        let previous = manifest_by_path.get(&entry.path);
        // 增量快路径：size + mtime 命中就复用摘要，不读文件。
        if previous.is_some_and(|row| {
            row.backed_up && row.size_bytes == entry.size_bytes && row.mtime_ns == entry.mtime_ns
        }) {
            outcome.skipped += 1;
            continue;
        }

        let Ok(bytes) = std::fs::read(root.join(&entry.path)) else {
            read_errors += 1;
            outcome.unsaved.push(UnsavedFile {
                path: entry.path.clone(),
                reason: "unreadable",
                size_bytes: Some(entry.size_bytes),
            });
            continue;
        };
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        // 扫描后文件被写大：这一趟不搬它（旧行仍受 active 保护）。
        if limits.max_file_bytes.is_some_and(|cap| size > cap) {
            outcome.unsaved.push(UnsavedFile {
                path: entry.path.clone(),
                reason: "too_large",
                size_bytes: Some(size),
            });
            continue;
        }

        let digest = sha256_hex(&bytes);
        let content_unchanged = previous.is_some_and(|row| row.backed_up && row.sha256 == digest);
        if content_unchanged {
            // 只变了 mtime / 权限：刷新 stamp，不再碰 blob。
            rows.push(NewWorkspaceFile {
                path: entry.path.clone(),
                size_bytes: size,
                mtime_ns: entry.mtime_ns,
                sha256: digest,
                backed_up: true,
            });
            outcome.skipped += 1;
            continue;
        }

        match blobs.put(&digest, &bytes).await {
            Ok(()) => {
                rows.push(NewWorkspaceFile {
                    path: entry.path.clone(),
                    size_bytes: size,
                    mtime_ns: entry.mtime_ns,
                    sha256: digest,
                    backed_up: true,
                });
                outcome.synced += 1;
            }
            Err(err) => {
                tracing::warn!(
                    %workspace_id,
                    path = %entry.path,
                    error = %err,
                    "写备份 blob 失败；清单行以 backed_up=false 落下，下次重试"
                );
                rows.push(NewWorkspaceFile {
                    path: entry.path.clone(),
                    size_bytes: size,
                    mtime_ns: entry.mtime_ns,
                    sha256: digest,
                    backed_up: false,
                });
                outcome.unsaved.push(UnsavedFile {
                    path: entry.path.clone(),
                    reason: "failed",
                    size_bytes: Some(size),
                });
            }
        }
    }

    // 超限文件不会进清单，但目录里确实有它：active 里必须保留，
    // 否则一次成功的 prune 会把它的旧行删掉（旧行是它唯一的历史）。
    for entry in &scan.oversized {
        active.push(entry.path.clone());
        outcome.unsaved.push(UnsavedFile {
            path: entry.path.clone(),
            reason: "too_large",
            size_bytes: Some(entry.size_bytes),
        });
    }

    let (backed, unbacked): (Vec<_>, Vec<_>) = rows.into_iter().partition(|row| row.backed_up);
    if !backed.is_empty() {
        store.upsert_files(workspace_id, &backed).await?;
    }
    if !unbacked.is_empty() {
        store.upsert_files(workspace_id, &unbacked).await?;
    }

    // prune 的门槛：扫描完整 + 恢复没中断。两个条件都是"缺口可能不是删除"。
    let may_prune = read_errors == 0 && !state.restore_incomplete;
    if may_prune {
        outcome.deleted = store.prune_files(workspace_id, &active).await?;
    }

    let retryable: u32 = u32::try_from(
        outcome
            .unsaved
            .iter()
            .filter(|file| file.retryable())
            .count(),
    )
    .unwrap_or(u32::MAX);
    let permanent: u32 = u32::try_from(
        outcome
            .unsaved
            .iter()
            .filter(|file| !file.retryable())
            .count(),
    )
    .unwrap_or(u32::MAX);
    outcome.errors = retryable;
    outcome.oversized = permanent;

    let after = store.list_files(workspace_id).await?;
    outcome.total_size = after.iter().map(|row| row.size_bytes).sum();
    // 完整跑完（prune 没被跳过、没有可重试错误）才记"最近完整备份"。
    if may_prune && outcome.errors == 0 {
        store.mark_backed_up(workspace_id).await?;
    }
    Ok(outcome)
}

// ---------------------------------------------------------------- 状态

/// `backup-status` 的分类结果。
#[derive(Debug, Default)]
pub struct StatusOutcome {
    pub backed_up: Vec<String>,
    pub modified: Vec<String>,
    pub untracked: Vec<String>,
    pub total_backed_up_size: u64,
    pub restore_offered_at: Option<String>,
    pub restore_incomplete: bool,
    pub last_backed_up_at: Option<String>,
}

/// 把目录里的文件与清单对账，分成 backed_up / modified / untracked。
///
/// **只比 size + mtime，不读字节**：状态接口在每次文件列表刷新时被调用，
/// 哈希整棵树会把"看一眼"变成一次备份。
///
/// 目录整块不见 / 恢复选择还挂着 / 扫描读不了时，退回"清单即事实"：
/// 清单里每行都是 backed_up（这与 dsalpha 在沙箱停止时的行为一致）。
pub async fn status(
    workspace_id: WorkspaceId,
    root: &Path,
    store: &dyn WorkspaceFilesStore,
) -> Result<StatusOutcome, ApiError> {
    let manifest = store.list_files(workspace_id).await?;
    let state = store.backup_state(workspace_id).await?;
    let total: u64 = manifest.iter().map(|row| row.size_bytes).sum();
    let mirror = |manifest: &[WorkspaceFile], state: &WorkspaceBackupState| StatusOutcome {
        backed_up: manifest.iter().map(|row| row.path.clone()).collect(),
        modified: Vec::new(),
        untracked: Vec::new(),
        total_backed_up_size: total,
        restore_offered_at: state.restore_offered_at.clone(),
        restore_incomplete: state.restore_incomplete,
        last_backed_up_at: state.last_backed_up_at.clone(),
    };

    let root_is_dir = std::fs::metadata(root).is_ok_and(|metadata| metadata.is_dir());
    if !root_is_dir {
        return Ok(mirror(&manifest, &state));
    }
    if state.restore_offered_at.is_some() {
        return Ok(mirror(&manifest, &state));
    }
    let scan = scan_workspace(root, BackupLimits::unlimited());
    if scan.read_errors > 0 {
        return Ok(mirror(&manifest, &state));
    }

    let by_path: BTreeMap<&str, &WorkspaceFile> = manifest
        .iter()
        .map(|row| (row.path.as_str(), row))
        .collect();
    let mut outcome = StatusOutcome {
        total_backed_up_size: total,
        restore_offered_at: state.restore_offered_at,
        restore_incomplete: state.restore_incomplete,
        last_backed_up_at: state.last_backed_up_at,
        ..StatusOutcome::default()
    };
    for entry in scan.all_files() {
        match by_path.get(entry.path.as_str()) {
            Some(row)
                if row.backed_up
                    && row.size_bytes == entry.size_bytes
                    && row.mtime_ns == entry.mtime_ns =>
            {
                outcome.backed_up.push(entry.path.clone());
            }
            Some(_) => outcome.modified.push(entry.path.clone()),
            None => outcome.untracked.push(entry.path.clone()),
        }
    }
    Ok(outcome)
}

// ---------------------------------------------------------------- 恢复

/// 恢复失败的单个文件。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RestoreFailure {
    pub path: String,
    /// `path_invalid` / `blob_missing` / `not_backed_up` / `write_failed`。
    pub reason: &'static str,
}

/// 快照恢复的结果。
#[derive(Debug, Default)]
pub struct RestoreOutcome {
    pub restored: u64,
    pub failed: Vec<RestoreFailure>,
}

/// 把清单里的 blob 写回工作区根目录。
///
/// 成功的文件会刷新自己的清单 stamp（size/mtime 取写回后的真实值），
/// 这样紧接着的 `backup-status` 不会把它们报成 `modified`。
/// 有任何失败就置 `restore_incomplete = true`：下一次 sync 因此不 prune。
pub async fn restore_snapshot(
    workspace_id: WorkspaceId,
    root: &Path,
    store: &dyn WorkspaceFilesStore,
    blobs: &dyn BlobStore,
) -> Result<RestoreOutcome, ApiError> {
    // 恢复的前提是工作区根目录存在：它可能正是"整块没了"才走到这里。
    // 根路径由服务端算，不接受客户端传；建目录本身不涉及路径逃逸。
    if std::fs::create_dir_all(root).is_err() {
        return Err(ApiError::Internal("工作区根目录不可用".to_owned()));
    }
    let manifest = store.list_files(workspace_id).await?;
    let mut outcome = RestoreOutcome::default();
    let mut refreshed: Vec<NewWorkspaceFile> = Vec::new();
    // 同摘要只读一次：去重后的工作区里常见很多相同内容的小文件。
    let mut cache: HashMap<String, Option<Vec<u8>>> = HashMap::new();

    for row in &manifest {
        if !row.backed_up {
            outcome.failed.push(RestoreFailure {
                path: row.path.clone(),
                reason: "not_backed_up",
            });
            continue;
        }
        let Ok(relative) = normalize_relative(&row.path) else {
            outcome.failed.push(RestoreFailure {
                path: row.path.clone(),
                reason: "path_invalid",
            });
            continue;
        };
        if !cache.contains_key(&row.sha256) {
            let bytes = blobs.get(&row.sha256).await.map_err(|err| {
                tracing::warn!(%workspace_id, digest = %row.sha256, error = %err, "读备份 blob 失败");
                ApiError::Internal("备份存储不可用".to_owned())
            })?;
            cache.insert(row.sha256.clone(), bytes);
        }
        let Some(Some(bytes)) = cache.get(&row.sha256) else {
            outcome.failed.push(RestoreFailure {
                path: row.path.clone(),
                reason: "blob_missing",
            });
            continue;
        };
        match write_restored(root, &relative, bytes) {
            Ok(()) => {
                outcome.restored += 1;
                if let Some((size, mtime)) = stat_file(&root.join(&relative)) {
                    refreshed.push(NewWorkspaceFile {
                        path: relative,
                        size_bytes: size,
                        mtime_ns: mtime,
                        sha256: row.sha256.clone(),
                        backed_up: true,
                    });
                }
            }
            Err(err) => {
                tracing::warn!(
                    %workspace_id,
                    path = %row.path,
                    error = ?err,
                    "恢复写文件失败"
                );
                outcome.failed.push(RestoreFailure {
                    path: row.path.clone(),
                    reason: if err == PathError::Io {
                        "write_failed"
                    } else {
                        "path_invalid"
                    },
                });
            }
        }
    }

    if !refreshed.is_empty() {
        store.upsert_files(workspace_id, &refreshed).await?;
    }
    store
        .set_restore_incomplete(workspace_id, !outcome.failed.is_empty())
        .await?;
    Ok(outcome)
}

/// 消费恢复选择：返回 `false` = 这个工作区没有待选择的恢复（409）。
pub async fn take_restore_offer(
    workspace_id: WorkspaceId,
    store: &dyn WorkspaceFilesStore,
) -> Result<bool, ApiError> {
    Ok(store.take_restore_offer(workspace_id).await?)
}

/// 恢复选择执行失败（存储不可用 / 目录建不出来）：把标记放回去并标
/// `restore_incomplete`。
///
/// 标记在真正恢复之前就被原子消费掉了；失败后不放回去，用户重试会得到
/// 409，而清单与目录仍是错位状态。放回去让同一个选择可以再点一次。
pub async fn restore_failed(
    workspace_id: WorkspaceId,
    store: &dyn WorkspaceFilesStore,
) -> Result<(), ApiError> {
    store.set_restore_incomplete(workspace_id, true).await?;
    store.offer_restore(workspace_id).await?;
    Ok(())
}

/// `empty_folder`：只消费标记，清单保持原样；下一次 sync 会跟着空目录 prune
/// （这正是"备份跟着文件夹走"的语义）。
///
/// 目录本身要建出来（空的）：否则下一次备份又会把它读成"目录整块没了"，
/// 再次置恢复标记，选择就永远消费不掉。创建空目录也就是把工作区当作
/// "已经回来了，只是没有文件"。
pub async fn keep_empty_folder(
    workspace_id: WorkspaceId,
    root: &Path,
    store: &dyn WorkspaceFilesStore,
) -> Result<(), ApiError> {
    std::fs::create_dir_all(root)
        .map_err(|_| ApiError::Internal("工作区根目录不可用".to_owned()))?;
    store.set_restore_incomplete(workspace_id, false).await?;
    Ok(())
}

fn stat_file(path: &Path) -> Option<(u64, i64)> {
    let metadata = std::fs::metadata(path).ok()?;
    if !metadata.is_file() {
        return None;
    }
    Some((metadata.len(), mtime_ns(&metadata)))
}

// ---------------------------------------------------------------- 路径安全

/// 清单路径非法 / 不安全 / 写失败。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathError {
    /// 形状非法（空、绝对、`..`、NUL、反斜杠……）。
    Invalid,
    /// 路径上遇到符号链接或非目录成分（可能逃出工作区）。
    Unsafe,
    /// 文件系统操作失败。
    Io,
}

/// 校验并规范清单路径。
///
/// 只接受**相对**路径：拒绝空串、NUL、绝对路径、Windows 盘符 / 反斜杠、
/// `.` / `..` 成分。返回值用 `/` 连接，与清单的存储形状一致。
pub fn normalize_relative(raw: &str) -> Result<String, PathError> {
    if raw.is_empty()
        || raw.contains('\0')
        || raw.contains('\\')
        || raw.starts_with('/')
        || (raw.len() >= 2 && raw.as_bytes()[1] == b':')
    {
        return Err(PathError::Invalid);
    }
    let mut parts: Vec<&str> = Vec::new();
    for segment in raw.split('/') {
        if segment.is_empty() || segment == "." {
            continue;
        }
        if segment == ".." {
            return Err(PathError::Invalid);
        }
        parts.push(segment);
    }
    if parts.is_empty() {
        return Err(PathError::Invalid);
    }
    Ok(parts.join("/"))
}

/// 逐级创建目录，**拒绝任何符号链接成分**。
///
/// `create_dir_all` 会安静地跟着已有符号链接走：工作区里一个指向 `/etc` 的
/// 链接就能让恢复写到工作区外面。这里逐段检查：已存在且是符号链接 /
/// 不是目录 → 拒绝；不存在才 `create_dir`。
pub fn ensure_safe_dir(root: &Path, relative: &str) -> Result<PathBuf, PathError> {
    let mut current = root.to_path_buf();
    if relative.is_empty() {
        return Ok(current);
    }
    for segment in relative.split('/') {
        if normalize_relative(segment).as_deref() != Ok(segment) {
            return Err(PathError::Invalid);
        }
        current.push(segment);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => return Err(PathError::Unsafe),
            Ok(metadata) if !metadata.is_dir() => return Err(PathError::Unsafe),
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::NotFound => {
                std::fs::create_dir(&current).map_err(|_| PathError::Io)?;
            }
            Err(_) => return Err(PathError::Io),
        }
    }
    Ok(current)
}

/// 安全写一个恢复文件：父目录逐级校验、目标不能是符号链接、tmp + rename。
fn write_restored(root: &Path, relative: &str, bytes: &[u8]) -> Result<(), PathError> {
    let normalized = normalize_relative(relative)?;
    let (parent, name) = match normalized.rsplit_once('/') {
        Some((parent, name)) => (parent, name),
        None => ("", normalized.as_str()),
    };
    let dir = ensure_safe_dir(root, parent)?;
    let target = dir.join(name);
    match std::fs::symlink_metadata(&target) {
        Ok(metadata) if metadata.file_type().is_symlink() => return Err(PathError::Unsafe),
        Ok(metadata) if metadata.is_dir() => return Err(PathError::Unsafe),
        Ok(_) => {}
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(_) => return Err(PathError::Io),
    }
    let tmp = dir.join(format!(".{name}.{}.tmp", Uuid::now_v7()));
    if std::fs::write(&tmp, bytes).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return Err(PathError::Io);
    }
    if std::fs::rename(&tmp, &target).is_err() {
        let _ = std::fs::remove_file(&tmp);
        return Err(PathError::Io);
    }
    Ok(())
}

// ---------------------------------------------------------------- 响应体

/// `POST .../files/backup` 的响应（形状照 dsalpha `backup_workspace_files`）。
#[derive(Debug, Serialize)]
pub struct BackupResponse {
    pub workspace_id: WorkspaceId,
    pub synced: u64,
    pub skipped: u64,
    pub deleted: u64,
    pub errors: u32,
    pub oversized: u32,
    pub total_size: u64,
    pub max_file_bytes: Option<u64>,
    pub unsaved: Vec<UnsavedView>,
    pub unsaved_count: usize,
}

/// `unsaved` 列表里的一项（`path` / `reason` / `size`）。
#[derive(Debug, Serialize)]
pub struct UnsavedView {
    pub path: String,
    pub reason: &'static str,
    pub size: Option<u64>,
}

impl BackupResponse {
    #[must_use]
    pub fn new(workspace_id: WorkspaceId, outcome: SyncOutcome) -> Self {
        let unsaved: Vec<UnsavedView> = outcome
            .unsaved
            .iter()
            .take(UNSAVED_LISTED)
            .map(|file| UnsavedView {
                path: file.path.clone(),
                reason: file.reason,
                size: file.size_bytes,
            })
            .collect();
        Self {
            workspace_id,
            synced: outcome.synced,
            skipped: outcome.skipped,
            deleted: outcome.deleted,
            errors: outcome.errors,
            oversized: outcome.oversized,
            total_size: outcome.total_size,
            max_file_bytes: outcome.max_file_bytes,
            unsaved,
            unsaved_count: outcome.unsaved.len(),
        }
    }
}

/// 响应体里最多列多少个未备份文件。
const UNSAVED_LISTED: usize = 50;

/// `GET .../files/backup-status` 的响应。
#[derive(Debug, Serialize)]
pub struct BackupStatusResponse {
    pub workspace_id: WorkspaceId,
    pub backed_up: Vec<String>,
    pub modified: Vec<String>,
    pub untracked: Vec<String>,
    pub total_backed_up_size: u64,
    /// 非空 = 工作区目录整块不见了，等用户选 `restore-choice`。
    pub restore_offered_at: Option<String>,
    /// 上次快照恢复有文件没写回去。
    pub restore_incomplete: bool,
    /// 最近一次完整备份时间；从未完整备份过是 `null`。
    pub last_backed_up_at: Option<String>,
}

impl BackupStatusResponse {
    #[must_use]
    pub fn new(workspace_id: WorkspaceId, outcome: StatusOutcome) -> Self {
        Self {
            workspace_id,
            backed_up: outcome.backed_up,
            modified: outcome.modified,
            untracked: outcome.untracked,
            total_backed_up_size: outcome.total_backed_up_size,
            restore_offered_at: outcome.restore_offered_at,
            restore_incomplete: outcome.restore_incomplete,
            last_backed_up_at: outcome.last_backed_up_at,
        }
    }
}

/// `restore-choice` 的请求体：`{"choice": "empty_folder" | "snapshot"}`。
#[derive(Debug, Deserialize)]
pub struct RestoreChoiceBody {
    pub choice: RestoreChoice,
}

/// 两种恢复选择。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RestoreChoice {
    /// 保留空目录（只消费标记；下一次 sync 跟着目录 prune）。
    EmptyFolder,
    /// 把 blob 写回工作区。
    Snapshot,
}

impl RestoreChoice {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::EmptyFolder => "empty_folder",
            Self::Snapshot => "snapshot",
        }
    }
}

/// `POST .../files/restore-choice` 的响应。
///
/// dsalpha 回的是整个 workspace；本部署的恢复标记不在 `workspaces` 行上，
/// 回 workspace 反而看不到刚消费的标记，所以回选择结果本身（前端调用点
/// `web/src/pages/ChatAgent/utils/api/workspaces.ts:182` 只读 `choice` 的结果）。
#[derive(Debug, Serialize)]
pub struct RestoreChoiceResponse {
    pub workspace_id: WorkspaceId,
    pub choice: &'static str,
    pub restored: u64,
    pub failed: Vec<RestoreFailure>,
    pub restore_incomplete: bool,
    pub restore_offered_at: Option<String>,
}

impl RestoreChoiceResponse {
    #[must_use]
    pub fn new(workspace_id: WorkspaceId, choice: RestoreChoice, outcome: RestoreOutcome) -> Self {
        Self {
            workspace_id,
            choice: choice.as_str(),
            restore_incomplete: !outcome.failed.is_empty(),
            restored: outcome.restored,
            failed: outcome.failed,
            restore_offered_at: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use roostbot_store::{LocalBlobStore, MemoryWorkspaceFilesStore};

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().expect("临时目录")
    }

    fn write(root: &Path, relative: &str, bytes: &[u8]) {
        let path = root.join(relative);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn scan_skips_internal_dirs_symlinks_and_junk() {
        let root = tempdir();
        write(root.path(), "docs/a.md", b"a");
        write(root.path(), ".agents/user/prefs.md", b"internal");
        write(root.path(), ".roboroot/state", b"internal");
        write(root.path(), ".git/HEAD", b"ref");
        write(root.path(), "node_modules/x/index.js", b"dep");
        write(root.path(), "__pycache__/a.pyc", b"bytecode");
        write(root.path(), ".DS_Store", b"junk");
        #[cfg(unix)]
        std::os::unix::fs::symlink("/etc/passwd", root.path().join("escape")).unwrap();

        let scan = scan_workspace(root.path(), BackupLimits::unlimited());
        let paths: Vec<&str> = scan
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(paths, vec!["docs/a.md"]);
        assert!(scan.issues.is_empty());
        assert_eq!(scan.read_errors, 0);
    }

    #[test]
    fn scan_reports_oversized_files_separately() {
        let root = tempdir();
        write(root.path(), "small.txt", b"1234");
        write(root.path(), "big.bin", &[0_u8; 32]);

        let scan = scan_workspace(root.path(), BackupLimits::new(8));
        assert_eq!(
            scan.entries
                .iter()
                .map(|e| e.path.as_str())
                .collect::<Vec<_>>(),
            vec!["small.txt"]
        );
        assert_eq!(
            scan.oversized
                .iter()
                .map(|e| e.path.as_str())
                .collect::<Vec<_>>(),
            vec!["big.bin"]
        );
        assert_eq!(scan.all_files().count(), 2);
    }

    #[test]
    fn normalize_rejects_escapes_and_absolute_paths() {
        for bad in [
            "",
            ".",
            "..",
            "../etc/passwd",
            "docs/../../etc/passwd",
            "/etc/passwd",
            "\\windows\\system32",
            "C:/windows",
            "a\0b",
            "docs//../../x",
        ] {
            assert!(normalize_relative(bad).is_err(), "应拒绝 {bad:?}");
        }
        assert_eq!(normalize_relative("./docs//a.md").unwrap(), "docs/a.md");
    }

    #[cfg(unix)]
    #[test]
    fn ensure_safe_dir_rejects_symlinked_component() {
        let root = tempdir();
        let outside = tempdir();
        std::os::unix::fs::symlink(outside.path(), root.path().join("link")).unwrap();
        assert!(ensure_safe_dir(root.path(), "link/sub").is_err());
        // 正常路径可以逐级建出来。
        assert!(ensure_safe_dir(root.path(), "a/b").is_ok());
        assert!(root.path().join("a/b").is_dir());
    }

    #[tokio::test]
    async fn sync_is_incremental_and_dedupes_blobs() {
        let root = tempdir();
        let blobs_root = tempdir();
        let store = MemoryWorkspaceFilesStore::new();
        let blobs = LocalBlobStore::new(blobs_root.path());
        let workspace_id = WorkspaceId::now();
        write(root.path(), "a.txt", b"same bytes");
        write(root.path(), "b.txt", b"same bytes");

        let first = sync(
            workspace_id,
            root.path(),
            &store,
            &blobs,
            BackupLimits::unlimited(),
        )
        .await
        .unwrap();
        assert_eq!(first.synced, 2);
        assert_eq!(first.skipped, 0);
        assert_eq!(first.errors, 0);
        assert_eq!(first.oversized, 0);
        assert_eq!(first.total_size, 20);
        // 同内容只存一份 blob。
        let files: Vec<_> = std::fs::read_dir(blobs_root.path())
            .unwrap()
            .flat_map(|shard| std::fs::read_dir(shard.unwrap().path()).unwrap())
            .collect();
        assert_eq!(files.len(), 1, "两份相同内容只应有一个 blob");

        // 第二次：全部命中 size/mtime 快路径。
        let second = sync(
            workspace_id,
            root.path(),
            &store,
            &blobs,
            BackupLimits::unlimited(),
        )
        .await
        .unwrap();
        assert_eq!(second.synced, 0);
        assert_eq!(second.skipped, 2);
        assert_eq!(second.deleted, 0);

        // 改一个文件：只同步它，另一个仍 skip。
        write(root.path(), "a.txt", b"changed!");
        let third = sync(
            workspace_id,
            root.path(),
            &store,
            &blobs,
            BackupLimits::unlimited(),
        )
        .await
        .unwrap();
        assert_eq!(third.synced, 1);
        assert_eq!(third.skipped, 1);
        let listed = store.list_files(workspace_id).await.unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].size_bytes, 8);
    }

    #[tokio::test]
    async fn sync_reports_oversized_and_keeps_old_row() {
        let root = tempdir();
        let store = MemoryWorkspaceFilesStore::new();
        let blobs = LocalBlobStore::new(tempdir().path());
        let workspace_id = WorkspaceId::now();
        write(root.path(), "big.bin", b"0123456789");
        let unlimited = sync(
            workspace_id,
            root.path(),
            &store,
            &blobs,
            BackupLimits::unlimited(),
        )
        .await
        .unwrap();
        assert_eq!(unlimited.synced, 1);

        let limited = sync(
            workspace_id,
            root.path(),
            &store,
            &blobs,
            BackupLimits::new(4),
        )
        .await
        .unwrap();
        assert_eq!(limited.oversized, 1);
        assert_eq!(limited.synced, 0);
        assert_eq!(limited.unsaved[0].reason, "too_large");
        // 旧行还在（超限不等于用户删除）。
        assert_eq!(store.list_files(workspace_id).await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn sync_prunes_deleted_files() {
        let root = tempdir();
        let store = MemoryWorkspaceFilesStore::new();
        let blobs = LocalBlobStore::new(tempdir().path());
        let workspace_id = WorkspaceId::now();
        write(root.path(), "a.txt", b"a");
        write(root.path(), "b.txt", b"b");
        sync(
            workspace_id,
            root.path(),
            &store,
            &blobs,
            BackupLimits::unlimited(),
        )
        .await
        .unwrap();
        std::fs::remove_file(root.path().join("b.txt")).unwrap();
        let outcome = sync(
            workspace_id,
            root.path(),
            &store,
            &blobs,
            BackupLimits::unlimited(),
        )
        .await
        .unwrap();
        assert_eq!(outcome.deleted, 1);
        let listed = store.list_files(workspace_id).await.unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, "a.txt");
        // 完整备份后记了时间。
        assert!(
            store
                .backup_state(workspace_id)
                .await
                .unwrap()
                .last_backed_up_at
                .is_some()
        );
    }

    #[tokio::test]
    async fn missing_root_offers_restore_instead_of_pruning() {
        let root = tempdir();
        let store = MemoryWorkspaceFilesStore::new();
        let blobs = LocalBlobStore::new(tempdir().path());
        let workspace_id = WorkspaceId::now();
        write(root.path(), "a.txt", b"a");
        sync(
            workspace_id,
            root.path(),
            &store,
            &blobs,
            BackupLimits::unlimited(),
        )
        .await
        .unwrap();

        std::fs::remove_dir_all(root.path()).unwrap();
        let outcome = sync(
            workspace_id,
            root.path(),
            &store,
            &blobs,
            BackupLimits::unlimited(),
        )
        .await
        .unwrap();
        assert!(outcome.held);
        assert_eq!(outcome.deleted, 0);
        assert_eq!(store.list_files(workspace_id).await.unwrap().len(), 1);
        assert!(
            store
                .backup_state(workspace_id)
                .await
                .unwrap()
                .restore_offered_at
                .is_some()
        );
    }

    #[tokio::test]
    async fn restore_snapshot_writes_files_and_refreshes_stamps() {
        let root = tempdir();
        let store = MemoryWorkspaceFilesStore::new();
        let blobs = LocalBlobStore::new(tempdir().path());
        let workspace_id = WorkspaceId::now();
        write(root.path(), "docs/a.md", b"# a");
        write(root.path(), "b.txt", b"b");
        sync(
            workspace_id,
            root.path(),
            &store,
            &blobs,
            BackupLimits::unlimited(),
        )
        .await
        .unwrap();
        std::fs::remove_dir_all(root.path()).unwrap();

        let restored = restore_snapshot(workspace_id, root.path(), &store, &blobs)
            .await
            .unwrap();
        assert_eq!(restored.restored, 2);
        assert!(restored.failed.is_empty());
        assert_eq!(
            std::fs::read(root.path().join("docs/a.md")).unwrap(),
            b"# a"
        );
        assert_eq!(std::fs::read(root.path().join("b.txt")).unwrap(), b"b");

        let status = status(workspace_id, root.path(), &store).await.unwrap();
        assert_eq!(status.backed_up.len(), 2);
        assert!(status.modified.is_empty(), "恢复后不应再报 modified");
        assert!(!status.restore_incomplete);
    }

    #[tokio::test]
    async fn restore_reports_missing_blob_and_marks_incomplete() {
        let root = tempdir();
        let store = MemoryWorkspaceFilesStore::new();
        let blobs_root = tempdir();
        let blobs = LocalBlobStore::new(blobs_root.path());
        let workspace_id = WorkspaceId::now();
        write(root.path(), "a.txt", b"a");
        sync(
            workspace_id,
            root.path(),
            &store,
            &blobs,
            BackupLimits::unlimited(),
        )
        .await
        .unwrap();
        // 运维删掉 blob：恢复必须报出来，而不是写个空文件。
        std::fs::remove_dir_all(blobs_root.path()).unwrap();
        let restored = restore_snapshot(workspace_id, root.path(), &store, &blobs)
            .await
            .unwrap();
        assert_eq!(restored.restored, 0);
        assert_eq!(restored.failed[0].reason, "blob_missing");
        assert!(
            store
                .backup_state(workspace_id)
                .await
                .unwrap()
                .restore_incomplete
        );
    }

    #[tokio::test]
    async fn status_classifies_three_ways_by_size_and_mtime() {
        let root = tempdir();
        let store = MemoryWorkspaceFilesStore::new();
        let blobs = LocalBlobStore::new(tempdir().path());
        let workspace_id = WorkspaceId::now();
        write(root.path(), "unchanged.txt", b"same");
        write(root.path(), "changed.txt", b"before");
        sync(
            workspace_id,
            root.path(),
            &store,
            &blobs,
            BackupLimits::unlimited(),
        )
        .await
        .unwrap();

        write(root.path(), "changed.txt", b"after!");
        // 长度与改写前相同，分类只能靠 mtime。高并发时文件系统可能把两次写入
        // 记成同一个时间戳，这里把 mtime 拨到将来，保证这一支测的是时间而不是长度。
        let changed = std::fs::File::options()
            .write(true)
            .open(root.path().join("changed.txt"))
            .unwrap();
        changed
            .set_times(
                std::fs::FileTimes::new()
                    .set_modified(std::time::SystemTime::now() + std::time::Duration::from_secs(2)),
            )
            .unwrap();
        write(root.path(), "new.txt", b"new");
        let status = status(workspace_id, root.path(), &store).await.unwrap();
        assert_eq!(status.backed_up, vec!["unchanged.txt"]);
        assert_eq!(status.modified, vec!["changed.txt"]);
        assert_eq!(status.untracked, vec!["new.txt"]);
        assert!(status.total_backed_up_size >= 10);
    }

    #[tokio::test]
    async fn restore_offer_is_taken_only_once() {
        let store = MemoryWorkspaceFilesStore::new();
        let workspace_id = WorkspaceId::now();
        store.offer_restore(workspace_id).await.unwrap();
        assert!(take_restore_offer(workspace_id, &store).await.unwrap());
        assert!(!take_restore_offer(workspace_id, &store).await.unwrap());
        keep_empty_folder(workspace_id, tempdir().path(), &store)
            .await
            .unwrap();
        assert!(
            !store
                .backup_state(workspace_id)
                .await
                .unwrap()
                .restore_incomplete
        );
    }

    #[tokio::test]
    async fn sync_refuses_concurrent_scan() {
        let root = tempdir();
        let store = MemoryWorkspaceFilesStore::new();
        let blobs = LocalBlobStore::new(tempdir().path());
        let workspace_id = WorkspaceId::now();
        assert!(
            store
                .claim_backup_scan(workspace_id, "other", 600)
                .await
                .unwrap()
        );
        let error = sync(
            workspace_id,
            root.path(),
            &store,
            &blobs,
            BackupLimits::unlimited(),
        )
        .await
        .expect_err("并发的第二次同步应被拒");
        assert!(matches!(error, ApiError::Structured { .. }));
    }
}

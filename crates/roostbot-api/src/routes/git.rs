//! 工作区多仓库 git 视图（issue #333）。
//!
//! workspace 不是单一仓库，而是可能包含多个 git 仓库的目录。这里提供只读的
//! 仓库发现与 worktree diff 接口；`code-reviews` 仍只评审已提交的 base/head，
//! 本模块的 Changes/diff 不要求先提交。
//!
//! 安全边界与 ADR 0018 一致：所有路径 canonicalize 后必须落在 workspace 内；
//! git 命令逐项 argv、禁用 ext-diff/textconv/color/pager，输出有字节上限。
use std::collections::HashMap;
use std::path::{Component, Path as StdPath, PathBuf};
use std::process::Stdio;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::Method;
use axum::routing::get;
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::auth::Principal;
use crate::error::ApiError;
use crate::routes::workspaces::workspace_for;
use crate::routes::{Module, Route, route};
use crate::state::AppState;

pub const ROUTES: &[Route] = &[
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/repos",
        || get(list_repos),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/git/status",
        || get(git_status),
    ),
    route(
        Method::GET,
        "/api/v1/workspaces/{workspace_id}/git/diff",
        || get(git_diff),
    ),
];

#[must_use]
pub fn module() -> Module {
    Module::new(ROUTES)
}

const MAX_SCAN_DEPTH: usize = 4;
const MAX_SCAN_ENTRIES: usize = 5_000;
const MAX_REPOS: usize = 64;
const MAX_COMMAND_BYTES: usize = 4 * 1_048_576;
const MAX_PATCH_BYTES: usize = 1_048_576;
const MAX_FILES: usize = 200;
const MAX_STATUS_FILES: usize = 500;
const MAX_UNTRACKED_BYTES: u64 = 1_048_576;
const SKIP_DIRS: &[&str] = &["node_modules", "target", ".venv", "venv", ".git"];

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct RepoView {
    /// 相对 workspace 根目录的路径；workspace 根自身是仓库时为 `.`。
    pub path: String,
    pub name: String,
    pub branch: Option<String>,
    pub dirty: bool,
    pub changed_count: u32,
}

#[derive(Debug, Serialize)]
pub struct StatusFile {
    pub path: String,
    pub old_path: Option<String>,
    pub status: String,
    pub untracked: bool,
    pub additions: u32,
    pub deletions: u32,
    pub binary: bool,
}

#[derive(Debug, Serialize)]
pub struct GitStatusView {
    pub repo: String,
    pub branch: Option<String>,
    pub dirty: bool,
    pub files: Vec<StatusFile>,
    pub truncated: bool,
}

#[derive(Debug, Serialize)]
pub struct WorktreeDiffView {
    pub repo: String,
    pub path: String,
    pub old_path: Option<String>,
    pub status: String,
    pub binary: bool,
    pub additions: u32,
    pub deletions: u32,
    pub patch: String,
    pub truncated: bool,
}

#[derive(Debug, Serialize)]
pub struct DiffFile {
    pub path: String,
    pub old_path: Option<String>,
    pub status: String,
    pub old_blob_sha: Option<String>,
    pub new_blob_sha: Option<String>,
    pub additions: u32,
    pub deletions: u32,
    pub binary: bool,
    pub patch: String,
    pub truncated: bool,
}

#[derive(Debug, Deserialize, Default)]
pub struct RepoQuery {
    #[serde(default)]
    pub repo: Option<String>,
}

#[derive(Debug, Deserialize, Default)]
pub struct GitDiffQuery {
    #[serde(default)]
    pub repo: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub unified: Option<u32>,
}

async fn workspace_root(
    state: &AppState,
    principal: &Principal,
    raw: &str,
) -> Result<PathBuf, ApiError> {
    let ws = workspace_for(state, principal, raw).await?;
    Ok(PathBuf::from(ws.root_path))
}

fn required(value: Option<String>, field: &str) -> Result<String, ApiError> {
    value
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| ApiError::BadRequest(format!("缺少 {field}")))
}

/// GET /repos：发现 workspace 下的 git 仓库。
pub async fn list_repos(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw_ws): AxumPath<String>,
) -> Result<Json<Vec<RepoView>>, ApiError> {
    let root = workspace_root(&state, &principal, &raw_ws).await?;
    Ok(Json(discover_repos(&root).await?))
}

/// GET /git/status?repo=：当前 worktree 的文件级 status。
pub async fn git_status(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw_ws): AxumPath<String>,
    Query(query): Query<RepoQuery>,
) -> Result<Json<GitStatusView>, ApiError> {
    let root = workspace_root(&state, &principal, &raw_ws).await?;
    let raw = required(query.repo, "repo")?;
    let resolved = resolve_repo(&root, &raw).await?;
    let branch = resolved.repo.branch().await;
    let (files, truncated) = resolved.repo.status_files().await?;
    let dirty = !files.is_empty();
    Ok(Json(GitStatusView {
        repo: resolved.rel_path,
        branch,
        dirty,
        files,
        truncated,
    }))
}

/// GET /git/diff?repo=&path=：单个文件的 worktree unified diff（含未提交/未跟踪）。
pub async fn git_diff(
    State(state): State<AppState>,
    principal: Principal,
    AxumPath(raw_ws): AxumPath<String>,
    Query(query): Query<GitDiffQuery>,
) -> Result<Json<WorktreeDiffView>, ApiError> {
    let root = workspace_root(&state, &principal, &raw_ws).await?;
    let raw_repo = required(query.repo, "repo")?;
    let raw_path = required(query.path, "path")?;
    let resolved = resolve_repo(&root, &raw_repo).await?;
    let diff = resolved
        .repo
        .worktree_diff(
            &resolved.rel_path,
            &raw_path,
            query.unified.unwrap_or(3).clamp(0, 20),
        )
        .await?;
    Ok(Json(diff))
}

/// 发现 workspace 下的仓库。跳过依赖/构建目录与符号链接；嵌套仓库单独列出。
pub(crate) async fn discover_repos(root: &StdPath) -> Result<Vec<RepoView>, ApiError> {
    let root =
        std::fs::canonicalize(root).map_err(|_| ApiError::BadRequest("工作区不可读".to_owned()))?;
    let mut candidates = Vec::new();
    let mut visited = 0usize;
    scan_repos(&root, &root, 0, &mut candidates, &mut visited);
    candidates.sort();

    let mut repos = Vec::new();
    for path in candidates {
        let repo = GitRepo::new(path.clone());
        if !repo.valid_worktree(&root).await {
            continue;
        }
        let branch = repo.branch().await;
        let changed_count = repo.changed_count().await.unwrap_or(0);
        let rel = path.strip_prefix(&root).unwrap_or(StdPath::new(""));
        let display = if rel.as_os_str().is_empty() {
            ".".to_owned()
        } else {
            rel.to_string_lossy().replace('\\', "/")
        };
        let name = path
            .file_name()
            .map_or_else(|| display.clone(), |n| n.to_string_lossy().into_owned());
        repos.push(RepoView {
            path: display,
            name,
            branch,
            dirty: changed_count > 0,
            changed_count,
        });
    }
    repos.sort_unstable_by(|a, b| a.path.cmp(&b.path));
    Ok(repos)
}

fn scan_repos(
    dir: &StdPath,
    root: &StdPath,
    depth: usize,
    out: &mut Vec<PathBuf>,
    visited: &mut usize,
) {
    if depth > MAX_SCAN_DEPTH || out.len() >= MAX_REPOS || *visited >= MAX_SCAN_ENTRIES {
        return;
    }
    let Ok(dir) = std::fs::canonicalize(dir) else {
        return;
    };
    if !dir.starts_with(root) {
        return;
    }
    *visited += 1;
    if has_git_entry(&dir) {
        out.push(dir.clone());
        if out.len() >= MAX_REPOS {
            return;
        }
    }
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut children = Vec::new();
    for entry in entries.flatten() {
        if *visited >= MAX_SCAN_ENTRIES || out.len() >= MAX_REPOS {
            break;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() || !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name();
        if name.to_str().is_some_and(|name| SKIP_DIRS.contains(&name)) {
            continue;
        }
        children.push(entry.path());
    }
    children.sort();
    for child in children {
        scan_repos(&child, root, depth + 1, out, visited);
    }
}

fn has_git_entry(dir: &StdPath) -> bool {
    std::fs::symlink_metadata(dir.join(".git")).is_ok_and(|meta| !meta.file_type().is_symlink())
}

/// 同步校验旧 review 存储的 repo_path：canonicalize 后必须仍在 workspace 内。
pub(crate) fn checked_repo(root: &StdPath, raw: &str) -> Result<PathBuf, ApiError> {
    let raw = raw.trim();
    if raw.is_empty()
        || raw.starts_with('/')
        || raw.starts_with('\\')
        || raw.contains('\0')
        || StdPath::new(raw).components().any(|c| {
            matches!(
                c,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(ApiError::BadRequest("repo_path 非法".to_owned()));
    }
    let root =
        std::fs::canonicalize(root).map_err(|_| ApiError::BadRequest("工作区不可读".to_owned()))?;
    let path = std::fs::canonicalize(root.join(raw))
        .map_err(|_| ApiError::BadRequest("review 路径不可读".to_owned()))?;
    if !path.starts_with(&root) {
        return Err(ApiError::BadRequest("repo_path 越界".to_owned()));
    }
    Ok(path)
}

pub(crate) struct ResolvedRepo {
    pub repo: GitRepo,
    /// 规范化的相对路径（根仓库为 `.`）。
    pub rel_path: String,
}

/// 解析并校验 `repo` 参数：必须是 workspace 内的 git 工作树根目录。
pub(crate) async fn resolve_repo(root: &StdPath, raw: &str) -> Result<ResolvedRepo, ApiError> {
    let root =
        std::fs::canonicalize(root).map_err(|_| ApiError::BadRequest("工作区不可读".to_owned()))?;
    let raw = raw.trim();
    let rel_path = if raw == "." {
        ".".to_owned()
    } else {
        normalize_rel_path(raw)?
    };
    let join = if rel_path == "." {
        root.clone()
    } else {
        root.join(&rel_path)
    };
    let path = std::fs::canonicalize(join)
        .map_err(|_| ApiError::BadRequest("repo_path 不可读".to_owned()))?;
    if !path.starts_with(&root) {
        return Err(ApiError::BadRequest("repo_path 越界".to_owned()));
    }
    let repo = GitRepo::new(path);
    if !repo.valid_worktree(&root).await {
        return Err(ApiError::BadRequest(
            "repo_path 不是工作区内的 git 仓库根目录".to_owned(),
        ));
    }
    Ok(ResolvedRepo { repo, rel_path })
}

/// 规范化远端传入的文件相对路径：拒绝绝对路径、`..`、根/前缀与 NUL。
fn normalize_rel_path(raw: &str) -> Result<String, ApiError> {
    let raw = raw.trim();
    if raw.is_empty() || raw.contains('\0') || raw.starts_with('/') || raw.starts_with('\\') {
        return Err(ApiError::BadRequest("path 非法".to_owned()));
    }
    let path = StdPath::new(raw);
    if path.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    }) {
        return Err(ApiError::BadRequest("path 不能包含 ..".to_owned()));
    }
    let parts: Vec<String> = path
        .components()
        .filter_map(|c| match c {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        return Err(ApiError::BadRequest("path 非法".to_owned()));
    }
    Ok(parts.join("/"))
}

/// 校验请求路径不会经由符号链接逃出仓库根。
fn check_file_path(repo_root: &StdPath, rel: &str) -> Result<(), ApiError> {
    let root = std::fs::canonicalize(repo_root)
        .map_err(|_| ApiError::BadRequest("仓库不可读".to_owned()))?;
    let full = repo_root.join(rel);
    if let Ok(meta) = std::fs::symlink_metadata(&full) {
        if meta.is_dir() {
            return Err(ApiError::BadRequest("path 必须是文件".to_owned()));
        }
        let canonical = std::fs::canonicalize(&full)
            .map_err(|_| ApiError::BadRequest("path 不可读".to_owned()))?;
        if !canonical.starts_with(&root) {
            return Err(ApiError::BadRequest("path 越界".to_owned()));
        }
        if canonical.is_dir() {
            return Err(ApiError::BadRequest("path 必须是文件".to_owned()));
        }
    } else {
        // 已删除/尚未落盘的文件：检查最近一个存在的父目录。
        let mut current = full.parent();
        while let Some(parent) = current {
            if let Ok(canonical) = std::fs::canonicalize(parent) {
                if !canonical.starts_with(&root) {
                    return Err(ApiError::BadRequest("path 越界".to_owned()));
                }
                break;
            }
            current = parent.parent();
        }
    }
    Ok(())
}

pub(crate) fn truncate(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn patch_stats(patch: &str) -> (u32, u32) {
    let mut additions = 0;
    let mut deletions = 0;
    for line in patch.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            additions += 1;
        } else if line.starts_with('-') {
            deletions += 1;
        }
    }
    (additions, deletions)
}

fn kind_from_xy(x: char, y: char) -> &'static str {
    if x == '?' && y == '?' {
        return "untracked";
    }
    if x == '!' && y == '!' {
        return "ignored";
    }
    if x == 'U' || y == 'U' || (x == 'A' && y == 'A') || (x == 'D' && y == 'D') {
        return "conflicted";
    }
    if x == 'R' || y == 'R' {
        return "renamed";
    }
    if x == 'C' || y == 'C' {
        return "copied";
    }
    if x == 'A' || y == 'A' {
        return "added";
    }
    if x == 'D' || y == 'D' {
        return "deleted";
    }
    "modified"
}

#[derive(Debug, PartialEq, Eq)]
struct PorcelainEntry {
    x: char,
    y: char,
    path: String,
    old_path: Option<String>,
}

impl PorcelainEntry {
    fn kind(&self) -> &'static str {
        kind_from_xy(self.x, self.y)
    }
    fn untracked(&self) -> bool {
        self.x == '?' && self.y == '?'
    }
}

fn parse_porcelain_z(text: &str) -> Vec<PorcelainEntry> {
    let mut entries = Vec::new();
    let mut parts = text.split('\0');
    while let Some(record) = parts.next() {
        if record.is_empty() {
            continue;
        }
        let bytes = record.as_bytes();
        if bytes.len() < 4 || bytes[2] != b' ' {
            continue;
        }
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        let path = record.get(3..).unwrap_or_default().to_owned();
        let old_path = if x == 'R' || x == 'C' {
            parts
                .next()
                .filter(|old| !old.is_empty())
                .map(str::to_owned)
        } else {
            None
        };
        entries.push(PorcelainEntry {
            x,
            y,
            path,
            old_path,
        });
    }
    entries
}

fn parse_numstat_z(text: &str) -> HashMap<String, (u32, u32, bool)> {
    let mut stats = HashMap::new();
    let mut parts = text.split('\0').filter(|part| !part.is_empty());
    while let Some(record) = parts.next() {
        let mut fields = record.splitn(3, '\t');
        let additions = fields.next().unwrap_or_default();
        let deletions = fields.next().unwrap_or_default();
        let rest = fields.next().unwrap_or_default();
        let binary = additions == "-" || deletions == "-";
        let additions = additions.parse().unwrap_or(0);
        let deletions = deletions.parse().unwrap_or(0);
        if rest.is_empty() {
            // rename/copy: <add>\t<del>\t\0<old>\0<new>\0
            let _old = parts.next();
            if let Some(new) = parts.next().filter(|new| !new.is_empty()) {
                stats.insert(new.to_owned(), (additions, deletions, binary));
            }
        } else {
            stats.insert(rest.to_owned(), (additions, deletions, binary));
        }
    }
    stats
}

struct GitOutput {
    text: String,
    ok: bool,
    code: Option<i32>,
    truncated: bool,
}

pub(crate) struct GitRepo {
    path: PathBuf,
}

impl GitRepo {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    fn path(&self) -> &StdPath {
        &self.path
    }

    /// 有界执行 git：超过 `cap` 字节立即停止读取并终止子进程。
    async fn run(&self, args: &[&str], cap: usize) -> Result<GitOutput, ApiError> {
        let mut child = Command::new("git")
            .args(args)
            .current_dir(&self.path)
            // 只读、非交互、字面 pathspec；颜色/外部 diff 由参数再兜一层。
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_PAGER", "cat")
            .env("GIT_LITERAL_PATHSPECS", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| ApiError::Internal(format!("git 不可用: {e}")))?;
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| ApiError::Internal("git stdout 不可用".to_owned()))?;
        let mut bytes = Vec::new();
        // 堆分配：16 KiB 的栈缓冲会把所有 await 它的 future 撑到 clippy 的
        // large_futures 阈值之上。
        let mut buffer = vec![0u8; 16 * 1024];
        let mut truncated = false;
        loop {
            let read = stdout
                .read(&mut buffer[..])
                .await
                .map_err(|e| ApiError::Internal(format!("git 输出不可读: {e}")))?;
            if read == 0 {
                break;
            }
            let room = cap.saturating_sub(bytes.len());
            if read > room {
                bytes.extend_from_slice(&buffer[..room]);
                truncated = true;
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
        }
        let code = if truncated {
            drop(stdout);
            let _ = child.start_kill();
            let _ = child.wait().await;
            None
        } else {
            child
                .wait()
                .await
                .map_err(|e| ApiError::Internal(format!("git 等待失败: {e}")))?
                .code()
        };
        Ok(GitOutput {
            text: String::from_utf8_lossy(&bytes).into_owned(),
            ok: truncated || code == Some(0),
            code,
            truncated,
        })
    }

    async fn git(&self, args: &[&str]) -> Result<String, ApiError> {
        let out = self.run(args, MAX_COMMAND_BYTES).await?;
        if !out.ok {
            return Err(ApiError::BadRequest(format!("git {} 失败", args.join(" "))));
        }
        Ok(out.text.trim().to_owned())
    }

    /// 仓库根目录必须正好是自身，且 git dir 也在 workspace 内（子模块/内嵌仓库仍可）。
    async fn valid_worktree(&self, workspace_root: &StdPath) -> bool {
        let Ok(top) = self.git(&["rev-parse", "--show-toplevel"]).await else {
            return false;
        };
        let (Ok(top), Ok(here)) = (
            std::fs::canonicalize(top),
            std::fs::canonicalize(self.path()),
        ) else {
            return false;
        };
        if top != here {
            return false;
        }
        let Ok(git_dir) = self.git(&["rev-parse", "--absolute-git-dir"]).await else {
            return false;
        };
        std::fs::canonicalize(git_dir).is_ok_and(|dir| dir.starts_with(workspace_root))
    }

    pub async fn branch(&self) -> Option<String> {
        self.git(&["symbolic-ref", "--short", "-q", "HEAD"])
            .await
            .ok()
            .filter(|branch| !branch.is_empty())
    }

    async fn has_head(&self) -> bool {
        self.git(&["rev-parse", "--verify", "HEAD^{commit}"])
            .await
            .is_ok()
    }

    async fn porcelain(&self) -> Result<(Vec<PorcelainEntry>, bool), ApiError> {
        let out = self
            .run(
                &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
                MAX_COMMAND_BYTES,
            )
            .await?;
        if !out.ok {
            return Err(ApiError::BadRequest("git status 失败".to_owned()));
        }
        Ok((parse_porcelain_z(&out.text), out.truncated))
    }

    pub async fn changed_count(&self) -> Result<u32, ApiError> {
        let (entries, _) = self.porcelain().await?;
        Ok(entries.len() as u32)
    }

    pub async fn dirty(&self) -> Result<bool, ApiError> {
        Ok(self.changed_count().await? > 0)
    }

    pub async fn resolve(&self, rev: &str) -> Result<String, ApiError> {
        if rev.starts_with('-') {
            return Err(ApiError::BadRequest("rev 非法".to_owned()));
        }
        let sha = self
            .git(&["rev-parse", "--verify", &format!("{rev}^{{commit}}")])
            .await?;
        if sha.len() != 40 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(ApiError::BadRequest("rev 不是提交".to_owned()));
        }
        Ok(sha)
    }

    async fn numstat_map(&self, has_head: bool) -> HashMap<String, (u32, u32, bool)> {
        let mut args = vec![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--numstat",
            "-z",
        ];
        if has_head {
            args.push("HEAD");
        } else {
            args.push("--cached");
        }
        match self.run(&args, MAX_COMMAND_BYTES).await {
            Ok(out) if out.ok => parse_numstat_z(&out.text),
            _ => HashMap::new(),
        }
    }

    // 不引入 bytecount 依赖；文件大小已有上限。
    #[allow(clippy::naive_bytecount)]
    fn untracked_stats(&self, rel: &str) -> (u32, u32, bool) {
        let full = self.path.join(rel);
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            return (0, 0, false);
        };
        if !meta.is_file() || meta.len() > MAX_UNTRACKED_BYTES {
            return (0, 0, false);
        }
        let Ok(bytes) = std::fs::read(&full) else {
            return (0, 0, false);
        };
        if bytes.iter().take(8192).any(|byte| *byte == 0) {
            return (0, 0, true);
        }
        let mut additions = bytes.iter().filter(|byte| **byte == b'\n').count() as u32;
        if !bytes.is_empty() && !bytes.ends_with(b"\n") {
            additions += 1;
        }
        (additions, 0, false)
    }

    /// 当前 worktree 的文件级 status（含 staged + unstaged + untracked）。
    pub async fn status_files(&self) -> Result<(Vec<StatusFile>, bool), ApiError> {
        let (entries, mut truncated) = self.porcelain().await?;
        let numstat = self.numstat_map(self.has_head().await).await;
        let mut files = Vec::new();
        for entry in entries {
            if files.len() >= MAX_STATUS_FILES {
                truncated = true;
                break;
            }
            let untracked = entry.untracked();
            let (additions, deletions, binary) = if untracked {
                self.untracked_stats(&entry.path)
            } else {
                numstat.get(&entry.path).copied().unwrap_or((0, 0, false))
            };
            let status = entry.kind().to_owned();
            files.push(StatusFile {
                path: entry.path,
                old_path: entry.old_path,
                status,
                untracked,
                additions,
                deletions,
                binary,
            });
        }
        Ok((files, truncated))
    }

    /// 当前 worktree 的单文件 unified diff；未提交改动与 untracked 文件都可见。
    pub async fn worktree_diff(
        &self,
        repo: &str,
        raw_path: &str,
        unified: u32,
    ) -> Result<WorktreeDiffView, ApiError> {
        let rel = normalize_rel_path(raw_path)?;
        check_file_path(&self.path, &rel)?;
        let (entries, _) = self.porcelain().await?;
        let entry = entries.iter().find(|entry| entry.path == rel);
        let status = entry.map_or("modified", PorcelainEntry::kind);
        let untracked = entry.is_some_and(PorcelainEntry::untracked);
        let has_head = self.has_head().await;
        let unified = unified.clamp(0, 20);

        let exists = std::fs::symlink_metadata(self.path.join(&rel)).is_ok();
        let (patch, raw_truncated, ok) = if (status == "deleted" || !exists) && !has_head {
            (String::new(), false, true)
        } else {
            let no_index = untracked || !has_head;
            let mut args: Vec<String> = vec![
                "diff".to_owned(),
                "--no-ext-diff".to_owned(),
                "--no-textconv".to_owned(),
                "--no-color".to_owned(),
                "--find-renames".to_owned(),
                format!("--unified={unified}"),
            ];
            if no_index {
                args.push("--no-index".to_owned());
                args.push("--".to_owned());
                args.push("/dev/null".to_owned());
                args.push(rel.clone());
            } else {
                args.push("HEAD".to_owned());
                args.push("--".to_owned());
                args.push(rel.clone());
            }
            let refs: Vec<&str> = args.iter().map(String::as_str).collect();
            let out = self.run(&refs, MAX_PATCH_BYTES).await?;
            // `--no-index` 有差异时退出码为 1，这是正常结果。
            let ok = out.ok || (no_index && out.code == Some(1));
            (out.text, out.truncated, ok)
        };
        if !ok {
            return Err(ApiError::BadRequest(format!("git diff 失败: {rel}")));
        }
        let cut = raw_truncated || patch.len() > MAX_PATCH_BYTES;
        let patch = if cut {
            truncate(&patch, MAX_PATCH_BYTES)
        } else {
            patch
        };
        let binary = patch.starts_with("Binary files ")
            || patch.contains("\nBinary files ")
            || patch.contains("GIT binary patch");
        let (additions, deletions) = if binary { (0, 0) } else { patch_stats(&patch) };
        Ok(WorktreeDiffView {
            repo: repo.to_owned(),
            path: rel,
            old_path: entry.and_then(|entry| entry.old_path.clone()),
            status: status.to_owned(),
            binary,
            additions,
            deletions,
            patch,
            truncated: cut,
        })
    }

    /// 已提交范围（base..head）的完整 diff，供 review 详情使用（ADR 0018）。
    pub async fn diff(
        &self,
        base: &str,
        head: &str,
        filter: Option<&str>,
        unified: u32,
    ) -> Result<(Vec<DiffFile>, bool), ApiError> {
        let mut args = vec![
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--no-color",
            "--find-renames",
            "--name-status",
            "-z",
            base,
            head,
        ];
        if let Some(path) = filter {
            if path.contains("..") || StdPath::new(path).is_absolute() {
                return Err(ApiError::BadRequest("path 非法".to_owned()));
            }
            args.push("--");
            args.push(path);
        }
        let out = self.run(&args, MAX_COMMAND_BYTES).await?;
        if !out.ok {
            return Err(ApiError::BadRequest("git diff 失败".to_owned()));
        }
        let mut parts = out.text.split('\0').filter(|part| !part.is_empty());
        let mut files = Vec::new();
        let mut truncated = out.truncated;
        while let Some(status) = parts.next() {
            if files.len() >= MAX_FILES {
                truncated = true;
                break;
            }
            let old_path = if status.starts_with('R') || status.starts_with('C') {
                parts.next().map(str::to_owned)
            } else {
                None
            };
            let Some(path) = parts.next() else { break };
            let path = path.to_owned();
            let kind = status.chars().next().unwrap_or('M');
            let (patch, patch_truncated) = self.patch(base, head, &path, unified).await?;
            let binary = patch.starts_with("Binary files ") || patch.contains("\nBinary files ");
            let old_blob = if kind == 'A' {
                None
            } else {
                self.blob(base, old_path.as_deref().unwrap_or(&path))
                    .await
                    .ok()
            };
            let new_blob = if kind == 'D' {
                None
            } else {
                self.blob(head, &path).await.ok()
            };
            let (additions, deletions) = self.numstat(base, head, &path).await?;
            let cut = patch_truncated || patch.len() > MAX_PATCH_BYTES;
            truncated |= cut;
            files.push(DiffFile {
                path,
                old_path,
                status: match kind {
                    'A' => "added",
                    'D' => "deleted",
                    'R' => "renamed",
                    'C' => "copied",
                    _ => "modified",
                }
                .to_owned(),
                old_blob_sha: old_blob,
                new_blob_sha: new_blob,
                additions,
                deletions,
                binary,
                patch: if cut {
                    truncate(&patch, MAX_PATCH_BYTES)
                } else {
                    patch
                },
                truncated: cut,
            });
        }
        Ok((files, truncated))
    }

    async fn patch(
        &self,
        base: &str,
        head: &str,
        path: &str,
        unified: u32,
    ) -> Result<(String, bool), ApiError> {
        let out = self
            .run(
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--find-renames",
                    &format!("--unified={unified}"),
                    base,
                    head,
                    "--",
                    path,
                ],
                MAX_PATCH_BYTES,
            )
            .await?;
        if !out.ok {
            return Err(ApiError::BadRequest("git diff 失败".to_owned()));
        }
        Ok((out.text, out.truncated))
    }

    async fn blob(&self, commit: &str, path: &str) -> Result<String, ApiError> {
        self.git(&["rev-parse", "--verify", &format!("{commit}:{path}")])
            .await
    }

    async fn numstat(&self, base: &str, head: &str, path: &str) -> Result<(u32, u32), ApiError> {
        let out = self
            .git(&[
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--no-color",
                "--numstat",
                base,
                head,
                "--",
                path,
            ])
            .await?;
        let Some(line) = out.lines().next() else {
            return Ok((0, 0));
        };
        let mut fields = line.split('\t');
        Ok((
            fields.next().and_then(|v| v.parse().ok()).unwrap_or(0),
            fields.next().and_then(|v| v.parse().ok()).unwrap_or(0),
        ))
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::similar_names)]

    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn run_git(dir: &StdPath, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .output()
            .expect("git 可执行");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    fn init_repo(dir: &StdPath) {
        fs::create_dir_all(dir).expect("mkdir");
        run_git(dir, &["init", "-q"]);
        run_git(dir, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    }

    fn commit_all(dir: &StdPath, message: &str) {
        run_git(dir, &["add", "-A"]);
        run_git(dir, &["commit", "-q", "-m", message]);
    }

    #[tokio::test]
    async fn discovers_repos_and_skips_dependency_dirs() {
        let tmp = TempDir::new().expect("临时目录");
        let root = tmp.path();
        init_repo(&root.join("repo-a"));
        init_repo(&root.join("repo-b"));
        init_repo(&root.join("outer/inner"));
        init_repo(&root.join("node_modules/pkg"));
        fs::create_dir_all(root.join("data")).expect("mkdir");
        fs::write(root.join("repo-a/a.txt"), "hello\n").expect("write");

        let repos = discover_repos(root).await.expect("discover");
        let paths: Vec<&str> = repos.iter().map(|repo| repo.path.as_str()).collect();
        assert_eq!(paths, vec!["outer/inner", "repo-a", "repo-b"]);

        let repo_a = repos
            .iter()
            .find(|repo| repo.path == "repo-a")
            .expect("repo-a");
        assert_eq!(repo_a.name, "repo-a");
        assert_eq!(repo_a.branch.as_deref(), Some("main"));
        assert!(repo_a.dirty);
        assert_eq!(repo_a.changed_count, 1);

        let repo_b = repos
            .iter()
            .find(|repo| repo.path == "repo-b")
            .expect("repo-b");
        assert!(!repo_b.dirty);
        assert_eq!(repo_b.changed_count, 0);
    }

    #[tokio::test]
    async fn nested_repo_inside_repo_is_listed_separately() {
        let tmp = TempDir::new().expect("临时目录");
        let root = tmp.path();
        init_repo(&root.join("repo-a"));
        init_repo(&root.join("repo-a/vendor/dep"));

        let repos = discover_repos(root).await.expect("discover");
        let paths: Vec<&str> = repos.iter().map(|repo| repo.path.as_str()).collect();
        assert!(paths.contains(&"repo-a"));
        assert!(paths.contains(&"repo-a/vendor/dep"));
    }

    #[tokio::test]
    async fn status_reports_additions_deletions_and_untracked() {
        let tmp = TempDir::new().expect("临时目录");
        let root = tmp.path();
        let work = root.join("repo");
        init_repo(&work);
        fs::write(work.join("a.txt"), "one\n").expect("write");
        commit_all(&work, "init");

        fs::write(work.join("a.txt"), "one\ntwo\n").expect("write");
        fs::write(work.join("b.txt"), "hello\n").expect("write");

        let resolved = resolve_repo(root, "repo").await.expect("resolve");
        let (files, truncated) = resolved.repo.status_files().await.expect("status");
        assert!(!truncated);
        assert_eq!(files.len(), 2);

        let a = files
            .iter()
            .find(|file| file.path == "a.txt")
            .expect("a.txt");
        assert_eq!(a.status, "modified");
        assert_eq!((a.additions, a.deletions), (1, 0));
        assert!(!a.untracked);

        let b = files
            .iter()
            .find(|file| file.path == "b.txt")
            .expect("b.txt");
        assert_eq!(b.status, "untracked");
        assert!(b.untracked);
        assert_eq!((b.additions, b.deletions), (1, 0));
    }

    #[tokio::test]
    async fn worktree_diff_sees_uncommitted_and_untracked_without_base_ref() {
        let tmp = TempDir::new().expect("临时目录");
        let root = tmp.path();
        let work = root.join("repo");
        init_repo(&work);
        fs::write(work.join("a.txt"), "one\n").expect("write");
        commit_all(&work, "init");

        fs::write(work.join("a.txt"), "one\ntwo\n").expect("write");
        fs::write(work.join("b.txt"), "hello\n").expect("write");

        let resolved = resolve_repo(root, "repo").await.expect("resolve");
        let modified = resolved
            .repo
            .worktree_diff("repo", "a.txt", 3)
            .await
            .expect("diff a");
        assert_eq!(modified.status, "modified");
        assert!(modified.patch.contains("+two"));
        assert_eq!((modified.additions, modified.deletions), (1, 0));
        assert!(!modified.truncated);

        let untracked = resolved
            .repo
            .worktree_diff("repo", "b.txt", 3)
            .await
            .expect("diff b");
        assert_eq!(untracked.status, "untracked");
        assert!(untracked.patch.contains("+hello"));
        assert_eq!(untracked.additions, 1);
    }

    #[tokio::test]
    async fn diff_and_status_do_not_leak_across_repos() {
        let tmp = TempDir::new().expect("临时目录");
        let root = tmp.path();
        init_repo(&root.join("repo-a"));
        init_repo(&root.join("repo-b"));
        fs::write(root.join("repo-a/a.txt"), "a\n").expect("write");
        commit_all(&root.join("repo-a"), "a");
        fs::write(root.join("repo-b/b.txt"), "b\n").expect("write");
        commit_all(&root.join("repo-b"), "b");

        fs::write(root.join("repo-a/a.txt"), "a changed\n").expect("write");

        let repo_a = resolve_repo(root, "repo-a").await.expect("repo-a");
        let repo_b = resolve_repo(root, "repo-b").await.expect("repo-b");
        let (files_a, _) = repo_a.repo.status_files().await.expect("status a");
        let (files_b, _) = repo_b.repo.status_files().await.expect("status b");
        assert_eq!(files_a.len(), 1);
        assert_eq!(files_a[0].path, "a.txt");
        assert!(files_b.is_empty());

        let diff_b = repo_b
            .repo
            .worktree_diff("repo-b", "a.txt", 3)
            .await
            .expect("diff b");
        // repo-b 没有 a.txt，git 会报错或给空 patch；关键是不能读到 repo-a 的内容。
        assert!(!diff_b.patch.contains("a changed"));
    }

    #[tokio::test]
    async fn non_git_directory_is_empty_and_rejected_as_repo() {
        let tmp = TempDir::new().expect("临时目录");
        let root = tmp.path();
        fs::create_dir_all(root.join("data")).expect("mkdir");
        fs::write(root.join("notes.md"), "hi\n").expect("write");

        let repos = discover_repos(root).await.expect("discover");
        assert!(repos.is_empty());
        assert!(resolve_repo(root, "data").await.is_err());
    }

    #[tokio::test]
    async fn repo_and_file_paths_cannot_escape_workspace() {
        let tmp = TempDir::new().expect("临时目录");
        let root = tmp.path();
        init_repo(&root.join("repo"));
        assert!(resolve_repo(root, "../etc").await.is_err());
        assert!(normalize_rel_path("../secret").is_err());
        assert!(normalize_rel_path("/etc/passwd").is_err());
    }

    #[test]
    fn parses_porcelain_renames_and_untracked() {
        let entries = parse_porcelain_z("R  new.txt\0old.txt\0?? u.txt\0 M a.txt\0");
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].kind(), "renamed");
        assert_eq!(entries[0].path, "new.txt");
        assert_eq!(entries[0].old_path.as_deref(), Some("old.txt"));
        assert!(entries[1].untracked());
        assert_eq!(entries[2].kind(), "modified");
    }

    #[test]
    fn parses_numstat_with_renames_and_binary() {
        let stats = parse_numstat_z(concat!("1\t2\ta.txt\0-\t-\tb.bin\0", "3\t0\t\0old\0new\0"));
        assert_eq!(stats.get("a.txt"), Some(&(1, 2, false)));
        assert_eq!(stats.get("b.bin"), Some(&(0, 0, true)));
        assert_eq!(stats.get("new"), Some(&(3, 0, false)));
    }
}

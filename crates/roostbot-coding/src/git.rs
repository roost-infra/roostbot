//! Coding 写闭环的本地 git 操作（issue #340）：clone / worktree / commit / push /
//! 清理 / 状态。
//!
//! 安全边界和 `routes/git.rs`（ADR 0018）一致，只是多了写命令：
//!
//! - **逐项 argv**：所有参数都是单独一项，绝不经 shell；
//! - **只认工作区**：worktree / repo 路径 canonicalize 后必须落在 workspace 内，
//!   且 commit / push 只接受 `.roostbot/worktrees/` 下的任务工作树；
//! - **禁用外部执行面**：`core.hooksPath=/dev/null`、`core.fsmonitor=false`、
//!   `--no-verify`、`--no-ext-diff` / `--no-textconv`，子进程环境清空后只保留
//!   最小变量（不继承 `GIT_*` / `LD_*`）；
//! - **token 不进 argv / 配置文件**：HTTPS 凭据经 `GIT_CONFIG_KEY_0=http.extraHeader`
//!   注入，错误输出里再按 token 与 base64 双重脱敏；
//! - **输出有界**：stdout / stderr 各自限制 64 KiB；
//! - **不 force push**：refspec 固定 `HEAD:refs/heads/<branch>`，拒绝 main / master。

use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::{CodingError, RepoSlug};

/// 部署配置：git（smart HTTP）上游基地址。默认 github.com；契约测试指向本地裸仓库。
pub const GIT_BASE_URL_ENV: &str = "ROOSTBOT_GITHUB_GIT_BASE_URL";
/// 默认 GitHub.com git 地址。
pub const DEFAULT_GIT_BASE_URL: &str = "https://github.com";

/// 单条 git 命令的 stdout / stderr 上限。
const MAX_OUTPUT_BYTES: usize = 64 * 1024;
/// 单条 git 命令的总时限：clone / push 可以慢，但不能无限占住 blocking worker。
const GIT_TIMEOUT: Duration = Duration::from_secs(300);
/// 等待子进程退出时的轮询间隔。
const GIT_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// commit message 上限（字符）。
const MAX_COMMIT_MESSAGE_CHARS: usize = 10_000;
/// 任务工作树 / agent 分支前缀。
const AGENT_BRANCH_PREFIX: &str = "roostbot/";
const MANAGED_DIR: &str = ".roostbot";
const WORKTREES_DIR: &str = "worktrees";

/// clone 结果。`path` 是宿主绝对路径；`relative_path` 相对 workspace 根。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CloneResult {
    pub path: String,
    pub relative_path: String,
    pub branch: Option<String>,
}

/// 新建 worktree 的结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorktreeResult {
    pub path: String,
    pub relative_path: String,
    pub branch: String,
    pub base_ref: String,
}

/// commit 的结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommitResult {
    pub commit: String,
    pub branch: String,
}

/// push 的结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PushResult {
    pub branch: String,
    pub remote: String,
}

/// 清理结果。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CleanupResult {
    pub worktree_removed: bool,
    pub branch_deleted: bool,
}

/// 一个 worktree 的只读视图（`path` 相对 workspace 根）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WorktreeInfo {
    pub path: String,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub managed: bool,
}

/// 仓库 clone 与任务工作树的当前状态。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RepoStatus {
    pub cloned: bool,
    pub repo_path: Option<String>,
    pub branch: Option<String>,
    pub worktrees: Vec<WorktreeInfo>,
}

/// clone 用的 git 客户端。PAT / GitHub App 安装 token 都经 [`crate::GitHubTokenProvider`]
/// 取到后传进来，本类型不持有凭据。
#[derive(Debug, Clone)]
pub struct GitWorkspace {
    base_url: String,
}

impl Default for GitWorkspace {
    fn default() -> Self {
        Self::from_env()
    }
}

impl GitWorkspace {
    #[must_use]
    pub fn new(base_url: impl Into<String>) -> Self {
        let raw = base_url.into();
        let trimmed = raw.trim().trim_end_matches('/').trim();
        Self {
            base_url: if trimmed.is_empty() {
                DEFAULT_GIT_BASE_URL.to_owned()
            } else {
                trimmed.to_owned()
            },
        }
    }

    /// 从 `ROOSTBOT_GITHUB_GIT_BASE_URL` 读取；未配置时是 github.com。
    #[must_use]
    pub fn from_env() -> Self {
        Self::new(Self::from_env_base_url())
    }

    /// 只读取并规范化基地址（`AppState` 需要在非 `GitWorkspace` 形态下携带它）。
    #[must_use]
    pub fn from_env_base_url() -> String {
        let base = std::env::var(GIT_BASE_URL_ENV)
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_GIT_BASE_URL.to_owned());
        Self::new(base).base_url
    }

    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// `owner/repo` 在本部署 git 上游的 clone 地址。
    #[must_use]
    pub fn repo_url(&self, repo: &RepoSlug) -> String {
        format!("{}/{}/{}.git", self.base_url, repo.owner(), repo.name())
    }

    /// clone `owner/repo` 到 `<workspace>/repos/<owner>/<repo>`。
    ///
    /// 目标已存在（不论空不空）一律拒绝，避免覆盖 agent 的工作。目录用
    /// `create_dir` **原子抢占**：并发 clone 只有一个请求能创建目标，失败方直接
    /// 409，绝不会在失败清理时删掉另一个请求的 clone 结果。
    ///
    /// `--no-recurse-submodules` 保证不会拉取子模块（子模块是额外的代码执行面）。
    pub fn clone_repo(
        &self,
        workspace_root: &Path,
        repo: &RepoSlug,
        token: &str,
    ) -> Result<CloneResult, CodingError> {
        if token.trim().is_empty() {
            return Err(CodingError::Unauthorized);
        }
        let root = canonical_root(workspace_root)?;
        let url = self.repo_url(repo);
        let credential = credential_for(&url, token)?;
        let parent = root.join("repos").join(repo.owner());
        create_dir_all_within(&root, &parent)?;
        // `repos/` 可能是用户放的符号链接；canonicalize 后再落到根内。
        let parent = std::fs::canonicalize(&parent)
            .map_err(|_| CodingError::Unavailable("工作区仓库目录不可用".to_owned()))?;
        if !parent.starts_with(&root) {
            return Err(CodingError::InvalidRequest(
                "仓库目录必须落在工作区内".to_owned(),
            ));
        }
        let dest = parent.join(repo.name());
        match std::fs::create_dir(&dest) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(CodingError::Conflict(format!(
                    "{} 已存在，拒绝覆盖",
                    dest.display()
                )));
            }
            Err(_) => {
                return Err(CodingError::Unavailable("无法创建仓库目录".to_owned()));
            }
        }

        let dest_arg = dest.to_string_lossy().into_owned();
        let output = match run_git(
            &root,
            &["clone", "--no-recurse-submodules", "--", &url, &dest_arg],
            credential,
            MAX_OUTPUT_BYTES,
        ) {
            Ok(output) => output,
            Err(err) => {
                // 目标是本请求用 create_dir 独占创建的，失败清理不会误伤并发请求。
                let _ = std::fs::remove_dir_all(&dest);
                return Err(err);
            }
        };
        if !output.success {
            let _ = std::fs::remove_dir_all(&dest);
            return Err(git_failure("git clone 失败", &output));
        }
        let dest = std::fs::canonicalize(&dest)
            .map_err(|_| CodingError::Unavailable("clone 后的目录不可用".to_owned()))?;
        if !dest.starts_with(&root) {
            let _ = std::fs::remove_dir_all(&dest);
            return Err(CodingError::InvalidRequest(
                "clone 目标越出工作区".to_owned(),
            ));
        }
        let branch = symbolic_branch(&dest)?;
        Ok(CloneResult {
            relative_path: relative_to(&root, &dest),
            path: dest.to_string_lossy().into_owned(),
            branch,
        })
    }
}

/// 为任务建独立 branch + worktree：`roostbot/<task>/<short-id>`，
/// 路径 `<repo>/.roostbot/worktrees/<branch>`。
///
/// `base_ref` 缺省用 `HEAD`（clone 后的默认分支）；显式 ref 会先解析成 commit，
/// 避免把用户输入直接当 revision 表达式。`branch` 可由调用方指定，但必须以
/// `roostbot/` 开头。
pub fn create_worktree(
    workspace_root: &Path,
    repo: &RepoSlug,
    task_id: &str,
    base_ref: Option<&str>,
    branch: Option<&str>,
) -> Result<WorktreeResult, CodingError> {
    let root = canonical_root(workspace_root)?;
    let repo_path = repo_dir(&root, repo)?;
    validate_task_id(task_id)?;

    let base_ref = base_ref.map(str::trim).filter(|v| !v.is_empty());
    let base_ref = base_ref.unwrap_or("HEAD");
    validate_branch_name(base_ref)?;

    let branch = match branch {
        Some(branch) => branch.trim().to_owned(),
        None => generated_branch(task_id),
    };
    // 生成的分支名也要过同一套 ref 规则：`build..docs` 这类 task_id 会在分支里
    // 留下 `..`，必须在这里返回 400，而不是把 git 的失败伪装成上游故障。
    ensure_agent_branch(&branch)?;

    let resolved = run_git(
        &repo_path,
        &["rev-parse", "--verify", &format!("{base_ref}^{{commit}}")],
        None,
        MAX_OUTPUT_BYTES,
    )?;
    if !resolved.success {
        return Err(CodingError::InvalidRequest(format!(
            "base_ref `{base_ref}` 不是可解析的提交"
        )));
    }
    let base_sha = resolved.stdout.trim().to_owned();
    if base_sha.is_empty() {
        return Err(CodingError::InvalidRequest(
            "base_ref 解析为空提交".to_owned(),
        ));
    }

    let worktree_path = repo_path
        .join(MANAGED_DIR)
        .join(WORKTREES_DIR)
        .join(&branch);
    if let Some(parent) = worktree_path.parent() {
        // 逐级确认每个已存在的祖先仍在工作区内再创建缺失目录；仓库内容可以把
        // `.roostbot` 做成指向仓库外的符号链接，不能经由它越界建目录。
        create_dir_all_within(&root, parent)?;
        let parent = std::fs::canonicalize(parent)
            .map_err(|_| CodingError::Unavailable("worktree 目录不可用".to_owned()))?;
        if !parent.starts_with(&repo_path) {
            return Err(CodingError::InvalidRequest(
                "worktree 目录必须落在仓库内".to_owned(),
            ));
        }
    }
    if worktree_path.exists() {
        return Err(CodingError::Conflict(format!(
            "worktree {} 已存在",
            worktree_path.display()
        )));
    }

    let path_arg = worktree_path.to_string_lossy().into_owned();
    let output = run_git(
        &repo_path,
        &["worktree", "add", "-b", &branch, &path_arg, &base_sha],
        None,
        MAX_OUTPUT_BYTES,
    )?;
    if !output.success {
        return Err(git_failure("git worktree add 失败", &output));
    }
    let worktree_path = std::fs::canonicalize(&worktree_path)
        .map_err(|_| CodingError::Unavailable("worktree 目录不可用".to_owned()))?;
    if !worktree_path.starts_with(&root) {
        let _ = run_git(
            &repo_path,
            &["worktree", "remove", "--force", &path_arg],
            None,
            MAX_OUTPUT_BYTES,
        );
        return Err(CodingError::InvalidRequest(
            "worktree 越出工作区".to_owned(),
        ));
    }
    Ok(WorktreeResult {
        relative_path: relative_to(&root, &worktree_path),
        path: worktree_path.to_string_lossy().into_owned(),
        branch,
        base_ref: base_ref.to_owned(),
    })
}

/// 在任务 worktree 内提交。
///
/// 显式 `paths` 时用 `git add -- <paths>` 暂存，再用 `git commit -- <paths>`
/// **只提交这些路径**：已暂存的其他文件会留在暂存区，不会被顺手带走。省略
/// `paths` 才表示提交全部改动。空提交直接拒绝，让调用方能安全重试。
pub fn commit(
    workspace_root: &Path,
    repo: &RepoSlug,
    worktree: &str,
    message: &str,
    paths: Option<&[String]>,
) -> Result<CommitResult, CodingError> {
    let root = canonical_root(workspace_root)?;
    let worktree = resolve_worktree(&root, repo, worktree)?;
    let message = message.trim();
    if message.is_empty() {
        return Err(CodingError::InvalidRequest(
            "commit message 不能为空".to_owned(),
        ));
    }
    if message.chars().count() > MAX_COMMIT_MESSAGE_CHARS {
        return Err(CodingError::InvalidRequest(format!(
            "commit message 不能超过 {MAX_COMMIT_MESSAGE_CHARS} 字符"
        )));
    }
    let branch = symbolic_branch(&worktree)?
        .ok_or_else(|| CodingError::InvalidRequest("worktree 处于 detached HEAD".to_owned()))?;
    ensure_agent_branch(&branch)?;

    match paths {
        Some([]) => {
            return Err(CodingError::InvalidRequest(
                "paths 为空数组；省略该字段才表示提交全部改动".to_owned(),
            ));
        }
        Some(paths) => {
            for path in paths {
                validate_pathspec(path)?;
            }
            let mut args = vec!["add", "--"];
            args.extend(paths.iter().map(String::as_str));
            let output = run_git(&worktree, &args, None, MAX_OUTPUT_BYTES)?;
            if !output.success {
                return Err(git_failure("git add 失败", &output));
            }
            // 只对显式路径做空检查，别的已暂存改动不参与本次提交。
            let mut diff = vec![
                "diff",
                "--cached",
                "--quiet",
                "--no-ext-diff",
                "--no-textconv",
                "--",
            ];
            diff.extend(paths.iter().map(String::as_str));
            let staged = run_git(&worktree, &diff, None, MAX_OUTPUT_BYTES)?;
            if staged.success {
                return Err(CodingError::InvalidRequest("没有可提交的改动".to_owned()));
            }
            if staged.code != Some(1) {
                return Err(git_failure("git diff --cached 失败", &staged));
            }
            // `git commit -- <paths>` 是 --only 语义：不带上暂存区里的其他文件。
            let mut args = vec!["commit", "--no-verify", "-m", message, "--"];
            args.extend(paths.iter().map(String::as_str));
            let output = run_git(&worktree, &args, None, MAX_OUTPUT_BYTES)?;
            if !output.success {
                return Err(git_failure("git commit 失败", &output));
            }
        }
        None => {
            let output = run_git(&worktree, &["add", "-A", "--", "."], None, MAX_OUTPUT_BYTES)?;
            if !output.success {
                return Err(git_failure("git add 失败", &output));
            }
            // --quiet：有差异时退出码 1，没有差异时 0。别把 git 的 1 当故障。
            let staged = run_git(
                &worktree,
                &[
                    "diff",
                    "--cached",
                    "--quiet",
                    "--no-ext-diff",
                    "--no-textconv",
                ],
                None,
                MAX_OUTPUT_BYTES,
            )?;
            if staged.success {
                return Err(CodingError::InvalidRequest("没有可提交的改动".to_owned()));
            }
            if staged.code != Some(1) {
                return Err(git_failure("git diff --cached 失败", &staged));
            }
            let output = run_git(
                &worktree,
                &["commit", "--no-verify", "-m", message],
                None,
                MAX_OUTPUT_BYTES,
            )?;
            if !output.success {
                return Err(git_failure("git commit 失败", &output));
            }
        }
    }

    let head = run_git(&worktree, &["rev-parse", "HEAD"], None, MAX_OUTPUT_BYTES)?;
    if !head.success {
        return Err(git_failure("读取 commit 失败", &head));
    }
    Ok(CommitResult {
        commit: head.stdout.trim().to_owned(),
        branch,
    })
}

impl GitWorkspace {
    /// push 当前 worktree 的 HEAD 到 `origin` 的同名分支。
    ///
    /// 只允许 `roostbot/` 前缀，main / master 一律拒绝；不提供 force 选项。
    ///
    /// `origin` 必须正好是本部署 git 上游里的 `<owner>/<repo>.git`：远程地址
    /// 存在工作区文件里，agent 可以改它；不校验就等于把工作区 token 和代码发到
    /// 任意主机。凭据也只注入给 HTTPS 的该地址（`http.<url>.extraHeader`）。
    pub fn push(
        &self,
        workspace_root: &Path,
        repo: &RepoSlug,
        worktree: &str,
        token: &str,
    ) -> Result<PushResult, CodingError> {
        if token.trim().is_empty() {
            return Err(CodingError::Unauthorized);
        }
        let root = canonical_root(workspace_root)?;
        let worktree = resolve_worktree(&root, repo, worktree)?;
        let branch = symbolic_branch(&worktree)?
            .ok_or_else(|| CodingError::InvalidRequest("worktree 处于 detached HEAD".to_owned()))?;
        ensure_push_branch(&branch)?;

        let origin = run_git(
            &worktree,
            &["remote", "get-url", "origin"],
            None,
            MAX_OUTPUT_BYTES,
        )?;
        if !origin.success || origin.stdout.trim().is_empty() {
            return Err(CodingError::InvalidRequest(
                "仓库没有 origin 远程，无法 push".to_owned(),
            ));
        }
        let origin = origin.stdout.trim().to_owned();
        let expected = self.repo_url(repo);
        if !same_remote(&origin, &expected) {
            return Err(CodingError::InvalidRequest(format!(
                "origin `{origin}` 不是目标仓库 `{expected}`，拒绝 push"
            )));
        }
        let credential = credential_for(&origin, token)?;

        let refspec = format!("HEAD:refs/heads/{branch}");
        let output = run_git(
            &worktree,
            &["push", "--no-verify", "origin", &refspec],
            credential,
            MAX_OUTPUT_BYTES,
        )?;
        if !output.success {
            return Err(git_failure("git push 失败", &output));
        }
        Ok(PushResult {
            branch,
            remote: "origin".to_owned(),
        })
    }
}

/// 清理任务 worktree + 本地 branch（不删远端，不 force push）。
///
/// worktree 必须属于 URL 指定的仓库。目录已被删掉时仍从受管路径推导分支并继续
/// 删本地分支，所以清理中途失败后可以重试收敛（不会卡在「worktree 不存在」）。
pub fn cleanup_worktree(
    workspace_root: &Path,
    repo: &RepoSlug,
    worktree: &str,
) -> Result<CleanupResult, CodingError> {
    let root = canonical_root(workspace_root)?;
    let repo_path = repo_dir(&root, repo)?;
    let worktrees_root = repo_path.join(MANAGED_DIR).join(WORKTREES_DIR);

    let raw = worktree.trim();
    if raw.is_empty() || raw.contains('\0') {
        return Err(CodingError::InvalidRequest("worktree 不能为空".to_owned()));
    }
    let candidate = Path::new(raw);
    let candidate = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    };

    if candidate.exists() {
        let worktree = resolve_worktree(&root, repo, raw)?;
        let branch = symbolic_branch(&worktree)?;
        if let Some(branch) = branch.as_deref() {
            ensure_agent_branch(branch)?;
        }
        let list = run_git(
            &repo_path,
            &["worktree", "list", "--porcelain"],
            None,
            MAX_OUTPUT_BYTES,
        )?;
        if !list.success {
            return Err(git_failure("git worktree list 失败", &list));
        }
        let path_arg = worktree.to_string_lossy().into_owned();
        let removed = run_git(
            &repo_path,
            &["worktree", "remove", "--force", &path_arg],
            None,
            MAX_OUTPUT_BYTES,
        )?;
        if !removed.success {
            return Err(git_failure("git worktree remove 失败", &removed));
        }
        let mut branch_deleted = false;
        if let Some(branch) = branch {
            let deleted = run_git(
                &repo_path,
                &["branch", "-D", &branch],
                None,
                MAX_OUTPUT_BYTES,
            )?;
            branch_deleted = deleted.success;
        }
        return Ok(CleanupResult {
            worktree_removed: true,
            branch_deleted,
        });
    }

    // worktree 目录已不存在：从受管路径推导分支名，继续删除本地分支。
    let branch = candidate.strip_prefix(&worktrees_root).map_err(|_| {
        CodingError::InvalidRequest("只允许清理 .roostbot/worktrees/ 下的任务工作树".to_owned())
    })?;
    let branch = branch.to_string_lossy().trim_matches('/').to_owned();
    if branch.is_empty() {
        return Err(CodingError::InvalidRequest("worktree 不能为空".to_owned()));
    }
    ensure_agent_branch(&branch)?;
    // 清掉可能残留的 worktree 元数据，再删本地分支。
    let _ = run_git(&repo_path, &["worktree", "prune"], None, MAX_OUTPUT_BYTES);
    let deleted = run_git(
        &repo_path,
        &["branch", "-D", &branch],
        None,
        MAX_OUTPUT_BYTES,
    )?;
    Ok(CleanupResult {
        worktree_removed: false,
        branch_deleted: deleted.success,
    })
}

/// 读取任务 worktree 的当前分支（开 PR 时没显式给 `head` 用它）。
pub fn worktree_branch(
    workspace_root: &Path,
    repo: &RepoSlug,
    worktree: &str,
) -> Result<String, CodingError> {
    let root = canonical_root(workspace_root)?;
    let worktree = resolve_worktree(&root, repo, worktree)?;
    symbolic_branch(&worktree)?
        .ok_or_else(|| CodingError::InvalidRequest("worktree 处于 detached HEAD".to_owned()))
}

/// 当前 clone / worktree 状态。纯本地读取，不需要 token。
///
/// 只有目录确实是 Git 工作树的根时才报 `cloned: true`；普通目录 / 空目录不算。
/// `worktree list` 失败是错误，不再伪装成「已 clone 且没有 worktree」。
pub fn status(workspace_root: &Path, repo: &RepoSlug) -> Result<RepoStatus, CodingError> {
    let root = canonical_root(workspace_root)?;
    let repo_path = root.join("repos").join(repo.owner()).join(repo.name());
    if !repo_path.exists() {
        return Ok(RepoStatus {
            cloned: false,
            repo_path: None,
            branch: None,
            worktrees: Vec::new(),
        });
    }
    let repo_path = std::fs::canonicalize(&repo_path)
        .map_err(|_| CodingError::Unavailable("仓库目录不可用".to_owned()))?;
    if !repo_path.starts_with(&root) {
        return Err(CodingError::InvalidRequest(
            "仓库目录必须落在工作区内".to_owned(),
        ));
    }
    match ensure_git_toplevel(&repo_path) {
        Ok(()) => {}
        // 普通目录不是 git 工作树根：如实报告没 clone。
        Err(CodingError::InvalidRequest(_)) => {
            return Ok(RepoStatus {
                cloned: false,
                repo_path: None,
                branch: None,
                worktrees: Vec::new(),
            });
        }
        Err(err) => return Err(err),
    }
    let branch = symbolic_branch(&repo_path)?;
    let list = run_git(
        &repo_path,
        &["worktree", "list", "--porcelain"],
        None,
        MAX_OUTPUT_BYTES,
    )?;
    if !list.success {
        return Err(git_failure("git worktree list 失败", &list));
    }
    Ok(RepoStatus {
        cloned: true,
        repo_path: Some(relative_to(&root, &repo_path)),
        branch,
        worktrees: parse_worktrees(&list.stdout, &root),
    })
}

// ---------------------------------------------------------------- 校验

/// git 分支名校验（`git check-ref-format --branch` 的保守子集）。
pub fn validate_branch_name(branch: &str) -> Result<(), CodingError> {
    if branch.is_empty() || branch.len() > 200 {
        return Err(CodingError::InvalidRequest(
            "branch 长度必须在 1..=200 之间".to_owned(),
        ));
    }
    if branch.starts_with('-')
        || branch.starts_with('/')
        || branch.ends_with('/')
        || branch.ends_with('.')
        || branch == "@"
        || branch.contains("..")
        || branch.contains("//")
        || branch.contains("@{")
    {
        return Err(CodingError::InvalidRequest(format!(
            "branch 名非法: {branch}"
        )));
    }
    if branch.chars().any(|ch| {
        ch.is_control()
            || ch.is_whitespace()
            || matches!(ch, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
    }) {
        return Err(CodingError::InvalidRequest(format!(
            "branch 名包含非法字符: {branch}"
        )));
    }
    for part in branch.split('/') {
        if part.is_empty() || part.starts_with('.') || has_lock_suffix(part) {
            return Err(CodingError::InvalidRequest(format!(
                "branch 名非法: {branch}"
            )));
        }
    }
    Ok(())
}

/// agent 分支必须以 `roostbot/` 开头；这是"不碰主分支"的第一道闸。
pub fn ensure_agent_branch(branch: &str) -> Result<(), CodingError> {
    validate_branch_name(branch)?;
    if !branch.starts_with(AGENT_BRANCH_PREFIX) {
        return Err(CodingError::InvalidRequest(format!(
            "agent 分支必须以 {AGENT_BRANCH_PREFIX} 开头: {branch}"
        )));
    }
    Ok(())
}

/// push 额外拒绝 main / master（即使有人误建了同名 agent 分支）。
pub fn ensure_push_branch(branch: &str) -> Result<(), CodingError> {
    if branch == "main" || branch == "master" {
        return Err(CodingError::InvalidRequest(
            "禁止直接 push main / master".to_owned(),
        ));
    }
    ensure_agent_branch(branch)
}

/// `.lock` 后缀（大小写不敏感；git ref 规则本身是大小写敏感的，但拒绝更保守）。
fn has_lock_suffix(value: &str) -> bool {
    value.len() >= 5 && value.as_bytes()[value.len() - 5..].eq_ignore_ascii_case(b".lock")
}

fn validate_task_id(task_id: &str) -> Result<(), CodingError> {
    let task_id = task_id.trim();
    if task_id.is_empty()
        || task_id.len() > 64
        || task_id.starts_with('.')
        || task_id.ends_with('.')
        || has_lock_suffix(task_id)
        || !task_id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
    {
        return Err(CodingError::InvalidRequest(
            "task_id 只能包含字母、数字、-、_、.，长度 1..=64".to_owned(),
        ));
    }
    Ok(())
}

fn validate_pathspec(path: &str) -> Result<(), CodingError> {
    if path.is_empty()
        || path.len() > 1_024
        || path.contains('\0')
        || path.contains('\\')
        || path.starts_with('-')
        || Path::new(path).is_absolute()
    {
        return Err(CodingError::InvalidRequest(format!("path 非法: {path}")));
    }
    for component in Path::new(path).components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(CodingError::InvalidRequest(format!("path 非法: {path}")));
        }
    }
    Ok(())
}

fn canonical_root(workspace_root: &Path) -> Result<PathBuf, CodingError> {
    std::fs::canonicalize(workspace_root)
        .map_err(|_| CodingError::InvalidRequest("工作区目录不可用".to_owned()))
}

/// workspace 内的 `repos/<owner>/<repo>`，且必须是 git 工作树根。
fn repo_dir(root: &Path, repo: &RepoSlug) -> Result<PathBuf, CodingError> {
    let path = root.join("repos").join(repo.owner()).join(repo.name());
    let path = std::fs::canonicalize(&path).map_err(|_| {
        CodingError::InvalidRequest(format!("仓库 {} 还没有 clone 到工作区", repo.as_string()))
    })?;
    if !path.starts_with(root) {
        return Err(CodingError::InvalidRequest(
            "仓库目录必须落在工作区内".to_owned(),
        ));
    }
    ensure_git_toplevel(&path)?;
    Ok(path)
}

/// 解析并校验 `worktree` 参数：相对路径按 workspace 根解释，canonicalize 后必须
/// 在 workspace 内、位于 `.roostbot/worktrees/` 下、是 git 工作树根，且属于 URL
/// 指定的仓库（防止把仓库 B 的 worktree 拿到仓库 A 的接口上操作）。
fn resolve_worktree(root: &Path, repo: &RepoSlug, raw: &str) -> Result<PathBuf, CodingError> {
    let raw = raw.trim();
    if raw.is_empty() || raw.contains('\0') {
        return Err(CodingError::InvalidRequest("worktree 不能为空".to_owned()));
    }
    let candidate = Path::new(raw);
    let candidate = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        root.join(candidate)
    };
    let canonical = std::fs::canonicalize(&candidate)
        .map_err(|_| CodingError::InvalidRequest("worktree 不存在".to_owned()))?;
    if !canonical.starts_with(root) {
        return Err(CodingError::InvalidRequest(
            "worktree 必须落在工作区内".to_owned(),
        ));
    }
    let relative = canonical
        .strip_prefix(root)
        .map_err(|_| CodingError::InvalidRequest("worktree 必须落在工作区内".to_owned()))?;
    if !is_managed_path(relative) {
        return Err(CodingError::InvalidRequest(
            "只允许操作 .roostbot/worktrees/ 下的任务工作树".to_owned(),
        ));
    }
    ensure_git_toplevel(&canonical)?;
    ensure_worktree_belongs_to(root, repo, &canonical)?;
    Ok(canonical)
}

/// worktree 的 git 公共目录必须正好是 URL 指定仓库的 `.git`。
fn ensure_worktree_belongs_to(
    root: &Path,
    repo: &RepoSlug,
    worktree: &Path,
) -> Result<(), CodingError> {
    let expected_repo = repo_dir(root, repo)?;
    let expected_git = std::fs::canonicalize(expected_repo.join(".git"))
        .map_err(|_| CodingError::Unavailable("仓库 .git 目录不可用".to_owned()))?;
    let common = run_git(
        worktree,
        &["rev-parse", "--git-common-dir"],
        None,
        MAX_OUTPUT_BYTES,
    )?;
    if !common.success || common.stdout.trim().is_empty() {
        return Err(CodingError::InvalidRequest(
            "worktree 不是 git 工作树".to_owned(),
        ));
    }
    let raw = common.stdout.trim();
    let path = Path::new(raw);
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        worktree.join(path)
    };
    let common = std::fs::canonicalize(&path)
        .map_err(|_| CodingError::Unavailable("worktree 的 git 元数据不可用".to_owned()))?;
    if common != expected_git {
        return Err(CodingError::InvalidRequest(format!(
            "worktree 不属于仓库 {}",
            repo.as_string()
        )));
    }
    Ok(())
}

/// 从可信根逐级解析 `target`：每个已存在的祖先 canonicalize 后必须仍在 `root`
/// 内，缺失的目录才逐级创建。避免 `create_dir_all` 先创建、后检查，被仓库里
/// 指向外部的符号链接（如受版本控制的 `.roostbot`）借道越界建目录。
fn create_dir_all_within(root: &Path, target: &Path) -> Result<(), CodingError> {
    let relative = target
        .strip_prefix(root)
        .map_err(|_| CodingError::InvalidRequest("目录必须落在工作区内".to_owned()))?;
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(part) = component else {
            return Err(CodingError::InvalidRequest(
                "目录必须落在工作区内".to_owned(),
            ));
        };
        current.push(part);
        match std::fs::symlink_metadata(&current) {
            Ok(_) => {
                let canonical = std::fs::canonicalize(&current)
                    .map_err(|_| CodingError::Unavailable("工作区目录不可用".to_owned()))?;
                if !canonical.starts_with(root) || !canonical.is_dir() {
                    return Err(CodingError::InvalidRequest(
                        "目录必须落在工作区内".to_owned(),
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                std::fs::create_dir(&current)
                    .map_err(|_| CodingError::Unavailable("无法创建工作区目录".to_owned()))?;
                // 创建后再解析一次：并发替换成指向外部的符号链接时仍会失败。
                let canonical = std::fs::canonicalize(&current)
                    .map_err(|_| CodingError::Unavailable("工作区目录不可用".to_owned()))?;
                if !canonical.starts_with(root) {
                    return Err(CodingError::InvalidRequest(
                        "目录必须落在工作区内".to_owned(),
                    ));
                }
            }
            Err(_) => {
                return Err(CodingError::Unavailable("工作区目录不可用".to_owned()));
            }
        }
    }
    Ok(())
}

/// origin 是否正好是本部署上游里的目标仓库地址（允许末尾 `/`）。
fn same_remote(origin: &str, expected: &str) -> bool {
    origin.trim().trim_end_matches('/') == expected.trim().trim_end_matches('/')
}

/// 凭据只发给 HTTPS 上游；`file://`（离线测试）允许访问但**不注入**凭据。
fn credential_for<'a>(url: &'a str, token: &'a str) -> Result<Option<GitAuth<'a>>, CodingError> {
    if token.trim().is_empty() {
        return Err(CodingError::Unauthorized);
    }
    if url.starts_with("https://") {
        Ok(Some(GitAuth { url, token }))
    } else if url.starts_with("file://") {
        Ok(None)
    } else if url.starts_with("http://") {
        Err(CodingError::InvalidRequest(
            "Git 上游必须是 HTTPS，拒绝向明文 HTTP 发送凭据".to_owned(),
        ))
    } else {
        Err(CodingError::InvalidRequest(format!(
            "不支持的 Git 上游协议: {url}"
        )))
    }
}

fn ensure_git_toplevel(path: &Path) -> Result<(), CodingError> {
    let top = run_git(
        path,
        &["rev-parse", "--show-toplevel"],
        None,
        MAX_OUTPUT_BYTES,
    )?;
    if !top.success {
        return Err(CodingError::InvalidRequest(
            "目标不是 git 工作树".to_owned(),
        ));
    }
    let top_path = std::fs::canonicalize(top.stdout.trim())
        .map_err(|_| CodingError::InvalidRequest("git 工作树根目录不可用".to_owned()))?;
    if top_path != path {
        return Err(CodingError::InvalidRequest(
            "目标必须是 git 工作树根目录".to_owned(),
        ));
    }
    Ok(())
}

fn is_managed_path(relative: &Path) -> bool {
    let parts: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    parts
        .windows(2)
        .any(|pair| pair[0] == MANAGED_DIR && pair[1] == WORKTREES_DIR)
}

fn generated_branch(task_id: &str) -> String {
    let task = task_id.trim();
    format!("{AGENT_BRANCH_PREFIX}{task}/{}", short_id(task))
}

/// 8 位十六进制短 id：FNV-1a(task) 混入纳秒时间，避免同一任务重复建 worktree 撞名。
fn short_id(task_id: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in task_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos() as u64);
    format!("{:08x}", (hash ^ nanos) as u32)
}

fn symbolic_branch(repo: &Path) -> Result<Option<String>, CodingError> {
    let output = run_git(
        repo,
        &["symbolic-ref", "--short", "-q", "HEAD"],
        None,
        MAX_OUTPUT_BYTES,
    )?;
    if !output.success {
        return Ok(None);
    }
    let branch = output.stdout.trim();
    if branch.is_empty() {
        Ok(None)
    } else {
        Ok(Some(branch.to_owned()))
    }
}

fn relative_to(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).map_or_else(
        |_| path.to_string_lossy().into_owned(),
        |relative| relative.to_string_lossy().into_owned(),
    )
}

fn parse_worktrees(porcelain: &str, root: &Path) -> Vec<WorktreeInfo> {
    let mut worktrees = Vec::new();
    for block in porcelain.split("\n\n") {
        let mut path = None;
        let mut head = None;
        let mut branch = None;
        for line in block.lines() {
            if let Some(value) = line.strip_prefix("worktree ") {
                path = Some(value.to_owned());
            } else if let Some(value) = line.strip_prefix("HEAD ") {
                head = Some(value.to_owned());
            } else if let Some(value) = line.strip_prefix("branch ") {
                branch = Some(
                    value
                        .strip_prefix("refs/heads/")
                        .unwrap_or(value)
                        .to_owned(),
                );
            }
        }
        let Some(path) = path else { continue };
        let relative = Path::new(&path);
        let managed = relative.strip_prefix(root).is_ok_and(is_managed_path);
        worktrees.push(WorktreeInfo {
            path: relative_to(root, relative),
            branch,
            head,
            managed,
        });
    }
    worktrees
}

// ---------------------------------------------------------------- 进程执行

struct GitOutput {
    success: bool,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// 一次 git 调用允许注入的凭据，以及它只应发往的 URL。
#[derive(Debug, Clone, Copy)]
struct GitAuth<'a> {
    url: &'a str,
    token: &'a str,
}

/// 有界执行 git。参数逐项传递，子进程环境从零开始构造。
fn run_git(
    cwd: &Path,
    args: &[&str],
    auth: Option<GitAuth<'_>>,
    cap: usize,
) -> Result<GitOutput, CodingError> {
    let mut command = Command::new("git");
    command
        .current_dir(cwd)
        .args([
            // 仓库/全局配置都可能指定 hooks / fsmonitor / 外部 diff；-c 优先级最高。
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "credential.helper=",
            "-c",
            "advice.detachedHead=false",
        ])
        .args(args)
        .env_clear()
        .env(
            "PATH",
            std::env::var_os("PATH").unwrap_or_else(|| "/usr/bin:/bin".into()),
        )
        .env("HOME", "/nonexistent")
        .env("LANG", "C")
        .env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_LITERAL_PATHSPECS", "1")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_AUTHOR_NAME", "roostbot")
        .env("GIT_AUTHOR_EMAIL", "roostbot@users.noreply.github.com")
        .env("GIT_COMMITTER_NAME", "roostbot")
        .env("GIT_COMMITTER_EMAIL", "roostbot@users.noreply.github.com")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // 自己的进程组：超时时要连 git 拉起的远端 helper 一起回收。
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    if let Some(auth) = auth {
        if auth.token.trim().is_empty() {
            return Err(CodingError::Unauthorized);
        }
        // 凭据放环境变量而不是 argv：进程列表里看不到 token，.git/config 也不落盘。
        // 配置 key 带 URL subsection：Git 只会把这个 header 发给该上游，重定向到
        // 其他主机时不会带上。
        let credential = base64_encode(format!("x-access-token:{}", auth.token).as_bytes());
        command
            .env("GIT_CONFIG_COUNT", "1")
            .env("GIT_CONFIG_KEY_0", format!("http.{}.extraHeader", auth.url))
            .env(
                "GIT_CONFIG_VALUE_0",
                format!("Authorization: Basic {credential}"),
            );
    }

    let mut child = command
        .spawn()
        .map_err(|err| CodingError::Unavailable(format!("git 不可用: {err}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| CodingError::Unavailable("git stdout 不可用".to_owned()))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| CodingError::Unavailable("git stderr 不可用".to_owned()))?;
    let stdout_thread = thread::spawn(move || read_bounded(stdout, cap));
    let stderr_thread = thread::spawn(move || read_bounded(stderr, cap));
    let status = wait_with_timeout(&mut child)?;
    // kill 进程组后管道关闭，读线程拿到 EOF 退出；再回收线程。
    let (stdout, _) = stdout_thread.join().unwrap_or_default();
    let (stderr, _) = stderr_thread.join().unwrap_or_default();
    let Some(status) = status else {
        return Err(CodingError::Unavailable(format!(
            "git 命令超过 {} 秒，已终止",
            GIT_TIMEOUT.as_secs()
        )));
    };
    let stderr = redact(stderr, auth.map(|auth| auth.token));
    Ok(GitOutput {
        success: status.success(),
        code: status.code(),
        stdout,
        stderr,
    })
}

/// 在总时限内等待子进程；超时则杀掉进程组、回收子进程并返回 `None`。
fn wait_with_timeout(
    child: &mut std::process::Child,
) -> Result<Option<std::process::ExitStatus>, CodingError> {
    let deadline = Instant::now() + GIT_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Ok(Some(status)),
            Ok(None) => {}
            Err(err) => {
                return Err(CodingError::Unavailable(format!("git 等待失败: {err}")));
            }
        }
        if Instant::now() >= deadline {
            let pid = child.id();
            let _ = child.kill();
            kill_process_group(pid);
            let _ = child.wait();
            return Ok(None);
        }
        thread::sleep(GIT_POLL_INTERVAL);
    }
}

/// 杀掉 git 的整个进程组：`git-remote-https` 等 helper 也持有 stdout/stderr，
/// 只杀父进程会让读线程一直等不到 EOF。
#[cfg(unix)]
fn kill_process_group(pid: u32) {
    let _ = Command::new("kill")
        .args(["-KILL", &format!("-{pid}")])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

#[cfg(not(unix))]
fn kill_process_group(_pid: u32) {}

fn read_bounded(mut pipe: impl Read, cap: usize) -> (String, bool) {
    let mut kept = Vec::new();
    let mut truncated = false;
    let mut buffer = [0u8; 8 * 1024];
    loop {
        match pipe.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let room = cap.saturating_sub(kept.len());
                if read > room {
                    kept.extend_from_slice(&buffer[..room]);
                    truncated = true;
                } else {
                    kept.extend_from_slice(&buffer[..read]);
                }
            }
        }
    }
    (String::from_utf8_lossy(&kept).into_owned(), truncated)
}

fn redact(text: String, token: Option<&str>) -> String {
    let Some(token) = token.filter(|value| !value.is_empty()) else {
        return text;
    };
    let encoded = base64_encode(format!("x-access-token:{token}").as_bytes());
    text.replace(token, "<redacted>")
        .replace(&encoded, "<redacted>")
}

fn git_failure(context: &str, output: &GitOutput) -> CodingError {
    let detail: String = output.stderr.trim().chars().take(500).collect();
    if detail.is_empty() {
        CodingError::Unavailable(format!("{context}（退出码 {:?}）", output.code))
    } else {
        CodingError::Unavailable(format!("{context}: {detail}"))
    }
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        out.push(char::from(TABLE[usize::from(first >> 2)]));
        out.push(char::from(
            TABLE[usize::from(((first & 0b0000_0011) << 4) | (second >> 4))],
        ));
        if chunk.len() > 1 {
            out.push(char::from(
                TABLE[usize::from(((second & 0b0000_1111) << 2) | (third >> 6))],
            ));
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(char::from(TABLE[usize::from(third & 0b0011_1111)]));
        } else {
            out.push('=');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn agent_branches_reject_main_and_path_tricks() {
        assert!(ensure_agent_branch("roostbot/t-1/abcd1234").is_ok());
        for branch in [
            "main",
            "master",
            "roostbot/t-1/../../etc",
            "roostbot/t-1/x..y",
            "-roostbot/x",
            "roostbot/t-1/x.lock",
            "roostbot/t-1/x y",
        ] {
            assert!(ensure_agent_branch(branch).is_err(), "{branch} 应该被拒绝");
        }
    }

    #[test]
    fn push_rejects_main_even_if_prefix_changed() {
        assert!(ensure_push_branch("roostbot/t-1/abcd1234").is_ok());
        assert!(ensure_push_branch("main").is_err());
        assert!(ensure_push_branch("master").is_err());
    }

    #[test]
    fn pathspec_rejects_absolute_and_parent_paths() {
        assert!(validate_pathspec("src/lib.rs").is_ok());
        for path in ["../secret", "/etc/passwd", "-rf", "a\\b", ""] {
            assert!(validate_pathspec(path).is_err(), "{path} 应该被拒绝");
        }
    }

    #[test]
    fn generated_branch_has_prefix_task_and_short_id() {
        let branch = generated_branch("task-42");
        assert!(branch.starts_with("roostbot/task-42/"));
        assert_eq!(branch.rsplit('/').next().expect("short id").len(), 8);
        assert!(ensure_agent_branch(&branch).is_ok());
    }

    #[test]
    fn task_ids_are_restricted() {
        assert!(validate_task_id("task-42").is_ok());
        for task in ["", "../x", "a/b", "x.lock", ".hidden"] {
            assert!(validate_task_id(task).is_err(), "{task} 应该被拒绝");
        }
    }

    #[test]
    fn managed_path_must_be_under_roostbot_worktrees() {
        assert!(is_managed_path(Path::new(
            "repos/acme/app/.roostbot/worktrees/roostbot/t/abc"
        )));
        assert!(is_managed_path(Path::new(
            ".roostbot/worktrees/roostbot/t/abc"
        )));
        assert!(!is_managed_path(Path::new("repos/acme/app")));
        assert!(!is_managed_path(Path::new(
            "repos/acme/app/.roostbot/elsewhere"
        )));
    }

    #[test]
    fn generated_branch_rejects_double_dot_task_ids() {
        // `build..docs` 能通过 task_id 字符校验，但生成的分支含 `..`，必须 400。
        assert!(validate_task_id("build..docs").is_ok());
        assert!(ensure_agent_branch(&generated_branch("build..docs")).is_err());
        assert!(ensure_agent_branch(&generated_branch("build.docs")).is_ok());
    }

    #[test]
    fn credentials_only_go_to_https_upstreams() {
        assert!(credential_for("https://github.com/acme/app.git", "t").is_ok());
        let offline = credential_for("file:///tmp/upstream/acme/app.git", "t").expect("file 允许");
        assert!(offline.is_none(), "file:// 不注入凭据");
        assert!(credential_for("http://github.com/acme/app.git", "t").is_err());
        assert!(credential_for("ssh://github.com/acme/app.git", "t").is_err());
    }

    #[test]
    fn push_origin_must_match_expected_remote() {
        let expected = "https://github.com/acme/app.git";
        assert!(same_remote(expected, expected));
        assert!(same_remote("https://github.com/acme/app.git/", expected));
        assert!(!same_remote("https://evil.example/acme/app.git", expected));
        assert!(!same_remote("https://github.com/acme/other.git", expected));
        assert!(!same_remote("git@github.com:acme/app.git", expected));
    }

    #[cfg(unix)]
    #[test]
    fn directory_creation_rejects_symlink_escape() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("root");
        let outside = tempfile::tempdir().expect("outside");
        let root_path = std::fs::canonicalize(root.path()).expect("root canonical");
        let outside_path = std::fs::canonicalize(outside.path()).expect("outside canonical");
        symlink(&outside_path, root_path.join("repos")).expect("symlink");
        let target = root_path.join("repos").join("acme");
        assert!(create_dir_all_within(&root_path, &target).is_err());
        assert!(!outside_path.join("acme").exists(), "不能越界建目录");
    }

    #[cfg(unix)]
    #[test]
    fn directory_creation_allows_symlinks_inside_root() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().expect("root");
        let root_path = std::fs::canonicalize(root.path()).expect("root canonical");
        std::fs::create_dir_all(root_path.join("real")).expect("real");
        symlink(root_path.join("real"), root_path.join("repos")).expect("symlink");
        let target = root_path.join("repos").join("acme");
        create_dir_all_within(&root_path, &target).expect("根内符号链接可用");
        assert!(root_path.join("real").join("acme").is_dir());
    }
}

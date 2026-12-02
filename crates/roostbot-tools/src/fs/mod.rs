//! 文件工具：`read_file` / `write_file` / `edit_file` / `grep` / `list_dir`，
//! 以及给 HTTP 面复用的 `remove`。
//!
//! 设计要点：
//! - 文件系统走自己定义的 [`FileSystem`] trait，[`LocalFs`] 只是本地实现；
//!   接容器/远端时换一个实现即可，工具本身不认识 `std::fs`。
//! - 所有路径参数都是**相对根目录**的路径；先拒绝、再拼接、最后用
//!   `canonicalize` 校验前缀，符号链接逃逸也会被拦下。
//! - 写权限交给 `roostbot_policy::SandboxPolicy::allows_write`（删除也算写）。
//! - 工具只负责读写，**不做审批**：审批由 `ApprovalGate` 按工具名拦截。
//! - 记忆是**文件系统的挂载点**（见 [`composite`]）：一个工作区对外只暴露一棵树，
//!   其中 `.agents/*` 由 [`CompositeFs`] 前缀路由到别的后端；模型不需要新工具。
//! - `edit_file` / `grep` 写成 trait 的默认方法（[`FileSystem::edit_file`] /
//!   [`FileSystem::grep`]）：local / sandbox 走**同一份实现**，后端只需提供
//!   [`FileSystem::read_whole_file`]。edit 仍是"读 → 替换 → 原子写回"，
//!   不是就地打补丁；两者与 `read_file` 共用同一套路径校验。

pub mod composite;
pub mod sandbox;

pub use composite::{
    AGENTS_ROOT, CompositeFs, FsLimits, Mount, SKILLS_PREFIX, USER_MEMORY_PREFIX,
    WORKSPACE_MEMORY_PREFIX,
};
pub use sandbox::SandboxFs;

use std::io::{BufRead, BufReader, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use roostbot_agent::tool::{Tool, ToolCtx, ToolError, ToolOutput, ToolSpec};
use roostbot_policy::SandboxPolicy;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// 单次读取的默认（也是最大）行数。
pub const MAX_READ_LINES: usize = 2_000;
/// 单次读取的字节上限。
pub const MAX_READ_BYTES: usize = 256 * 1024;
/// 单次写入的字节上限（1 MiB）。
pub const MAX_WRITE_BYTES: usize = 1024 * 1024;
/// 单次列目录返回的条目上限。
pub const MAX_LIST_ENTRIES: usize = 500;
/// 单次 `grep` 返回的命中行上限。
pub const MAX_GREP_MATCHES: usize = 200;
/// `grep` 跳过的单文件大小上限（与 [`MAX_WRITE_BYTES`] 一致）。
pub const MAX_GREP_FILE_BYTES: u64 = 1024 * 1024;
/// 单次 `grep` 扫描的文件数上限：超大目录树里先停下来，不把内存/时间吃光。
const MAX_GREP_SCAN_ENTRIES: usize = 10_000;
/// 平台技能目录清单（相对工作区根）。
///
/// `roostbot-api` 的 `skills_sync` 写入 `name → sha256`。文件工具只读这份清单：
/// 登记过的 `.agents/skills/<name>/` 是平台内置技能，`write_file` / `remove`
/// 必须拒绝。用户技能与 agent 自装技能不在这份清单里，不受这条拒绝影响。
pub const PLATFORM_SKILLS_MANIFEST: &str = ".roostbot/skills-manifest.json";

/// 列目录时跳过的目录名。
pub(crate) const NOISE_DIRS: [&str; 3] = [".git", "node_modules", "target"];
/// 递归遍历的硬上限：防止在超大目录树里先把内存吃光。
const MAX_SCAN_ENTRIES: usize = 10_000;

static WRITE_SEQ: AtomicU64 = AtomicU64::new(0);

// ---------------------------------------------------------------- 文件系统抽象

/// 一次读取的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadFileResult {
    /// 读到的内容（按原样保留换行，不附加截断提示）。
    pub content: String,
    /// 文件总行数（用于截断提示）。
    pub total_lines: usize,
    /// 是否因行数/字节上限截断。
    pub truncated: bool,
}

/// 目录项类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Dir,
}

/// `remove` 删掉的是什么。HTTP 面据此决定要不要回 204 / 提示"目录已删"。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoveOutcome {
    File,
    Dir,
}

/// 一个目录项；`path` 是相对被列举目录的路径，分隔符统一为 `/`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub path: String,
    pub kind: EntryKind,
    pub size: u64,
}

/// 一次列目录的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListDirResult {
    pub entries: Vec<DirEntry>,
    pub truncated: bool,
}

/// 一次精确替换的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditResult {
    /// 实际替换的处数（`replace_all=false` 时恒为 1）。
    pub replacements: usize,
    /// 写完之后的文件行数。
    pub total_lines: usize,
}

/// 一条 `grep` 命中。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrepMatch {
    /// 相对工作区根的路径（`/` 分隔）。
    pub path: String,
    /// 1 基行号。
    pub line: usize,
    /// 命中行正文（不含换行符）。
    pub text: String,
}

/// 一次 `grep` 的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GrepResult {
    pub matches: Vec<GrepMatch>,
    /// 是否因命中数 / 扫描数上限提前停止。
    pub truncated: bool,
}

/// 后端的容量视图，供 [`CompositeFs`] 判容量挂载点的配额。
///
/// 默认实现返回 `None`（"这个后端不参与计量"），所以容器 / 远端实现不必关心；
/// 只有容量型后端（记忆层）需要实现它。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Usage {
    /// 后端根目录当前占用（字节）。
    pub total: u64,
    /// 目标路径当前占用（字节）；不存在算 0。覆盖写时用它做差额，避免重复计数。
    pub entry: u64,
}

/// 文件系统抽象：本地磁盘、容器内文件系统、远端 exec-server 都可以实现它。
///
/// 路径参数一律是**相对根目录**的路径；路径解析与写权限判定由实现负责，
/// 工具层不接触真实绝对路径（避免把宿主机路径泄露给模型）。
///
/// **异步接口**：本地实现内部仍用 `std::fs`（小文件足够快），
/// 但容器/远端实现需要真正异步（RPC），所以接口先定成 async——
/// 反过来的代价是将来要改所有调用点。
#[async_trait::async_trait]
pub trait FileSystem: Send + Sync + std::fmt::Debug {
    /// 按行读取。`offset` 从 1 开始；`limit` 为 `None` 时用 [`MAX_READ_LINES`]。
    async fn read_file(
        &self,
        rel: &str,
        offset: usize,
        limit: Option<usize>,
    ) -> Result<ReadFileResult, ToolError>;

    /// 写入（实现必须保证原子性：同目录临时文件 + rename）。
    async fn write_file(
        &self,
        rel: &str,
        content: &str,
        create_dirs: bool,
    ) -> Result<(), ToolError>;

    /// 整份读取文本（`edit_file` / `grep` 用）。
    ///
    /// 默认实现复用 [`Self::read_file`]，但后者有 2000 行 / 256 KiB 的分页上限，
    /// 所以真正的后端应覆盖它（读满 [`MAX_WRITE_BYTES`]）；默认实现对截断、二进制
    /// 或非 UTF-8 内容明确报错，而不是拿半份文件去替换/搜索。
    async fn read_whole_file(&self, rel: &str) -> Result<String, ToolError> {
        let content = self.read_file(rel, 1, None).await?;
        if content.truncated {
            return Err(ToolError::InvalidArgs(format!(
                "文件超过读取上限，无法整份读取: {rel}"
            )));
        }
        refuse_binary(rel, &content.content)?;
        Ok(content.content)
    }

    /// 精确字符串替换。默认实现在 [`Self::read_whole_file`] + [`Self::write_file`]
    /// 之上完成，**local / sandbox 共用**；写回仍走后端的原子写。
    ///
    /// `replace_all=false` 时 `old_string` 必须恰好匹配 1 次；0 次或多次都报
    /// [`ToolError::InvalidArgs`] 并提示先用 `read_file` 确认。
    async fn edit_file(
        &self,
        rel: &str,
        old_string: &str,
        new_string: &str,
        replace_all: bool,
    ) -> Result<EditResult, ToolError> {
        edit_via(self, rel, old_string, new_string, replace_all).await
    }

    /// 按**字面子串**搜索文本内容（区分大小写）。默认实现走
    /// [`Self::list_dir`] + [`Self::read_whole_file`]，**local / sandbox 共用**。
    ///
    /// `rel` 可以是文件或目录；`glob` 按文件路径过滤（`*` / `**` / `?`）。
    /// 最多返回 [`MAX_GREP_MATCHES`] 条；跳过二进制与大文件；不跟随符号链接。
    /// 无匹配返回空结果，不是错误。
    async fn grep(
        &self,
        rel: &str,
        pattern: &str,
        glob: Option<&str>,
    ) -> Result<GrepResult, ToolError> {
        grep_via(self, rel, pattern, glob).await
    }

    /// 列举目录。`depth` 为 1 时只看当前目录。
    ///
    /// 单次最多返回 [`MAX_LIST_ENTRIES`] 条，`truncated` 表示"返回的比实际少"。
    /// **先按模式筛选、后按条数限量**的调用方（如 `glob`）不能用它：截断发生在
    /// 筛选之前，会漏掉排序在后的匹配文件（#349 review）。见 [`Self::scan_dir`]。
    async fn list_dir(&self, rel: &str, depth: u32) -> Result<ListDirResult, ToolError>;

    /// 与 [`Self::list_dir`] 相同，但**不按 [`MAX_LIST_ENTRIES`] 截断**后再返回。
    ///
    /// 给 `glob` 这类"先筛选、后限量"的调用方用：它要看到截断之前的全部条目，
    /// 否则模式匹配发生在被截断的列表上。扫描仍有 `MAX_SCAN_ENTRIES` 硬上限，
    /// `truncated` 表示**扫描**被截断（与结果条数上限是两回事）。
    ///
    /// 默认实现退回 [`Self::list_dir`]：本就不会截断的后端（如技能文件面）无需实现；
    /// 会截断的后端必须覆盖，否则筛选前截断的缺陷依旧存在。
    async fn scan_dir(&self, rel: &str, depth: u32) -> Result<ListDirResult, ToolError> {
        self.list_dir(rel, depth).await
    }

    /// 删除文件或**空**目录。
    ///
    /// 非空目录返回 [`ToolError::Conflict`]，删除不是递归的：递归删目录不可回滚，
    /// 要么显式加 `recursive` 参数，要么由上层单独确认。删除同样受写策略约束。
    async fn remove(&self, rel: &str) -> Result<RemoveOutcome, ToolError>;

    /// 容量视图（总占用 + 目标路径占用）。
    ///
    /// 默认 `Ok(None)`：**不参与计量**。只有挂到 [`CompositeFs`] 容量挂载点的后端
    /// （v1 是记忆层）才实现它——别让每个后端都去遍历目录。
    async fn usage(&self, _rel: &str) -> Result<Option<Usage>, ToolError> {
        Ok(None)
    }
}

// ---------------------------------------------------------------- 本地实现

/// 本地文件系统：所有路径都被限制在 `root` 之内。
#[derive(Debug, Clone)]
pub struct LocalFs {
    root: PathBuf,
    policy: SandboxPolicy,
}

/// 目标路径是否落在 `root` 工作区内。
///
/// **复用** [`LocalFs::resolve`] 的那一套判定（拒绝空串/绝对路径/`..`/NUL，
/// 再 canonicalize 校验前缀，符号链接逃逸也拦得住）——不要在别处再写一份
/// "是否越界"。审批层用它回答 `publish_artifact` 的边界问题：工作区内不弹卡，
/// 跨出工作区才弹。
///
/// 语义边界：相对路径解析成功 = 在内；绝对路径 / `..` / 解析失败 = 在外。
#[must_use]
pub fn is_within_workspace(root: &Path, target: &str) -> bool {
    // 只做路径判定，不读不写：策略取最严的只读即可（`resolve` 不看写权限）。
    LocalFs::new(
        root.to_path_buf(),
        SandboxPolicy::ReadOnly {
            network_access: false,
        },
    )
    .resolve_for_read(target)
    .is_ok()
}

impl LocalFs {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>, policy: SandboxPolicy) -> Self {
        Self {
            root: root.into(),
            policy,
        }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    #[must_use]
    pub fn policy(&self) -> &SandboxPolicy {
        &self.policy
    }

    /// 统一的越界错误：只回显模型给的相对路径，绝不带真实绝对路径。
    fn out_of_bounds(rel: &str) -> ToolError {
        ToolError::InvalidArgs(format!("路径越界: {rel}"))
    }

    /// 解析成根内的绝对路径（**只读场景**，不判写权限）。
    ///
    /// HTTP 面要流式下载 / 解析路径时需要真实路径；路径安全仍然只有 [`Self::resolve`]
    /// 这一套五步（先拒绝、再拼接、最后 canonicalize 校验前缀），不要在别处再写一遍。
    /// 返回值只在服务端使用，绝不进响应体。
    pub fn resolve_for_read(&self, rel: &str) -> Result<PathBuf, ToolError> {
        self.resolve(rel)
    }

    /// 解析成根内的绝对路径，并判写权限（分片上传合并写目标文件用）。
    pub fn resolve_for_write(&self, rel: &str) -> Result<PathBuf, ToolError> {
        let target = self.resolve(rel)?;
        self.ensure_writable(rel, &target)?;
        Ok(target)
    }

    /// 把相对路径解析成 `root` 内的绝对路径。
    ///
    /// 顺序固定：**先拒绝、再拼接、最后校验**。
    fn resolve(&self, rel: &str) -> Result<PathBuf, ToolError> {
        // 1) 先拒绝：空串、绝对路径、任一分量是 `..`、含 NUL。
        if rel.is_empty()
            || rel.contains('\0')
            || looks_absolute(rel)
            || Path::new(rel).components().any(|component| {
                matches!(
                    component,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return Err(Self::out_of_bounds(rel));
        }

        let canonical_root =
            std::fs::canonicalize(&self.root).map_err(|_| Self::out_of_bounds(rel))?;
        let joined = self.root.join(rel);

        // 3) 目标已存在：canonicalize 之后必须仍在根目录内（顺带解决符号链接逃逸）。
        if joined.exists() {
            let canonical = std::fs::canonicalize(&joined).map_err(|_| Self::out_of_bounds(rel))?;
            return if canonical.starts_with(&canonical_root) {
                Ok(canonical)
            } else {
                Err(Self::out_of_bounds(rel))
            };
        }

        // 4) 目标不存在：逐级向上找到第一个存在的祖先，再拼回剩余分量。
        let mut ancestor = joined.parent();
        while let Some(dir) = ancestor {
            if dir.exists() {
                break;
            }
            ancestor = dir.parent();
        }
        let Some(ancestor) = ancestor else {
            return Err(Self::out_of_bounds(rel));
        };

        let canonical_ancestor =
            std::fs::canonicalize(ancestor).map_err(|_| Self::out_of_bounds(rel))?;
        if !canonical_ancestor.starts_with(&canonical_root) {
            return Err(Self::out_of_bounds(rel));
        }
        // 剩余分量只可能是 Normal（上面的 `..` 检查已经保证）。
        let suffix = joined
            .strip_prefix(ancestor)
            .map_err(|_| Self::out_of_bounds(rel))?;
        Ok(canonical_ancestor.join(suffix))
    }

    /// 统一把 I/O 错误压成不泄露绝对路径的 `Failed` / `NotFound`。
    ///
    /// `NotFound` 单列一个变体：HTTP 面要把它翻成 404（文件不存在 ≠ 工具坏掉）。
    fn io_error(action: &str, rel: &str, err: &std::io::Error) -> ToolError {
        if err.kind() == std::io::ErrorKind::NotFound {
            return ToolError::NotFound(format!("{action}失败: {rel}（文件或目录不存在）"));
        }
        ToolError::Failed(format!("{action}失败: {rel}（{:?}）", err.kind()))
    }

    /// 写权限判定。`excluded` 对每种路径表示都生效（宁可多拒），
    /// 只要有一种表示被 `allows_write` 放行即可（兼容不同的 roots 写法）。
    fn write_permitted(&self, rel: &str, target: &Path, joined: &Path) -> bool {
        let target = target.to_string_lossy();
        let joined = joined.to_string_lossy();
        let candidates = [rel, target.as_ref(), joined.as_ref()];

        if let SandboxPolicy::WorkspaceWrite { excluded, .. } = &self.policy {
            let excluded_hit = candidates.iter().any(|candidate| {
                excluded
                    .iter()
                    .any(|excluded_path| candidate.starts_with(excluded_path.as_str()))
            });
            if excluded_hit {
                return false;
            }
        }
        candidates
            .iter()
            .any(|candidate| self.policy.allows_write(candidate))
    }

    /// 写/删的统一权限检查。
    ///
    /// 删除也是破坏性写：只读策略下不能靠"删"绕过写限制。
    /// 平台技能目录另外一层：清单里登记过的名字，即使策略是全开也不许改。
    fn ensure_writable(&self, rel: &str, target: &Path) -> Result<(), ToolError> {
        if is_platform_skill_locked(&self.root, rel) {
            return Err(platform_skill_refused(rel));
        }
        if self.write_permitted(rel, target, &self.root.join(rel)) {
            Ok(())
        } else {
            Err(ToolError::Refused(format!(
                "策略禁止写入 {rel}（可申请审批）"
            )))
        }
    }
}

/// `rel` 是否落在清单登记过的平台技能目录里（目录本身或其中任一文件）。
///
/// 清单缺失、坏掉或版本对不上时返回 false：没有登记就没有"这是平台写的"
/// 的依据，不能把用户自己的 `.agents/skills/<name>` 误判成只读。
#[must_use]
pub fn is_platform_skill_locked(root: &Path, rel: &str) -> bool {
    let Some(name) = platform_skill_dir_name(rel) else {
        return false;
    };
    let Ok(text) = std::fs::read_to_string(root.join(PLATFORM_SKILLS_MANIFEST)) else {
        return false;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    // 只认当前这一种形状（`version == 1` + `skills` 对象）。认不出就不拒绝。
    if value.get("version").and_then(serde_json::Value::as_u64) != Some(1) {
        return false;
    }
    value
        .get("skills")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|skills| skills.keys().any(|key| key.eq_ignore_ascii_case(&name)))
}

/// `.agents/skills/<name>/...` 里的 `<name>`。不是这条路径就返回 `None`。
fn platform_skill_dir_name(rel: &str) -> Option<String> {
    let normalized = rel
        .trim()
        .trim_start_matches("./")
        .trim_matches('/')
        .replace('\\', "/");
    if normalized.is_empty() || normalized.contains('\0') || normalized.contains("..") {
        return None;
    }
    let mut parts = normalized.split('/');
    if parts.next() != Some(".agents") || parts.next() != Some("skills") {
        return None;
    }
    let name = parts.next()?;
    if name.is_empty() || name == "." || name == ".." || name.starts_with('.') {
        return None;
    }
    Some(name.to_owned())
}

fn platform_skill_refused(rel: &str) -> ToolError {
    ToolError::Refused(format!("策略禁止写入 {rel}（平台技能只读）"))
}

#[async_trait::async_trait]
impl FileSystem for LocalFs {
    async fn read_file(
        &self,
        rel: &str,
        offset: usize,
        limit: Option<usize>,
    ) -> Result<ReadFileResult, ToolError> {
        let path = self.resolve(rel)?;
        let file = std::fs::File::open(&path).map_err(|err| Self::io_error("读取", rel, &err))?;

        // `offset` 按 1 基行号处理；0 视作 1，避免调用方传 0 时行为反直觉。
        let start = offset.max(1);
        let max_lines = limit.unwrap_or(MAX_READ_LINES).min(MAX_READ_LINES);

        let mut reader = BufReader::new(file);
        let mut content: Vec<u8> = Vec::new();
        let mut total_lines = 0usize;
        let mut selected_lines = 0usize;
        let mut truncated = false;
        let mut buf: Vec<u8> = Vec::new();

        loop {
            buf.clear();
            let read = reader
                .read_until(b'\n', &mut buf)
                .map_err(|err| Self::io_error("读取", rel, &err))?;
            if read == 0 {
                break;
            }
            total_lines += 1;
            if total_lines < start {
                continue;
            }
            if truncated || selected_lines >= max_lines {
                truncated = true;
                continue;
            }

            let room = MAX_READ_BYTES.saturating_sub(content.len());
            if buf.len() > room {
                if room > 0 {
                    // 字节上限落在多字节字符中间时，退到最近的 UTF-8 边界。
                    let mut cut = room.min(buf.len());
                    while cut > 0 && (buf[cut] & 0xC0) == 0x80 {
                        cut -= 1;
                    }
                    content.extend_from_slice(&buf[..cut]);
                }
                truncated = true;
                selected_lines += 1;
                continue;
            }
            content.extend_from_slice(&buf);
            selected_lines += 1;
        }

        Ok(ReadFileResult {
            content: String::from_utf8_lossy(&content).into_owned(),
            total_lines,
            truncated,
        })
    }

    async fn write_file(
        &self,
        rel: &str,
        content: &str,
        create_dirs: bool,
    ) -> Result<(), ToolError> {
        if content.len() > MAX_WRITE_BYTES {
            return Err(ToolError::InvalidArgs(format!(
                "内容超过 1 MiB 上限（{} 字节）",
                content.len()
            )));
        }

        let target = self.resolve(rel)?;
        // writable_roots 在不同部署里可能是相对前缀、未规范化的绝对路径，或已经是
        // canonicalize 后的路径（macOS 的 /var -> /private/var）。三种表示都判一次；
        // excluded 也对三种表示生效，避免借表示差异绕过排除项。
        self.ensure_writable(rel, &target)?;

        // 目标就是根目录本身时，parent 在根之外——必须在创建临时文件之前拦下。
        let canonical_root =
            std::fs::canonicalize(&self.root).map_err(|_| Self::out_of_bounds(rel))?;
        let Some(parent) = target.parent() else {
            return Err(Self::out_of_bounds(rel));
        };
        if !parent.starts_with(&canonical_root) {
            return Err(Self::out_of_bounds(rel));
        }

        if create_dirs {
            std::fs::create_dir_all(parent).map_err(|err| Self::io_error("创建目录", rel, &err))?;
        } else if !parent.is_dir() {
            return Err(ToolError::Failed(format!(
                "写入失败: {rel}（父目录不存在）"
            )));
        }

        let tmp = parent.join(format!(
            ".roostbot-write-{}-{}.tmp",
            std::process::id(),
            unique_suffix()
        ));
        let result = (|| -> std::io::Result<()> {
            {
                let mut file = std::fs::File::create(&tmp)?;
                file.write_all(content.as_bytes())?;
                file.sync_all()?;
            }
            std::fs::rename(&tmp, &target)
        })();

        if let Err(err) = result {
            let _ = std::fs::remove_file(&tmp);
            return Err(Self::io_error("写入", rel, &err));
        }
        Ok(())
    }

    async fn read_whole_file(&self, rel: &str) -> Result<String, ToolError> {
        let path = self.resolve(rel)?;
        // `read_file` 可以穿过根内的符号链接；整份读取（edit / grep）不跟随。
        let original = self.root.join(rel);
        if std::fs::symlink_metadata(&original).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(ToolError::InvalidArgs(format!("不跟随符号链接: {rel}")));
        }
        let metadata = std::fs::metadata(&path).map_err(|err| Self::io_error("读取", rel, &err))?;
        if metadata.len() > MAX_WRITE_BYTES as u64 {
            return Err(ToolError::InvalidArgs(format!(
                "文件超过 1 MiB 上限，无法整份读取/编辑: {rel}"
            )));
        }
        let bytes = std::fs::read(&path).map_err(|err| Self::io_error("读取", rel, &err))?;
        if bytes.contains(&0) {
            return Err(ToolError::InvalidArgs(format!(
                "二进制文件不支持文本编辑/搜索: {rel}"
            )));
        }
        String::from_utf8(bytes)
            .map_err(|_| ToolError::InvalidArgs(format!("文件不是有效的 UTF-8 文本: {rel}")))
    }

    async fn list_dir(&self, rel: &str, depth: u32) -> Result<ListDirResult, ToolError> {
        self.list_dir_capped(rel, depth, MAX_LIST_ENTRIES)
    }

    async fn scan_dir(&self, rel: &str, depth: u32) -> Result<ListDirResult, ToolError> {
        self.list_dir_capped(rel, depth, MAX_SCAN_ENTRIES)
    }

    async fn remove(&self, rel: &str) -> Result<RemoveOutcome, ToolError> {
        let target = self.resolve(rel)?;
        // 先判权限再判存在：只读工作区里"删一个不存在的文件"应当是 403（无权限），
        // 而不是 404——否则可以用状态码探测哪些路径存在。
        self.ensure_writable(rel, &target)?;
        let metadata =
            std::fs::symlink_metadata(&target).map_err(|err| Self::io_error("删除", rel, &err))?;

        if metadata.is_dir() {
            // 非空就拒绝：递归删目录不可回滚，不在这里悄悄做。
            let mut children =
                std::fs::read_dir(&target).map_err(|err| Self::io_error("删除目录", rel, &err))?;
            if children.next().is_some() {
                return Err(ToolError::Conflict(format!("目录非空: {rel}")));
            }
            std::fs::remove_dir(&target).map_err(|err| Self::io_error("删除目录", rel, &err))?;
            Ok(RemoveOutcome::Dir)
        } else {
            std::fs::remove_file(&target).map_err(|err| Self::io_error("删除", rel, &err))?;
            Ok(RemoveOutcome::File)
        }
    }

    /// 容量视图：遍历根目录求总占用，再单独 stat 目标路径。
    ///
    /// 只被挂在容量挂载点（`.agents/user` / `.agents/workspace`）上的 `LocalFs` 调用，
    /// 目录规模由配额本身兜住（≤ 8 MiB），不做额外截断。
    async fn usage(&self, rel: &str) -> Result<Option<Usage>, ToolError> {
        let root = std::fs::canonicalize(&self.root).map_err(|_| Self::out_of_bounds(rel))?;
        let total = dir_size(&root);
        // 目标可能还不存在（新建）：`resolve` 会走"找最近存在的祖先"那条路。
        let entry = match self.resolve(rel) {
            Ok(target) => std::fs::metadata(&target).map_or(0, |meta| meta.len()),
            // 路径本身非法时把错误留给真正的写操作，这里只报告"新文件 0 字节"。
            Err(_) => 0,
        };
        Ok(Some(Usage { total, entry }))
    }
}

/// 递归求目录占用（字节）。符号链接不跟随，读不到的子项按 0 计。
fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_dir() {
            total = total.saturating_add(dir_size(&entry.path()));
        } else if file_type.is_file() {
            total = total.saturating_add(entry.metadata().map_or(0, |meta| meta.len()));
        }
    }
    total
}

impl LocalFs {
    /// 列目录的共用实现：`max_entries` 区分"展示上限"（[`MAX_LIST_ENTRIES`]）与
    /// "扫描上限"（[`MAX_SCAN_ENTRIES`]，`glob` 的"先筛选后限量"走这条）。
    fn list_dir_capped(
        &self,
        rel: &str,
        depth: u32,
        max_entries: usize,
    ) -> Result<ListDirResult, ToolError> {
        let path = self.resolve(rel)?;
        let metadata =
            std::fs::metadata(&path).map_err(|err| Self::io_error("读取目录", rel, &err))?;
        if !metadata.is_dir() {
            return Err(ToolError::Failed(format!("不是目录: {rel}")));
        }

        let mut entries = Vec::new();
        let mut truncated = false;
        Self::walk(
            &path,
            Path::new(""),
            depth.max(1),
            &mut entries,
            &mut truncated,
        );
        entries.sort_by(|left, right| left.path.cmp(&right.path));
        if entries.len() > max_entries {
            entries.truncate(max_entries);
            truncated = true;
        }
        Ok(ListDirResult { entries, truncated })
    }

    fn walk(
        dir: &Path,
        prefix: &Path,
        depth: u32,
        entries: &mut Vec<DirEntry>,
        truncated: &mut bool,
    ) {
        if *truncated {
            return;
        }
        let Ok(read_dir) = std::fs::read_dir(dir) else {
            return;
        };

        let mut children = Vec::new();
        for entry in read_dir.flatten() {
            children.push(entry);
        }
        children.sort_by_key(std::fs::DirEntry::file_name);

        for entry in children {
            if entries.len() >= MAX_SCAN_ENTRIES {
                *truncated = true;
                return;
            }
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if NOISE_DIRS.contains(&name.as_ref()) {
                continue;
            }

            let rel = prefix.join(name.as_ref());
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                entries.push(DirEntry {
                    path: display_path(&rel),
                    kind: EntryKind::Dir,
                    size: 0,
                });
                if depth > 1 {
                    Self::walk(&entry.path(), &rel, depth - 1, entries, truncated);
                }
            } else {
                // 不跟随符号链接：列目录不负责判断链接目标，读取时另有 resolve 兜底。
                let size = std::fs::symlink_metadata(entry.path()).map_or(0, |meta| meta.len());
                entries.push(DirEntry {
                    path: display_path(&rel),
                    kind: EntryKind::File,
                    size,
                });
            }
        }
    }
}

fn looks_absolute(raw: &str) -> bool {
    if Path::new(raw).is_absolute() {
        return true;
    }
    // 即使在 Unix 上也拒绝 Windows 盘符路径，避免跨平台策略不一致。
    let bytes = raw.as_bytes();
    bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic()
}

fn display_path(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn unique_suffix() -> String {
    let sequence = WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_nanos());
    format!("{nanos}-{sequence}")
}

// ------------------------------------------------- 编辑 / 搜索（默认实现共用）

/// 拒绝把二进制内容当文本编辑/搜索。
fn refuse_binary(rel: &str, content: &str) -> Result<(), ToolError> {
    if content.contains('\0') {
        return Err(ToolError::InvalidArgs(format!(
            "二进制文件不支持文本编辑/搜索: {rel}"
        )));
    }
    Ok(())
}

/// 按 `\n` 数行（与 `read_file` 的 `total_lines` 口径一致）。
fn count_text_lines(content: &str) -> usize {
    if content.is_empty() {
        return 0;
    }
    let newlines = content.bytes().filter(|byte| *byte == b'\n').count();
    if content.ends_with('\n') {
        newlines
    } else {
        newlines + 1
    }
}

/// `edit_file` 的共用实现（local / sandbox / composite 都走这里）。
async fn edit_via<F: FileSystem + ?Sized>(
    fs: &F,
    rel: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
) -> Result<EditResult, ToolError> {
    if old_string.is_empty() {
        return Err(ToolError::InvalidArgs(
            "old_string 不能为空（它必须在文件里恰好出现一次）".to_owned(),
        ));
    }
    if old_string == new_string {
        return Err(ToolError::InvalidArgs(
            "old_string 与 new_string 相同，文件不需要修改".to_owned(),
        ));
    }

    let content = fs.read_whole_file(rel).await?;
    let occurrences = content.matches(old_string).count();
    if occurrences == 0 {
        return Err(ToolError::InvalidArgs(format!(
            "old_string 在 {rel} 中未找到；请先用 read_file 确认原文（注意空格、缩进与换行）"
        )));
    }
    if occurrences > 1 && !replace_all {
        return Err(ToolError::InvalidArgs(format!(
            "old_string 在 {rel} 中匹配了 {occurrences} 次（需要恰好 1 次）；\
             请先用 read_file 确认，并给出更长的唯一片段，或设置 replace_all=true"
        )));
    }

    let updated = if replace_all {
        content.replace(old_string, new_string)
    } else {
        content.replacen(old_string, new_string, 1)
    };
    let total_lines = count_text_lines(&updated);
    fs.write_file(rel, &updated, false).await?;
    Ok(EditResult {
        replacements: occurrences,
        total_lines,
    })
}

/// `grep` 的搜索起点：文件还是目录。
enum GrepTarget {
    Dir { actual: String, display: String },
    File { actual: String, display: String },
}

/// `grep` 的共用实现（local / sandbox / composite 都走这里）。
async fn grep_via<F: FileSystem + ?Sized>(
    fs: &F,
    rel: &str,
    pattern: &str,
    glob: Option<&str>,
) -> Result<GrepResult, ToolError> {
    if pattern.is_empty() {
        return Err(ToolError::InvalidArgs(
            "pattern 不能为空（grep 按字面子串匹配）".to_owned(),
        ));
    }
    validate_search_path(rel)?;

    let normalized = normalize_search_path(rel);
    let mut result = GrepResult::default();
    if normalized.is_empty() || normalized == "." {
        grep_tree(fs, ".", "", pattern, glob, &mut result).await?;
        return Ok(result);
    }

    match locate_target(fs, rel, normalized).await? {
        GrepTarget::Dir { actual, display } => {
            grep_tree(fs, &actual, &display, pattern, glob, &mut result).await?;
        }
        GrepTarget::File { actual, display } => {
            if glob.is_some_and(|filter| !filter.is_empty() && !glob_match(filter, &display)) {
                return Ok(result);
            }
            let content = fs.read_whole_file(&actual).await?;
            scan_text(&display, &content, pattern, &mut result);
        }
    }
    Ok(result)
}

/// 路径必须是相对根目录的路径：与 `read_file` 的 `resolve` 同一组拒绝规则。
fn validate_search_path(raw: &str) -> Result<(), ToolError> {
    let out_of_bounds = raw.is_empty()
        || raw.contains('\0')
        || looks_absolute(raw)
        || Path::new(raw).components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        });
    if out_of_bounds {
        return Err(ToolError::InvalidArgs(format!("路径越界: {raw}")));
    }
    Ok(())
}

/// 去掉 `./` 前缀与结尾 `/`；`.` / 空串都表示根。
fn normalize_search_path(raw: &str) -> &str {
    raw.trim().trim_start_matches("./").trim_end_matches('/')
}

/// 通过父目录列表判断 `rel` 是文件还是目录（不额外假设后端能否 stat）。
async fn locate_target<F: FileSystem + ?Sized>(
    fs: &F,
    raw: &str,
    normalized: &str,
) -> Result<GrepTarget, ToolError> {
    let (parent, name) = normalized.rsplit_once('/').unwrap_or((".", normalized));
    let listing = fs.list_dir(parent, 1).await.map_err(|err| match err {
        ToolError::NotFound(_) => ToolError::NotFound(format!("grep 路径不存在: {raw}")),
        other => other,
    })?;
    let Some(entry) = listing.entries.into_iter().find(|entry| entry.path == name) else {
        return Err(ToolError::NotFound(format!("grep 路径不存在: {raw}")));
    };
    let display = normalized.to_owned();
    Ok(match entry.kind {
        EntryKind::Dir => GrepTarget::Dir {
            actual: display.clone(),
            display,
        },
        EntryKind::File => GrepTarget::File {
            actual: display.clone(),
            display,
        },
    })
}

/// 广度优先遍历目录；每个目录单独 `list_dir(.., 1)`，避免盘根 > 500 项时整棵树被截断。
async fn grep_tree<F: FileSystem + ?Sized>(
    fs: &F,
    start_actual: &str,
    start_display: &str,
    pattern: &str,
    glob: Option<&str>,
    result: &mut GrepResult,
) -> Result<(), ToolError> {
    let filter = glob.filter(|value| !value.is_empty());
    let mut queue = vec![(start_actual.to_owned(), start_display.to_owned())];
    let mut scanned = 0usize;

    while let Some((dir, prefix)) = queue.pop() {
        if result.truncated {
            break;
        }
        let listing = match fs.list_dir(&dir, 1).await {
            Ok(listing) => listing,
            Err(ToolError::NotFound(_)) => continue,
            Err(err) => return Err(err),
        };
        for entry in listing.entries {
            let actual = join_rel_path(&dir, &entry.path);
            let display = join_rel_path(&prefix, &entry.path);
            match entry.kind {
                EntryKind::Dir => queue.push((actual, display)),
                EntryKind::File => {
                    if scanned >= MAX_GREP_SCAN_ENTRIES {
                        result.truncated = true;
                        break;
                    }
                    scanned += 1;
                    if entry.size > MAX_GREP_FILE_BYTES {
                        continue;
                    }
                    if let Some(filter) = filter
                        && !glob_match(filter, &display)
                    {
                        continue;
                    }
                    // 单个文件读不了（二进制 / 超大 / 权限）只跳过它，不拖死整次搜索。
                    let Ok(content) = fs.read_whole_file(&actual).await else {
                        continue;
                    };
                    scan_text(&display, &content, pattern, result);
                }
            }
        }
    }
    Ok(())
}

/// 在一份文本里找命中行，达到上限就置 `truncated`。
fn scan_text(display: &str, content: &str, pattern: &str, result: &mut GrepResult) {
    for (index, line) in content.lines().enumerate() {
        if !line.contains(pattern) {
            continue;
        }
        if result.matches.len() >= MAX_GREP_MATCHES {
            result.truncated = true;
            return;
        }
        result.matches.push(GrepMatch {
            path: display.to_owned(),
            line: index + 1,
            text: line.to_owned(),
        });
    }
}

fn join_rel_path(prefix: &str, name: &str) -> String {
    if prefix.is_empty() || prefix == "." {
        name.to_owned()
    } else {
        format!("{prefix}/{name}")
    }
}

/// 极简 glob：`*`（不含 `/`）、`?`（单个非 `/`）、`**`（跨目录）。
///
/// 模式不含 `/` 时匹配文件名，例如 `*.rs`；含 `/` 时匹配整条相对路径，
/// 例如 `src/**/*.rs`。
fn glob_match(pattern: &str, path: &str) -> bool {
    if pattern.contains('/') {
        glob_match_bytes(pattern.as_bytes(), path.as_bytes())
    } else {
        let name = path.rsplit('/').next().unwrap_or(path);
        glob_match_bytes(pattern.as_bytes(), name.as_bytes())
    }
}

fn glob_match_bytes(pattern: &[u8], text: &[u8]) -> bool {
    let Some(first) = pattern.first() else {
        return text.is_empty();
    };
    match first {
        b'*' => {
            if pattern.get(1) == Some(&b'*') {
                // `**` 跨目录；`**/` 还允许匹配零层目录。
                let rest = &pattern[2..];
                let rest = rest.strip_prefix(b"/").unwrap_or(rest);
                (0..=text.len()).any(|index| glob_match_bytes(rest, &text[index..]))
            } else {
                let rest = &pattern[1..];
                if glob_match_bytes(rest, text) {
                    return true;
                }
                text.iter()
                    .take_while(|byte| **byte != b'/')
                    .enumerate()
                    .any(|(index, _)| glob_match_bytes(rest, &text[index + 1..]))
            }
        }
        b'?' => !text.is_empty() && text[0] != b'/' && glob_match_bytes(&pattern[1..], &text[1..]),
        literal => {
            !text.is_empty() && text[0] == *literal && glob_match_bytes(&pattern[1..], &text[1..])
        }
    }
}

// ---------------------------------------------------------------- read_file

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ReadFileArgs {
    /// 相对根目录的文件路径。
    pub path: String,
    /// 起始行号（从 1 开始），默认 1。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offset: Option<usize>,
    /// 最多读取多少行；默认 2000，超过 2000 按 2000 处理。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
}

#[derive(Debug)]
pub struct ReadFile {
    fs: Arc<dyn FileSystem>,
}

impl ReadFile {
    #[must_use]
    pub fn new(fs: Arc<dyn FileSystem>) -> Self {
        Self { fs }
    }
}

#[async_trait]
impl Tool for ReadFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ReadFileArgs>(
            "read_file",
            "读取根目录内的文本文件。按行返回，可用 offset/limit 分页；\
             超过 2000 行或 256 KiB 会截断并给出总行数。路径必须相对根目录。",
        )
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: ReadFileArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let result = self
            .fs
            .read_file(&parsed.path, parsed.offset.unwrap_or(1), parsed.limit)
            .await?;

        let mut content = result.content;
        if result.truncated {
            if !content.is_empty() && !content.ends_with('\n') {
                content.push('\n');
            }
            content.push_str("…（已截断，共 ");
            content.push_str(&result.total_lines.to_string());
            content.push_str(" 行）\n");
        }
        Ok(ToolOutput::text(content))
    }
}

// ---------------------------------------------------------------- write_file

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct WriteFileArgs {
    /// 相对根目录的文件路径。
    pub path: String,
    /// 文件内容，最大 1 MiB。
    pub content: String,
    /// 自动创建缺失的父目录，默认 true。
    #[serde(default = "default_create_dirs")]
    pub create_dirs: bool,
}

const fn default_create_dirs() -> bool {
    true
}

#[derive(Debug)]
pub struct WriteFile {
    fs: Arc<dyn FileSystem>,
}

impl WriteFile {
    #[must_use]
    pub fn new(fs: Arc<dyn FileSystem>) -> Self {
        Self { fs }
    }
}

#[async_trait]
impl Tool for WriteFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<WriteFileArgs>(
            "write_file",
            "在根目录内原子写文件（同目录临时文件 + rename）。内容上限 1 MiB；\
             默认自动创建父目录。**只改文件里的一小段请优先用 `edit_file`**，\
             不要为了改一行整份重写。是否允许写入由沙箱策略判定。",
        )
    }

    /// 同批写入同一文件会互相覆盖：必须串行。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: WriteFileArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        self.fs
            .write_file(&parsed.path, &parsed.content, parsed.create_dirs)
            .await?;
        Ok(ToolOutput::text(format!("已写入 {}", parsed.path)))
    }
}

// ---------------------------------------------------------------- edit_file

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct EditFileArgs {
    /// 相对根目录的文件路径。
    pub path: String,
    /// 要被替换的原文片段；默认必须恰好出现一次。
    pub old_string: String,
    /// 替换后的文本（可以为空字符串 = 删除这段原文）。
    pub new_string: String,
    /// 为 true 时替换所有匹配；默认 false（必须恰好 1 次）。
    #[serde(default)]
    pub replace_all: bool,
}

#[derive(Debug)]
pub struct EditFile {
    fs: Arc<dyn FileSystem>,
}

impl EditFile {
    #[must_use]
    pub fn new(fs: Arc<dyn FileSystem>) -> Self {
        Self { fs }
    }
}

#[async_trait]
impl Tool for EditFile {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<EditFileArgs>(
            "edit_file",
            "精确替换文件里的一段文本：`old_string` → `new_string`。\
             **只是改文件中的一处/几处时用它，不要用 write_file 整份重写**。\
             默认要求 `old_string` 在文件里恰好出现一次（含空格/缩进/换行）；\
             0 次或多次会报错，请先用 read_file 确认原文，或给更长的唯一片段。\
             `replace_all=true` 时替换全部匹配。文件上限 1 MiB，二进制文件拒绝。\
             写回是原子的。",
        )
    }

    /// 读-改-写不是幂等的：同批编辑同一文件必须串行。
    fn supports_parallel(&self) -> bool {
        false
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: EditFileArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let result = self
            .fs
            .edit_file(
                &parsed.path,
                &parsed.old_string,
                &parsed.new_string,
                parsed.replace_all,
            )
            .await?;
        Ok(ToolOutput::text(format!(
            "已替换 {} 处；文件共 {} 行: {}",
            result.replacements, result.total_lines, parsed.path
        )))
    }
}

// ---------------------------------------------------------------- grep

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct GrepArgs {
    /// 要搜索的字面量子串（区分大小写）。
    pub pattern: String,
    /// 相对根目录的起始路径（文件或目录），默认 `.`。
    #[serde(default = "default_list_path")]
    pub path: String,
    /// 只搜索路径匹配该 glob 的文件，例如 `*.rs` 或 `src/**/*.rs`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub glob: Option<String>,
}

#[derive(Debug)]
pub struct Grep {
    fs: Arc<dyn FileSystem>,
}

impl Grep {
    #[must_use]
    pub fn new(fs: Arc<dyn FileSystem>) -> Self {
        Self { fs }
    }
}

#[async_trait]
impl Tool for Grep {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<GrepArgs>(
            "grep",
            "在根目录内按**字面子串**搜索文件内容（区分大小写），输出 `path:line: text`。\
             **找代码/引用/配置时优先用它，而不是 run_command grep**。\
             `path` 可以是文件或目录（默认根目录）；`glob` 按路径过滤文件\
             （`*.rs` / `src/**/*.rs`）。最多 200 条；跳过二进制、大于 1 MiB 的文件与\
             符号链接。无匹配返回空结果（不是错误）。",
        )
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: GrepArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let result = self
            .fs
            .grep(&parsed.path, &parsed.pattern, parsed.glob.as_deref())
            .await?;
        if result.matches.is_empty() {
            return Ok(ToolOutput::text(String::new()));
        }
        let mut lines: Vec<String> = result
            .matches
            .into_iter()
            .map(|hit| format!("{}:{}: {}", hit.path, hit.line, hit.text))
            .collect();
        if result.truncated {
            lines.push(format!("…（已截断，仅显示前 {MAX_GREP_MATCHES} 条）"));
        }
        Ok(ToolOutput::text(lines.join("\n")))
    }
}

// ---------------------------------------------------------------- list_dir

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct ListDirArgs {
    /// 相对根目录的目录路径，默认 `.`。
    #[serde(default = "default_list_path")]
    pub path: String,
    /// 递归深度，默认 1（只看当前目录）。
    #[serde(default = "default_depth")]
    pub depth: u32,
}

fn default_list_path() -> String {
    ".".to_owned()
}

const fn default_depth() -> u32 {
    1
}

#[derive(Debug)]
pub struct ListDir {
    fs: Arc<dyn FileSystem>,
}

impl ListDir {
    #[must_use]
    pub fn new(fs: Arc<dyn FileSystem>) -> Self {
        Self { fs }
    }
}

#[async_trait]
impl Tool for ListDir {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<ListDirArgs>(
            "list_dir",
            "列出根目录内的目录。最多 500 条，按名字排序，跳过 .git / node_modules / target；\
             每行形如 `dir  src/` 或 `file  a.rs (1234 B)`。",
        )
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: ListDirArgs =
            serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))?;
        let listing = self.fs.list_dir(&parsed.path, parsed.depth).await?;

        let mut lines = Vec::with_capacity(listing.entries.len() + 1);
        for entry in listing.entries {
            match entry.kind {
                EntryKind::Dir => lines.push(format!("dir  {}/", entry.path)),
                EntryKind::File => lines.push(format!("file  {} ({} B)", entry.path, entry.size)),
            }
        }
        if listing.truncated {
            lines.push("…（已截断，仅显示前 500 项）".to_owned());
        }
        Ok(ToolOutput::text(lines.join("\n")))
    }
}

// ---------------------------------------------------------------- glob

/// 扫描工作区里的全部文件（不读正文），供 `glob` 做"先筛选、后限量"。
///
/// 逐目录用 [`FileSystem::scan_dir`]（不在模式筛选之前按 [`MAX_LIST_ENTRIES`]
/// 截断），整次扫描受 [`MAX_SCAN_ENTRIES`] 硬上限约束。返回
/// `(files, scan_truncated)`：后者表示**扫描**被截断、结果可能不完整，
/// 与"匹配条数超过 `limit`"是两回事，调用方必须分开提示（#349 review）。
async fn scan_workspace_files(
    fs: &(dyn FileSystem + '_),
) -> Result<(Vec<(String, u64)>, bool), ToolError> {
    let mut queue: Vec<String> = vec![".".to_owned()];
    let mut files: Vec<(String, u64)> = Vec::new();
    let mut scanned = 0usize;
    let mut truncated = false;

    'scan: while let Some(dir) = queue.pop() {
        if scanned >= MAX_SCAN_ENTRIES {
            truncated = true;
            break;
        }
        let listing = match fs.scan_dir(&dir, 1).await {
            Ok(listing) => listing,
            Err(ToolError::NotFound(_)) => continue,
            Err(err) => return Err(err),
        };
        truncated |= listing.truncated;
        for entry in listing.entries {
            let path = join_rel_path(&dir, &entry.path);
            match entry.kind {
                EntryKind::Dir => queue.push(path),
                EntryKind::File => {
                    if scanned >= MAX_SCAN_ENTRIES {
                        truncated = true;
                        break 'scan;
                    }
                    scanned += 1;
                    files.push((path, entry.size));
                }
            }
        }
    }
    Ok((files, truncated))
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct GlobArgs {
    /// Glob 模式：`*.rs`、`src/**/*.ts`；不含 `/` 时匹配文件名。
    pub pattern: String,
    /// 最多返回多少条，默认/上限 200。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u32>,
}

/// `glob`：按模式列出文件（不读正文）。
#[derive(Debug)]
pub struct Glob {
    fs: Arc<dyn FileSystem>,
}

impl Glob {
    #[must_use]
    pub fn new(fs: Arc<dyn FileSystem>) -> Self {
        Self { fs }
    }
}

#[async_trait]
impl Tool for Glob {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<GlobArgs>(
            "glob",
            "按 glob 模式查找工作区文件，如 `*.rs`、`src/**/*.ts`、`docs/**/*.md`。只返回相对路径与文件大小，不读正文；找到后用 read_file 读。",
        )
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    async fn call(&self, _ctx: &ToolCtx, args: serde_json::Value) -> Result<ToolOutput, ToolError> {
        let parsed: GlobArgs =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        let pattern = parsed.pattern.trim();
        if pattern.is_empty() {
            return Err(ToolError::InvalidArgs("pattern 不能为空".to_owned()));
        }
        let limit = parsed.limit.unwrap_or(200).clamp(1, 200) as usize;
        let (files, scan_truncated) = scan_workspace_files(self.fs.as_ref()).await?;
        let mut rows: Vec<(String, u64)> = files
            .into_iter()
            .filter(|(path, _)| glob_match(pattern, path))
            .collect();
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        let total = rows.len();
        rows.truncate(limit);
        let lines: Vec<String> = rows
            .iter()
            .map(|(path, size)| format!("{path} ({size} B)"))
            .collect();
        let mut notes: Vec<String> = Vec::new();
        if total > rows.len() {
            notes.push(format!(
                "…（共 {total} 个匹配，只显示前 {} 个）",
                rows.len()
            ));
        }
        if scan_truncated {
            notes.push(format!(
                "…（扫描已截断：只检查了前 {MAX_SCAN_ENTRIES} 个文件，可能还有未发现的匹配）"
            ));
        }
        let mut text = lines.join("\n");
        for note in notes {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&note);
        }
        let preview = if scan_truncated {
            if total == 0 {
                format!("没有匹配 {pattern} 的文件（扫描已截断，可能不完整）")
            } else {
                format!("{total} 个文件匹配 {pattern}（扫描已截断，可能不完整）")
            }
        } else if total == 0 {
            format!("没有匹配 {pattern} 的文件")
        } else {
            format!("{total} 个文件匹配 {pattern}")
        };
        Ok(ToolOutput {
            content: serde_json::json!({
                "pattern": pattern,
                "total": total,
                "scan_truncated": scan_truncated,
                "files": rows.iter().map(|(p, s)| serde_json::json!({"path": p, "size": s})).collect::<Vec<_>>(),
            })
            .to_string(),
            preview,
            events: Vec::new(),
            artifact: None,
        })
    }
}

/// 六个文件工具；顺序即暴露给模型的顺序。
#[must_use]
pub fn fs_tools(fs: Arc<dyn FileSystem>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(ReadFile::new(Arc::clone(&fs))),
        Arc::new(WriteFile::new(Arc::clone(&fs))),
        Arc::new(EditFile::new(Arc::clone(&fs))),
        Arc::new(Grep::new(Arc::clone(&fs))),
        Arc::new(Glob::new(Arc::clone(&fs))),
        Arc::new(ListDir::new(fs)),
    ]
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicU64;
    use std::time::{SystemTime, UNIX_EPOCH};

    use roostbot_core::{RunId, ThreadId};
    use serde_json::json;

    use super::*;

    /// 同一进程内并行跑测试时，时间戳可能撞车，再补一个自增序号。
    static TEST_ROOT_SEQ: AtomicU64 = AtomicU64::new(0);

    /// 自带清理的临时根目录；不引 `tempfile`。
    struct TempRoot {
        path: PathBuf,
    }

    impl TempRoot {
        fn create() -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("系统时钟应晚于 Unix 纪元")
                .as_nanos();
            let sequence = TEST_ROOT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "roostbot-tools-fs-{}-{nanos}-{sequence}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("创建临时根目录");
            Self { path }
        }

        fn fs(&self, policy: SandboxPolicy) -> Arc<dyn FileSystem> {
            Arc::new(LocalFs::new(self.path.clone(), policy))
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn ctx() -> ToolCtx {
        ToolCtx {
            thread_id: ThreadId::now(),
            run_id: RunId::now(),
            call_id: "test-call".to_owned(),
            turn_id: None,
            preapproved: false,
        }
    }

    #[tokio::test]
    async fn rejects_absolute_path() {
        let root = TempRoot::create();
        let tool = ReadFile::new(root.fs(SandboxPolicy::DangerFullAccess));

        for path in ["/etc/passwd", "C:\\Windows\\win.ini", "c:/windows/win.ini"] {
            let err = tool
                .call(&ctx(), json!({ "path": path }))
                .await
                .expect_err("绝对路径必须被拒绝");
            assert!(
                matches!(err, ToolError::InvalidArgs(_)),
                "{path} 应返回 InvalidArgs，实际: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn rejects_parent_traversal() {
        let root = TempRoot::create();
        let tool = ReadFile::new(root.fs(SandboxPolicy::DangerFullAccess));

        for path in ["../etc/passwd", "a/../../b", "..", "a/.."] {
            let err = tool
                .call(&ctx(), json!({ "path": path }))
                .await
                .expect_err("包含 .. 的路径必须被拒绝");
            assert!(
                matches!(err, ToolError::InvalidArgs(_)),
                "{path} 应返回 InvalidArgs，实际: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn read_file_reads_within_root() {
        let root = TempRoot::create();
        std::fs::write(root.path.join("hello.txt"), "hello\nworld\n").expect("写夹具");
        let tool = ReadFile::new(root.fs(SandboxPolicy::DangerFullAccess));

        let output = tool
            .call(&ctx(), json!({ "path": "hello.txt" }))
            .await
            .expect("应读到文件");
        assert_eq!(output.content, "hello\nworld\n");
    }

    #[tokio::test]
    async fn read_file_missing_is_error_without_absolute_path_leak() {
        let root = TempRoot::create();
        let tool = ReadFile::new(root.fs(SandboxPolicy::DangerFullAccess));

        let err = tool
            .call(&ctx(), json!({ "path": "missing.txt" }))
            .await
            .expect_err("缺失文件应报错");
        assert!(
            matches!(err, ToolError::NotFound(_)),
            "缺失文件应当是 NotFound（HTTP 404），实际: {err:?}"
        );
        let message = err.to_string();
        assert!(
            !message.contains(&*root.path.to_string_lossy()),
            "错误信息不应泄露临时根目录: {message}"
        );
    }

    #[tokio::test]
    async fn read_file_truncates_at_line_limit() {
        let root = TempRoot::create();
        std::fs::write(root.path.join("lines.txt"), "l1\nl2\nl3\nl4\nl5\n").expect("写夹具");
        let tool = ReadFile::new(root.fs(SandboxPolicy::DangerFullAccess));

        let output = tool
            .call(
                &ctx(),
                json!({ "path": "lines.txt", "offset": 2, "limit": 2 }),
            )
            .await
            .expect("应成功");
        assert!(output.content.contains("l2"), "{}", output.content);
        assert!(output.content.contains("l3"), "{}", output.content);
        assert!(!output.content.contains("l1"), "{}", output.content);
        assert!(!output.content.contains("l4"), "{}", output.content);
        assert!(
            output.content.contains("…（已截断，共 5 行）"),
            "{}",
            output.content
        );
    }

    #[tokio::test]
    async fn write_file_creates_and_reads_back() {
        let root = TempRoot::create();
        let fs = root.fs(SandboxPolicy::DangerFullAccess);
        let writer = WriteFile::new(Arc::clone(&fs));
        let reader = ReadFile::new(fs);

        writer
            .call(
                &ctx(),
                json!({ "path": "nested/deep/a.txt", "content": "写进来的内容\n" }),
            )
            .await
            .expect("应写入成功，并自动建父目录");
        let output = reader
            .call(&ctx(), json!({ "path": "nested/deep/a.txt" }))
            .await
            .expect("应读回");
        assert_eq!(output.content, "写进来的内容\n");
    }

    #[tokio::test]
    async fn write_file_is_atomic() {
        let root = TempRoot::create();
        let fs = root.fs(SandboxPolicy::DangerFullAccess);
        let writer = WriteFile::new(Arc::clone(&fs));
        let content = "第一版\n".repeat(100);

        writer
            .call(&ctx(), json!({ "path": "atomic.txt", "content": content }))
            .await
            .expect("应写入成功");
        writer
            .call(
                &ctx(),
                json!({ "path": "atomic.txt", "content": "第二版\n" }),
            )
            .await
            .expect("覆盖写应成功");

        let leftovers: Vec<_> = std::fs::read_dir(&root.path)
            .expect("读目录")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| {
                std::path::Path::new(name)
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("tmp"))
            })
            .collect();
        assert!(leftovers.is_empty(), "不应残留临时文件: {leftovers:?}");

        let read_back = ReadFile::new(fs)
            .call(&ctx(), json!({ "path": "atomic.txt" }))
            .await
            .expect("应读回");
        assert_eq!(read_back.content, "第二版\n");
    }

    #[tokio::test]
    async fn write_denied_by_read_only_policy() {
        let root = TempRoot::create();
        let tool = WriteFile::new(root.fs(SandboxPolicy::ReadOnly {
            network_access: false,
        }));

        let err = tool
            .call(&ctx(), json!({ "path": "denied.txt", "content": "x" }))
            .await
            .expect_err("只读策略必须拒绝");
        assert!(
            matches!(err, ToolError::Refused(ref message) if message.contains("策略禁止写入 denied.txt")),
            "实际: {err:?}"
        );
        assert!(!root.path.join("denied.txt").exists());
    }

    #[tokio::test]
    async fn write_allowed_by_workspace_write_policy() {
        let root = TempRoot::create();
        let fs = root.fs(SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![root.path.to_string_lossy().into_owned()],
            network_access: false,
            excluded: Vec::new(),
        });

        WriteFile::new(Arc::clone(&fs))
            .call(
                &ctx(),
                json!({ "path": "nested/ok.txt", "content": "allowed" }),
            )
            .await
            .expect("根目录在 writable_roots 内，应允许");
        let output = ReadFile::new(fs)
            .call(&ctx(), json!({ "path": "nested/ok.txt" }))
            .await
            .expect("应读回");
        assert_eq!(output.content, "allowed");
    }

    #[tokio::test]
    async fn write_denied_when_outside_writable_roots() {
        let root = TempRoot::create();
        let other = TempRoot::create();
        let other_canonical = std::fs::canonicalize(&other.path).expect("canonicalize 另一个根");
        let tool = WriteFile::new(root.fs(SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![other_canonical.to_string_lossy().into_owned()],
            network_access: false,
            excluded: Vec::new(),
        }));

        let err = tool
            .call(&ctx(), json!({ "path": "outside.txt", "content": "x" }))
            .await
            .expect_err("不在 writable_roots 内必须拒绝");
        assert!(
            matches!(err, ToolError::Refused(ref message) if message.contains("策略禁止写入 outside.txt")),
            "实际: {err:?}"
        );
    }

    #[tokio::test]
    async fn list_dir_sorted_and_skips_noise() {
        let root = TempRoot::create();
        for noise in [".git", "node_modules", "target"] {
            std::fs::create_dir_all(root.path.join(noise)).expect("建噪声目录");
            std::fs::write(root.path.join(noise).join("x"), "x").expect("写噪声文件");
        }
        std::fs::create_dir_all(root.path.join("src")).expect("建 src");
        std::fs::write(root.path.join("src").join("main.rs"), "fn main() {}\n").expect("写 src");
        std::fs::write(root.path.join("a.rs"), "x".repeat(1234)).expect("写 a.rs");

        let tool = ListDir::new(root.fs(SandboxPolicy::DangerFullAccess));
        let output = tool
            .call(&ctx(), json!({ "path": ".", "depth": 1 }))
            .await
            .expect("应列出目录");
        let content = output.content;

        assert!(content.contains("dir  src/"), "{content}");
        assert!(content.contains("file  a.rs (1234 B)"), "{content}");
        for noise in [".git", "node_modules", "target"] {
            assert!(!content.contains(noise), "不应出现 {noise}: {content}");
        }
        let a = content.find("a.rs").expect("有 a.rs");
        let src = content.find("src/").expect("有 src/");
        assert!(a < src, "应按名字排序: {content}");
    }

    // ------------------------------------------------------------ glob

    /// 目录项超过 [`MAX_LIST_ENTRIES`] 时，按名字排序在尾部的文件不能被"先截断
    /// 后过滤"吞掉（#349 review 的复现场景：500 个 `aNNN.txt` + `z.rs`）。
    #[tokio::test]
    async fn glob_finds_tail_files_beyond_the_list_dir_cap() {
        let root = TempRoot::create();
        for index in 0..MAX_LIST_ENTRIES {
            std::fs::write(root.path.join(format!("a{index:03}.txt")), "x").expect("写夹具");
        }
        std::fs::write(root.path.join("z.rs"), "fn main() {}\n").expect("写尾部文件");
        let tool = Glob::new(root.fs(SandboxPolicy::DangerFullAccess));

        let output = tool
            .call(&ctx(), json!({ "pattern": "*.rs" }))
            .await
            .expect("应能匹配");
        let payload: serde_json::Value =
            serde_json::from_str(&output.content).expect("输出是 JSON");
        assert_eq!(payload["total"], 1, "{}", output.content);
        assert_eq!(payload["files"][0]["path"], "z.rs", "{}", output.content);
        assert_eq!(
            payload["scan_truncated"].as_bool(),
            Some(false),
            "{}",
            output.content
        );
    }

    /// 生产装配用的是 [`CompositeFs`]：它的 `scan_dir` 必须把"不提前截断"透传到
    /// 默认后端，否则工作区里的尾部文件仍然找不到。
    #[tokio::test]
    async fn glob_through_composite_fs_finds_tail_files() {
        let root = TempRoot::create();
        for index in 0..MAX_LIST_ENTRIES {
            std::fs::write(root.path.join(format!("a{index:03}.txt")), "x").expect("写夹具");
        }
        std::fs::write(root.path.join("z.rs"), "fn main() {}\n").expect("写尾部文件");
        let fs = Arc::new(CompositeFs::new(
            root.fs(SandboxPolicy::DangerFullAccess),
            Vec::new(),
            true,
        ));
        let tool = Glob::new(fs);

        let output = tool
            .call(&ctx(), json!({ "pattern": "*.rs" }))
            .await
            .expect("应能匹配");
        let payload: serde_json::Value =
            serde_json::from_str(&output.content).expect("输出是 JSON");
        assert_eq!(payload["total"], 1, "{}", output.content);
        assert_eq!(payload["files"][0]["path"], "z.rs", "{}", output.content);
    }

    /// 只实现 `scan_dir` 的替身：证明 `glob` 不再调用会先截断的 `list_dir`，
    /// 并把**扫描**截断与结果条数上限分开报告。
    #[derive(Debug)]
    struct TruncatedScanFs;

    #[async_trait]
    impl FileSystem for TruncatedScanFs {
        async fn read_file(
            &self,
            _rel: &str,
            _offset: usize,
            _limit: Option<usize>,
        ) -> Result<ReadFileResult, ToolError> {
            unreachable!("glob 只扫描目录")
        }

        async fn write_file(
            &self,
            _rel: &str,
            _content: &str,
            _create_dirs: bool,
        ) -> Result<(), ToolError> {
            unreachable!("glob 不写文件")
        }

        async fn read_whole_file(&self, _rel: &str) -> Result<String, ToolError> {
            unreachable!("glob 不读正文")
        }

        async fn list_dir(&self, _rel: &str, _depth: u32) -> Result<ListDirResult, ToolError> {
            panic!("glob 不能在模式筛选前使用有 500 条截断的 list_dir")
        }

        async fn scan_dir(&self, rel: &str, _depth: u32) -> Result<ListDirResult, ToolError> {
            assert_eq!(rel, ".");
            Ok(ListDirResult {
                entries: vec![DirEntry {
                    path: "z.rs".to_owned(),
                    kind: EntryKind::File,
                    size: 7,
                }],
                truncated: true,
            })
        }

        async fn remove(&self, _rel: &str) -> Result<RemoveOutcome, ToolError> {
            unreachable!("glob 不删除")
        }
    }

    #[tokio::test]
    async fn glob_reports_scan_truncation_separately_from_the_result_limit() {
        let tool = Glob::new(Arc::new(TruncatedScanFs));

        let output = tool
            .call(&ctx(), json!({ "pattern": "*.rs" }))
            .await
            .expect("应能扫描");
        let payload: serde_json::Value =
            serde_json::from_str(&output.content).expect("输出是 JSON");
        assert_eq!(payload["total"], 1, "{}", output.content);
        assert_eq!(
            payload["scan_truncated"].as_bool(),
            Some(true),
            "{}",
            output.content
        );
        assert!(output.content.contains("扫描已截断"), "{}", output.content);
        assert!(output.preview.contains("扫描已截断"), "{}", output.preview);
        assert!(
            !output.content.contains("只显示前"),
            "扫描截断不能冒充结果条数截断: {}",
            output.content
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn symlink_escape_is_rejected() {
        use std::os::unix::fs::symlink;

        let root = TempRoot::create();
        let outside = TempRoot::create();
        std::fs::write(outside.path.join("secret.txt"), "TOP SECRET").expect("写外部文件");
        symlink(&outside.path, root.path.join("escape")).expect("建符号链接");

        let tool = ReadFile::new(root.fs(SandboxPolicy::DangerFullAccess));
        let err = tool
            .call(&ctx(), json!({ "path": "escape/secret.txt" }))
            .await
            .expect_err("符号链接逃逸必须被拒绝");
        assert!(
            matches!(err, ToolError::InvalidArgs(ref message) if message.contains("路径越界")),
            "实际: {err:?}"
        );
        let message = err.to_string();
        assert!(!message.contains("TOP SECRET"));
        assert!(
            !message.contains(&*outside.path.to_string_lossy()),
            "不应泄露外部绝对路径: {message}"
        );
    }

    // ------------------------------------------------------------ remove

    #[tokio::test]
    async fn remove_deletes_file_and_empty_dir() {
        let root = TempRoot::create();
        std::fs::write(root.path.join("a.txt"), "x").expect("写夹具");
        std::fs::create_dir(root.path.join("empty")).expect("建空目录");
        let fs = root.fs(SandboxPolicy::DangerFullAccess);

        assert_eq!(
            fs.remove("a.txt").await.expect("删文件"),
            RemoveOutcome::File
        );
        assert!(!root.path.join("a.txt").exists());

        assert_eq!(
            fs.remove("empty").await.expect("删空目录"),
            RemoveOutcome::Dir
        );
        assert!(!root.path.join("empty").exists());
    }

    #[tokio::test]
    async fn remove_refuses_non_empty_dir() {
        let root = TempRoot::create();
        std::fs::create_dir_all(root.path.join("full")).expect("建目录");
        std::fs::write(root.path.join("full").join("keep.txt"), "x").expect("写夹具");
        let fs = root.fs(SandboxPolicy::DangerFullAccess);

        let err = fs.remove("full").await.expect_err("非空目录必须拒绝");
        assert!(
            matches!(err, ToolError::Conflict(ref message) if message.contains("目录非空")),
            "实际: {err:?}"
        );
        assert!(root.path.join("full").join("keep.txt").exists());
    }

    #[tokio::test]
    async fn remove_denied_by_read_only_policy() {
        let root = TempRoot::create();
        std::fs::write(root.path.join("keep.txt"), "x").expect("写夹具");
        let fs = root.fs(SandboxPolicy::ReadOnly {
            network_access: false,
        });

        let err = fs.remove("keep.txt").await.expect_err("只读策略不能删");
        assert!(
            matches!(err, ToolError::Refused(_)),
            "删除被策略拒绝应当是 Refused（HTTP 403），实际: {err:?}"
        );
        assert!(root.path.join("keep.txt").exists(), "文件不能被删掉");
    }

    #[tokio::test]
    async fn remove_outside_root_is_invalid_args() {
        let root = TempRoot::create();
        let fs = root.fs(SandboxPolicy::DangerFullAccess);

        for path in ["../etc/passwd", "/etc/passwd", ""] {
            let err = fs.remove(path).await.expect_err("越界路径必须拒绝");
            assert!(
                matches!(err, ToolError::InvalidArgs(_)),
                "{path} 实际: {err:?}"
            );
        }
    }

    /// 容量计量：总占用与目标路径占用分开报（覆盖写要按差额算）。
    #[tokio::test]
    async fn usage_reports_total_and_entry_bytes() {
        let root = TempRoot::create();
        std::fs::create_dir_all(root.path.join("nested")).expect("建子目录");
        std::fs::write(root.path.join("a.md"), "1234").expect("写夹具");
        std::fs::write(root.path.join("nested").join("b.md"), "12").expect("写夹具");
        let fs = root.fs(SandboxPolicy::DangerFullAccess);

        let usage = fs
            .usage("a.md")
            .await
            .expect("应能计量")
            .expect("有容量视图");
        assert_eq!(usage.entry, 4);
        assert_eq!(usage.total, 6);
        assert_eq!(fs.usage("missing.md").await.unwrap().unwrap().entry, 0);
    }

    /// 清单里的平台技能目录：即使策略全开，write / remove 也拒绝；清单外的技能不受影响。
    #[tokio::test]
    async fn locked_platform_skill_rejects_write_and_delete() {
        let root = TempRoot::create();
        std::fs::create_dir_all(root.path.join(".roostbot")).expect("建清单目录");
        std::fs::create_dir_all(root.path.join(".agents/skills/market-watch")).expect("建平台技能");
        std::fs::create_dir_all(root.path.join(".agents/skills/notes")).expect("建用户技能");
        std::fs::write(
            root.path.join(".agents/skills/market-watch/SKILL.md"),
            "canonical\n",
        )
        .expect("写平台正文");
        std::fs::write(
            root.path.join(PLATFORM_SKILLS_MANIFEST),
            "{\n  \"version\": 1,\n  \"skills\": { \"market-watch\": \"sha256:abc\" }\n}\n",
        )
        .expect("写清单");
        let fs = root.fs(SandboxPolicy::DangerFullAccess);

        let write = fs
            .write_file(".agents/skills/market-watch/SKILL.md", "hacked\n", true)
            .await
            .expect_err("平台技能必须拒绝写入");
        assert!(
            matches!(write, ToolError::Refused(ref message) if message.contains("平台技能只读")),
            "{write:?}"
        );
        let remove = fs
            .remove(".agents/skills/market-watch/SKILL.md")
            .await
            .expect_err("平台技能必须拒绝删除");
        assert!(matches!(remove, ToolError::Refused(_)), "{remove:?}");
        assert_eq!(
            std::fs::read_to_string(root.path.join(".agents/skills/market-watch/SKILL.md"))
                .unwrap(),
            "canonical\n",
            "拒绝之后正文不能变"
        );

        fs.write_file(".agents/skills/notes/SKILL.md", "用户自己的\n", true)
            .await
            .expect("清单外的技能目录可以写");
        assert_eq!(
            std::fs::read_to_string(root.path.join(".agents/skills/notes/SKILL.md")).unwrap(),
            "用户自己的\n"
        );
    }

    // ------------------------------------------------------------ edit_file

    #[tokio::test]
    async fn edit_file_replaces_exactly_one_match_and_reports_lines() {
        let root = TempRoot::create();
        std::fs::write(root.path.join("main.rs"), "fn main() {\n    old();\n}\n").expect("写夹具");
        let fs = root.fs(SandboxPolicy::DangerFullAccess);
        let tool = EditFile::new(Arc::clone(&fs));

        let output = tool
            .call(
                &ctx(),
                json!({ "path": "main.rs", "old_string": "old()", "new_string": "new()" }),
            )
            .await
            .expect("应替换成功");
        assert!(output.content.contains("已替换 1 处"), "{}", output.content);
        assert!(output.content.contains("文件共 3 行"), "{}", output.content);
        assert_eq!(
            std::fs::read_to_string(root.path.join("main.rs")).unwrap(),
            "fn main() {\n    new();\n}\n"
        );
    }

    #[tokio::test]
    async fn edit_file_zero_match_points_at_read_file() {
        let root = TempRoot::create();
        std::fs::write(root.path.join("a.txt"), "hello\n").expect("写夹具");
        let tool = EditFile::new(root.fs(SandboxPolicy::DangerFullAccess));

        let err = tool
            .call(
                &ctx(),
                json!({ "path": "a.txt", "old_string": "missing", "new_string": "x" }),
            )
            .await
            .expect_err("0 次匹配必须报错");
        assert!(
            matches!(err, ToolError::InvalidArgs(ref message) if message.contains("read_file")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn edit_file_multiple_match_refused_unless_replace_all() {
        let root = TempRoot::create();
        std::fs::write(root.path.join("a.txt"), "x\nx\nx\n").expect("写夹具");
        let tool = EditFile::new(root.fs(SandboxPolicy::DangerFullAccess));

        let err = tool
            .call(
                &ctx(),
                json!({ "path": "a.txt", "old_string": "x", "new_string": "y" }),
            )
            .await
            .expect_err("多次匹配默认必须报错");
        assert!(
            matches!(err, ToolError::InvalidArgs(ref message) if message.contains("3 次")),
            "{err:?}"
        );
        assert_eq!(
            std::fs::read_to_string(root.path.join("a.txt")).unwrap(),
            "x\nx\nx\n",
            "报错时文件不能变"
        );

        let output = tool
            .call(
                &ctx(),
                json!({
                    "path": "a.txt",
                    "old_string": "x",
                    "new_string": "y",
                    "replace_all": true
                }),
            )
            .await
            .expect("replace_all 应全部替换");
        assert!(output.content.contains("已替换 3 处"), "{}", output.content);
        assert_eq!(
            std::fs::read_to_string(root.path.join("a.txt")).unwrap(),
            "y\ny\ny\n"
        );
    }

    #[tokio::test]
    async fn edit_file_rejects_binary_file() {
        let root = TempRoot::create();
        std::fs::write(root.path.join("bin.dat"), [0x00, 0x01, 0x02]).expect("写二进制夹具");
        let tool = EditFile::new(root.fs(SandboxPolicy::DangerFullAccess));

        let err = tool
            .call(
                &ctx(),
                json!({ "path": "bin.dat", "old_string": "a", "new_string": "b" }),
            )
            .await
            .expect_err("二进制文件必须拒绝");
        assert!(
            matches!(err, ToolError::InvalidArgs(ref message) if message.contains("二进制")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn edit_file_rejects_path_outside_root() {
        let root = TempRoot::create();
        let tool = EditFile::new(root.fs(SandboxPolicy::DangerFullAccess));

        for path in ["../etc/passwd", "/etc/passwd", ""] {
            let err = tool
                .call(
                    &ctx(),
                    json!({ "path": path, "old_string": "a", "new_string": "b" }),
                )
                .await
                .expect_err("越界路径必须拒绝");
            assert!(
                matches!(err, ToolError::InvalidArgs(_)),
                "{path} 实际: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn edit_file_empty_old_string_is_invalid() {
        let root = TempRoot::create();
        std::fs::write(root.path.join("a.txt"), "hello\n").expect("写夹具");
        let tool = EditFile::new(root.fs(SandboxPolicy::DangerFullAccess));

        let err = tool
            .call(
                &ctx(),
                json!({ "path": "a.txt", "old_string": "", "new_string": "x" }),
            )
            .await
            .expect_err("空 old_string 必须拒绝");
        assert!(matches!(err, ToolError::InvalidArgs(_)), "{err:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn edit_file_does_not_follow_symlink() {
        use std::os::unix::fs::symlink;

        let root = TempRoot::create();
        let outside = TempRoot::create();
        std::fs::write(outside.path.join("target.txt"), "old\n").expect("写外部夹具");
        symlink(outside.path.join("target.txt"), root.path.join("link.txt")).expect("建符号链接");
        let tool = EditFile::new(root.fs(SandboxPolicy::DangerFullAccess));

        let err = tool
            .call(
                &ctx(),
                json!({ "path": "link.txt", "old_string": "old", "new_string": "new" }),
            )
            .await
            .expect_err("不跟随符号链接");
        // 根外链接会在 resolve 的 canonicalize 阶段先被拒（"路径越界"）；
        // 根内链接则由 read_whole_file 的 symlink_metadata 拒（"不跟随符号链接"）。
        // 两条路径都必须拒绝，且链接目标不能被改。
        assert!(
            matches!(
                err,
                ToolError::InvalidArgs(ref message)
                    if message.contains("符号链接") || message.contains("路径越界")
            ),
            "{err:?}"
        );
        assert_eq!(
            std::fs::read_to_string(outside.path.join("target.txt")).unwrap(),
            "old\n",
            "链接目标不能被改"
        );
    }

    // ------------------------------------------------------------ grep

    #[tokio::test]
    async fn grep_reports_file_and_line() {
        let root = TempRoot::create();
        std::fs::create_dir_all(root.path.join("src")).expect("建 src");
        std::fs::write(
            root.path.join("src").join("main.rs"),
            "fn main() {\n    let needle = 1;\n}\n",
        )
        .expect("写夹具");
        std::fs::write(root.path.join("notes.txt"), "needle\n").expect("写夹具");
        let tool = Grep::new(root.fs(SandboxPolicy::DangerFullAccess));

        let output = tool
            .call(&ctx(), json!({ "pattern": "needle" }))
            .await
            .expect("应能搜索");
        assert!(
            output
                .content
                .contains("src/main.rs:2:     let needle = 1;"),
            "{}",
            output.content
        );
        assert!(
            output.content.contains("notes.txt:1: needle"),
            "{}",
            output.content
        );
    }

    #[tokio::test]
    async fn grep_no_match_is_empty_not_error() {
        let root = TempRoot::create();
        std::fs::write(root.path.join("a.txt"), "hello\n").expect("写夹具");
        let tool = Grep::new(root.fs(SandboxPolicy::DangerFullAccess));

        let output = tool
            .call(&ctx(), json!({ "pattern": "zzz" }))
            .await
            .expect("无匹配不是错误");
        assert_eq!(output.content, "");
    }

    #[tokio::test]
    async fn grep_glob_filters_files() {
        let root = TempRoot::create();
        std::fs::create_dir_all(root.path.join("src")).expect("建 src");
        std::fs::write(root.path.join("a.rs"), "needle\n").expect("写夹具");
        std::fs::write(root.path.join("b.txt"), "needle\n").expect("写夹具");
        std::fs::write(root.path.join("src").join("c.rs"), "needle\n").expect("写夹具");
        let tool = Grep::new(root.fs(SandboxPolicy::DangerFullAccess));

        let output = tool
            .call(&ctx(), json!({ "pattern": "needle", "glob": "*.rs" }))
            .await
            .expect("应能按 glob 过滤");
        assert!(
            output.content.contains("a.rs:1: needle"),
            "{}",
            output.content
        );
        assert!(
            output.content.contains("src/c.rs:1: needle"),
            "{}",
            output.content
        );
        assert!(!output.content.contains("b.txt"), "{}", output.content);

        let nested = tool
            .call(
                &ctx(),
                json!({ "pattern": "needle", "glob": "src/**/*.rs" }),
            )
            .await
            .expect("应能按带目录的 glob 过滤");
        assert!(
            nested.content.contains("src/c.rs:1: needle"),
            "{}",
            nested.content
        );
        assert!(!nested.content.contains("a.rs"), "{}", nested.content);
    }

    #[tokio::test]
    async fn grep_single_file_path_works() {
        let root = TempRoot::create();
        std::fs::create_dir_all(root.path.join("src")).expect("建 src");
        std::fs::write(
            root.path.join("src").join("main.rs"),
            "needle one\nneedle two\n",
        )
        .expect("写夹具");
        let tool = Grep::new(root.fs(SandboxPolicy::DangerFullAccess));

        let output = tool
            .call(
                &ctx(),
                json!({ "pattern": "needle", "path": "src/main.rs" }),
            )
            .await
            .expect("文件路径也应能搜索");
        assert!(
            output.content.contains("src/main.rs:1: needle one"),
            "{}",
            output.content
        );
        assert!(
            output.content.contains("src/main.rs:2: needle two"),
            "{}",
            output.content
        );
    }

    #[tokio::test]
    async fn grep_skips_binary_files() {
        let root = TempRoot::create();
        std::fs::write(root.path.join("bin.dat"), b"needle\x00binary").expect("写二进制夹具");
        std::fs::write(root.path.join("text.txt"), "needle\n").expect("写文本夹具");
        let tool = Grep::new(root.fs(SandboxPolicy::DangerFullAccess));

        let output = tool
            .call(&ctx(), json!({ "pattern": "needle" }))
            .await
            .expect("应跳过二进制");
        assert!(
            output.content.contains("text.txt:1: needle"),
            "{}",
            output.content
        );
        assert!(!output.content.contains("bin.dat"), "{}", output.content);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn grep_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;

        let root = TempRoot::create();
        let outside = TempRoot::create();
        std::fs::write(outside.path.join("secret.txt"), "needle\n").expect("写外部夹具");
        symlink(outside.path.join("secret.txt"), root.path.join("link.txt")).expect("建符号链接");
        let tool = Grep::new(root.fs(SandboxPolicy::DangerFullAccess));

        let output = tool
            .call(&ctx(), json!({ "pattern": "needle" }))
            .await
            .expect("应能搜索");
        assert_eq!(output.content, "", "不应读出链接目标");
    }

    #[tokio::test]
    async fn grep_caps_matches_at_the_limit() {
        let root = TempRoot::create();
        let body: String = (0..250).map(|_| "needle\n").collect();
        std::fs::write(root.path.join("many.txt"), body).expect("写夹具");
        let tool = Grep::new(root.fs(SandboxPolicy::DangerFullAccess));

        let output = tool
            .call(&ctx(), json!({ "pattern": "needle" }))
            .await
            .expect("应能搜索");
        let lines: Vec<&str> = output.content.lines().collect();
        assert_eq!(lines.len(), MAX_GREP_MATCHES + 1, "200 条命中 + 截断提示");
        assert!(
            lines.last().is_some_and(|line| line.contains("已截断")),
            "{}",
            output.content
        );
    }

    #[tokio::test]
    async fn grep_rejects_path_outside_root() {
        let root = TempRoot::create();
        let tool = Grep::new(root.fs(SandboxPolicy::DangerFullAccess));

        for path in ["../etc", "/etc", ""] {
            let err = tool
                .call(&ctx(), json!({ "pattern": "x", "path": path }))
                .await
                .expect_err("越界路径必须拒绝");
            assert!(
                matches!(err, ToolError::InvalidArgs(_)),
                "{path} 实际: {err:?}"
            );
        }
    }
}

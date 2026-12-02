//! 组合文件系统：一棵树，多个后端，按**最长路径前缀**路由。
//!
//! 这是"记忆 = 文件系统的挂载点"（`docs/design/memory.md` §2）的落地：
//!
//! ```text
//! 模型眼里的工作区根
//!   ├─ （普通文件）          → 默认后端（工作区目录）
//!   ├─ .agents/user/         → 用户记忆后端（<data_dir>/memory/<user_id>/）
//!   ├─ .agents/workspace/    → 工作区记忆后端（<root>/.agents/workspace/）
//!   └─ .agents/skills/       → 技能内容（只读，由 skills 接口维护）
//! ```
//!
//! 三条硬约束：
//!
//! 1. **前缀匹配规则**：路径等于挂载点、或以 `挂载点 + "/"` 开头才算命中；
//!    `.agents/user2` 不会命中 `.agents/user`。多个命中时**最长前缀优先**。
//! 2. **身份每请求绑定一次**：`CompositeFs` 由 handler 按 `principal` 现场构造，
//!    **绝不允许缓存进 `AppState` 跨请求复用**。dsalpha 源码里对此有明确警告：
//!    身份闭包在 agent 创建时捕获，复用实例会把一个用户的记忆读写给另一个用户
//!    （跨请求串号 = 越权）。它不持有任何跨请求状态，缓存也没有收益。
//! 3. **容量与写权限在这里判**：容量挂载点（[`Mount::with_limits`]）单条 / 总量
//!    超限返回 [`ToolError::QuotaExceeded`]（HTTP 413 `memory_full`），**不静默截断**；
//!    写挂载点还要过工作区 `access` 策略（`read_only` 时拒绝，见 [`CompositeFs::writable`]）。
//!
//! ## 被身份排除的挂载点（`bots.memory_scopes`）
//!
//! 一个 bot 可能只被允许看见其中一层记忆。装配方用 [`Mount::deny_scope`] 把
//! **不授权**的层标成"隐藏"而不是干脆不挂载，原因有三：
//!
//! - **读/列按不存在回**（`NotFound`）：不泄露"那一层里有什么"，与真实缺文件同形；
//! - **写单独报**（[`ToolError::MemoryScopeDenied`] → HTTP 403 `memory_scope_denied`）：
//!   模型需要知道"这是范围问题"，而不是"路径写错了"；
//! - **兜底后端不会接住**：不挂载会让 `.agents/user/x` 落到默认后端（工作区目录），
//!   一旦用户真在工作区里建过 `.agents/user/`，隔离就漏了。隐藏层先把前缀吃掉。
//!
//! 隐藏只作用于**这个实例**（每请求/每回合按身份构造），不影响 HTTP 用户面
//! （那个面按 principal 全量挂载）。

use std::collections::BTreeSet;
use std::path::{Component, Path};
use std::sync::Arc;

use async_trait::async_trait;
use roostbot_agent::tool::ToolError;

use super::{
    DirEntry, EntryKind, FileSystem, ListDirResult, MAX_LIST_ENTRIES, MAX_SCAN_ENTRIES,
    ReadFileResult, RemoveOutcome,
};

/// `.agents` 根目录名。三个挂载点都在它下面。
pub const AGENTS_ROOT: &str = ".agents";
/// 用户记忆（跨工作区）。
pub const USER_MEMORY_PREFIX: &str = ".agents/user";
/// 工作区记忆（只属于这个工作区）。
pub const WORKSPACE_MEMORY_PREFIX: &str = ".agents/workspace";
/// 技能内容（只读挂载；写走 `/api/v1/skills`）。
pub const SKILLS_PREFIX: &str = ".agents/skills";

/// 容量挂载点的上限。
///
/// 只管"写"：读取不因为接近上限被拒（否则用户连删都删不动）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FsLimits {
    /// 单条上限（字节）。超了直接报错，**不截断**：截断会静默丢用户数据。
    pub max_entry_bytes: u64,
    /// 整个挂载点上限（字节）。
    pub max_total_bytes: u64,
}

/// 一个挂载点：前缀 + 后端 +（可选）容量上限。
#[derive(Debug, Clone)]
pub struct Mount {
    prefix: String,
    backend: Arc<dyn FileSystem>,
    limits: Option<FsLimits>,
    /// 被身份排除的记忆层名（`user` / `workspace`）；`None` = 可见。
    denied_scope: Option<String>,
}

impl Mount {
    /// 挂载一个后端。`prefix` 是相对工作区根的路径（如 `.agents/user`）。
    ///
    /// 前缀在构造时规范化（去掉首尾 `/` 与 `./`），非法前缀是**装配期错误**：
    /// 由调用方的 const 决定，不是在请求里拼出来的，所以这里直接 panic。
    #[must_use]
    pub fn new(prefix: impl Into<String>, backend: Arc<dyn FileSystem>) -> Self {
        let raw = prefix.into();
        let prefix = normalize_prefix(&raw)
            .unwrap_or_else(|| panic!("挂载点前缀非法: {raw:?}（必须是相对路径且不含 ..）"));
        Self {
            prefix,
            backend,
            limits: None,
            denied_scope: None,
        }
    }

    /// 给挂载点加上容量上限（记忆层用）。
    #[must_use]
    pub const fn with_limits(mut self, limits: FsLimits) -> Self {
        self.limits = Some(limits);
        self
    }

    /// 把这一层标成**身份未授权**（`bots.memory_scopes` 不含它）。
    ///
    /// 语义见模块文档：读/列按不存在回，写报 [`ToolError::MemoryScopeDenied`]。
    #[must_use]
    pub fn deny_scope(mut self, scope: impl Into<String>) -> Self {
        self.denied_scope = Some(scope.into());
        self
    }

    #[must_use]
    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    #[must_use]
    pub const fn limits(&self) -> Option<FsLimits> {
        self.limits
    }

    /// 被排除的层名；`None` = 这一层对本实例可见。
    #[must_use]
    pub fn denied_scope(&self) -> Option<&str> {
        self.denied_scope.as_deref()
    }

    #[must_use]
    pub fn backend(&self) -> &Arc<dyn FileSystem> {
        &self.backend
    }
}

/// 一次路由的结果。
enum Route<'a> {
    /// 命中挂载点；`rel` 是**相对挂载根**的路径（根为 `.`）。
    Mount { mount: &'a Mount, rel: String },
    /// 命中一个**被身份排除**的挂载点：这一层对本实例不存在。
    Denied { mount: &'a Mount },
    /// 落到默认后端。
    Default(String),
}

/// 组合文件系统。**每请求按 principal 构造，不要放进 `AppState`。**
#[derive(Debug, Clone)]
pub struct CompositeFs {
    /// 按前缀长度**降序**保存：第一个命中即最长前缀。
    mounts: Vec<Mount>,
    default: Arc<dyn FileSystem>,
    /// 工作区是否允许写（`access != read_only`）。
    ///
    /// 挂载点的后端是服务端目录（不在工作区的 `writable_roots` 里），所以它们的
    /// 写权限不能靠后端自己的 `SandboxPolicy` 判——在这里按工作区的 `access` 统一判。
    writable: bool,
}

impl CompositeFs {
    /// 装配。`mounts` 顺序无关紧要：内部按前缀长度降序排。
    #[must_use]
    pub fn new(default: Arc<dyn FileSystem>, mounts: Vec<Mount>, writable: bool) -> Self {
        let mut mounts = mounts;
        mounts.sort_by(|left, right| right.prefix.len().cmp(&left.prefix.len()));
        Self {
            mounts,
            default,
            writable,
        }
    }

    #[must_use]
    pub fn writable(&self) -> bool {
        self.writable
    }

    #[must_use]
    pub fn mounts(&self) -> &[Mount] {
        &self.mounts
    }

    /// 路由：规范化 → 最长前缀匹配。
    ///
    /// 规范化在匹配**之前**做，所以 `.agents/user/../workspace/x` 这类路径不会
    /// 借前缀差异跳进另一个挂载点（直接按越界拒绝）。
    ///
    /// 命中被身份排除的挂载点时返回 [`Route::Denied`]：前缀已经被它吃掉，
    /// **不会**落到默认后端（否则隔离会漏，见模块文档）。
    fn route<'a>(&'a self, rel: &str) -> Result<Route<'a>, ToolError> {
        let normalized = normalize_rel(rel)?;
        for mount in &self.mounts {
            if normalized == mount.prefix {
                return Ok(mount_route(mount, ".".to_owned()));
            }
            if let Some(rest) = normalized.strip_prefix(&mount.prefix) {
                // 边界必须是 `/`：`.agents/user2` 不是 `.agents/user` 的子路径。
                if let Some(rest) = rest.strip_prefix('/') {
                    return Ok(mount_route(mount, rest.to_owned()));
                }
            }
        }
        Ok(Route::Default(if normalized.is_empty() {
            ".".to_owned()
        } else {
            normalized
        }))
    }

    /// `rel` 的第一段是否落在某个**可见**挂载点的路径上
    /// （`.agents` / `.agents/user` 这类虚拟目录）。
    ///
    /// 被排除的层不算：它们对本实例不存在，不该在父目录里露出名字。
    fn is_ancestor_of_mount(&self, rel: &str) -> bool {
        self.mounts
            .iter()
            .filter(|mount| mount.denied_scope.is_none())
            .any(|mount| mount_under(&mount.prefix, rel).is_some())
    }

    /// 这个路径是否落在某个被排除的层之下（含层根本身）。
    ///
    /// 用来把默认后端里真实存在的 `.agents/user/…` 也滤掉：不挂载不等于看不见，
    /// 工作区目录里可能真有同名的用户自建目录。
    fn denied_at(&self, rel: &str) -> Option<&str> {
        self.mounts
            .iter()
            .filter(|mount| mount.denied_scope.is_some())
            .find(|mount| under_prefix(rel, &mount.prefix))
            .and_then(|mount| mount.denied_scope.as_deref())
    }

    /// 列目录时：`entry`（相对当前 `rel`）是否属于某个被排除的层。
    ///
    /// 例：列 `.agents` 时，真实目录里的 `user` 若被排除就不该出现。
    fn entry_is_denied(&self, rel: &str, entry: &str) -> bool {
        let path = join(rel, entry);
        self.denied_at(&path).is_some()
    }

    /// 容量检查。`Ok(())` 才允许写到后端。
    async fn check_limits(
        &self,
        mount: &Mount,
        rel: &str,
        size: u64,
        limits: FsLimits,
    ) -> Result<(), ToolError> {
        if size > limits.max_entry_bytes {
            return Err(ToolError::QuotaExceeded(format!(
                "单条记忆超过 {} KiB 上限（本次写入 {size} 字节）",
                limits.max_entry_bytes / 1024
            )));
        }
        let Some(usage) = mount.backend.usage(rel).await? else {
            // 后端不参与计量（例如测试替身）；只校验单条上限。
            return Ok(());
        };
        // 覆盖写：先减掉目标原大小，否则改一个同样大的文件会被误判超限。
        let projected = usage.total.saturating_sub(usage.entry).saturating_add(size);
        if projected > limits.max_total_bytes {
            return Err(ToolError::QuotaExceeded(format!(
                "记忆空间已满：{} 层上限 {} KiB（已用 {} 字节，本次写入 {size} 字节）",
                mount.prefix,
                limits.max_total_bytes / 1024,
                usage.total
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl FileSystem for CompositeFs {
    async fn read_file(
        &self,
        rel: &str,
        offset: usize,
        limit: Option<usize>,
    ) -> Result<ReadFileResult, ToolError> {
        match self.route(rel)? {
            Route::Mount { mount, rel: inner } => {
                mount.backend.read_file(&inner, offset, limit).await
            }
            // 读被排除的层 = 不存在：不泄露那一层里有什么。
            Route::Denied { .. } => Err(denied_not_found(rel)),
            Route::Default(inner) => self.default.read_file(&inner, offset, limit).await,
        }
    }

    async fn write_file(
        &self,
        rel: &str,
        content: &str,
        create_dirs: bool,
    ) -> Result<(), ToolError> {
        match self.route(rel)? {
            Route::Mount { mount, rel: inner } => {
                if !self.writable {
                    return Err(ToolError::Refused(format!(
                        "策略禁止写入 {rel}（可申请审批）"
                    )));
                }
                if let Some(limits) = mount.limits {
                    self.check_limits(mount, &inner, content.len() as u64, limits)
                        .await?;
                }
                mount.backend.write_file(&inner, content, create_dirs).await
            }
            // 写被排除的层要**明确**报范围问题（HTTP 403 `memory_scope_denied`）：
            // 与"工作区只读"（`Refused` → `write_denied`）是两件事。
            Route::Denied { mount } => Err(scope_denied(
                mount.denied_scope.as_deref().unwrap_or_default(),
            )),
            Route::Default(inner) => self.default.write_file(&inner, content, create_dirs).await,
        }
    }

    /// 整份读取：按挂载点路由到后端自己的实现（默认后端因此能读满 1 MiB）。
    async fn read_whole_file(&self, rel: &str) -> Result<String, ToolError> {
        match self.route(rel)? {
            Route::Mount { mount, rel: inner } => mount.backend.read_whole_file(&inner).await,
            Route::Denied { .. } => Err(denied_not_found(rel)),
            Route::Default(inner) => self.default.read_whole_file(&inner).await,
        }
    }

    async fn list_dir(&self, rel: &str, depth: u32) -> Result<ListDirResult, ToolError> {
        self.list_dir_inner(rel, depth, ListingMode::Capped).await
    }

    async fn scan_dir(&self, rel: &str, depth: u32) -> Result<ListDirResult, ToolError> {
        self.list_dir_inner(rel, depth, ListingMode::Scan).await
    }

    async fn remove(&self, rel: &str) -> Result<RemoveOutcome, ToolError> {
        let normalized = normalize_rel(rel)?;
        match self.route(&normalized)? {
            // 删被排除的层 = 不存在（连"有没有"都不确认）。
            Route::Denied { .. } => Err(denied_not_found(rel)),
            Route::Mount { mount, rel: inner } => {
                if inner == "." {
                    return Err(ToolError::InvalidArgs(format!(
                        "不能删除挂载点 {rel}（先删里面的文件）"
                    )));
                }
                if !self.writable {
                    return Err(ToolError::Refused(format!(
                        "策略禁止写入 {rel}（可申请审批）"
                    )));
                }
                mount.backend.remove(&inner).await
            }
            Route::Default(inner) => {
                // 虚拟目录（`.agents`）在默认后端里可能不存在；删它就是删挂载点。
                if self.is_ancestor_of_mount(&normalized) {
                    return Err(ToolError::InvalidArgs(format!(
                        "不能删除挂载点 {rel}（先删里面的文件）"
                    )));
                }
                self.default.remove(&inner).await
            }
        }
    }

    async fn usage(&self, rel: &str) -> Result<Option<super::Usage>, ToolError> {
        match self.route(rel)? {
            Route::Mount { mount, rel: inner } => mount.backend.usage(&inner).await,
            // 计量也不暴露被排除的层（`None` = 这个后端不参与计量）。
            Route::Denied { .. } => Ok(None),
            Route::Default(inner) => self.default.usage(&inner).await,
        }
    }
}

/// 目录列举模式。
#[derive(Clone, Copy)]
enum ListingMode {
    /// 单次最多 [`MAX_LIST_ENTRIES`] 条（[`FileSystem::list_dir`]）。
    Capped,
    /// 不在筛选前按展示上限截断，只受扫描硬上限 [`MAX_SCAN_ENTRIES`] 约束
    /// （[`FileSystem::scan_dir`]，`glob` 用）。
    Scan,
}

impl ListingMode {
    const fn cap(self) -> usize {
        match self {
            Self::Capped => MAX_LIST_ENTRIES,
            Self::Scan => MAX_SCAN_ENTRIES,
        }
    }

    async fn list(
        self,
        fs: &(dyn FileSystem + '_),
        rel: &str,
        depth: u32,
    ) -> Result<ListDirResult, ToolError> {
        match self {
            Self::Capped => fs.list_dir(rel, depth).await,
            Self::Scan => fs.scan_dir(rel, depth).await,
        }
    }
}

impl CompositeFs {
    async fn list_dir_inner(
        &self,
        rel: &str,
        depth: u32,
        mode: ListingMode,
    ) -> Result<ListDirResult, ToolError> {
        let normalized = normalize_rel(rel)?;
        let depth = depth.max(1);
        match self.route(&normalized)? {
            Route::Mount { mount, rel: inner } => {
                return mode.list(mount.backend.as_ref(), &inner, depth).await;
            }
            // 列被排除的层 = 不存在。
            Route::Denied { .. } => return Err(denied_not_found(rel)),
            Route::Default(_) => {}
        }
        // 没命中挂载点，但这个目录可能是挂载点的祖先（例如 `.agents`）：
        // 把默认后端的目录项与虚拟挂载目录合并，否则模型看不到 `.agents/user`。
        if self.is_ancestor_of_mount(&normalized) {
            return self.list_with_mounts(&normalized, depth, mode).await;
        }
        mode.list(
            self.default.as_ref(),
            &normalized_or_root(&normalized),
            depth,
        )
        .await
    }

    /// 列"挂载点祖先目录"：默认后端的真实目录项 + 虚拟出来的挂载目录（可递归）。
    ///
    /// 例：`list_dir(".agents", 2)` → `user/`、`workspace/`、`skills/`；
    /// `list_dir(".", 2)` → `.agents/`、`.agents/user/`…
    ///
    /// `mode` 决定各层后端用 [`FileSystem::list_dir`] 还是 [`FileSystem::scan_dir`]，
    /// 以及合并后的条数上限。
    async fn list_with_mounts(
        &self,
        rel: &str,
        depth: u32,
        mode: ListingMode,
    ) -> Result<ListDirResult, ToolError> {
        let mut entries = Vec::new();
        let mut truncated = false;

        // 1) 默认后端可能真有这个目录（用户自己建过 `.agents`），有就合并进来。
        //    被身份排除的层即使在真实目录里存在也要滤掉（隔离不能靠"刚好没建"）。
        match mode
            .list(self.default.as_ref(), &normalized_or_root(rel), depth)
            .await
        {
            Ok(listing) => {
                entries = listing.entries;
                truncated = listing.truncated;
            }
            // 只是没有这个真实目录：虚拟目录照样要列出来。
            Err(ToolError::NotFound(_)) => {}
            Err(err) => return Err(err),
        }
        entries.retain(|entry| !self.entry_is_denied(rel, &entry.path));

        // 2) 挂载点在这一层的"第一段"目录项。被排除的层不出现。
        let mut seen: BTreeSet<String> = entries.iter().map(|entry| entry.path.clone()).collect();
        let mut virtual_dirs: BTreeSet<String> = BTreeSet::new();
        for mount in &self.mounts {
            if mount.denied_scope.is_some() {
                continue;
            }
            let Some(rest) = mount_under(&mount.prefix, rel) else {
                continue;
            };
            let first = rest.split('/').next().unwrap_or(rest);
            if first.is_empty() {
                continue;
            }
            if seen.insert(first.to_owned()) {
                entries.push(DirEntry {
                    path: first.to_owned(),
                    kind: EntryKind::Dir,
                    size: 0,
                });
            }
            virtual_dirs.insert(first.to_owned());
        }

        // 3) depth > 1 时把虚拟目录再展开一层（挂载根本身直接列后端）。
        if depth > 1 {
            for dir in virtual_dirs {
                let child_rel = join(rel, &dir);
                if let Some(mount) = self.mount_at(&child_rel) {
                    // 这一层就是挂载根：列后端内容，并补上相对当前目录的前缀。
                    let listing = mode.list(mount.backend.as_ref(), ".", depth - 1).await?;
                    for entry in &listing.entries {
                        entries.push(DirEntry {
                            path: join(&dir, &entry.path),
                            kind: entry.kind,
                            size: entry.size,
                        });
                    }
                    truncated |= listing.truncated;
                } else {
                    // 仍是虚拟目录（`.agents`）：递归往下。
                    let listing =
                        Box::pin(self.list_with_mounts(&child_rel, depth - 1, mode)).await?;
                    for entry in &listing.entries {
                        entries.push(DirEntry {
                            path: join(&dir, &entry.path),
                            kind: entry.kind,
                            size: entry.size,
                        });
                    }
                    truncated |= listing.truncated;
                }
            }
        }

        entries.sort_by(|left, right| left.path.cmp(&right.path));
        entries.dedup_by(|left, right| left.path == right.path);
        if entries.len() > mode.cap() {
            entries.truncate(mode.cap());
            truncated = true;
        }
        Ok(ListDirResult { entries, truncated })
    }

    fn mount_at(&self, prefix: &str) -> Option<&Mount> {
        self.mounts
            .iter()
            .find(|mount| mount.prefix == prefix && mount.denied_scope.is_none())
    }
}

// ---------------------------------------------------------------- 路径工具

/// 规范化挂载前缀（装配期）：相对路径、不含 `.` / `..` / 绝对分量。
fn normalize_prefix(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_matches('/');
    let trimmed = trimmed.strip_prefix("./").unwrap_or(trimmed);
    if trimmed.is_empty() || trimmed.contains('\0') || is_absolute_like(trimmed) {
        return None;
    }
    let mut out = Vec::new();
    for component in Path::new(trimmed).components() {
        match component {
            Component::Normal(part) => out.push(part.to_string_lossy().into_owned()),
            Component::CurDir => {}
            // 挂载点前缀不接受 `..` / 根 / 盘符：否则前缀匹配会跟真实路径不一致。
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if out.is_empty() {
        return None;
    }
    Some(out.join("/"))
}

/// 规范化请求路径：统一 `/` 分隔、去掉首尾 `/` 与 `./`；拒绝绝对路径、`..`、NUL。
///
/// 与 `LocalFs::resolve` 的"先拒绝"一致，额外好处是前缀匹配永远作用在
/// 与真实路径同形的字符串上。
fn normalize_rel(raw: &str) -> Result<String, ToolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Ok(String::new());
    }
    let out_of_bounds = || ToolError::InvalidArgs(format!("路径越界: {raw}"));
    if trimmed.contains('\0') || is_absolute_like(trimmed) {
        return Err(out_of_bounds());
    }
    let mut parts = Vec::new();
    for component in Path::new(trimmed).components() {
        match component {
            Component::Normal(part) => parts.push(part.to_string_lossy().into_owned()),
            // `.` 与 `a/./b` 都折叠掉；`..` 直接拒绝（不解析，避免跳出挂载点）。
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(out_of_bounds());
            }
        }
    }
    Ok(parts.join("/"))
}

fn is_absolute_like(raw: &str) -> bool {
    if Path::new(raw).is_absolute() {
        return true;
    }
    // Windows 盘符路径：即使跑在 Unix 上也拒绝，避免跨平台策略不一致。
    let bytes = raw.as_bytes();
    bytes.len() >= 2 && bytes[1] == b':' && bytes[0].is_ascii_alphabetic()
}

/// `prefix` 是否严格位于 `rel` 之下；是则返回相对 `rel` 的部分。
fn mount_under<'a>(prefix: &'a str, rel: &str) -> Option<&'a str> {
    if rel.is_empty() {
        return Some(prefix);
    }
    let rest = prefix.strip_prefix(rel)?;
    rest.strip_prefix('/')
}

/// 命中挂载点后按"是否被身份排除"分派。
fn mount_route(mount: &Mount, rel: String) -> Route<'_> {
    if mount.denied_scope.is_some() {
        Route::Denied { mount }
    } else {
        Route::Mount { mount, rel }
    }
}

/// 读/列/删一个被排除的层：**按不存在回**（不泄露里面有什么）。
fn denied_not_found(rel: &str) -> ToolError {
    ToolError::NotFound(format!("路径不存在: {rel}"))
}

/// 写一个被排除的层：明确报范围问题（HTTP 403 `memory_scope_denied`）。
fn scope_denied(scope: &str) -> ToolError {
    ToolError::MemoryScopeDenied(scope.to_owned())
}

/// `path` 是否等于 `prefix` 或位于它之下（边界必须是 `/`）。
///
/// 与 [`mount_under`] 方向相反：那个问"`rel` 是不是 `prefix` 的祖先"，
/// 这个问"`path` 是不是 `prefix` 的子路径"。
fn under_prefix(path: &str, prefix: &str) -> bool {
    if path == prefix {
        return true;
    }
    path.strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn normalized_or_root(rel: &str) -> String {
    if rel.is_empty() {
        ".".to_owned()
    } else {
        rel.to_owned()
    }
}

fn join(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_owned()
    } else if name.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix}/{name}")
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    use roostbot_policy::SandboxPolicy;

    use super::*;
    use crate::fs::LocalFs;

    static TEST_ROOT_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempRoot {
        path: PathBuf,
    }

    impl TempRoot {
        fn create() -> Self {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("系统时钟应晚于 Unix 纪元")
                .as_nanos();
            let sequence = TEST_ROOT_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "roostbot-tools-composite-{}-{nanos}-{sequence}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("创建临时根目录");
            Self { path }
        }

        fn fs(&self) -> Arc<dyn FileSystem> {
            Arc::new(LocalFs::new(
                self.path.clone(),
                SandboxPolicy::DangerFullAccess,
            ))
        }
    }

    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    struct Fixture {
        default: TempRoot,
        user: TempRoot,
        workspace: TempRoot,
        skills: TempRoot,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                default: TempRoot::create(),
                user: TempRoot::create(),
                workspace: TempRoot::create(),
                skills: TempRoot::create(),
            }
        }

        fn composite(&self) -> CompositeFs {
            self.composite_with(true, None)
        }

        fn composite_with(&self, writable: bool, limits: Option<FsLimits>) -> CompositeFs {
            let mut mounts = vec![
                Mount::new(USER_MEMORY_PREFIX, self.user.fs()),
                Mount::new(WORKSPACE_MEMORY_PREFIX, self.workspace.fs()),
                Mount::new(SKILLS_PREFIX, self.skills.fs()),
            ];
            if let Some(limits) = limits {
                mounts = mounts
                    .into_iter()
                    .map(|mount| {
                        if mount.prefix() == USER_MEMORY_PREFIX {
                            mount.with_limits(limits)
                        } else {
                            mount
                        }
                    })
                    .collect();
            }
            CompositeFs::new(self.default.fs(), mounts, writable)
        }

        /// 只有 `visible` 列出的层可见；其余层标成"身份未授权"（`memory_scopes`）。
        fn composite_scoped(&self, visible: &[&str]) -> CompositeFs {
            let visible = |scope: &str| visible.contains(&scope);
            let user = Mount::new(USER_MEMORY_PREFIX, self.user.fs());
            let user = if visible("user") {
                user
            } else {
                user.deny_scope("user")
            };
            let workspace = Mount::new(WORKSPACE_MEMORY_PREFIX, self.workspace.fs());
            let workspace = if visible("workspace") {
                workspace
            } else {
                workspace.deny_scope("workspace")
            };
            CompositeFs::new(
                self.default.fs(),
                vec![user, workspace, Mount::new(SKILLS_PREFIX, self.skills.fs())],
                true,
            )
        }
    }

    #[tokio::test]
    async fn denied_mount_reads_as_missing_and_writes_name_the_scope() {
        let fixture = Fixture::new();
        // user 层被排除；workspace 层照旧。写入用后端自己的句柄（agent 面看不见）。
        fixture
            .user
            .fs()
            .write_file("secret.md", "用户记忆", true)
            .await
            .expect("直接写用户层");
        let fs = fixture.composite_scoped(&["workspace"]);

        let err = fs
            .read_file(".agents/user/secret.md", 1, None)
            .await
            .expect_err("被排除的层读不到");
        assert!(
            matches!(err, ToolError::NotFound(_)),
            "读按不存在回（不泄露内容）: {err:?}"
        );
        assert!(
            fs.list_dir(".agents/user", 1).await.is_err(),
            "被排除的层列不出来"
        );

        let err = fs
            .write_file(".agents/user/x.md", "x", true)
            .await
            .expect_err("被排除的层写不进");
        assert!(
            matches!(err, ToolError::MemoryScopeDenied(ref scope) if scope == "user"),
            "写要明确报范围: {err:?}"
        );
        assert!(!fixture.user.path.join("x.md").exists(), "拒绝时不能落盘");

        // 可见的那一层不受影响。
        fs.write_file(".agents/workspace/ok.md", "ok", true)
            .await
            .expect("workspace 层应可写");
        assert_eq!(
            fs.read_file(".agents/workspace/ok.md", 1, None)
                .await
                .expect("workspace 层应可读")
                .content,
            "ok"
        );
    }

    #[tokio::test]
    async fn denied_mount_disappears_from_listings_even_if_it_exists_on_disk() {
        let fixture = Fixture::new();
        // 工作区里**真的**有一个 `.agents/user/` 目录（用户自建）：隐藏层不能靠
        // "刚好没建"来保证隔离，父目录列表也要把它滤掉。
        let default = fixture.default.fs();
        default
            .write_file(".agents/user/fake.md", "工作区里的同名目录", true)
            .await
            .expect("在默认后端建同名目录");

        let fs = fixture.composite_scoped(&["workspace"]);
        let agents = fs.list_dir(".agents", 1).await.expect("列 .agents");
        let names: Vec<&str> = agents
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(
            names,
            vec!["skills", "workspace"],
            "user 不该出现: {names:?}"
        );

        // 深度展开同样不泄露。
        let agents2 = fs.list_dir(".agents", 2).await.expect("列两层");
        let paths: Vec<&str> = agents2
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert!(
            !paths.iter().any(|path| path.starts_with("user")),
            "{paths:?}"
        );

        // 两个层都被排除时，`.agents` 只剩 skills。
        let none = fixture.composite_scoped(&[]);
        let agents = none.list_dir(".agents", 1).await.expect("列 .agents");
        let names: Vec<&str> = agents
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(names, vec!["skills"], "{names:?}");
    }

    #[tokio::test]
    async fn routes_each_mount_by_prefix() {
        let fixture = Fixture::new();
        let fs = fixture.composite();

        fs.write_file(".agents/user/a.md", "用户记忆", true)
            .await
            .expect("写 user 层");
        fs.write_file(".agents/workspace/b.md", "工作区记忆", true)
            .await
            .expect("写 workspace 层");
        fs.write_file("plain.txt", "普通文件", true)
            .await
            .expect("写默认后端");

        assert!(fixture.user.path.join("a.md").exists());
        assert!(fixture.workspace.path.join("b.md").exists());
        assert!(fixture.default.path.join("plain.txt").exists());
        assert!(!fixture.default.path.join(".agents").exists());
        assert!(!fixture.user.path.join("b.md").exists());

        // 读回同样走前缀路由。
        assert_eq!(
            fs.read_file(".agents/user/a.md", 1, None)
                .await
                .expect("读回 user")
                .content,
            "用户记忆"
        );
    }

    #[tokio::test]
    async fn longest_prefix_wins_and_boundary_is_a_slash() {
        let fixture = Fixture::new();
        let deep = TempRoot::create();
        let fs = CompositeFs::new(
            fixture.default.fs(),
            vec![
                Mount::new(USER_MEMORY_PREFIX, fixture.user.fs()),
                Mount::new(".agents/user/deep", deep.fs()),
            ],
            true,
        );

        fs.write_file(".agents/user/deep/x.md", "最深", true)
            .await
            .expect("写最深挂载点");
        assert!(deep.path.join("x.md").exists());
        assert!(!fixture.user.path.join("deep").join("x.md").exists());

        // `.agents/user2` 不是 `.agents/user` 的子路径 → 落默认后端。
        fs.write_file(".agents/user2/z.md", "不是挂载点", true)
            .await
            .expect("写默认后端");
        assert!(
            fixture
                .default
                .path
                .join(".agents")
                .join("user2")
                .join("z.md")
                .exists()
        );
        assert!(!fixture.user.path.join("user2").exists());
    }

    #[tokio::test]
    async fn rejects_traversal_before_prefix_matching() {
        let fixture = Fixture::new();
        let fs = fixture.composite();

        for path in [
            "../etc/passwd",
            ".agents/user/../workspace/x",
            "/etc/passwd",
            "a/../../b",
        ] {
            let err = fs
                .read_file(path, 1, None)
                .await
                .expect_err("越界路径必须拒绝");
            assert!(
                matches!(err, ToolError::InvalidArgs(_)),
                "{path} 实际: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn entry_limit_is_enforced_without_truncation() {
        let fixture = Fixture::new();
        let limits = FsLimits {
            max_entry_bytes: 16,
            max_total_bytes: 1024,
        };
        let fs = fixture.composite_with(true, Some(limits));

        let err = fs
            .write_file(".agents/user/big.md", &"x".repeat(17), true)
            .await
            .expect_err("单条超限必须拒绝");
        assert!(
            matches!(err, ToolError::QuotaExceeded(ref message) if message.contains("单条记忆")),
            "实际: {err:?}"
        );
        assert!(!fixture.user.path.join("big.md").exists(), "超限不能写进去");
    }

    #[tokio::test]
    async fn total_limit_counts_overwrite_as_delta() {
        let fixture = Fixture::new();
        let limits = FsLimits {
            max_entry_bytes: 64,
            max_total_bytes: 40,
        };
        let fs = fixture.composite_with(true, Some(limits));

        fs.write_file(".agents/user/a.md", &"a".repeat(20), true)
            .await
            .expect("第一次应写入");
        fs.write_file(".agents/user/b.md", &"b".repeat(20), true)
            .await
            .expect("正好用满 40 字节");
        // 覆盖同一个文件不该被重复计数。
        fs.write_file(".agents/user/a.md", &"c".repeat(20), true)
            .await
            .expect("同大小覆盖写不应超限");

        let err = fs
            .write_file(".agents/user/c.md", "z", true)
            .await
            .expect_err("超总量必须拒绝");
        assert!(
            matches!(err, ToolError::QuotaExceeded(ref message) if message.contains("空间已满")),
            "实际: {err:?}"
        );
        assert!(!fixture.user.path.join("c.md").exists());
    }

    #[tokio::test]
    async fn read_only_workspace_cannot_write_mounts() {
        let fixture = Fixture::new();
        let fs = fixture.composite_with(false, None);

        let err = fs
            .write_file(".agents/user/a.md", "x", true)
            .await
            .expect_err("只读工作区必须拒绝写记忆");
        assert!(
            matches!(err, ToolError::Refused(ref message) if message.contains("策略禁止写入")),
            "实际: {err:?}"
        );
        assert!(!fixture.user.path.join("a.md").exists());

        // 读不受影响。
        assert!(fs.read_file(".agents/user/a.md", 1, None).await.is_err());
    }

    #[tokio::test]
    async fn lists_virtual_mount_directories() {
        let fixture = Fixture::new();
        let fs = fixture.composite();
        fs.write_file(".agents/user/a.md", "x", true)
            .await
            .expect("写 user");
        fs.write_file(".agents/workspace/b.md", "y", true)
            .await
            .expect("写 workspace");

        let root = fs.list_dir(".", 1).await.expect("列根目录");
        let paths: Vec<&str> = root
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert!(
            paths.contains(&".agents"),
            "根目录应出现 .agents: {paths:?}"
        );

        let agents = fs.list_dir(".agents", 1).await.expect("列 .agents");
        let names: Vec<&str> = agents
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert_eq!(names, vec!["skills", "user", "workspace"]);

        // depth 2 展开到挂载根下的文件。
        let agents2 = fs.list_dir(".agents", 2).await.expect("列 .agents 两层");
        let paths: Vec<&str> = agents2
            .entries
            .iter()
            .map(|entry| entry.path.as_str())
            .collect();
        assert!(paths.contains(&"user/a.md"), "{paths:?}");
        assert!(paths.contains(&"workspace/b.md"), "{paths:?}");

        // 直接列挂载点是后端自己的相对路径。
        let user = fs.list_dir(".agents/user", 1).await.expect("列 user 层");
        assert_eq!(user.entries[0].path, "a.md");
    }

    #[tokio::test]
    async fn mount_roots_cannot_be_removed() {
        let fixture = Fixture::new();
        let fs = fixture.composite();
        fs.write_file(".agents/user/a.md", "x", true)
            .await
            .expect("写 user");

        for path in [".agents", ".agents/user"] {
            let err = fs.remove(path).await.expect_err("删挂载点必须拒绝");
            assert!(
                matches!(err, ToolError::InvalidArgs(ref message) if message.contains("挂载点")),
                "{path} 实际: {err:?}"
            );
        }
        assert!(fixture.user.path.join("a.md").exists());
    }

    #[test]
    fn prefix_normalization_rejects_invalid_mounts() {
        assert_eq!(
            normalize_prefix(".agents/user").as_deref(),
            Some(".agents/user")
        );
        assert_eq!(
            normalize_prefix("/.agents/user/").as_deref(),
            Some(".agents/user")
        );
        assert_eq!(
            normalize_prefix("./.agents//user").as_deref(),
            Some(".agents/user")
        );
        for bad in ["", ".", "..", "../x", "/", "C:/x", ".agents/../x"] {
            assert!(normalize_prefix(bad).is_none(), "{bad} 应被拒绝");
        }
    }
}

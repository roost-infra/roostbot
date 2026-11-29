//! 把技能投影成一个**只读文件系统**：`.agents/skills/<name>/...`。
//!
//! 为什么需要它：批次 8 的挂载点模型要求 `.agents/skills/` 也是文件系统的一部分，
//! 模型才能用已经会的 `read_file` / `list_dir` 看到技能。但技能正文的真相在数据库
//! （唯一索引、作用域、容量都在那儿），所以这里**不做第二份存储**：每次读都从
//! [`SkillStore`] 现取。
//!
//! T7a 起两种来源合并在这一棵树上：
//! - **DB 技能**（用户级 / 工作区级）：内容来自 `files`（多文件：`SKILL.md` +
//!   `references/` + `scripts/`），旧行 `files` 为空时回退到单条 `content`；
//! - **agent 自装**（`sourceType: agent`，DB 里没有行）：内容来自工作区磁盘上的
//!   `.agents/skills/<name>/`（物化产物）。`SkillFs::with_agent_root` 打开这一层；
//!   没有它时行为与批次 8 完全一致（测试与无沙箱部署不受影响）。
//!
//! 只读是刻意的：写技能走 `/api/v1/skills`（有参数校验与配额），不走文件工具。
//! agent 自装的技能是**另一个写者**（agent 在沙箱里用 bash 写），本模块只读它。
//! 平台内置技能物化之后也从这里读：没有同名用户/agent 技能时，用编译进二进制的
//! 整包文件集（`PlatformSkill::files`，含 `SKILL.md` 与随包的 `scripts/`、
//! `references/`，与磁盘上的目录同一份内容）。三个视图因此同形：
//! 都能 list 出子目录、都能逐个 `read_file`。写和删一律拒绝，平台目录也不例外。
//!
//! 名称解析与列表都按作用域合并：工作区级覆盖同名（大小写不敏感）用户级，
//! 这两层以及 agent 自装都遮住同名平台技能。

use std::collections::BTreeMap;
use std::path::PathBuf;

use async_trait::async_trait;
use roostbot_agent::tool::ToolError;
use roostbot_core::WorkspaceId;
use roostbot_store::{SkillRecord, SkillStore, SkillStoreError};
use roostbot_tools::fs::{MAX_READ_BYTES, MAX_READ_LINES};
use roostbot_tools::{
    DirEntry, EntryKind, FileSystem, ListDirResult, ReadFileResult, RemoveOutcome,
};
use std::sync::Arc;

use crate::skills_sync::{AgentSkillMeta, list_agent_skills};

/// 技能内容在挂载点里的默认入口文件名。
pub const SKILL_FILE: &str = "SKILL.md";

/// 挂载点里的一项：DB 行或磁盘上的 agent 自装。
#[derive(Debug, Clone)]
enum SkillView {
    Db(Box<SkillRecord>),
    Agent(Box<AgentSkillMeta>),
    Platform(&'static crate::platform_skills::PlatformSkill),
}

impl SkillView {
    fn name(&self) -> &str {
        match self {
            Self::Db(record) => &record.name,
            Self::Agent(meta) => &meta.name,
            Self::Platform(skill) => skill.name,
        }
    }

    fn entry_path(&self) -> &str {
        match self {
            Self::Db(record) => &record.entry_path,
            Self::Agent(meta) => &meta.entry_path,
            Self::Platform(skill) => skill.entry,
        }
    }

    fn entry_size(&self) -> u64 {
        match self {
            Self::Db(record) => record.entry_content().len() as u64,
            Self::Agent(meta) => meta
                .sizes
                .get(&meta.entry_path)
                .copied()
                .unwrap_or_default(),
            Self::Platform(skill) => skill.entry_bytes(),
        }
    }

    /// 文件路径 → 字节数（列表用）。
    fn sizes(&self) -> BTreeMap<String, u64> {
        match self {
            Self::Db(record) => record
                .effective_files()
                .into_iter()
                .map(|(path, content)| (path, content.len() as u64))
                .collect(),
            Self::Agent(meta) => meta.sizes.clone(),
            // 平台技能可以有随包脚本与参考文件：与 DB/agent 两个视图一样列出整棵目录，
            // 否则模型看得见 `scripts/` 在文档里被引用、却 `list_dir` 不到。
            Self::Platform(skill) => skill
                .files
                .iter()
                .map(|(path, body)| ((*path).to_owned(), body.len() as u64))
                .collect(),
        }
    }

    /// 读一个文件；不存在 / 非 UTF-8 → `None`。
    fn read(&self, rel: &str) -> Option<String> {
        match self {
            Self::Db(record) => record.effective_files().get(rel).cloned(),
            Self::Agent(meta) => meta.read(rel),
            Self::Platform(skill) => skill
                .files
                .iter()
                .find(|(path, _)| *path == rel)
                .map(|(_, body)| (*body).to_owned()),
        }
    }
}

/// 技能挂载点。**每请求按 principal 构造**（和 `CompositeFs` 同一纪律）。
#[derive(Debug, Clone)]
pub struct SkillFs {
    store: Arc<dyn SkillStore>,
    user_id: String,
    workspace_id: Option<WorkspaceId>,
    /// 这个身份的技能白名单（`bots.skills`）；`None` = 全部已启用技能。
    ///
    /// 语义与 `bots.skills` 一致：**空 = 不过滤**（向后兼容），非空 = 只留这些名字。
    /// 白名单只收窄投影，不改技能的真相（`/api/v1/skills` 仍然管理全部）。
    allowed: Option<Vec<String>>,
    /// 工作区根目录；`Some` 时把磁盘上的 agent 自装技能也投影进来。
    agent_root: Option<PathBuf>,
}

impl SkillFs {
    #[must_use]
    pub fn new(
        store: Arc<dyn SkillStore>,
        user_id: impl Into<String>,
        workspace_id: Option<WorkspaceId>,
    ) -> Self {
        Self {
            store,
            user_id: user_id.into(),
            workspace_id,
            allowed: None,
            agent_root: None,
        }
    }

    /// 只投影 `names` 里的技能（空列表 = 不过滤，见 [`Self::allowed`]）。
    #[must_use]
    pub fn with_allowed(mut self, names: Vec<String>) -> Self {
        self.allowed = (!names.is_empty()).then_some(names);
        self
    }

    /// 把这间工作区磁盘上的 agent 自装技能也投影进来（传工作区根目录）。
    #[must_use]
    pub fn with_agent_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.agent_root = Some(root.into());
        self
    }

    /// 一个技能名是否在这个身份的可见范围内。
    ///
    /// 名字大小写不敏感：技能的作用域合并（工作区覆盖用户级）本来就按
    /// `eq_ignore_ascii_case` 判同名，白名单必须用同一把尺子。
    fn permits(&self, name: &str) -> bool {
        match &self.allowed {
            None => true,
            Some(names) => names
                .iter()
                .any(|allowed| allowed.eq_ignore_ascii_case(name)),
        }
    }

    /// 合并两个作用域的 DB 行：工作区级覆盖同名（大小写不敏感）用户级。
    async fn db_skills(&self) -> Result<Vec<SkillRecord>, ToolError> {
        let mut records = self
            .store
            .list(&self.user_id, None)
            .await
            .map_err(store_error)?;
        if let Some(workspace_id) = self.workspace_id {
            let workspace_records = self
                .store
                .list(&self.user_id, Some(workspace_id))
                .await
                .map_err(store_error)?;
            for record in workspace_records {
                records.retain(|existing| !existing.name.eq_ignore_ascii_case(&record.name));
                records.push(record);
            }
        }
        // 插件级启停（批次 12c）：停用的行仍在库里，但不进挂载点投影。
        // agent 只看见"有哪些技能"，永远不需要知道"插件"这个概念。
        records.retain(|record| record.enabled);
        // 身份白名单（`bots.skills`）：空 = 全部（见字段文档）。
        records.retain(|record| self.permits(&record.name));
        records.sort_by(|left, right| left.name.to_lowercase().cmp(&right.name.to_lowercase()));
        Ok(records)
    }

    /// agent 自装（磁盘上有、DB 里没有）。
    fn agent_skills(&self, managed: &[SkillRecord]) -> Vec<AgentSkillMeta> {
        let Some(root) = &self.agent_root else {
            return Vec::new();
        };
        let known: std::collections::HashSet<String> = managed
            .iter()
            .map(|record| record.name.to_lowercase())
            .collect();
        list_agent_skills(root, &known)
            .into_iter()
            .filter(|meta| self.permits(&meta.name))
            .collect()
    }

    /// 全部可见技能（DB + agent 自装），按名字排序。
    async fn skills(&self) -> Result<Vec<SkillView>, ToolError> {
        let records = self.db_skills().await?;
        let agents = self.agent_skills(&records);
        let mut views: Vec<SkillView> = records
            .into_iter()
            .map(|record| SkillView::Db(Box::new(record)))
            .collect();
        views.extend(
            agents
                .into_iter()
                .map(|meta| SkillView::Agent(Box::new(meta))),
        );
        let mut shadowed = self.db_names().await?;
        shadowed.extend(views.iter().map(|view| view.name().to_lowercase()));
        views.extend(self.platform_views(&shadowed));
        views.sort_by_key(|view| view.name().to_lowercase());
        Ok(views)
    }

    /// DB 里出现过的名字（含停用）。停用仍然遮住平台技能。
    async fn db_names(&self) -> Result<std::collections::HashSet<String>, ToolError> {
        let mut names = std::collections::HashSet::new();
        for record in self
            .store
            .list(&self.user_id, None)
            .await
            .map_err(store_error)?
        {
            names.insert(record.name.to_lowercase());
        }
        if let Some(workspace_id) = self.workspace_id {
            for record in self
                .store
                .list(&self.user_id, Some(workspace_id))
                .await
                .map_err(store_error)?
            {
                names.insert(record.name.to_lowercase());
            }
        }
        Ok(names)
    }

    /// 没被用户/工作区/agent 遮住、且在白名单里的平台技能。
    fn platform_views(&self, shadowed: &std::collections::HashSet<String>) -> Vec<SkillView> {
        crate::platform_skills::PLATFORM_SKILLS
            .iter()
            .filter(|skill| self.permits(skill.name))
            .filter(|skill| !shadowed.contains(&skill.name.to_lowercase()))
            .map(SkillView::Platform)
            .collect()
    }

    /// 按名字取：工作区级优先，再用户级，最后 agent 自装。
    /// 白名单外的名字按"不存在"处理。
    async fn skill(&self, name: &str) -> Result<Option<SkillView>, ToolError> {
        if !self.permits(name) {
            return Ok(None);
        }
        let db = self.db_skill(name).await?;
        if let Some(record) = db {
            return Ok(Some(SkillView::Db(Box::new(record))));
        }
        if let Some(root) = &self.agent_root {
            let records = self
                .store
                .list(&self.user_id, None)
                .await
                .map_err(store_error)?;
            // DB 里任何作用域的同名行都算"有人占了名字"，不再回落到磁盘。
            let known: std::collections::HashSet<String> = records
                .iter()
                .map(|record| record.name.to_lowercase())
                .collect();
            if let Some(meta) = list_agent_skills(root, &known)
                .into_iter()
                .find(|meta| meta.name.eq_ignore_ascii_case(name))
            {
                return Ok(Some(SkillView::Agent(Box::new(meta))));
            }
        }
        // 停用的 DB 行也占住名字：不能把平台技能从下面漏出来。
        if self
            .db_names()
            .await?
            .iter()
            .any(|key| key.eq_ignore_ascii_case(name))
        {
            return Ok(None);
        }
        Ok(crate::platform_skills::get(name)
            .filter(|skill| self.permits(skill.name))
            .map(SkillView::Platform))
    }

    /// DB 里的按名字取（工作区级优先，再用户级；停用的按不存在）。
    async fn db_skill(&self, name: &str) -> Result<Option<SkillRecord>, ToolError> {
        if let Some(workspace_id) = self.workspace_id
            && let Some(record) = self
                .store
                .get(&self.user_id, Some(workspace_id), name)
                .await
                .map_err(store_error)?
        {
            // 停用的技能按"不存在"处理；工作区级停用后允许落到用户级同名技能。
            if record.enabled {
                return Ok(Some(record));
            }
        }
        Ok(self
            .store
            .get(&self.user_id, None, name)
            .await
            .map_err(store_error)?
            .filter(|record| record.enabled))
    }
}

fn store_error(err: SkillStoreError) -> ToolError {
    match err {
        SkillStoreError::NotFound(name) => ToolError::NotFound(format!("技能不存在: {name}")),
        // 读路径不该出现冲突；真出现了说明存储状态坏了，按失败报。
        SkillStoreError::Conflict(name) => ToolError::Failed(format!("技能名冲突: {name}")),
        SkillStoreError::Unavailable(message) => {
            ToolError::Failed(format!("技能存储不可用: {message}"))
        }
    }
}

/// 把 `<name>[/<文件>]` 拆成 (name, 技能内相对路径)。空文件 = 目录本身。
fn split_skill_path(rel: &str) -> Result<(&str, &str), ToolError> {
    let normalized = rel.trim_matches('/');
    let not_found = || ToolError::NotFound(format!("技能文件不存在: {rel}"));
    let mut parts = normalized.splitn(2, '/');
    let name = parts
        .next()
        .filter(|part| !part.is_empty())
        .ok_or_else(not_found)?;
    let rest = parts.next().unwrap_or_default();
    if rest.is_empty() {
        return Ok((name, ""));
    }
    if rest.split('/').any(|part| part == ".." || part.is_empty()) {
        return Err(not_found());
    }
    Ok((name, rest))
}

/// 把读到的全文按行切片（与 `LocalFs` 的 offset/limit 语义一致）。
fn slice_content(content: &str, offset: usize, limit: Option<usize>) -> ReadFileResult {
    let lines: Vec<&str> = content.lines().collect();
    let total_lines = lines.len();
    let start = offset.max(1) - 1;
    let max_lines = limit.unwrap_or(MAX_READ_LINES).min(MAX_READ_LINES);
    let selected: Vec<&str> = lines.iter().skip(start).take(max_lines).copied().collect();

    let mut text = selected.join("\n");
    let reached_end = start + selected.len() >= total_lines;
    if reached_end && content.ends_with('\n') && !text.is_empty() {
        text.push('\n');
    }
    let truncated = !reached_end || content.len() > MAX_READ_BYTES;
    ReadFileResult {
        content: text,
        total_lines,
        truncated,
    }
}

/// 列一个技能目录（或它下面的子目录）里的直接子项。
///
/// `files` 是相对技能根的 path → size；`prefix` 是空（根）或 `references/` 这类带尾斜杠的段。
fn list_children(files: &BTreeMap<String, u64>, prefix: &str) -> Vec<DirEntry> {
    let mut dirs = Vec::new();
    let mut entries = Vec::new();
    let mut seen_dirs = std::collections::BTreeSet::new();
    for (path, size) in files {
        let Some(rest) = path.strip_prefix(prefix) else {
            continue;
        };
        if rest.is_empty() {
            continue;
        }
        match rest.split_once('/') {
            Some((head, _)) => {
                if seen_dirs.insert(head.to_owned()) {
                    dirs.push(DirEntry {
                        path: head.to_owned(),
                        kind: EntryKind::Dir,
                        size: 0,
                    });
                }
            }
            None => entries.push(DirEntry {
                path: rest.to_owned(),
                kind: EntryKind::File,
                size: *size,
            }),
        }
    }
    dirs.sort_by(|left, right| left.path.cmp(&right.path));
    entries.sort_by(|left, right| left.path.cmp(&right.path));
    dirs.extend(entries);
    dirs
}

#[async_trait]
impl FileSystem for SkillFs {
    async fn read_file(
        &self,
        rel: &str,
        offset: usize,
        limit: Option<usize>,
    ) -> Result<ReadFileResult, ToolError> {
        let (name, file) = split_skill_path(rel)?;
        let view = self
            .skill(name)
            .await?
            .ok_or_else(|| ToolError::NotFound(format!("技能不存在: {name}")))?;
        let Some(content) = view.read(file) else {
            return Err(ToolError::NotFound(format!("技能文件不存在: {rel}")));
        };
        Ok(slice_content(&content, offset, limit))
    }

    async fn write_file(
        &self,
        rel: &str,
        _content: &str,
        _create_dirs: bool,
    ) -> Result<(), ToolError> {
        Err(self.read_only(rel, "写入"))
    }

    async fn list_dir(&self, rel: &str, depth: u32) -> Result<ListDirResult, ToolError> {
        let depth = depth.max(1);
        let normalized = rel.trim_matches('/');
        let views = self.skills().await?;

        if normalized.is_empty() || normalized == "." {
            let mut entries = Vec::with_capacity(views.len() * 2);
            for view in &views {
                entries.push(DirEntry {
                    path: view.name().to_owned(),
                    kind: EntryKind::Dir,
                    size: 0,
                });
                if depth > 1 {
                    entries.push(DirEntry {
                        path: format!("{}/{}", view.name(), view.entry_path()),
                        kind: EntryKind::File,
                        size: view.entry_size(),
                    });
                }
            }
            return Ok(ListDirResult {
                entries,
                truncated: false,
            });
        }

        let (name, rest) = split_skill_path(normalized)?;
        let view = views
            .iter()
            .find(|view| view.name().eq_ignore_ascii_case(name))
            .ok_or_else(|| ToolError::NotFound(format!("技能不存在: {name}")))?;
        let prefix = if rest.is_empty() {
            String::new()
        } else {
            format!("{}/", rest.trim_end_matches('/'))
        };
        let sizes = view.sizes();
        // 子目录不存在（没有任何文件以它开头）→ 404，与真实文件系统同形。
        if !prefix.is_empty() && !sizes.keys().any(|path| path.starts_with(&prefix)) {
            return Err(ToolError::NotFound(format!("技能目录不存在: {normalized}")));
        }
        Ok(ListDirResult {
            entries: list_children(&sizes, &prefix),
            truncated: false,
        })
    }

    async fn remove(&self, rel: &str) -> Result<RemoveOutcome, ToolError> {
        Err(self.read_only(rel, "删除"))
    }
}

impl SkillFs {
    /// 挂载点只读。平台技能目录的拒绝文案点明"平台技能只读"，方便和普通技能区分。
    fn read_only(&self, rel: &str, verb: &str) -> ToolError {
        let name = rel.trim_matches('/').split('/').next().unwrap_or(rel);
        let platform = crate::platform_skills::get(name).is_some();
        let reason = if platform {
            "平台技能只读"
        } else {
            "技能由 /api/v1/skills 维护，挂载点只读"
        };
        ToolError::Refused(format!("策略禁止{verb} {rel}（{reason}）"))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use roostbot_store::{MemorySkillStore, NewSkill};

    use super::*;
    use crate::platform_skills::{PLATFORM_SKILLS, PlatformSkill};

    fn fs() -> SkillFs {
        SkillFs::new(
            Arc::new(MemorySkillStore::new()),
            "user-alice",
            Some(WorkspaceId::now()),
        )
    }

    /// 至少一个带子目录文件的平台技能（否则"能列脚本"这条测试等于没测）。
    fn packed() -> &'static PlatformSkill {
        PLATFORM_SKILLS
            .iter()
            .find(|skill| skill.files.iter().any(|(path, _)| path.contains('/')))
            .expect("至少要有一个多文件内置技能")
    }

    async fn list(fs: &SkillFs, path: &str, depth: u32) -> Vec<(String, EntryKind, u64)> {
        fs.list_dir(path, depth)
            .await
            .expect("列目录")
            .entries
            .into_iter()
            .map(|entry| (entry.path, entry.kind, entry.size))
            .collect()
    }

    /// 平台技能目录与 DB/agent 目录同形：`list_dir` 能看到 `scripts/`、`references/`，
    /// 逐个文件都能 `read_file` 到手，内容与编译进二进制的那一份逐字节相同。
    #[tokio::test]
    async fn platform_skill_lists_and_reads_every_shipped_file() {
        let fs = fs();
        let skill = packed();

        let top = list(&fs, &skill.name, 1).await;
        let names: Vec<&str> = top.iter().map(|(path, _, _)| path.as_str()).collect();
        assert!(names.contains(&"SKILL.md"), "{names:?}");
        // 每个子目录都要作为 Dir 出现在根下，而不是被吞掉。
        for dir in skill
            .files
            .iter()
            .filter_map(|(path, _)| path.split_once('/').map(|(head, _)| head))
        {
            let entry = top
                .iter()
                .find(|(path, _, _)| path == dir)
                .unwrap_or_else(|| panic!("根下缺目录: {dir}"));
            assert_eq!(entry.1, EntryKind::Dir, "{dir} 应当是目录");
        }

        // 子目录里能列到文件，大小与源一致。
        for (path, body) in skill.files {
            let Some((dir, file)) = path.split_once('/') else {
                continue;
            };
            let entries = list(&fs, &format!("{}/{dir}", skill.name), 1).await;
            let found = entries
                .iter()
                .find(|(name, _, _)| name == file)
                .unwrap_or_else(|| panic!("{dir} 里缺 {file}"));
            assert_eq!(found.1, EntryKind::File);
            assert_eq!(found.2, body.len() as u64, "{path} 的大小不对");

            let read = fs
                .read_file(&format!("{}/{path}", skill.name), 1, None)
                .await
                .expect("读随包文件");
            assert_eq!(&read.content, body, "{path} 的正文不对");
        }
    }

    /// 入口文件：大小是入口的字节数（不是整包），正文是 SKILL.md 本身。
    #[tokio::test]
    async fn platform_skill_entry_is_the_skill_md() {
        let fs = fs();
        let skill = packed();
        let read = fs
            .read_file(&format!("{}/{SKILL_FILE}", skill.name), 1, None)
            .await
            .expect("读入口");
        assert_eq!(read.content, skill.content);

        let top = list(&fs, &skill.name, 2).await;
        let entry = top
            .iter()
            .find(|(path, _, _)| path == SKILL_FILE)
            .expect("根下列出 SKILL.md");
        assert_eq!(entry.2, skill.content.len() as u64, "入口大小 = 入口字节数");
        assert!(entry.2 < skill.size_bytes(), "多文件技能的整包比入口大");
    }

    /// 不存在的文件/子目录仍然是 404，而不是空内容——否则模型会以为"文件是空的"。
    #[tokio::test]
    async fn platform_skill_rejects_unknown_paths() {
        let fs = fs();
        let skill = packed();
        let missing = fs
            .read_file(&format!("{}/scripts/no-such-file.py", skill.name), 1, None)
            .await
            .expect_err("不存在的文件要 404");
        assert!(matches!(missing, ToolError::NotFound(_)), "{missing:?}");
        let missing_dir = fs
            .list_dir(&format!("{}/no-such-dir", skill.name), 1)
            .await
            .expect_err("不存在的子目录要 404");
        assert!(
            matches!(missing_dir, ToolError::NotFound(_)),
            "{missing_dir:?}"
        );
    }

    /// 路径规范化和 DB/agent 视图同一把尺子：前后斜杠可以，`..` / 空段一律拒绝。
    #[tokio::test]
    async fn platform_skill_paths_are_normalized_the_same_way() {
        let fs = fs();
        let skill = packed();
        let path = skill
            .files
            .iter()
            .map(|(path, _)| *path)
            .find(|path| path.contains('/'))
            .unwrap();
        let body = skill.files.iter().find(|(rel, _)| *rel == path).unwrap().1;
        // 带前缀斜杠与尾斜杠等价于不带。
        for variant in [
            format!("{}/{path}", skill.name),
            format!("/{}/{path}", skill.name),
            format!("{}/{path}/", skill.name),
        ] {
            let read = fs.read_file(&variant, 1, None).await.expect("规范化后可读");
            assert_eq!(&read.content, body, "{variant}");
        }
        // `..` 不能穿出技能目录。
        let escape = fs
            .read_file(
                &format!("{}/../{}/SKILL.md", skill.name, skill.name),
                1,
                None,
            )
            .await
            .expect_err("`..` 必须拒绝");
        assert!(matches!(escape, ToolError::NotFound(_)), "{escape:?}");
    }

    /// 上层遮住底层：同名用户级技能在挂载点里必须盖掉平台技能，包括随包脚本。
    #[tokio::test]
    async fn user_skill_shadows_the_platform_view() {
        let store = Arc::new(MemorySkillStore::new());
        let skill = packed();
        store
            .create(
                NewSkill::new("user-alice", None, skill.name, "# 用户自己的版本\n")
                    .with_description(Some("用户自己的".to_owned())),
            )
            .await
            .expect("建用户技能");
        let fs = SkillFs::new(store, "user-alice", None);

        let top = list(&fs, skill.name, 1).await;
        assert_eq!(
            top.iter()
                .map(|(path, _, _)| path.as_str())
                .collect::<Vec<_>>(),
            vec![SKILL_FILE],
            "用户版本只有一个文件，平台随包脚本不能再漏出来"
        );
        let read = fs
            .read_file(&format!("{}/{SKILL_FILE}", skill.name), 1, None)
            .await
            .expect("读用户版本");
        assert_eq!(read.content, "# 用户自己的版本\n");
        let script = skill
            .files
            .iter()
            .map(|(path, _)| *path)
            .find(|path| path.contains('/'))
            .unwrap();
        let gone = fs
            .read_file(&format!("{}/{script}", skill.name), 1, None)
            .await
            .expect_err("平台脚本不能从用户技能里漏出来");
        assert!(matches!(gone, ToolError::NotFound(_)), "{gone:?}");
    }

    /// 白名单只放行点名的那一层：平台技能也在白名单的尺子下面。
    #[tokio::test]
    async fn whitelist_hides_platform_skills_outside_it() {
        let store: Arc<dyn SkillStore> = Arc::new(MemorySkillStore::new());
        let skill = packed();
        let fs = SkillFs::new(store, "user-alice", None).with_allowed(vec![skill.name.to_owned()]);
        let names: Vec<String> = fs
            .list_dir("", 1)
            .await
            .expect("列目录")
            .entries
            .into_iter()
            .map(|entry| entry.path)
            .collect();
        assert_eq!(names, vec![skill.name.to_owned()], "白名单外的一律不出现");
    }
}

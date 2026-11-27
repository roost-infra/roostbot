//! 把技能投影成一个**只读文件系统**：`.agents/skills/<name>/SKILL.md`。
//!
//! 为什么需要它：批次 8 的挂载点模型要求 `.agents/skills/` 也是文件系统的一部分，
//! 模型才能用已经会的 `read_file` / `list_dir` 看到技能。但技能的真相在数据库
//! （唯一索引、作用域、容量都在那儿），所以这里**不做第二份存储**：每次读都从
//! [`SkillStore`] 现取。
//!
//! 只读是刻意的：写技能走 `/api/v1/skills`（有参数校验与配额），不走文件工具。
//! 名称解析与列表都按作用域合并：工作区级覆盖同名（大小写不敏感）用户级。

use async_trait::async_trait;
use roostbot_agent::tool::ToolError;
use roostbot_core::WorkspaceId;
use roostbot_store::{SkillRecord, SkillStore, SkillStoreError};
use roostbot_tools::fs::{MAX_READ_BYTES, MAX_READ_LINES};
use roostbot_tools::{
    DirEntry, EntryKind, FileSystem, ListDirResult, ReadFileResult, RemoveOutcome,
};
use std::sync::Arc;

/// 技能内容在挂载点里的文件名。
pub const SKILL_FILE: &str = "SKILL.md";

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
        }
    }

    /// 只投影 `names` 里的技能（空列表 = 不过滤，见 [`Self::allowed`]）。
    #[must_use]
    pub fn with_allowed(mut self, names: Vec<String>) -> Self {
        self.allowed = (!names.is_empty()).then_some(names);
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

    /// 合并两个作用域：工作区级覆盖同名（大小写不敏感）用户级。
    async fn skills(&self) -> Result<Vec<SkillRecord>, ToolError> {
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

    /// 按名字取：工作区级优先，再用户级。白名单外的名字按"不存在"处理。
    async fn skill(&self, name: &str) -> Result<Option<SkillRecord>, ToolError> {
        if !self.permits(name) {
            return Ok(None);
        }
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

/// 把 `<name>/SKILL.md` 拆成 (name, file)；其它形状一律 404。
///
/// 只接受恰好两段：多一层目录、组件的文件名（`meta.json`）都不在投影里。
fn split_skill_path(rel: &str) -> Result<(&str, &str), ToolError> {
    let not_found = || ToolError::NotFound(format!("技能文件不存在: {rel}"));
    let mut parts = rel.split('/');
    let name = parts
        .next()
        .filter(|part| !part.is_empty())
        .ok_or_else(not_found)?;
    let file = parts.next().ok_or_else(not_found)?;
    if parts.next().is_some() || file != SKILL_FILE {
        return Err(not_found());
    }
    Ok((name, file))
}

#[async_trait]
impl FileSystem for SkillFs {
    async fn read_file(
        &self,
        rel: &str,
        offset: usize,
        limit: Option<usize>,
    ) -> Result<ReadFileResult, ToolError> {
        let (name, _) = split_skill_path(rel)?;
        let record = self
            .skill(name)
            .await?
            .ok_or_else(|| ToolError::NotFound(format!("技能不存在: {name}")))?;

        let lines: Vec<&str> = record.content.lines().collect();
        let total_lines = lines.len();
        let start = offset.max(1) - 1;
        let max_lines = limit.unwrap_or(MAX_READ_LINES).min(MAX_READ_LINES);
        let selected: Vec<&str> = lines.iter().skip(start).take(max_lines).copied().collect();

        // 读取截断沿用 LocalFs 的语义：行数或字节上限。
        let mut content = selected.join("\n");
        let reached_end = start + selected.len() >= total_lines;
        if reached_end && record.content.ends_with('\n') && !content.is_empty() {
            content.push('\n');
        }
        let truncated = !reached_end || record.content.len() > MAX_READ_BYTES;
        Ok(ReadFileResult {
            content,
            total_lines,
            truncated,
        })
    }

    async fn write_file(
        &self,
        rel: &str,
        _content: &str,
        _create_dirs: bool,
    ) -> Result<(), ToolError> {
        Err(ToolError::Refused(format!(
            "策略禁止写入 {rel}（技能由 /api/v1/skills 维护，挂载点只读）"
        )))
    }

    async fn list_dir(&self, rel: &str, depth: u32) -> Result<ListDirResult, ToolError> {
        let depth = depth.max(1);
        let normalized = rel.trim_matches('/');
        let records = self.skills().await?;

        if normalized.is_empty() || normalized == "." {
            let mut entries = Vec::with_capacity(records.len() * 2);
            for record in &records {
                entries.push(DirEntry {
                    path: record.name.clone(),
                    kind: EntryKind::Dir,
                    size: 0,
                });
                if depth > 1 {
                    entries.push(DirEntry {
                        path: format!("{}/{SKILL_FILE}", record.name),
                        kind: EntryKind::File,
                        size: record.content.len() as u64,
                    });
                }
            }
            return Ok(ListDirResult {
                entries,
                truncated: false,
            });
        }

        // 列单个技能目录：里面只有 SKILL.md。
        let name = normalized.split('/').next().unwrap_or(normalized);
        let Some(record) = self.skill(name).await? else {
            return Err(ToolError::NotFound(format!("技能不存在: {name}")));
        };
        Ok(ListDirResult {
            entries: vec![DirEntry {
                path: SKILL_FILE.to_owned(),
                kind: EntryKind::File,
                size: record.content.len() as u64,
            }],
            truncated: false,
        })
    }

    async fn remove(&self, rel: &str) -> Result<RemoveOutcome, ToolError> {
        Err(ToolError::Refused(format!(
            "策略禁止删除 {rel}（技能由 /api/v1/skills 维护，挂载点只读）"
        )))
    }
}

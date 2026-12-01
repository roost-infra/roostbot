//! `knowledge/index.md` 自动维护（issue #107 P2）。
//!
//! 文件是真相，`index.md` 是**派生视图**：扫一遍 `knowledge/**/*.md`，按
//! frontmatter `type` 分组，生成 Obsidian 双链列表。输出只依赖文件名 / frontmatter，
//! 不带时间戳，所以同一份 vault 重复生成得到逐字节相同的内容（幂等）。
//!
//! 触发点：`write_knowledge_note` / `link_knowledge_notes` 写完之后 best-effort 调
//! [`rebuild`]；失败只记日志，不影响笔记本身的写入（索引可重建，笔记不能丢）。
//! 没有后台任务也在每次写入后保持最新；需要全量修复时调同一个函数即可。

use std::collections::BTreeMap;

use roostbot_tools::{EntryKind, FileSystem, NOTE_TYPES, note_type_for_path};
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::error::ApiError;
use crate::knowledge_frontmatter::{self, Frontmatter};
use crate::routes::files::map_file_error;
use crate::routes::knowledge::{is_markdown, knowledge_path, note_title};
use crate::routes::workspace_ops::record_event;
use crate::routes::workspaces::{ensure_home_workspace, workspace_backend};
use crate::state::AppState;

/// 索引文件相对知识库根的路径。
pub const INDEX_PATH: &str = "index.md";
/// 知识库目录（工作区根下）。
const KNOWLEDGE_DIR: &str = "knowledge";
/// 扫描深度，与 `routes::knowledge` 的 `MAX_DEPTH` 一致。
const MAX_DEPTH: u32 = 5;

/// 索引里的一行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexEntry {
    /// 相对知识库根的路径（含 `.md`）。
    pub path: String,
    /// 展示标题（frontmatter `title`，退回第一个 `#` 标题或文件名）。
    pub title: String,
    /// 分组用的类型。
    pub note_type: String,
}

/// 生成索引正文。纯函数：同样的 entries 永远得到同样的字符串。
#[must_use]
pub fn render_index(entries: &[IndexEntry]) -> String {
    let mut groups: BTreeMap<&str, Vec<&IndexEntry>> = BTreeMap::new();
    for entry in entries {
        groups
            .entry(entry.note_type.as_str())
            .or_default()
            .push(entry);
    }

    let mut out = String::from(
        "<!-- 由 roostbot 自动生成，请勿手工编辑；下一次写入会覆盖本文件。 -->\n\
         # 知识库索引\n\n",
    );
    if entries.is_empty() {
        out.push_str("暂无笔记。\n");
        return out;
    }
    out.push_str(&format!("共 {} 篇。\n\n", entries.len()));

    // 固定顺序（entity → … → note），未知类型按名字排在最后。
    let mut order: Vec<&str> = NOTE_TYPES
        .iter()
        .copied()
        .filter(|kind| groups.contains_key(kind))
        .collect();
    let mut extra: Vec<&str> = groups
        .keys()
        .copied()
        .filter(|kind| !NOTE_TYPES.contains(kind))
        .collect();
    extra.sort_unstable();
    order.extend(extra);

    for note_type in order {
        let Some(mut rows) = groups.remove(note_type) else {
            continue;
        };
        rows.sort_by(|left, right| left.path.cmp(&right.path));
        out.push_str(&format!("## {note_type} ({})\n\n", rows.len()));
        for entry in rows {
            out.push_str("- ");
            out.push_str(&wikilink(entry));
            out.push('\n');
        }
        out.push('\n');
    }
    out
}

fn wikilink(entry: &IndexEntry) -> String {
    let target = entry
        .path
        .strip_suffix(".md")
        .unwrap_or(&entry.path)
        .replace('|', "｜");
    // Obsidian 的别名分隔符与链接闭合符不能出现在显示文本里。
    let title = entry.title.replace('|', "｜").replace(']', "）");
    format!("[[{target}|{title}]]")
}

/// 哪些文件不进索引：索引自身、派生目录、附件。
fn skip(path: &str) -> bool {
    let path = path.trim_start_matches('/');
    path.eq_ignore_ascii_case(INDEX_PATH)
        || path.starts_with(".index/")
        || path.starts_with("assets/")
}

/// 扫一遍知识库并重写 `index.md`。
///
/// 返回 `{path, notes, types, updated, size_bytes}`；内容与磁盘一致时
/// `updated=false`，不写事件。
pub(crate) async fn rebuild(state: &AppState, principal: &Principal) -> Result<Value, ApiError> {
    let workspace = ensure_home_workspace(state, principal).await?;
    let fs = workspace_backend(state, &workspace)?;

    let listing = match fs.list_dir(KNOWLEDGE_DIR, MAX_DEPTH).await {
        Ok(listing) => listing,
        Err(roostbot_agent::tool::ToolError::NotFound(_)) => roostbot_tools::ListDirResult {
            entries: Vec::new(),
            truncated: false,
        },
        Err(err) => return Err(map_file_error(err)),
    };

    let mut entries = Vec::new();
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    for entry in listing
        .entries
        .iter()
        .filter(|entry| entry.kind == EntryKind::File)
        .filter(|entry| is_markdown(&entry.path) && !skip(&entry.path))
    {
        let Ok(result) = fs.read_file(&knowledge_path(&entry.path), 1, None).await else {
            // 单篇读不出来（编码/临时 I/O）就跳过，不让整份索引失败。
            continue;
        };
        let frontmatter = knowledge_frontmatter::parse(&result.content);
        let map = match &frontmatter {
            Frontmatter::Parsed(map) => Some(map),
            Frontmatter::Absent | Frontmatter::Invalid => None,
        };
        let declared = map.and_then(|map| knowledge_frontmatter::text(map, "type"));
        let note_type = note_type_for_path(&entry.path, declared.as_deref()).to_owned();
        let title = map
            .and_then(|map| knowledge_frontmatter::text(map, "title"))
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| note_title(&result.content, &entry.path));
        *counts.entry(note_type.clone()).or_default() += 1;
        entries.push(IndexEntry {
            path: entry.path.clone(),
            title,
            note_type,
        });
    }

    let content = render_index(&entries);
    let index_path = knowledge_path(INDEX_PATH);
    let unchanged = fs
        .read_whole_file(&index_path)
        .await
        .is_ok_and(|existing| existing == content);
    let updated = !unchanged;
    if updated {
        fs.write_file(&index_path, &content, true)
            .await
            .map_err(map_file_error)?;
        record_event(
            state,
            workspace.id,
            "write",
            json!({ "path": index_path, "size_bytes": content.len() }),
        )
        .await;
    }

    Ok(json!({
        "path": INDEX_PATH,
        "notes": entries.len(),
        "types": counts,
        "updated": updated,
        "size_bytes": content.len(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, title: &str, note_type: &str) -> IndexEntry {
        IndexEntry {
            path: path.to_owned(),
            title: title.to_owned(),
            note_type: note_type.to_owned(),
        }
    }

    /// 1) 按 type 分组、组内按路径排序、双链带别名。
    #[test]
    fn groups_by_type_with_wikilinks() {
        let rendered = render_index(&[
            entry("entities/600519-贵州茅台.md", "贵州茅台", "entity"),
            entry("daily/2026-11-28.md", "2026-11-28", "daily"),
            entry("entities/000001-平安银行.md", "平安银行", "entity"),
        ]);
        assert!(rendered.contains("## entity (2)"));
        assert!(rendered.contains("- [[entities/000001-平安银行|平安银行]]"));
        assert!(rendered.contains("- [[entities/600519-贵州茅台|贵州茅台]]"));
        assert!(rendered.contains("## daily (1)"));
        assert!(rendered.contains("- [[daily/2026-11-28|2026-11-28]]"));
        // entity 组在 daily 之前（NOTE_TYPES 的固定顺序）。
        let entity_at = rendered.find("## entity").expect("entity 组");
        let daily_at = rendered.find("## daily").expect("daily 组");
        assert!(entity_at < daily_at);
    }

    /// 2) 幂等：同一组输入两次渲染逐字节相同；空库也有稳定输出。
    #[test]
    fn render_is_deterministic_and_handles_empty_vault() {
        let entries = vec![
            entry("sectors/白酒.md", "白酒", "sector"),
            entry("concepts/量比.md", "量比", "concept"),
        ];
        assert_eq!(render_index(&entries), render_index(&entries));
        assert_eq!(render_index(&[]), render_index(&[]));
        assert!(render_index(&[]).contains("暂无笔记"));
    }

    /// 3) 标题里的 `|` / `]` 不会破坏 wikilink。
    #[test]
    fn wikilink_escapes_alias_delimiters() {
        let rendered = render_index(&[entry("a.md", "a|b]c", "note")]);
        assert!(rendered.contains("[[a|a｜b）c]]"), "{rendered}");
    }
}

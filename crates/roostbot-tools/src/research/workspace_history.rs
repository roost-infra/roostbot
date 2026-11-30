//! `workspace_history`：按 mtime 列出最近 N 份报告 / 笔记。
//!
//! 只返回元数据（路径 / 类型 / 大小 / mtime / 标题），**不读正文**：读一篇具体
//! 历史报告仍用现有的 `read_file`。路径是相对工作区根的，模型拿到后可以直接读。
//!
//! 数据源要覆盖三个根（跨工作区记忆见 `docs/design/memory.md`）：
//!
//! | 根 | 模型看到的路径前缀 |
//! |---|---|
//! | 工作区目录 | `reports/…`、`notes/…`、根下的 `.md` … |
//! | 工作区记忆 | `.agents/workspace/…` |
//! | 用户记忆（跨工作区） | `.agents/user/…` |
//!
//! 排序按 `updated` 倒序；没有 mtime 的条目排在最后。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use roostbot_agent::tool::{Tool, ToolCtx, ToolEffects, ToolError, ToolOutput, ToolSpec};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{ResearchError, json_output, parse_args, with_timeout};

/// 工具名。
pub const WORKSPACE_HISTORY_TOOL: &str = "workspace_history";

/// 默认 / 最多返回条数。
pub const DEFAULT_HISTORY_LIMIT: usize = 20;
pub const MAX_HISTORY_LIMIT: usize = 100;

/// 条目类型。`Any` 只用于**查询过滤**；回包里的条目永远是具体类型。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HistoryKind {
    /// 报告（`reports/` 目录或文件名含 `report`）。
    Report,
    /// Markdown 笔记。
    Note,
    /// 其它文件。
    File,
    /// 不按类型过滤（查询用）。
    #[default]
    Any,
}

impl HistoryKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Report => "report",
            Self::Note => "note",
            Self::File => "file",
            Self::Any => "any",
        }
    }
}

/// 一条历史条目（元数据）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HistoryEntry {
    /// 相对工作区根的路径（`/` 分隔），可直接交给 `read_file`。
    pub path: String,
    pub kind: HistoryKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub size: u64,
    /// 文件 mtime（RFC 3339，UTC）。读不到就是 `None`。
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
}

/// 一次历史查询。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryQuery {
    pub limit: usize,
    /// `Any` = 不过滤。
    pub kind: HistoryKind,
    /// 路径子串过滤（大小写不敏感）；`None` = 不过滤。
    pub path_contains: Option<String>,
}

/// 历史数据源端口。实现负责扫目录 / 读 mtime，并**按 updated 倒序**返回。
#[async_trait]
pub trait WorkspaceHistoryService: Send + Sync + std::fmt::Debug {
    async fn recent(&self, query: &HistoryQuery) -> Result<Vec<HistoryEntry>, ResearchError>;
}

/// `workspace_history` 的参数。
#[derive(Debug, Default, Deserialize, Serialize, JsonSchema)]
pub struct WorkspaceHistoryArgs {
    /// 最多返回多少条（1–100，默认 20）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 100))]
    pub limit: Option<u32>,
    /// 只看某一类：`report` / `note` / `file`；默认全部。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<HistoryKind>,
    /// 可选：路径子串过滤（大小写不敏感）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 200))]
    pub query: Option<String>,
}

/// `workspace_history` 工具。
#[derive(Debug)]
pub struct WorkspaceHistory {
    service: Arc<dyn WorkspaceHistoryService>,
    timeout: Duration,
}

impl WorkspaceHistory {
    #[must_use]
    pub fn new(service: Arc<dyn WorkspaceHistoryService>, timeout: Duration) -> Self {
        Self { service, timeout }
    }
}

#[async_trait]
impl Tool for WorkspaceHistory {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<WorkspaceHistoryArgs>(
            WORKSPACE_HISTORY_TOOL,
            "按修改时间列出最近的工作区报告 / 笔记（也可包含跨工作区的 `.agents/user`、\
             `.agents/workspace` 记忆）。只返回路径、类型、大小与 mtime，**不读正文**；\
             找到目标后用 `read_file` 读全文。可用 `kind` / `query` 过滤。",
        )
    }

    fn effects(&self) -> ToolEffects {
        ToolEffects::READ_ONLY
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let spec = <Self as Tool>::spec(self);
        let parsed: WorkspaceHistoryArgs = parse_args(&spec, args)?;
        let limit = parsed
            .limit
            .map_or(DEFAULT_HISTORY_LIMIT, |limit| limit as usize)
            .clamp(1, MAX_HISTORY_LIMIT);
        let kind = parsed.kind.unwrap_or_default();
        let query = HistoryQuery {
            limit,
            kind,
            path_contains: super::non_empty(parsed.query.as_deref()),
        };

        let mut entries = with_timeout(
            "workspace_history_timeout",
            self.timeout,
            self.service.recent(&query),
        )
        .await?;
        // 数据源已按 mtime 排序；这里再稳定兜一次（`None` 永远排最后）。
        entries.sort_by(|left, right| right.updated.cmp(&left.updated));
        entries.truncate(limit);
        let preview = entries.first().map_or_else(
            || "工作区还没有历史报告/笔记".to_owned(),
            |first| {
                first.updated.as_ref().map_or_else(
                    || first.path.clone(),
                    |updated| format!("{updated} {}", first.path),
                )
            },
        );
        let content = json!({
            "count": entries.len(),
            "entries": entries,
        });
        Ok(json_output(&content, preview))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Debug)]
    struct FakeHistory {
        entries: Vec<HistoryEntry>,
        delay: Duration,
        seen: Mutex<Option<HistoryQuery>>,
    }

    impl FakeHistory {
        fn new(entries: Vec<HistoryEntry>) -> Arc<Self> {
            Arc::new(Self {
                entries,
                delay: Duration::ZERO,
                seen: Mutex::new(None),
            })
        }

        fn slow(delay: Duration) -> Arc<Self> {
            Arc::new(Self {
                entries: Vec::new(),
                delay,
                seen: Mutex::new(None),
            })
        }
    }

    #[async_trait]
    impl WorkspaceHistoryService for FakeHistory {
        async fn recent(&self, query: &HistoryQuery) -> Result<Vec<HistoryEntry>, ResearchError> {
            tokio::time::sleep(self.delay).await;
            *self.seen.lock().expect("seen") = Some(query.clone());
            Ok(self
                .entries
                .iter()
                .filter(|entry| query.kind == HistoryKind::Any || entry.kind == query.kind)
                .filter(|entry| {
                    query.path_contains.as_ref().is_none_or(|needle| {
                        entry.path.to_lowercase().contains(&needle.to_lowercase())
                    })
                })
                .take(query.limit)
                .cloned()
                .collect())
        }
    }

    fn entry(path: &str, kind: HistoryKind, updated: Option<&str>) -> HistoryEntry {
        HistoryEntry {
            path: path.to_owned(),
            kind,
            title: Some(path.to_owned()),
            size: 42,
            updated: updated.map(str::to_owned),
        }
    }

    fn tool(service: Arc<dyn WorkspaceHistoryService>, timeout: Duration) -> WorkspaceHistory {
        WorkspaceHistory::new(service, timeout)
    }

    #[tokio::test]
    async fn lists_recent_entries_and_passes_filters() {
        let fake = FakeHistory::new(vec![
            entry(
                "reports/2026-01-03.md",
                HistoryKind::Report,
                Some("2026-01-03T00:00:00Z"),
            ),
            entry(
                "notes/a.md",
                HistoryKind::Note,
                Some("2026-01-02T00:00:00Z"),
            ),
            entry(".agents/user/old.md", HistoryKind::Note, None),
        ]);
        let output = tool(fake.clone(), Duration::from_secs(1))
            .call(&ctx(), json!({"limit": 2, "kind": "note"}))
            .await
            .expect("成功");
        let value: Value = serde_json::from_str(&output.content).expect("JSON");
        assert_eq!(value["count"], 2);
        assert_eq!(value["entries"][0]["path"], "notes/a.md");
        assert_eq!(value["entries"][0]["kind"], "note");
        let seen = fake.seen.lock().expect("seen").clone().expect("called");
        assert_eq!(seen.kind, HistoryKind::Note);
        assert_eq!(seen.limit, 2);
    }

    #[tokio::test]
    async fn sorts_by_updated_desc_with_none_last() {
        let fake = FakeHistory::new(vec![
            entry("a.md", HistoryKind::Note, None),
            entry("b.md", HistoryKind::Note, Some("2026-01-01T00:00:00Z")),
            entry("c.md", HistoryKind::Note, Some("2026-02-01T00:00:00Z")),
        ]);
        let output = tool(fake, Duration::from_secs(1))
            .call(&ctx(), json!({}))
            .await
            .expect("成功");
        let value: Value = serde_json::from_str(&output.content).expect("JSON");
        let paths: Vec<&str> = value["entries"]
            .as_array()
            .expect("entries")
            .iter()
            .map(|entry| entry["path"].as_str().expect("path"))
            .collect();
        assert_eq!(paths, vec!["c.md", "b.md", "a.md"]);
    }

    #[tokio::test]
    async fn timeout_has_stable_code() {
        let fake = FakeHistory::slow(Duration::from_millis(100));
        let err = tool(fake, Duration::from_millis(10))
            .call(&ctx(), json!({}))
            .await
            .expect_err("超时");
        assert!(
            matches!(err, ToolError::Coded { ref code, .. } if code == "workspace_history_timeout"),
            "{err:?}"
        );
    }

    fn ctx() -> ToolCtx {
        ToolCtx {
            thread_id: roostbot_core::ThreadId::now(),
            run_id: roostbot_core::RunId::now(),
            call_id: "call".to_owned(),
            turn_id: None,
            preapproved: false,
        }
    }
}

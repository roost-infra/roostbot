//! `knowledge_search`：调 `/api/v1/knowledge/search`，返回笔记路径与片段。
//!
//! 与既有 `search_knowledge_base` 的区别：本工具对齐 issue #176 的数据面
//! （note 路径 + 片段 + 可选标题/更新时间），并且带上统一的超时与稳定错误 code。
//! 检索本身仍由宿主复用知识库路由，工具层不再实现第二套子串扫描。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use roostbot_agent::tool::{Tool, ToolCtx, ToolEffects, ToolError, ToolOutput, ToolSpec};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{ResearchError, json_output, parse_args, truncate_chars, with_timeout};

/// 工具名。
pub const KNOWLEDGE_SEARCH_TOOL: &str = "knowledge_search";

/// 默认 / 最多返回条数。
pub const DEFAULT_KNOWLEDGE_LIMIT: usize = 10;
pub const MAX_KNOWLEDGE_LIMIT: usize = 50;

/// 片段字符上限（知识库路由本身最多 200 字，这里再兜一层）。
pub const MAX_KNOWLEDGE_SNIPPET_CHARS: usize = 300;

/// 一条命中。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct KnowledgeHit {
    /// 相对知识库根的笔记路径（可直接交给 `read_file` / `read_knowledge_note`）。
    pub path: String,
    pub snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub updated: Option<String>,
}

/// 知识库搜索端口。
#[async_trait]
pub trait KnowledgeSearchService: Send + Sync + std::fmt::Debug {
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<KnowledgeHit>, ResearchError>;
}

/// `knowledge_search` 的参数。
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct KnowledgeSearchArgs {
    /// 关键词（大小写不敏感的子串）。
    #[schemars(length(min = 1, max = 200))]
    pub query: String,
    /// 最多返回多少条（1–50，默认 10）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 50))]
    pub limit: Option<u32>,
}

/// `knowledge_search` 工具。
#[derive(Debug)]
pub struct KnowledgeSearch {
    service: Arc<dyn KnowledgeSearchService>,
    timeout: Duration,
}

impl KnowledgeSearch {
    #[must_use]
    pub fn new(service: Arc<dyn KnowledgeSearchService>, timeout: Duration) -> Self {
        Self { service, timeout }
    }
}

#[async_trait]
impl Tool for KnowledgeSearch {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<KnowledgeSearchArgs>(
            KNOWLEDGE_SEARCH_TOOL,
            "在知识库里按关键词搜索（大小写不敏感的子串），返回命中的笔记路径与短片段。\
             先搜再读：拿到 `path` 后用 `read_file` / `read_knowledge_note` 读全文，\
             不要把整个知识库一次读进上下文。",
        )
    }

    fn effects(&self) -> ToolEffects {
        ToolEffects::READ_ONLY
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let spec = <Self as Tool>::spec(self);
        let parsed: KnowledgeSearchArgs = parse_args(&spec, args)?;
        let query = parsed.query.trim();
        if query.is_empty() {
            return Err(ToolError::InvalidArgs("query 不能为空".to_owned()));
        }
        let limit = parsed
            .limit
            .map_or(DEFAULT_KNOWLEDGE_LIMIT, |limit| limit as usize)
            .clamp(1, MAX_KNOWLEDGE_LIMIT);

        let hits = with_timeout(
            "knowledge_search_timeout",
            self.timeout,
            self.service.search(query, limit),
        )
        .await?;
        let hits: Vec<KnowledgeHit> = hits
            .into_iter()
            .take(limit)
            .map(|hit| KnowledgeHit {
                path: hit.path,
                snippet: truncate_chars(hit.snippet.trim(), MAX_KNOWLEDGE_SNIPPET_CHARS),
                title: hit.title.filter(|value| !value.trim().is_empty()),
                updated: hit.updated.filter(|value| !value.trim().is_empty()),
            })
            .collect();
        let preview = hits.first().map_or_else(
            || format!("知识库里没有匹配 {query:?} 的笔记"),
            |first| truncate_chars(&first.path, 120),
        );
        let content = json!({
            "query": query,
            "count": hits.len(),
            "hits": hits,
        });
        Ok(json_output(&content, preview))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Debug)]
    struct FakeKnowledge {
        hits: Vec<KnowledgeHit>,
        delay: Duration,
        seen: Mutex<Option<(String, usize)>>,
    }

    impl FakeKnowledge {
        fn new(hits: Vec<KnowledgeHit>) -> Arc<Self> {
            Arc::new(Self {
                hits,
                delay: Duration::ZERO,
                seen: Mutex::new(None),
            })
        }

        fn slow(delay: Duration) -> Arc<Self> {
            Arc::new(Self {
                hits: Vec::new(),
                delay,
                seen: Mutex::new(None),
            })
        }
    }

    #[async_trait]
    impl KnowledgeSearchService for FakeKnowledge {
        async fn search(
            &self,
            query: &str,
            limit: usize,
        ) -> Result<Vec<KnowledgeHit>, ResearchError> {
            tokio::time::sleep(self.delay).await;
            *self.seen.lock().expect("seen") = Some((query.to_owned(), limit));
            Ok(self.hits.iter().take(limit).cloned().collect())
        }
    }

    fn hit(path: &str) -> KnowledgeHit {
        KnowledgeHit {
            path: path.to_owned(),
            snippet: "s".repeat(MAX_KNOWLEDGE_SNIPPET_CHARS + 5),
            title: Some("标题".to_owned()),
            updated: Some("2026-01-02T03:04:05Z".to_owned()),
        }
    }

    fn tool(service: Arc<dyn KnowledgeSearchService>, timeout: Duration) -> KnowledgeSearch {
        KnowledgeSearch::new(service, timeout)
    }

    #[tokio::test]
    async fn returns_paths_and_truncated_snippets() {
        let fake = FakeKnowledge::new(vec![hit("research/nvda.md")]);
        let output = tool(fake.clone(), Duration::from_secs(1))
            .call(&ctx(), json!({"query": "NVDA", "limit": 5}))
            .await
            .expect("成功");
        let value: Value = serde_json::from_str(&output.content).expect("JSON");
        assert_eq!(value["count"], 1);
        assert_eq!(value["hits"][0]["path"], "research/nvda.md");
        assert!(
            value["hits"][0]["snippet"]
                .as_str()
                .expect("snippet")
                .chars()
                .count()
                <= MAX_KNOWLEDGE_SNIPPET_CHARS + 1
        );
        let seen = fake.seen.lock().expect("seen").clone().expect("called");
        assert_eq!(seen, ("NVDA".to_owned(), 5));
    }

    #[tokio::test]
    async fn timeout_has_stable_code() {
        let fake = FakeKnowledge::slow(Duration::from_millis(100));
        let err = tool(fake, Duration::from_millis(10))
            .call(&ctx(), json!({"query": "x"}))
            .await
            .expect_err("超时");
        assert!(
            matches!(err, ToolError::Coded { ref code, .. } if code == "knowledge_search_timeout"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn rejects_blank_query() {
        let fake = FakeKnowledge::new(Vec::new());
        let err = tool(fake, Duration::from_secs(1))
            .call(&ctx(), json!({"query": "  "}))
            .await
            .expect_err("空 query");
        assert!(matches!(err, ToolError::InvalidArgs(_)), "{err:?}");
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

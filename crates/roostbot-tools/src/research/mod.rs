//! 研究工具：`web_search` / `news` / `portfolio` / `knowledge_search` /
//! `workspace_history`。
//!
//! ## 边界
//!
//! 与 `market` / `chart` 等工具一致，这一层只定义"要什么"与模型可读的回包形状。
//! 真实数据源（搜索 provider、`/api/v1/news` 代理、持仓 store、知识库搜索、
//! 工作区目录扫描）都在宿主 `roostbot-api::research_tools` 里以 trait 实现注入；
//! `roostbot-tools` 不认识 HTTP、数据库或工作区路径。
//!
//! ## 效果位
//!
//! 五个工具都是**只读**：`web_search` / `news` 额外声明 [`ToolEffects::NETWORK`]，
//! 其余只声明 [`ToolEffects::READ_ONLY`]。因此它们都可以在同一回合里并发执行，
//! 不需要人工审批（`portfolio` 只读当前 principal 的持仓，不下单）。
//!
//! ## 不把长正文塞进 context
//!
//! 搜索摘要、新闻正文、知识片段都按字符数截断，并尽量给 `url` / `path` 让模型
//! 需要时再用 `read_file` / 其它工具取全文。`workspace_history` 只列元数据
//! （路径 / 大小 / mtime），读正文交给现有的 `read_file`。
//!
//! ## 降级
//!
//! - `web_search`：provider 链按顺序尝试；某个 provider 失败 / 超时就用下一个，
//!   结果按 URL 去重；全部失败才返回带稳定 code 的错误。
//! - `news`：上游的 `stale` 标志原样透传（过期缓存不是错误，但模型要知道）；
//!   超时返回 `news_timeout`。
//! - 其它三个只有超时（稳定 code 见各工具），没有"降级到假数据"这条路。

pub mod knowledge_search;
pub mod news;
pub mod portfolio;
pub mod web_search;
pub mod workspace_history;

pub use knowledge_search::{
    DEFAULT_KNOWLEDGE_LIMIT, KNOWLEDGE_SEARCH_TOOL, KnowledgeHit, KnowledgeSearch,
    KnowledgeSearchArgs, KnowledgeSearchService, MAX_KNOWLEDGE_LIMIT, MAX_KNOWLEDGE_SNIPPET_CHARS,
};
pub use news::{
    DEFAULT_NEWS_LIMIT, MAX_NEWS_LIMIT, MAX_NEWS_SUMMARY_CHARS, NEWS_TOOL, News, NewsFeed,
    NewsItem, NewsQuery, NewsService, NewsToolArgs,
};
pub use portfolio::{PORTFOLIO_TOOL, Portfolio, PortfolioArgs, PortfolioHolding, PortfolioService};
pub use web_search::{
    DEFAULT_PROVIDER_TIMEOUT, DEFAULT_WEB_RESULTS, MAX_PROVIDER_NAME_CHARS, MAX_SNIPPET_CHARS,
    MAX_TITLE_CHARS, MAX_WEB_RESULTS, WEB_SEARCH_TOOL, WebSearch, WebSearchArgs, WebSearchHit,
    WebSearchProvider, WebSearchReply, WebSearchResult, WebSearchService,
};
pub use workspace_history::{
    DEFAULT_HISTORY_LIMIT, HistoryEntry, HistoryKind, HistoryQuery, MAX_HISTORY_LIMIT,
    WORKSPACE_HISTORY_TOOL, WorkspaceHistory, WorkspaceHistoryArgs, WorkspaceHistoryService,
};

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use roostbot_agent::ToolRegistry;
use roostbot_agent::tool::{ToolError, ToolOutput};
use roostbot_core::{ThreadId, WorkspaceId};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde_json::Value;

/// 工具默认整体超时。宿主可以按部署覆盖（`ResearchToolsDeps::with_timeout`）。
pub const DEFAULT_RESEARCH_TIMEOUT: Duration = Duration::from_secs(15);

/// 一回合的研究工具身份。模型拿不到它，装配时由宿主捕获。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResearchActor {
    /// 归属主体：`portfolio` / `knowledge_search` 只允许读这个用户的数据。
    pub user_id: String,
    /// 当前线程的工作区。`None` = 没有工作区（`workspace_history` 不注册）。
    pub workspace_id: Option<WorkspaceId>,
    pub thread_id: ThreadId,
}

/// 数据源适配层的错误。工具把它翻成 [`ToolError`]。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ResearchError {
    /// 数据源暂时不可用（上游不可达、未配置、存储抖动）。
    #[error("{0}")]
    Unavailable(String),
    /// 调用方参数非法（trait 层再兜一层，工具层通常已经校验过）。
    #[error("{0}")]
    InvalidArgs(String),
    /// 目标不存在（工作区 / 笔记）。
    #[error("{0}")]
    NotFound(String),
}

impl ResearchError {
    /// 翻译成引擎认识的工具错误。
    #[must_use]
    pub fn into_tool_error(self) -> ToolError {
        match self {
            Self::Unavailable(message) => ToolError::coded("research_unavailable", message),
            Self::InvalidArgs(message) => ToolError::InvalidArgs(message),
            Self::NotFound(message) => ToolError::NotFound(message),
        }
    }
}

/// 注册研究工具所需的全部依赖。`None` = 宿主没有这个能力，**不注册**该工具。
#[derive(Debug, Clone)]
pub struct ResearchToolsDeps {
    pub actor: ResearchActor,
    pub timeout: Duration,
    pub web_search: Option<Arc<WebSearchService>>,
    pub news: Option<Arc<dyn NewsService>>,
    pub portfolio: Option<Arc<dyn PortfolioService>>,
    pub knowledge_search: Option<Arc<dyn KnowledgeSearchService>>,
    pub workspace_history: Option<Arc<dyn WorkspaceHistoryService>>,
}

impl ResearchToolsDeps {
    #[must_use]
    pub fn new(actor: ResearchActor) -> Self {
        Self {
            actor,
            timeout: DEFAULT_RESEARCH_TIMEOUT,
            web_search: None,
            news: None,
            portfolio: None,
            knowledge_search: None,
            workspace_history: None,
        }
    }

    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    #[must_use]
    pub fn with_web_search(mut self, service: Arc<WebSearchService>) -> Self {
        self.web_search = Some(service);
        self
    }

    #[must_use]
    pub fn with_news(mut self, service: Arc<dyn NewsService>) -> Self {
        self.news = Some(service);
        self
    }

    #[must_use]
    pub fn with_portfolio(mut self, service: Arc<dyn PortfolioService>) -> Self {
        self.portfolio = Some(service);
        self
    }

    #[must_use]
    pub fn with_knowledge_search(mut self, service: Arc<dyn KnowledgeSearchService>) -> Self {
        self.knowledge_search = Some(service);
        self
    }

    #[must_use]
    pub fn with_workspace_history(mut self, service: Arc<dyn WorkspaceHistoryService>) -> Self {
        self.workspace_history = Some(service);
        self
    }
}

/// 把已具备能力的研究工具注册进一个 registry。
#[must_use]
pub fn with_research_tools(registry: ToolRegistry, deps: ResearchToolsDeps) -> ToolRegistry {
    if let Some(service) = deps.web_search {
        registry.register(Arc::new(WebSearch::new(service, deps.timeout)));
    }
    if let Some(service) = deps.news {
        registry.register(Arc::new(News::new(service, deps.timeout)));
    }
    if let Some(service) = deps.portfolio {
        registry.register(Arc::new(Portfolio::new(service, deps.timeout)));
    }
    if let Some(service) = deps.knowledge_search {
        registry.register(Arc::new(KnowledgeSearch::new(service, deps.timeout)));
    }
    if let Some(service) = deps.workspace_history {
        registry.register(Arc::new(WorkspaceHistory::new(service, deps.timeout)));
    }
    registry
}

/// 先按 schema 校验，再 serde 收窄（`maxItems` / `pattern` 这类约束 serde 不看）。
pub(crate) fn parse_args<T: DeserializeOwned + JsonSchema>(
    spec: &roostbot_agent::tool::ToolSpec,
    args: Value,
) -> Result<T, ToolError> {
    crate::tool_args::validate_args(&spec.parameters, &args).map_err(ToolError::from)?;
    serde_json::from_value(args).map_err(|err| ToolError::InvalidArgs(err.to_string()))
}

/// 统一回包：`content` 是模型看到的 JSON，`preview` 是前端一行的摘要。
pub(crate) fn json_output(value: &Value, preview: impl Into<String>) -> ToolOutput {
    ToolOutput {
        content: value.to_string(),
        preview: preview.into(),
        events: Vec::new(),
        artifact: None,
    }
}

/// 按**字符**截断（不是字节），截断时补省略号。
pub(crate) fn truncate_chars(input: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    let mut chars = input.chars();
    let mut out: String = chars.by_ref().take(max).collect();
    if chars.next().is_some() {
        out.push('…');
    }
    out
}

/// 把一次数据源调用包上超时，并把超时翻成稳定的工具错误 code。
pub(crate) async fn with_timeout<T, F>(
    code: &'static str,
    timeout: Duration,
    future: F,
) -> Result<T, ToolError>
where
    F: Future<Output = Result<T, ResearchError>>,
{
    match tokio::time::timeout(timeout, future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(err)) => Err(err.into_tool_error()),
        Err(_) => Err(ToolError::coded(
            code,
            format!(
                "数据源在 {:.1} 秒内没有响应；本次调用没有返回数据，稍后重试",
                timeout.as_secs_f64()
            ),
        )),
    }
}

/// 只保留非空且已去掉首尾空白的字符串（解析上游/工具参数共用）。
pub(crate) fn non_empty(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn truncate_counts_chars_not_bytes() {
        assert_eq!(truncate_chars("中文abc", 3), "中文a…");
        assert_eq!(truncate_chars("abc", 10), "abc");
        assert_eq!(truncate_chars("", 3), "");
    }

    #[test]
    fn non_empty_trims_and_drops_blank() {
        assert_eq!(non_empty(Some("  AAPL ")), Some("AAPL".to_owned()));
        assert_eq!(non_empty(Some("   ")), None);
        assert_eq!(non_empty(None), None);
    }

    #[tokio::test]
    async fn timeout_uses_stable_code() {
        let err = with_timeout("demo_timeout", Duration::from_millis(5), async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Ok::<_, ResearchError>(())
        })
        .await
        .expect_err("必须超时");
        assert!(
            matches!(err, ToolError::Coded { ref code, .. } if code == "demo_timeout"),
            "{err:?}"
        );
    }
}

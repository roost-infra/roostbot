//! 研究工具的**装配点**：web_search / news / portfolio / knowledge_search /
//! workspace_history（issue #176）。
//!
//! 工具 crate（`roostbot_tools::research`）只定义 trait 与模型回包形状；这里把
//! 每个 trait 接到已有的数据面，**不重写业务逻辑**：
//!
//! | 工具 | 数据源 | 说明 |
//! |---|---|---|
//! | `web_search` | Tavily / Serper（env 配置） | 未配 key 就不注册，模型看不到注定失败的工具 |
//! | `news` | `market::proxy::forward` → `/api/v1/news` | 与新闻路由共用缓存 / stale 语义 |
//! | `portfolio` | `user_center` store | 只读当前 principal；**不直连 DB**（api 单写者） |
//! | `knowledge_search` | `routes::knowledge::search` | 复用路径归一化 / 扫描上限 |
//! | `workspace_history` | 工作区根 + `.agents/{user,workspace}` | 只读元数据，按 mtime 倒序 |
//!
//! ## 能力门禁
//!
//! - 没有 principal（`user_id` 为空）→ 不注册 portfolio / knowledge / history；
//! - 没有工作区 → 不注册 history（它只列工作区里的文件）；
//! - 没有 `ROOSTBOT_MARKET_BASE_URL` → 不注册 news（新闻只有外部代理这一条路）；
//! - 没有搜索 provider key → 不注册 web_search。
//!
//! ## 搜索 provider
//!
//! 部署配置（环境变量，不新增 Settings 字段）：
//!
//! - `ROOSTBOT_TAVILY_API_KEY`（可选 `ROOSTBOT_TAVILY_BASE_URL`，默认
//!   `https://api.tavily.com`）
//! - `ROOSTBOT_SERPER_API_KEY`（可选 `ROOSTBOT_SERPER_BASE_URL`，默认
//!   `https://google.serper.dev`）
//!
//! 两个都配时按 Tavily → Serper 的顺序组成 provider 链；失败 / 超时自动降级。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use axum::Json;
use axum::extract::{Query, State};
use chrono::{DateTime, SecondsFormat, Utc};
use roostbot_agent::tool::ToolRegistry;
use roostbot_core::{ThreadId, WorkspaceId};
use roostbot_tools::{
    DEFAULT_PROVIDER_TIMEOUT, HistoryEntry, HistoryKind, HistoryQuery, KnowledgeHit,
    KnowledgeSearchService, NewsFeed, NewsItem, NewsQuery, NewsService, PortfolioHolding,
    PortfolioService, ResearchActor, ResearchError, ResearchToolsDeps, WebSearchHit,
    WebSearchProvider, WebSearchService, WorkspaceHistoryService, with_research_tools,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::auth::Principal;
use crate::market::{Forward, Shape, proxy, ttl};
use crate::routes::knowledge::{SearchQuery, search as search_knowledge};
use crate::state::AppState;

/// 新闻代理响应的读取上限（标题 + 摘要，远小于这个数）。
const MAX_NEWS_BYTES: usize = 4 * 1024 * 1024;
/// 历史扫描的硬上限：防止一次工具调用把超大工作区遍历完。
const MAX_HISTORY_SCAN: usize = 2_000;
/// 历史扫描的目录深度上限。
const MAX_HISTORY_DEPTH: usize = 5;
/// 历史扫描跳过的目录名。
const HISTORY_SKIP_DIRS: [&str; 3] = [".git", "node_modules", "target"];

/// 把已具备能力的研究工具注册进本回合的 registry。
pub(crate) fn attach(
    registry: ToolRegistry,
    state: &AppState,
    user_id: &str,
    thread_id: ThreadId,
    workspace_id: Option<WorkspaceId>,
) -> ToolRegistry {
    let actor = ResearchActor {
        user_id: user_id.to_owned(),
        workspace_id,
        thread_id,
    };
    let mut deps = ResearchToolsDeps::new(actor);

    if !user_id.is_empty() {
        deps = deps.with_portfolio(Arc::new(StorePortfolio {
            state: state.clone(),
            user_id: user_id.to_owned(),
        }));
        deps = deps.with_knowledge_search(Arc::new(ApiKnowledgeSearch {
            state: state.clone(),
            user_id: user_id.to_owned(),
        }));
        if let Some(workspace_id) = workspace_id {
            deps = deps.with_workspace_history(Arc::new(HostWorkspaceHistory {
                state: state.clone(),
                user_id: user_id.to_owned(),
                workspace_id,
            }));
        }
    }

    // 新闻优先走 dsalpa 对齐链（astock → ginlix → fmp → yfinance）；
    // 没有外部源时才回退到旧的市场代理 /api/v1/news。
    if let Some(chain) = crate::news_chain::ChainNews::from_env() {
        deps = deps.with_news(Arc::new(chain));
    } else if state.settings.market_base_url.is_some() {
        deps = deps.with_news(Arc::new(ProxyNews {
            state: state.clone(),
        }));
    }

    if let Some(service) = web_search_from_env() {
        deps = deps.with_web_search(Arc::new(service));
    }

    attach_web_fetch(with_research_tools(registry, deps))
}

// ---------------------------------------------------------------- web_search

fn env_non_empty(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn web_search_from_env() -> Option<WebSearchService> {
    let mut providers: Vec<Arc<dyn WebSearchProvider>> = Vec::new();
    if let Some(api_key) = env_non_empty("ROOSTBOT_TAVILY_API_KEY") {
        let base_url = env_non_empty("ROOSTBOT_TAVILY_BASE_URL")
            .unwrap_or_else(|| "https://api.tavily.com".to_owned());
        providers.push(Arc::new(TavilyProvider::new(api_key, base_url)));
    }
    if let Some(api_key) = env_non_empty("ROOSTBOT_SERPER_API_KEY") {
        let base_url = env_non_empty("ROOSTBOT_SERPER_BASE_URL")
            .unwrap_or_else(|| "https://google.serper.dev".to_owned());
        providers.push(Arc::new(SerperProvider::new(api_key, base_url)));
    }
    if providers.is_empty() {
        return None;
    }
    Some(WebSearchService::new(providers, DEFAULT_PROVIDER_TIMEOUT))
}

fn search_client() -> Option<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(12))
        .user_agent("roostbot-web-search")
        .build()
        .ok()
}

/// Tavily：`POST /search`，JSON（含 `api_key`）。
struct TavilyProvider {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl TavilyProvider {
    fn new(api_key: String, base_url: String) -> Self {
        Self {
            client: search_client().unwrap_or_default(),
            base_url,
            api_key,
        }
    }
}

impl std::fmt::Debug for TavilyProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TavilyProvider")
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl WebSearchProvider for TavilyProvider {
    fn name(&self) -> &'static str {
        "tavily"
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<WebSearchHit>, ResearchError> {
        let url = format!("{}/search", self.base_url.trim_end_matches('/'));
        let response = self
            .client
            .post(url)
            .json(&json!({
                "api_key": self.api_key,
                "query": query,
                "max_results": limit,
                "search_depth": "basic",
                "include_answer": false,
                "include_raw_content": false,
            }))
            .send()
            .await
            .map_err(|err| ResearchError::Unavailable(format!("连接 Tavily 失败：{err}")))?;
        let status = response.status();
        let body: Value = response
            .json()
            .await
            .map_err(|err| ResearchError::Unavailable(format!("Tavily 回包不是 JSON：{err}")))?;
        if !status.is_success() {
            return Err(ResearchError::Unavailable(format!(
                "Tavily HTTP {status}{}",
                error_detail(&body)
            )));
        }
        let results = body
            .get("results")
            .and_then(Value::as_array)
            .map_or_else(Vec::new, Clone::clone);
        Ok(results
            .iter()
            .filter_map(|item| {
                let title = string_field(item, &["title"])?;
                let url = string_field(item, &["url"])?;
                Some(WebSearchHit {
                    title,
                    url,
                    snippet: string_field(item, &["content", "raw_content"]).unwrap_or_default(),
                    published_at: time_field(item, &["published_date", "published_at"]),
                })
            })
            .collect())
    }
}

/// Serper：`POST /search`，`X-API-KEY` 头。
struct SerperProvider {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl SerperProvider {
    fn new(api_key: String, base_url: String) -> Self {
        Self {
            client: search_client().unwrap_or_default(),
            base_url,
            api_key,
        }
    }
}

impl std::fmt::Debug for SerperProvider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SerperProvider")
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

#[async_trait]
impl WebSearchProvider for SerperProvider {
    fn name(&self) -> &'static str {
        "serper"
    }

    async fn search(&self, query: &str, limit: usize) -> Result<Vec<WebSearchHit>, ResearchError> {
        let url = format!("{}/search", self.base_url.trim_end_matches('/'));
        let response = self
            .client
            .post(url)
            .header("X-API-KEY", &self.api_key)
            .json(&json!({ "q": query, "num": limit }))
            .send()
            .await
            .map_err(|err| ResearchError::Unavailable(format!("连接 Serper 失败：{err}")))?;
        let status = response.status();
        let body: Value = response
            .json()
            .await
            .map_err(|err| ResearchError::Unavailable(format!("Serper 回包不是 JSON：{err}")))?;
        if !status.is_success() {
            return Err(ResearchError::Unavailable(format!(
                "Serper HTTP {status}{}",
                error_detail(&body)
            )));
        }
        let results = body
            .get("organic")
            .and_then(Value::as_array)
            .map_or_else(Vec::new, Clone::clone);
        Ok(results
            .iter()
            .filter_map(|item| {
                let title = string_field(item, &["title"])?;
                let url = string_field(item, &["link", "url"])?;
                Some(WebSearchHit {
                    title,
                    url,
                    snippet: string_field(item, &["snippet", "description"]).unwrap_or_default(),
                    published_at: time_field(item, &["date", "published_at"]),
                })
            })
            .collect())
    }
}

// ---------------------------------------------------------------- news

#[derive(Debug)]
struct ProxyNews {
    state: AppState,
}

#[async_trait]
impl NewsService for ProxyNews {
    async fn fetch(&self, query: &NewsQuery) -> Result<NewsFeed, ResearchError> {
        // 在同步函数里拼完再 await：`form_urlencoded::Serializer` 不是 `Send`，
        // 不能跨 await 持有（否则整个工具 future 不是 `Send`）。
        let raw_query = news_query_string(query);

        let response = proxy::forward(
            &self.state,
            Forward {
                method: axum::http::Method::GET,
                path: "/api/v1/news",
                query: Some(raw_query.as_str()),
                body: None,
                ttl: Some(ttl::NEWS),
                authorization: None,
                shape: Shape::Envelope,
            },
        )
        .await
        .map_err(|err| ResearchError::Unavailable(format!("新闻上游不可用：{err:?}")))?;

        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), MAX_NEWS_BYTES)
            .await
            .map_err(|err| ResearchError::Unavailable(format!("读取新闻响应失败：{err}")))?;
        if !status.is_success() {
            return Err(ResearchError::Unavailable(format!(
                "新闻上游返回 HTTP {status}"
            )));
        }
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|err| ResearchError::Unavailable(format!("新闻回包不是 JSON：{err}")))?;
        Ok(parse_news(value))
    }
}

fn news_query_string(query: &NewsQuery) -> String {
    let mut params = url::form_urlencoded::Serializer::new(String::new());
    if let Some(symbol) = query.symbol.as_deref() {
        params.append_pair("symbol", symbol);
    }
    if let Some(keyword) = query.keyword.as_deref() {
        params.append_pair("q", keyword);
    }
    if let Some(since) = query.since {
        params.append_pair("since", &since.to_rfc3339_opts(SecondsFormat::Secs, true));
    }
    if let Some(until) = query.until {
        params.append_pair("until", &until.to_rfc3339_opts(SecondsFormat::Secs, true));
    }
    params.append_pair("limit", &query.limit.to_string());
    params.finish()
}

/// 把新闻代理的 envelope（`{data, stale, source}`）拆成 [`NewsFeed`]。
///
/// 上游内容形状不固定（数组 / `items` / `articles` / `news` / `results`），这里
/// 只做形状归一；字段名按常见拼写兜底，缺字段就 `None`，**不编造**。
fn parse_news(value: Value) -> NewsFeed {
    let stale = value.get("stale").and_then(Value::as_bool).unwrap_or(false);
    let source = string_field(&value, &["source"]);
    let data = value.get("data").cloned().unwrap_or(value);
    let rows = if let Some(rows) = data.as_array() {
        rows.clone()
    } else {
        ["items", "articles", "news", "results"]
            .iter()
            .find_map(|key| data.get(*key).and_then(Value::as_array))
            .map_or_else(Vec::new, Clone::clone)
    };
    let items = rows
        .iter()
        .filter_map(|item| {
            let title = string_field(item, &["title", "headline", "name"])?;
            Some(NewsItem {
                title,
                source: string_field(item, &["source", "publisher", "provider", "site"]),
                published_at: time_field(
                    item,
                    &[
                        "published_at",
                        "publishedAt",
                        "publish_time",
                        "datetime",
                        "date",
                        "time",
                    ],
                ),
                url: string_field(item, &["url", "link", "permalink"]),
                summary: string_field(item, &["summary", "description", "content", "snippet"]),
            })
        })
        .collect();
    NewsFeed {
        items,
        stale,
        source,
    }
}

fn error_detail(body: &Value) -> String {
    string_field(body, &["detail", "error", "message"]).map_or_else(String::new, |detail| {
        let short: String = detail.chars().take(200).collect();
        format!("：{short}")
    })
}

// ---------------------------------------------------------------- portfolio

#[derive(Debug)]
struct StorePortfolio {
    state: AppState,
    user_id: String,
}

#[async_trait]
impl PortfolioService for StorePortfolio {
    async fn holdings(&self) -> Result<Vec<PortfolioHolding>, ResearchError> {
        let rows = self
            .state
            .stores
            .user_center
            .list_holdings(&self.user_id)
            .await
            .map_err(|err| ResearchError::Unavailable(format!("读取持仓失败：{err}")))?;
        Ok(rows
            .into_iter()
            .map(|holding| PortfolioHolding {
                symbol: holding.symbol,
                // 持仓表没有公司名字段：不编造，工具层用 symbol 顶替。
                name: None,
                quantity: holding.shares,
                cost: holding.cost_basis,
                // 当前 store 没有 mark price；宁可 null 也不拿成本价冒充市价。
                last_price: None,
                currency: Some(holding.currency),
                price_as_of: None,
            })
            .collect())
    }
}

// ------------------------------------------------------- knowledge_search

#[derive(Debug)]
struct ApiKnowledgeSearch {
    state: AppState,
    user_id: String,
}

#[async_trait]
impl KnowledgeSearchService for ApiKnowledgeSearch {
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<KnowledgeHit>, ResearchError> {
        let Json(value) = search_knowledge(
            State(self.state.clone()),
            // 内部调用：只有用户 id（`org_id = None`、无角色），用身份边界的
            // 标准构造器（`Principal::new` 的文档就是"内部调用/测试构造用"）。
            Principal::new(self.user_id.clone()),
            Query(SearchQuery {
                q: query.to_owned(),
                limit: Some(limit),
                symbol: None,
                sector: None,
            }),
        )
        .await
        .map_err(|err| ResearchError::Unavailable(format!("知识库搜索失败：{err}")))?;
        let hits = value
            .get("items")
            .and_then(Value::as_array)
            .map_or_else(Vec::new, Clone::clone);
        Ok(hits
            .iter()
            .filter_map(|hit| {
                Some(KnowledgeHit {
                    path: string_field(hit, &["path"])?,
                    snippet: string_field(hit, &["snippet"]).unwrap_or_default(),
                    title: string_field(hit, &["title"]),
                    updated: string_field(hit, &["updated"]),
                })
            })
            .collect())
    }
}

// -------------------------------------------------------- workspace_history

#[derive(Debug)]
struct HostWorkspaceHistory {
    state: AppState,
    user_id: String,
    workspace_id: WorkspaceId,
}

#[async_trait]
impl WorkspaceHistoryService for HostWorkspaceHistory {
    async fn recent(&self, query: &HistoryQuery) -> Result<Vec<HistoryEntry>, ResearchError> {
        let workspace = self
            .state
            .stores
            .workspace
            .get(self.workspace_id)
            .await
            .map_err(|err| ResearchError::Unavailable(format!("读取工作区失败：{err}")))?
            .ok_or_else(|| ResearchError::NotFound("工作区不存在".to_owned()))?;

        let workspace_root = self.state.workspace_root(&workspace);
        let user_root = self.state.stores.memory.user_root(&self.user_id);
        let workspace_memory_root = self.state.stores.memory.workspace_root(&workspace_root);

        let mut entries = Vec::new();
        scan_history(&workspace_root, "", &mut entries).await;
        scan_history(
            &workspace_memory_root,
            roostbot_tools::WORKSPACE_MEMORY_PREFIX,
            &mut entries,
        )
        .await;
        scan_history(&user_root, roostbot_tools::USER_MEMORY_PREFIX, &mut entries).await;

        let needle = query
            .path_contains
            .as_ref()
            .map(|value| value.to_lowercase());
        entries.retain(|entry| {
            (query.kind == HistoryKind::Any || entry.kind == query.kind)
                && needle
                    .as_ref()
                    .is_none_or(|needle| entry.path.to_lowercase().contains(needle))
        });
        entries.sort_by(|left, right| right.updated.cmp(&left.updated));
        entries.truncate(query.limit);
        Ok(entries)
    }
}

/// 递归扫描一个根，收集文件元数据。只读 metadata，不读正文。
async fn scan_history(root: &Path, prefix: &str, entries: &mut Vec<HistoryEntry>) {
    let mut stack: Vec<(PathBuf, String, usize)> =
        vec![(root.to_path_buf(), String::new(), 0usize)];
    let mut scanned = 0usize;

    while let Some((dir, rel, depth)) = stack.pop() {
        if entries.len() >= MAX_HISTORY_SCAN || scanned >= MAX_HISTORY_SCAN {
            break;
        }
        let Ok(mut read_dir) = tokio::fs::read_dir(&dir).await else {
            continue;
        };
        while let Ok(Some(entry)) = read_dir.next_entry().await {
            if entries.len() >= MAX_HISTORY_SCAN || scanned >= MAX_HISTORY_SCAN {
                break;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            // 隐藏目录不扫：`.agents` 由三个根显式覆盖，其它点目录是工具元数据。
            if name.starts_with('.') {
                continue;
            }
            let Ok(file_type) = entry.file_type().await else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let child_rel = if rel.is_empty() {
                name.clone()
            } else {
                format!("{rel}/{name}")
            };
            if file_type.is_dir() {
                if depth < MAX_HISTORY_DEPTH && !HISTORY_SKIP_DIRS.contains(&name.as_str()) {
                    stack.push((entry.path(), child_rel, depth + 1));
                }
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            scanned += 1;
            let Ok(metadata) = entry.metadata().await else {
                continue;
            };
            let shown = if prefix.is_empty() {
                child_rel
            } else {
                format!("{prefix}/{child_rel}")
            };
            let updated = metadata.modified().ok().map(|modified| {
                DateTime::<Utc>::from(modified).to_rfc3339_opts(SecondsFormat::Millis, true)
            });
            entries.push(HistoryEntry {
                kind: classify_history(&shown),
                title: file_title(&name),
                path: shown,
                size: metadata.len(),
                updated,
            });
        }
    }
}

fn classify_history(path: &str) -> HistoryKind {
    let lower = path.to_ascii_lowercase();
    let filename = lower.rsplit('/').next().unwrap_or(lower.as_str());
    if lower.starts_with("reports/") || lower.contains("/reports/") || filename.contains("report") {
        HistoryKind::Report
    } else if lower.ends_with(".md") {
        HistoryKind::Note
    } else {
        HistoryKind::File
    }
}

fn file_title(name: &str) -> Option<String> {
    let stem = name.rsplit_once('.').map_or(name, |(stem, _)| stem);
    (!stem.is_empty()).then(|| stem.to_owned())
}

// ---------------------------------------------------------------- 解析小工具

/// 从对象里按候选字段名取第一个非空字符串（数字按 JSON 文本）。
fn string_field(value: &Value, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        value.get(*name).and_then(|field| match field {
            Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        })
    })
}

/// 时间字段：字符串原样返回；数字按 Unix 秒转 RFC 3339。
fn time_field(value: &Value, names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        value.get(*name).and_then(|field| match field {
            Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_owned()),
            Value::Number(number) => number
                .as_i64()
                .and_then(|seconds| DateTime::from_timestamp(seconds, 0))
                .map(|time| time.to_rfc3339_opts(SecondsFormat::Millis, true)),
            _ => None,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_news_accepts_envelope_and_common_key_names() {
        let feed = parse_news(json!({
            "data": {
                "articles": [
                    {"title": "T1", "link": "https://a.test/1", "publisher": "Wire",
                     "published_at": 1_767_323_045_i64, "description": "D1"},
                    {"headline": "T2", "url": "https://a.test/2"},
                ]
            },
            "stale": true,
            "source": "stale_cache"
        }));
        assert!(feed.stale);
        assert_eq!(feed.source.as_deref(), Some("stale_cache"));
        assert_eq!(feed.items.len(), 2);
        assert_eq!(feed.items[0].title, "T1");
        assert_eq!(feed.items[0].url.as_deref(), Some("https://a.test/1"));
        assert!(feed.items[0].published_at.is_some());
        assert_eq!(feed.items[1].title, "T2");
    }

    #[test]
    fn parse_news_accepts_bare_array() {
        let feed = parse_news(json!([
            {"title": "A", "url": "https://a.test"},
            {"title": "B", "url": "https://b.test"}
        ]));
        assert_eq!(feed.items.len(), 2);
        assert!(!feed.stale);
    }

    #[test]
    fn history_kind_classification() {
        assert_eq!(classify_history("reports/2026-q1.md"), HistoryKind::Report);
        assert_eq!(classify_history("notes/idea.md"), HistoryKind::Note);
        assert_eq!(
            classify_history(".agents/user/earnings-report.md"),
            HistoryKind::Report
        );
        assert_eq!(classify_history("data.csv"), HistoryKind::File);
    }

    #[test]
    fn string_and_time_fields_prefer_non_empty() {
        let value = json!({"title": "  ", "headline": " H ", "time": 1_767_323_045_i64});
        assert_eq!(
            string_field(&value, &["title", "headline"]).as_deref(),
            Some("H")
        );
        let time = time_field(&value, &["time"]).expect("time");
        assert!(time.starts_with("2026-"));
    }
}

// ---------------------------------------------------------------- web_fetch

/// Fetch one public web page as text. Deliberately not a search provider:
/// `web_search` returns snippets + links; this reads the page a search hit or
/// the user pointed at.
pub const WEB_FETCH_TOOL: &str = "web_fetch";
const WEB_FETCH_MAX_BYTES: usize = 2 * 1024 * 1024;
const WEB_FETCH_MAX_CHARS: usize = 120_000;

#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct WebFetchArgs {
    /// Public http(s) URL.
    pub url: String,
    /// Optional extraction hint. The tool returns the page text; the model
    /// reads it, so this is kept for parity with the dsalpa signature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
}

#[derive(Debug)]
struct WebFetch {
    client: reqwest::Client,
}

impl WebFetch {
    fn new() -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(20))
                .user_agent("roostbot-web-fetch")
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .unwrap_or_default(),
        }
    }
}

#[async_trait]
impl roostbot_agent::tool::Tool for WebFetch {
    fn spec(&self) -> roostbot_agent::tool::ToolSpec {
        roostbot_agent::tool::ToolSpec::from_schema::<WebFetchArgs>(
            WEB_FETCH_TOOL,
            "抓取一个公开 http(s) 网页的正文文本。用于读取 web_search 返回的链接或用户给出的 URL；只接受公网地址，拒绝 localhost/私网/云 metadata。返回截断后的文本，不执行页面脚本。",
        )
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    async fn call(
        &self,
        _ctx: &roostbot_agent::tool::ToolCtx,
        args: Value,
    ) -> Result<roostbot_agent::tool::ToolOutput, roostbot_agent::tool::ToolError> {
        use roostbot_agent::tool::{ToolError, ToolOutput};
        let args: WebFetchArgs =
            serde_json::from_value(args).map_err(|e| ToolError::InvalidArgs(e.to_string()))?;
        let url = validate_fetch_url(&args.url)?;
        let response = self
            .client
            .get(url.as_str())
            .send()
            .await
            .map_err(|e| ToolError::Failed(format!("抓取失败: {e}")))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ToolError::Failed(format!("网页返回 HTTP {status}")));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_owned();
        let bytes = response
            .bytes()
            .await
            .map_err(|e| ToolError::Failed(format!("读取响应失败: {e}")))?;
        if bytes.len() > WEB_FETCH_MAX_BYTES {
            return Err(ToolError::Failed("网页超过 2 MiB 上限".to_owned()));
        }
        let raw = String::from_utf8_lossy(&bytes);
        let text = if content_type.contains("html") || raw.trim_start().starts_with('<') {
            html_to_text(&raw)
        } else {
            raw.into_owned()
        };
        let mut text = text.trim().to_owned();
        let truncated = text.chars().count() > WEB_FETCH_MAX_CHARS;
        if truncated {
            text = text.chars().take(WEB_FETCH_MAX_CHARS).collect();
        }
        let preview: String = text.chars().take(160).collect();
        Ok(ToolOutput {
            content: json!({
                "url": url.as_str(),
                "status": status.as_u16(),
                "content_type": content_type,
                "truncated": truncated,
                "prompt": args.prompt,
                "text": text,
            })
            .to_string(),
            preview,
            events: Vec::new(),
            artifact: None,
        })
    }
}

fn validate_fetch_url(raw: &str) -> Result<reqwest::Url, roostbot_agent::tool::ToolError> {
    use roostbot_agent::tool::ToolError;
    let url = reqwest::Url::parse(raw.trim())
        .map_err(|e| ToolError::InvalidArgs(format!("URL 非法: {e}")))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(ToolError::InvalidArgs("只允许 http/https URL".to_owned()));
    }
    let host = url
        .host_str()
        .ok_or_else(|| ToolError::InvalidArgs("URL 没有 host".to_owned()))?;
    let host_lower = host.to_ascii_lowercase();
    if host_lower == "localhost"
        || host_lower.ends_with(".localhost")
        || host_lower.ends_with(".internal")
        || host_lower == "metadata.google.internal"
        || host_lower == "169.254.169.254"
    {
        return Err(ToolError::Refused(
            "拒绝抓取 localhost/私网/metadata 地址".to_owned(),
        ));
    }
    if let Ok(ip) = host_lower.parse::<std::net::IpAddr>() {
        let private = match ip {
            std::net::IpAddr::V4(v4) => {
                v4.is_private() || v4.is_loopback() || v4.is_link_local() || v4.is_unspecified()
            }
            std::net::IpAddr::V6(v6) => {
                v6.is_loopback() || v6.is_unspecified() || v6.is_unique_local()
            }
        };
        if private {
            return Err(ToolError::Refused("拒绝抓取私网地址".to_owned()));
        }
    }
    Ok(url)
}

/// Small dependency-free HTML → readable text pass. Scripts/styles are
/// dropped, tags become spaces, common entities decoded. Not a browser.
fn html_to_text(html: &str) -> String {
    let mut out = String::with_capacity(html.len() / 2);
    let mut rest = html;
    let mut skip_until: Option<&str> = None;
    while let Some(start) = rest.find('<') {
        let before = &rest[..start];
        if skip_until.is_none() {
            push_text(&mut out, before);
        }
        let after = &rest[start..];
        let Some(end) = after.find('>') else { break };
        let tag = after[1..end].trim().to_ascii_lowercase();
        if let Some(close) = skip_until {
            let closing = tag.strip_prefix('/').unwrap_or(&tag);
            if closing.starts_with(close) {
                skip_until = None;
            }
        } else if tag.starts_with("script") {
            skip_until = Some("script");
        } else if tag.starts_with("style") {
            skip_until = Some("style");
        } else if tag.starts_with("br")
            || tag.starts_with('p')
            || tag.starts_with("div")
            || tag.starts_with("li")
            || tag.starts_with("h1")
            || tag.starts_with("h2")
            || tag.starts_with("h3")
        {
            out.push('\n');
        } else {
            out.push(' ');
        }
        rest = &after[end + 1..];
    }
    if skip_until.is_none() {
        push_text(&mut out, rest);
    }
    out
}

fn push_text(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '&' => out.push('&'),
            _ => out.push(ch),
        }
    }
    out.push(' ');
}

/// Register `web_fetch` on the research registry. Always available: unlike a
/// search provider it has no API key or upstream gate.
pub(crate) fn attach_web_fetch(registry: ToolRegistry) -> ToolRegistry {
    registry.register(Arc::new(WebFetch::new()));
    registry
}

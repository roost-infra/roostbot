//! `web_search`：query → 标题 / URL / 摘要 / 时间。
//!
//! provider 链在 [`WebSearchService`] 里：按装配顺序尝试，单个 provider 的失败或
//! 超时只记一条错误并继续；拿到第一条成功结果就返回，并把"前面失败过"标成
//! `degraded`。结果按 URL 去重（忽略 fragment / 末尾 `/` / 大小写）。
//!
//! 真实 provider（Tavily / Serper）由宿主实现 [`WebSearchProvider`]；工具 crate
//! 只认这个 trait，所以测试可以用零网络的 fake 覆盖降级、超时与去重。

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use roostbot_agent::tool::{Tool, ToolCtx, ToolEffects, ToolError, ToolOutput, ToolSpec};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{ResearchError, json_output, parse_args, truncate_chars, with_timeout};

/// 工具名（契约的一部分）。
pub const WEB_SEARCH_TOOL: &str = "web_search";

/// 默认 / 最多返回条数。
pub const DEFAULT_WEB_RESULTS: usize = 5;
pub const MAX_WEB_RESULTS: usize = 10;

/// 标题 / 摘要 / provider 名的字符上限（不把长正文塞进 context）。
pub const MAX_TITLE_CHARS: usize = 200;
pub const MAX_SNIPPET_CHARS: usize = 500;
pub const MAX_PROVIDER_NAME_CHARS: usize = 40;

/// 单个 provider 的默认超时。工具整体超时由宿主装配时给出的 `timeout` 兜底。
pub const DEFAULT_PROVIDER_TIMEOUT: Duration = Duration::from_secs(8);

/// 一个 provider 返回的原始命中。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSearchHit {
    pub title: String,
    pub url: String,
    pub snippet: String,
    /// RFC 3339 或上游给的原始日期串；没有就是 `None`。
    pub published_at: Option<String>,
}

/// 搜索 provider 端口。实现负责鉴权、HTTP、上游 JSON 解析。
#[async_trait]
pub trait WebSearchProvider: Send + Sync + std::fmt::Debug {
    /// 稳定的 provider 名（进回包，模型/前端据此知道来源）。
    fn name(&self) -> &str;

    /// 只返回原始命中；超时 / HTTP 错误 / 解析失败都返回 [`ResearchError`]。
    async fn search(&self, query: &str, limit: usize) -> Result<Vec<WebSearchHit>, ResearchError>;
}

/// 回包里的一条结果（带 provider 名）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WebSearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    pub provider: String,
}

/// 一次链式搜索的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebSearchReply {
    pub results: Vec<WebSearchResult>,
    /// 真正给出结果的 provider。
    pub provider: String,
    /// `true` = 前面的 provider 失败 / 超时过，结果来自更后面的 provider。
    pub degraded: bool,
    /// 失败过的 provider（最多保留前几条，避免回包无限长）。
    pub errors: Vec<String>,
}

/// provider 链。持有顺序即优先级。
#[derive(Debug)]
pub struct WebSearchService {
    providers: Vec<Arc<dyn WebSearchProvider>>,
    provider_timeout: Duration,
}

impl WebSearchService {
    #[must_use]
    pub fn new(providers: Vec<Arc<dyn WebSearchProvider>>, provider_timeout: Duration) -> Self {
        Self {
            providers,
            provider_timeout,
        }
    }

    /// 装配顺序（配置/日志用）。
    #[must_use]
    pub fn provider_names(&self) -> Vec<String> {
        self.providers
            .iter()
            .map(|provider| provider.name().to_owned())
            .collect()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    /// 依次尝试 provider；某个失败只记错误，不中断。全部失败才返回错误。
    pub async fn search(&self, query: &str, limit: usize) -> Result<WebSearchReply, ResearchError> {
        let mut errors = Vec::new();
        for provider in &self.providers {
            let name = provider.name().to_owned();
            match tokio::time::timeout(self.provider_timeout, provider.search(query, limit)).await {
                Ok(Ok(hits)) => {
                    let results = dedupe(hits, &name, limit);
                    return Ok(WebSearchReply {
                        results,
                        provider: name,
                        degraded: !errors.is_empty(),
                        errors,
                    });
                }
                Ok(Err(err)) => errors.push(format!("{name}: {err}")),
                Err(_) => errors.push(format!(
                    "{name}: 超过 {:.1}s",
                    self.provider_timeout.as_secs_f64()
                )),
            }
        }
        if self.providers.is_empty() {
            return Err(ResearchError::Unavailable(
                "没有配置网页搜索 provider".to_owned(),
            ));
        }
        Err(ResearchError::Unavailable(format!(
            "所有网页搜索 provider 都失败：{}",
            errors.join("；")
        )))
    }
}

fn dedupe(hits: Vec<WebSearchHit>, provider: &str, limit: usize) -> Vec<WebSearchResult> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for hit in hits {
        let key = dedupe_key(&hit.url);
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        out.push(WebSearchResult {
            title: truncate_chars(hit.title.trim(), MAX_TITLE_CHARS),
            url: hit.url.trim().to_owned(),
            snippet: truncate_chars(hit.snippet.trim(), MAX_SNIPPET_CHARS),
            published_at: hit.published_at.filter(|value| !value.trim().is_empty()),
            provider: truncate_chars(provider, MAX_PROVIDER_NAME_CHARS),
        });
        if out.len() >= limit {
            break;
        }
    }
    out
}

/// 去重键：忽略 fragment、末尾 `/` 与大小写（查询参数保留，`?id=1` 与 `?id=2`
/// 是不同页面）。
fn dedupe_key(url: &str) -> String {
    let trimmed = url.trim();
    let without_fragment = trimmed.split('#').next().unwrap_or(trimmed);
    without_fragment.trim_end_matches('/').to_ascii_lowercase()
}

/// `web_search` 的参数。
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct WebSearchArgs {
    /// 搜索词。用自然语言或关键词，不要带引号/运算符（那些会被 provider 原样处理）。
    #[schemars(length(min = 1, max = 500))]
    pub query: String,
    /// 最多返回多少条（1–10，默认 5）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 10))]
    pub limit: Option<u32>,
}

/// `web_search` 工具。
#[derive(Debug)]
pub struct WebSearch {
    service: Arc<WebSearchService>,
    timeout: Duration,
}

impl WebSearch {
    #[must_use]
    pub fn new(service: Arc<WebSearchService>, timeout: Duration) -> Self {
        Self { service, timeout }
    }
}

#[async_trait]
impl Tool for WebSearch {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<WebSearchArgs>(
            WEB_SEARCH_TOOL,
            "搜索公开网页：返回标题、URL、摘要与（若有）发布时间，按 URL 去重。\
             用于找公告、新闻、研报与背景资料；只给短摘要，需要全文时再用 read_file 等工具。\
             搜索 provider 由部署配置决定，结果里带 provider 名；前一个 provider 失败会自动降级到下一个。",
        )
    }

    fn effects(&self) -> ToolEffects {
        ToolEffects::READ_ONLY.union(ToolEffects::NETWORK)
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let spec = <Self as Tool>::spec(self);
        let parsed: WebSearchArgs = parse_args(&spec, args)?;
        let query = parsed.query.trim();
        if query.is_empty() {
            return Err(ToolError::InvalidArgs("query 不能为空".to_owned()));
        }
        let limit = parsed
            .limit
            .map_or(DEFAULT_WEB_RESULTS, |limit| limit as usize)
            .clamp(1, MAX_WEB_RESULTS);

        let reply = with_timeout(
            "web_search_timeout",
            self.timeout,
            self.service.search(query, limit),
        )
        .await?;

        let preview = reply.results.first().map_or_else(
            || format!("{} 没有搜索结果", reply.provider),
            |first| truncate_chars(&format!("{}：{}", reply.provider, first.title), 120),
        );
        let content = json!({
            "query": query,
            "count": reply.results.len(),
            "provider": reply.provider,
            "degraded": reply.degraded,
            "errors": reply.errors,
            "results": reply.results,
        });
        Ok(json_output(&content, preview))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Debug)]
    enum Behavior {
        Hits(Vec<WebSearchHit>),
        Fail(&'static str),
        Sleep(Duration, Vec<WebSearchHit>),
    }

    #[derive(Debug)]
    struct FakeProvider {
        name: String,
        behavior: Behavior,
        calls: Mutex<usize>,
    }

    impl FakeProvider {
        fn new(name: &str, behavior: Behavior) -> Arc<Self> {
            Arc::new(Self {
                name: name.to_owned(),
                behavior,
                calls: Mutex::new(0),
            })
        }
    }

    #[async_trait]
    impl WebSearchProvider for FakeProvider {
        fn name(&self) -> &str {
            &self.name
        }

        async fn search(
            &self,
            _query: &str,
            _limit: usize,
        ) -> Result<Vec<WebSearchHit>, ResearchError> {
            *self.calls.lock().expect("calls") += 1;
            match &self.behavior {
                Behavior::Hits(hits) => Ok(hits.clone()),
                Behavior::Fail(message) => Err(ResearchError::Unavailable((*message).to_owned())),
                Behavior::Sleep(delay, hits) => {
                    tokio::time::sleep(*delay).await;
                    Ok(hits.clone())
                }
            }
        }
    }

    fn hit(title: &str, url: &str) -> WebSearchHit {
        WebSearchHit {
            title: title.to_owned(),
            url: url.to_owned(),
            snippet: format!("{title} 的摘要"),
            published_at: Some("2026-01-02T03:04:05Z".to_owned()),
        }
    }

    fn service(providers: Vec<Arc<dyn WebSearchProvider>>, timeout: Duration) -> WebSearchService {
        WebSearchService::new(providers, timeout)
    }

    #[tokio::test]
    async fn first_provider_wins_and_results_are_deduplicated() {
        let first = FakeProvider::new(
            "tavily",
            Behavior::Hits(vec![
                hit("A", "https://example.com/a/"),
                hit("A 重复", "https://EXAMPLE.com/a#section"),
                hit("B", "https://example.com/b"),
            ]),
        );
        let second = FakeProvider::new("serper", Behavior::Hits(vec![hit("C", "https://c.test")]));
        let service = service(vec![first, second], Duration::from_secs(1));

        let reply = service.search("q", 10).await.expect("搜索成功");
        assert_eq!(reply.provider, "tavily");
        assert!(!reply.degraded);
        assert_eq!(
            reply
                .results
                .iter()
                .map(|result| result.url.as_str())
                .collect::<Vec<_>>(),
            vec!["https://example.com/a/", "https://example.com/b"]
        );
        assert!(
            reply
                .results
                .iter()
                .all(|result| result.provider == "tavily")
        );
    }

    #[tokio::test]
    async fn failure_falls_back_to_the_next_provider_and_marks_degraded() {
        let first = FakeProvider::new("tavily", Behavior::Fail("503"));
        let second = FakeProvider::new("serper", Behavior::Hits(vec![hit("B", "https://b.test")]));
        let service = service(vec![first, second], Duration::from_secs(1));

        let reply = service.search("q", 10).await.expect("第二个 provider 成功");
        assert_eq!(reply.provider, "serper");
        assert!(reply.degraded);
        assert_eq!(reply.errors, vec!["tavily: 503"]);
        assert_eq!(reply.results.len(), 1);
    }

    #[tokio::test]
    async fn timeout_falls_back_to_the_next_provider() {
        let slow = FakeProvider::new(
            "slow",
            Behavior::Sleep(
                Duration::from_millis(80),
                vec![hit("迟到", "https://slow.test")],
            ),
        );
        let fast = FakeProvider::new("fast", Behavior::Hits(vec![hit("快", "https://fast.test")]));
        let service = service(vec![slow, fast], Duration::from_millis(10));

        let reply = service.search("q", 10).await.expect("快速 provider 成功");
        assert_eq!(reply.provider, "fast");
        assert!(reply.degraded);
        assert!(
            reply.errors[0].contains("slow") && reply.errors[0].contains("超过"),
            "{:?}",
            reply.errors
        );
    }

    #[tokio::test]
    async fn all_providers_fail_is_an_error() {
        let service = service(
            vec![
                FakeProvider::new("a", Behavior::Fail("boom")),
                FakeProvider::new("b", Behavior::Fail("down")),
            ],
            Duration::from_secs(1),
        );
        let err = service.search("q", 5).await.expect_err("全部失败");
        assert!(err.to_string().contains("a: boom"), "{err}");
    }

    #[tokio::test]
    async fn tool_reports_timeout_with_stable_code() {
        let slow = FakeProvider::new(
            "slow",
            Behavior::Sleep(Duration::from_millis(100), Vec::new()),
        );
        let tool = WebSearch::new(
            Arc::new(service(vec![slow], Duration::from_secs(1))),
            Duration::from_millis(10),
        );
        let err = tool
            .call(&ctx(), json!({"query": "NVDA 新闻"}))
            .await
            .expect_err("必须超时");
        assert!(
            matches!(err, ToolError::Coded { ref code, .. } if code == "web_search_timeout"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn tool_rejects_blank_query() {
        let tool = WebSearch::new(
            Arc::new(service(
                vec![FakeProvider::new("x", Behavior::Hits(Vec::new()))],
                Duration::from_secs(1),
            )),
            Duration::from_secs(1),
        );
        let err = tool
            .call(&ctx(), json!({"query": "   "}))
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

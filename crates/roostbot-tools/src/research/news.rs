//! `news`：按 symbol / 关键词 / 时间窗拉资讯。
//!
//! 数据面复用现有的 `/api/v1/news` 代理（`roostbot-api::routes::news`），
//! 宿主适配层只负责把 [`NewsQuery`] 拼成上游 query 并解析回包；这一层定义
//! 模型看到的形状：标题 / 来源 / 时间 / 链接 / 短摘要。
//!
//! 上游的 `stale`（过期缓存降级）原样透传：过期数据不是错误，但模型必须知道
//! 它不是刚拉到的。没有"用假新闻补空"这条路。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, NaiveDate, Utc};
use roostbot_agent::tool::{Tool, ToolCtx, ToolEffects, ToolError, ToolOutput, ToolSpec};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{ResearchError, json_output, parse_args, truncate_chars, with_timeout};

/// 工具名。
pub const NEWS_TOOL: &str = "news";

/// 默认 / 最多返回条数。
pub const DEFAULT_NEWS_LIMIT: usize = 10;
pub const MAX_NEWS_LIMIT: usize = 50;

/// 摘要 / 标题的字符上限。
pub const MAX_NEWS_SUMMARY_CHARS: usize = 400;
const MAX_NEWS_TITLE_CHARS: usize = 200;

/// 一次新闻查询。`symbol` 与 `keyword` 至少有一个（工具层校验）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewsQuery {
    /// 标的代码（宿主会规范化大写）。
    pub symbol: Option<String>,
    /// 关键词（标题/正文）。
    pub keyword: Option<String>,
    /// 起始时间（含）。
    pub since: Option<DateTime<Utc>>,
    /// 结束时间（含）。
    pub until: Option<DateTime<Utc>>,
    pub limit: usize,
}

/// 一条资讯。`url` 让模型需要时自己打开/引用，正文只给截断摘要。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NewsItem {
    pub title: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// 一次新闻读取。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewsFeed {
    pub items: Vec<NewsItem>,
    /// `true` = 上游失败时返回的过期缓存（降级）。
    pub stale: bool,
    /// `upstream` / `cache` / `stale_cache` 等上游声明。
    pub source: Option<String>,
}

/// 新闻数据源端口。实现必须按 `NewsQuery` 过滤，不要把整站新闻倒给模型。
#[async_trait]
pub trait NewsService: Send + Sync + std::fmt::Debug {
    async fn fetch(&self, query: &NewsQuery) -> Result<NewsFeed, ResearchError>;
}

/// `news` 的参数。
#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct NewsToolArgs {
    /// 标的代码（如 `AAPL` / `600519.SH`）。与 `query` 至少给一个。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 32), pattern(r"^\s*[A-Za-z0-9._\-]+\s*$"))]
    pub symbol: Option<String>,
    /// 关键词（如 "回购" / "guidance"）。与 `symbol` 至少给一个。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 200))]
    pub query: Option<String>,
    /// 起始时间：RFC 3339 或 `YYYY-MM-DD`（含）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// 结束时间：RFC 3339 或 `YYYY-MM-DD`（含）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    /// 最多返回多少条（1–50，默认 10）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(min = 1, max = 50))]
    pub limit: Option<u32>,
}

/// `news` 工具。
#[derive(Debug)]
pub struct News {
    service: Arc<dyn NewsService>,
    timeout: Duration,
}

impl News {
    #[must_use]
    pub fn new(service: Arc<dyn NewsService>, timeout: Duration) -> Self {
        Self { service, timeout }
    }
}

#[async_trait]
impl Tool for News {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<NewsToolArgs>(
            NEWS_TOOL,
            "按标的代码 / 关键词 / 时间窗拉取资讯，返回标题、来源、时间、链接与短摘要。\
             `symbol` 与 `query` 至少给一个；时间用 RFC 3339 或 `YYYY-MM-DD`。\
             回包的 `stale=true` 表示上游降级到了过期缓存；需要正文时按 `url` 进一步查。",
        )
    }

    fn effects(&self) -> ToolEffects {
        ToolEffects::READ_ONLY.union(ToolEffects::NETWORK)
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let spec = <Self as Tool>::spec(self);
        let parsed: NewsToolArgs = parse_args(&spec, args)?;

        let symbol = parsed.symbol.as_deref().map(normalize_symbol).transpose()?;
        let keyword = super::non_empty(parsed.query.as_deref());
        if symbol.is_none() && keyword.is_none() {
            return Err(ToolError::InvalidArgs(
                "symbol 与 query 至少给一个".to_owned(),
            ));
        }
        let since = parsed
            .since
            .as_deref()
            .map(|raw| parse_time(raw, "since"))
            .transpose()?;
        let until = parsed
            .until
            .as_deref()
            .map(|raw| parse_time(raw, "until"))
            .transpose()?;
        if let (Some(since), Some(until)) = (since, until)
            && since > until
        {
            return Err(ToolError::InvalidArgs(format!(
                "since（{since}）不能晚于 until（{until}）"
            )));
        }
        let limit = parsed
            .limit
            .map_or(DEFAULT_NEWS_LIMIT, |limit| limit as usize)
            .clamp(1, MAX_NEWS_LIMIT);

        let query = NewsQuery {
            symbol: symbol.clone(),
            keyword: keyword.clone(),
            since,
            until,
            limit,
        };
        let feed = with_timeout("news_timeout", self.timeout, self.service.fetch(&query)).await?;

        let items: Vec<NewsItem> = feed
            .items
            .into_iter()
            .take(limit)
            .map(|item| NewsItem {
                title: truncate_chars(item.title.trim(), MAX_NEWS_TITLE_CHARS),
                source: item.source.filter(|value| !value.trim().is_empty()),
                published_at: item.published_at.filter(|value| !value.trim().is_empty()),
                url: item.url.filter(|value| !value.trim().is_empty()),
                summary: item
                    .summary
                    .map(|value| truncate_chars(value.trim(), MAX_NEWS_SUMMARY_CHARS))
                    .filter(|value| !value.is_empty()),
            })
            .collect();
        let preview = items.first().map_or_else(
            || "没有匹配的资讯".to_owned(),
            |item| {
                item.source.as_ref().map_or_else(
                    || truncate_chars(&item.title, 120),
                    |source| truncate_chars(&format!("{source}：{}", item.title), 120),
                )
            },
        );
        let content = json!({
            "symbol": symbol,
            "query": keyword,
            "since": since.map(|value| value.to_rfc3339()),
            "until": until.map(|value| value.to_rfc3339()),
            "count": items.len(),
            "stale": feed.stale,
            "source": feed.source,
            "items": items,
        });
        Ok(json_output(&content, preview))
    }
}

fn normalize_symbol(raw: &str) -> Result<String, ToolError> {
    let symbol = raw.trim().to_ascii_uppercase();
    if symbol.is_empty()
        || symbol.len() > 32
        || !symbol
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_'))
    {
        return Err(ToolError::InvalidArgs(format!(
            "symbol 非法：{raw:?}（1–32 位 ASCII 字母、数字、. - _）"
        )));
    }
    Ok(symbol)
}

/// `YYYY-MM-DD` 或 RFC 3339 → UTC 时刻。
fn parse_time(raw: &str, field: &str) -> Result<DateTime<Utc>, ToolError> {
    let raw = raw.trim();
    if let Ok(value) = DateTime::parse_from_rfc3339(raw) {
        return Ok(value.with_timezone(&Utc));
    }
    if let Ok(date) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return Ok(date
            .and_hms_opt(0, 0, 0)
            .expect("00:00:00 是合法时刻")
            .and_utc());
    }
    Err(ToolError::InvalidArgs(format!(
        "{field} 需要 RFC 3339 或 YYYY-MM-DD，收到 {raw:?}"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Debug)]
    struct FakeNews {
        feed: Result<NewsFeed, ResearchError>,
        delay: Duration,
        seen: Mutex<Option<NewsQuery>>,
    }

    impl FakeNews {
        fn new(feed: NewsFeed) -> Arc<Self> {
            Arc::new(Self {
                feed: Ok(feed),
                delay: Duration::ZERO,
                seen: Mutex::new(None),
            })
        }

        fn slow(feed: NewsFeed, delay: Duration) -> Arc<Self> {
            Arc::new(Self {
                feed: Ok(feed),
                delay,
                seen: Mutex::new(None),
            })
        }
    }

    #[async_trait]
    impl NewsService for FakeNews {
        async fn fetch(&self, query: &NewsQuery) -> Result<NewsFeed, ResearchError> {
            tokio::time::sleep(self.delay).await;
            *self.seen.lock().expect("seen") = Some(query.clone());
            self.feed.clone()
        }
    }

    fn item(title: &str) -> NewsItem {
        NewsItem {
            title: title.to_owned(),
            source: Some("Wire".to_owned()),
            published_at: Some("2026-01-02T03:04:05Z".to_owned()),
            url: Some("https://news.test/a".to_owned()),
            summary: Some("x".repeat(MAX_NEWS_SUMMARY_CHARS + 20)),
        }
    }

    fn tool(service: Arc<dyn NewsService>, timeout: Duration) -> News {
        News::new(service, timeout)
    }

    #[tokio::test]
    async fn fetches_and_truncates_summary() {
        let fake = FakeNews::new(NewsFeed {
            items: vec![item("标题")],
            stale: false,
            source: Some("upstream".to_owned()),
        });
        let output = tool(fake.clone(), Duration::from_secs(1))
            .call(
                &ctx(),
                json!({"symbol": "aapl", "since": "2026-01-01", "limit": 5}),
            )
            .await
            .expect("成功");
        let value: Value = serde_json::from_str(&output.content).expect("JSON");
        assert_eq!(value["count"], 1);
        assert_eq!(value["symbol"], "AAPL");
        assert_eq!(value["items"][0]["title"], "标题");
        assert!(
            value["items"][0]["summary"]
                .as_str()
                .expect("summary")
                .chars()
                .count()
                <= MAX_NEWS_SUMMARY_CHARS + 1
        );
        let seen = fake.seen.lock().expect("seen").clone().expect("query");
        assert_eq!(seen.symbol.as_deref(), Some("AAPL"));
        assert_eq!(seen.limit, 5);
        assert!(seen.since.is_some());
    }

    #[tokio::test]
    async fn stale_feed_is_passed_through() {
        let fake = FakeNews::new(NewsFeed {
            items: vec![item("旧闻")],
            stale: true,
            source: Some("stale_cache".to_owned()),
        });
        let output = tool(fake, Duration::from_secs(1))
            .call(&ctx(), json!({"query": "回购"}))
            .await
            .expect("成功");
        let value: Value = serde_json::from_str(&output.content).expect("JSON");
        assert_eq!(value["stale"], true);
        assert_eq!(value["source"], "stale_cache");
    }

    #[tokio::test]
    async fn timeout_has_stable_code() {
        let fake = FakeNews::slow(
            NewsFeed {
                items: Vec::new(),
                stale: false,
                source: None,
            },
            Duration::from_millis(100),
        );
        let err = tool(fake, Duration::from_millis(10))
            .call(&ctx(), json!({"query": "earnings"}))
            .await
            .expect_err("超时");
        assert!(
            matches!(err, ToolError::Coded { ref code, .. } if code == "news_timeout"),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn requires_symbol_or_query_and_valid_time_window() {
        let fake = FakeNews::new(NewsFeed {
            items: Vec::new(),
            stale: false,
            source: None,
        });
        let tool = tool(fake, Duration::from_secs(1));
        let err = tool.call(&ctx(), json!({})).await.expect_err("缺过滤条件");
        assert!(matches!(err, ToolError::InvalidArgs(_)), "{err:?}");

        let err = tool
            .call(
                &ctx(),
                json!({"query": "x", "since": "2026-02-01", "until": "2026-01-01"}),
            )
            .await
            .expect_err("时间窗倒置");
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

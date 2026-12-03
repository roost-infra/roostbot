//! Ordered news chain aligned with dsalpa: astock → ginlix-data → FMP → yfinance.
//!
//! Each source returns the model-facing [`NewsFeed`] shape. The chain tries the
//! configured sources in order and returns the first non-empty feed; an empty
//! success is still a result (there is no "invent a headline" fallback). The
//! source name is stamped on the feed so the model knows where it came from.

use std::sync::Arc;

use async_trait::async_trait;
use roostbot_tools::{NewsFeed, NewsItem, NewsQuery, NewsService, ResearchError};
use serde_json::Value;

use crate::market_extra_tools::fmp_provider;
use crate::market_extra_tools::ginlix_provider;
use crate::market_extra_tools::yfinance_provider;

const ASTOCK_URL_ENV: &str = "ROOSTBOT_ASTOCK_NEWS_URL";
const ASTOCK_TOKEN_ENV: &str = "ROOSTBOT_ASTOCK_NEWS_TOKEN";

#[async_trait]
trait NewsSource: Send + Sync + std::fmt::Debug {
    fn name(&self) -> &'static str;
    async fn fetch(&self, query: &NewsQuery) -> Result<NewsFeed, ResearchError>;
}

/// Chain of sources; the first successful response wins.
#[derive(Debug)]
pub(crate) struct ChainNews {
    sources: Vec<Arc<dyn NewsSource>>,
}

impl ChainNews {
    pub(crate) fn from_env() -> Option<Self> {
        let mut sources: Vec<Arc<dyn NewsSource>> = Vec::new();
        if let Some(source) = AstockNews::from_env() {
            sources.push(Arc::new(source));
        }
        if let Some(provider) = ginlix_provider() {
            sources.push(Arc::new(GinlixNews { provider }));
        }
        if let Some(provider) = fmp_provider() {
            sources.push(Arc::new(FmpNews { provider }));
        }
        sources.push(Arc::new(YfinanceNews {
            provider: yfinance_provider(),
        }));
        (!sources.is_empty()).then_some(Self { sources })
    }
}

#[async_trait]
impl NewsService for ChainNews {
    async fn fetch(&self, query: &NewsQuery) -> Result<NewsFeed, ResearchError> {
        let mut failures = Vec::new();
        for source in &self.sources {
            match source.fetch(query).await {
                Ok(feed) if !feed.items.is_empty() => return Ok(feed),
                Ok(_feed) => failures.push(format!("{}: empty", source.name())),
                Err(err) => failures.push(format!("{}: {err}", source.name())),
            }
        }
        Err(ResearchError::Unavailable(format!(
            "所有新闻源都没有结果（{}）",
            failures.join("; ")
        )))
    }
}

#[derive(Debug)]
struct GinlixNews {
    provider: Arc<roostbot_market::ginlix::GinlixDataProvider>,
}

#[async_trait]
impl NewsSource for GinlixNews {
    fn name(&self) -> &'static str {
        "ginlix-data"
    }
    async fn fetch(&self, query: &NewsQuery) -> Result<NewsFeed, ResearchError> {
        let raw = self
            .provider
            .news(query.symbol.as_deref(), query.limit as u32)
            .await
            .map_err(|err| ResearchError::Unavailable(err.to_string()))?;
        Ok(parse(raw, "ginlix-data"))
    }
}

#[derive(Debug)]
struct FmpNews {
    provider: Arc<roostbot_market::fmp::FmpProvider>,
}

#[async_trait]
impl NewsSource for FmpNews {
    fn name(&self) -> &'static str {
        "fmp"
    }
    async fn fetch(&self, query: &NewsQuery) -> Result<NewsFeed, ResearchError> {
        let raw = self
            .provider
            .news(query.symbol.as_deref(), query.limit as u32)
            .await
            .map_err(|err| ResearchError::Unavailable(err.to_string()))?;
        Ok(parse(raw, "fmp"))
    }
}

#[derive(Debug)]
struct YfinanceNews {
    provider: Arc<roostbot_market::yfinance::YfinanceProvider>,
}

#[async_trait]
impl NewsSource for YfinanceNews {
    fn name(&self) -> &'static str {
        "yfinance"
    }
    async fn fetch(&self, query: &NewsQuery) -> Result<NewsFeed, ResearchError> {
        let Some(symbol) = query.symbol.as_deref() else {
            return Err(ResearchError::Unavailable(
                "yfinance news 需要 symbol".to_owned(),
            ));
        };
        let raw = self
            .provider
            .news(symbol, query.limit as u32)
            .await
            .map_err(|err| ResearchError::Unavailable(err.to_string()))?;
        Ok(parse(raw, "yfinance"))
    }
}

#[derive(Debug)]
struct AstockNews {
    base_url: String,
    token: Option<String>,
    client: reqwest::Client,
}

impl AstockNews {
    fn from_env() -> Option<Self> {
        let base_url = std::env::var(ASTOCK_URL_ENV)
            .ok()?
            .trim()
            .trim_end_matches('/')
            .to_owned();
        (!base_url.is_empty()).then(|| Self {
            base_url,
            token: std::env::var(ASTOCK_TOKEN_ENV)
                .ok()
                .filter(|value| !value.trim().is_empty()),
            client: reqwest::Client::new(),
        })
    }
}

#[async_trait]
impl NewsSource for AstockNews {
    fn name(&self) -> &'static str {
        "astock"
    }
    async fn fetch(&self, query: &NewsQuery) -> Result<NewsFeed, ResearchError> {
        let Some(symbol) = query.symbol.as_deref() else {
            return Err(ResearchError::Unavailable(
                "astock news 需要 symbol".to_owned(),
            ));
        };
        let mut request = self
            .client
            .get(format!("{}/news", self.base_url))
            .query(&[("symbol", symbol), ("limit", &query.limit.to_string())]);
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let response = request
            .send()
            .await
            .map_err(|err| ResearchError::Unavailable(format!("astock news 请求失败: {err}")))?;
        if !response.status().is_success() {
            return Err(ResearchError::Unavailable(format!(
                "astock news 返回 HTTP {}",
                response.status()
            )));
        }
        let raw: Value = response
            .json()
            .await
            .map_err(|err| ResearchError::Unavailable(format!("astock news 回包非法: {err}")))?;
        Ok(parse(raw, "astock"))
    }
}

/// Normalize the common envelope shapes (`data` / `items` / `articles` /
/// `results`, or a bare array) and the common field spellings. Missing fields
/// stay absent; this function never invents a title.
fn parse(raw: Value, source: &str) -> NewsFeed {
    let stale = raw.get("stale").and_then(Value::as_bool).unwrap_or(false);
    let data = raw.get("data").cloned().unwrap_or_else(|| raw.clone());
    let rows = if let Some(rows) = data.as_array() {
        rows.clone()
    } else {
        ["items", "articles", "news", "results", "data"]
            .iter()
            .find_map(|key| data.get(*key).and_then(Value::as_array))
            .map_or_else(Vec::new, Clone::clone)
    };
    let items = rows
        .iter()
        .filter_map(|item| {
            let title = text(item, &["title", "headline", "name"])?;
            Some(NewsItem {
                title,
                source: text(item, &["source", "publisher", "provider", "site"])
                    .or_else(|| Some(source.to_owned())),
                published_at: time(
                    item,
                    &[
                        "published_at",
                        "publishedAt",
                        "providerPublishTime",
                        "datetime",
                        "date",
                        "time",
                    ],
                ),
                url: text(item, &["url", "link", "permalink"]),
                summary: text(item, &["summary", "description", "content", "snippet"]),
            })
        })
        .collect();
    NewsFeed {
        items,
        stale,
        source: Some(source.to_owned()),
    }
}

fn text(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|key| value.get(*key).and_then(Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn time(value: &Value, keys: &[&str]) -> Option<String> {
    for key in keys {
        let Some(raw) = value.get(*key) else { continue };
        if let Some(text) = raw.as_str() {
            return Some(text.to_owned());
        }
        if let Some(seconds) = raw.as_i64() {
            let millis = if seconds < 10_000_000_000 {
                seconds * 1000
            } else {
                seconds
            };
            return chrono::DateTime::<chrono::Utc>::from_timestamp_millis(millis)
                .map(|time| time.to_rfc3339());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Debug)]
    struct FakeSource {
        name: &'static str,
        ok: bool,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl NewsSource for FakeSource {
        fn name(&self) -> &'static str {
            self.name
        }
        async fn fetch(&self, _: &NewsQuery) -> Result<NewsFeed, ResearchError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.ok {
                Ok(NewsFeed {
                    items: vec![NewsItem {
                        title: "hit".to_owned(),
                        source: None,
                        published_at: None,
                        url: None,
                        summary: None,
                    }],
                    stale: false,
                    source: Some(self.name.to_owned()),
                })
            } else {
                Err(ResearchError::Unavailable("down".to_owned()))
            }
        }
    }

    #[tokio::test]
    async fn chain_falls_through_to_the_next_source() {
        let calls = Arc::new(AtomicUsize::new(0));
        let chain = ChainNews {
            sources: vec![
                Arc::new(FakeSource {
                    name: "a",
                    ok: false,
                    calls: calls.clone(),
                }),
                Arc::new(FakeSource {
                    name: "b",
                    ok: true,
                    calls: calls.clone(),
                }),
            ],
        };
        let query = NewsQuery {
            symbol: Some("AAPL".to_owned()),
            keyword: None,
            since: None,
            until: None,
            limit: 5,
        };
        let feed = chain.fetch(&query).await.unwrap();
        assert_eq!(feed.source.as_deref(), Some("b"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn parse_accepts_results_and_yahoo_timestamp() {
        let feed = parse(
            json!({"results":[{"title":"T","publisher":"P","providerPublishTime":1_700_000_000,"link":"https://x"}]}),
            "yfinance",
        );
        assert_eq!(feed.items[0].title, "T");
        assert!(feed.items[0].published_at.is_some());
        assert_eq!(feed.items[0].url.as_deref(), Some("https://x"));
    }
}

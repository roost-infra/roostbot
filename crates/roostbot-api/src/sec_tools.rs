//! SEC 工具（`get_sec_filing`）的宿主适配。
//!
//! 工具 crate（`roostbot_finance_tools::sec`）只定义"要什么"和回包形状；这里
//! 把 [`SecGateway`] 接到已有的 [`SecFetcher`]（issue #201 的 SEC 文档抓取）。
//! 不新建 reqwest 客户端、不复刻 sec.gov 白名单：抓取层仍然是那一份实现。
//!
//! 能力门禁：`AppState.sec_fetcher` 始终存在（默认 `HttpSecFetcher`），所以
//! 这个工具默认注册；它不需要 API key。非美股代码由工具层直接报
//! `sec_not_us_filer`，不会走到网络。

use std::sync::Arc;

use async_trait::async_trait;
use roostbot_ports::sec::{SecGateway, SecGatewayError};
use serde_json::Value;

use crate::sec_fetch::{SecFetchError, SecFetcher};
use crate::state::AppState;

/// SEC 端口实现：始终有抓取能力（`state.sec_fetcher` 恒存在）。
///
/// 装配根用它构造 `roostbot_finance_tools::pack::FinanceToolPack`。
#[must_use]
pub fn gateway(state: &AppState) -> Arc<dyn SecGateway> {
    Arc::new(FetcherSecGateway {
        fetcher: Arc::clone(&state.sec_fetcher),
    })
}

/// 用既有 [`SecFetcher`] 实现工具层的窄端口。
#[derive(Debug)]
struct FetcherSecGateway {
    fetcher: Arc<dyn SecFetcher>,
}

#[async_trait]
impl SecGateway for FetcherSecGateway {
    async fn fetch_json(&self, url: &str) -> Result<Value, SecGatewayError> {
        let document = self.fetch(url).await?;
        serde_json::from_slice(&document).map_err(|err| SecGatewayError::Invalid {
            message: format!("{url} 不是 JSON：{err}"),
        })
    }

    async fn fetch_text(&self, url: &str) -> Result<String, SecGatewayError> {
        let document = self.fetch(url).await?;
        Ok(String::from_utf8_lossy(&document).into_owned())
    }
}

impl FetcherSecGateway {
    async fn fetch(&self, url: &str) -> Result<Vec<u8>, SecGatewayError> {
        self.fetcher
            .fetch(url)
            .await
            .map(|document| document.body)
            .map_err(map_error)
    }
}

fn map_error(err: SecFetchError) -> SecGatewayError {
    match err {
        SecFetchError::Request(message) => SecGatewayError::Unavailable { message },
        SecFetchError::Status(404) => SecGatewayError::NotFound {
            message: "HTTP 404".to_owned(),
        },
        SecFetchError::Status(429) => SecGatewayError::RateLimited {
            retry_after_secs: 10,
        },
        SecFetchError::Status(status) => SecGatewayError::Unavailable {
            message: format!("SEC 返回 HTTP {status}"),
        },
        SecFetchError::TooLarge => SecGatewayError::Invalid {
            message: "SEC 文档超过抓取上限".to_owned(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sec_fetch_errors_keep_retry_and_missing_semantics() {
        assert!(matches!(
            map_error(SecFetchError::Status(404)),
            SecGatewayError::NotFound { .. }
        ));
        assert!(matches!(
            map_error(SecFetchError::Status(429)),
            SecGatewayError::RateLimited { .. }
        ));
        assert!(matches!(
            map_error(SecFetchError::Request("timeout".to_owned())),
            SecGatewayError::Unavailable { .. }
        ));
        assert!(matches!(
            map_error(SecFetchError::TooLarge),
            SecGatewayError::Invalid { .. }
        ));
    }
}

//! `portfolio`：读当前 principal 的持仓（只读，不下单）。
//!
//! 宿主适配层从 `user_center` store 读 `/users/me/portfolio` 的同一份数据
//! （**不直连数据库**，保持 api 单写者）；工具层只做形状与估值。
//!
//! 估值规则（宁可给 `null` 也不拿成本价冒充市价）：
//!
//! - `market_value = quantity × last_price`
//! - `pnl = (last_price − cost) × quantity`
//! - `pnl_pct = (last_price − cost) / cost × 100`（`cost <= 0` 时为 `null`）
//!
//! 数据源没有 `last_price` 时三个字段都是 `null`，与现有 HTTP 持仓接口的
//! "无行情时 `market_value`/`unrealized_pnl` 恒为 null"语义一致。

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use roostbot_agent::tool::{Tool, ToolCtx, ToolEffects, ToolError, ToolOutput, ToolSpec};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{ResearchError, json_output, parse_args, with_timeout};

/// 工具名。
pub const PORTFOLIO_TOOL: &str = "portfolio";

/// 一条持仓（数据源形状）。`cost` 是**每单位**成本。
#[derive(Debug, Clone, PartialEq)]
pub struct PortfolioHolding {
    pub symbol: String,
    /// 名称；数据源没有时工具用 symbol 顶替（不编公司名）。
    pub name: Option<String>,
    pub quantity: f64,
    /// 每单位成本。
    pub cost: f64,
    /// 最新价；没有行情来源时为 `None`。
    pub last_price: Option<f64>,
    pub currency: Option<String>,
    /// 价格时间（RFC 3339，带时区）。
    pub price_as_of: Option<String>,
}

/// 持仓端口。实现必须**只**返回当前装配主体的持仓。
#[async_trait]
pub trait PortfolioService: Send + Sync + std::fmt::Debug {
    async fn holdings(&self) -> Result<Vec<PortfolioHolding>, ResearchError>;
}

/// `portfolio` 的参数：无必填项；可按 symbol 过滤。
#[derive(Debug, Default, Deserialize, Serialize, JsonSchema)]
pub struct PortfolioArgs {
    /// 可选：只看某个标的（大小写不敏感）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(length(min = 1, max = 32))]
    pub symbol: Option<String>,
}

/// `portfolio` 工具。
#[derive(Debug)]
pub struct Portfolio {
    service: Arc<dyn PortfolioService>,
    timeout: Duration,
}

impl Portfolio {
    #[must_use]
    pub fn new(service: Arc<dyn PortfolioService>, timeout: Duration) -> Self {
        Self { service, timeout }
    }
}

#[async_trait]
impl Tool for Portfolio {
    fn spec(&self) -> ToolSpec {
        ToolSpec::from_schema::<PortfolioArgs>(
            PORTFOLIO_TOOL,
            "读取**当前用户**的持仓（只读，不会下单）：symbol、name、quantity、每单位成本 cost、\
             market_value、pnl、pnl_pct。没有行情来源时 market_value / pnl / pnl_pct 为 null\
             （不是 0，也不拿成本价冒充市价）。可按 symbol 过滤。",
        )
    }

    fn effects(&self) -> ToolEffects {
        ToolEffects::READ_ONLY
    }

    async fn call(&self, _ctx: &ToolCtx, args: Value) -> Result<ToolOutput, ToolError> {
        let spec = <Self as Tool>::spec(self);
        let parsed: PortfolioArgs = parse_args(&spec, args)?;
        let filter = parsed
            .symbol
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_ascii_uppercase);

        let holdings =
            with_timeout("portfolio_timeout", self.timeout, self.service.holdings()).await?;

        let rows: Vec<Value> = holdings
            .into_iter()
            .filter(|holding| {
                filter
                    .as_ref()
                    .is_none_or(|symbol| holding.symbol.eq_ignore_ascii_case(symbol))
            })
            .map(holding_json)
            .collect();
        let preview = match rows.len() {
            0 => filter.as_ref().map_or_else(
                || "当前没有持仓".to_owned(),
                |symbol| format!("没有 {symbol} 的持仓"),
            ),
            count => {
                let first = rows[0]
                    .get("symbol")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                format!("{count} 条持仓（{first} …）")
            }
        };
        let content = json!({ "count": rows.len(), "holdings": rows });
        Ok(json_output(&content, preview))
    }
}

fn holding_json(holding: PortfolioHolding) -> Value {
    let market_value = holding.last_price.map(|price| price * holding.quantity);
    let pnl = holding
        .last_price
        .map(|price| (price - holding.cost) * holding.quantity);
    let pnl_pct = holding
        .last_price
        .filter(|_| holding.cost > 0.0)
        .map(|price| (price - holding.cost) / holding.cost * 100.0);
    json!({
        "symbol": holding.symbol,
        "name": holding.name.unwrap_or_else(|| holding.symbol.clone()),
        "quantity": holding.quantity,
        "cost": holding.cost,
        "market_value": market_value,
        "pnl": pnl,
        "pnl_pct": pnl_pct,
        "currency": holding.currency,
        "price_as_of": holding.price_as_of,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[derive(Debug)]
    struct FakePortfolio {
        holdings: Result<Vec<PortfolioHolding>, ResearchError>,
        delay: Duration,
        calls: Mutex<usize>,
    }

    impl FakePortfolio {
        fn new(holdings: Vec<PortfolioHolding>) -> Arc<Self> {
            Arc::new(Self {
                holdings: Ok(holdings),
                delay: Duration::ZERO,
                calls: Mutex::new(0),
            })
        }

        fn slow(delay: Duration) -> Arc<Self> {
            Arc::new(Self {
                holdings: Ok(Vec::new()),
                delay,
                calls: Mutex::new(0),
            })
        }
    }

    #[async_trait]
    impl PortfolioService for FakePortfolio {
        async fn holdings(&self) -> Result<Vec<PortfolioHolding>, ResearchError> {
            *self.calls.lock().expect("calls") += 1;
            tokio::time::sleep(self.delay).await;
            self.holdings.clone()
        }
    }

    fn holding(
        symbol: &str,
        quantity: f64,
        cost: f64,
        last_price: Option<f64>,
    ) -> PortfolioHolding {
        PortfolioHolding {
            symbol: symbol.to_owned(),
            name: None,
            quantity,
            cost,
            last_price,
            currency: Some("USD".to_owned()),
            price_as_of: last_price.map(|_| "2026-01-02T03:04:05Z".to_owned()),
        }
    }

    fn tool(service: Arc<dyn PortfolioService>, timeout: Duration) -> Portfolio {
        Portfolio::new(service, timeout)
    }

    #[tokio::test]
    async fn computes_market_value_and_pnl() {
        let fake = FakePortfolio::new(vec![
            holding("AAPL", 10.0, 100.0, Some(120.0)),
            holding("MSFT", 2.0, 0.0, Some(300.0)),
        ]);
        let output = tool(fake, Duration::from_secs(1))
            .call(&ctx(), json!({}))
            .await
            .expect("成功");
        let value: Value = serde_json::from_str(&output.content).expect("JSON");
        assert_eq!(value["count"], 2);
        assert_eq!(value["holdings"][0]["name"], "AAPL");
        assert_eq!(value["holdings"][0]["market_value"], 1200.0);
        assert_eq!(value["holdings"][0]["pnl"], 200.0);
        assert_eq!(value["holdings"][0]["pnl_pct"], 20.0);
        // cost = 0 → 百分比没有定义，必须 null 而不是 inf。
        assert!(value["holdings"][1]["pnl_pct"].is_null());
    }

    #[tokio::test]
    async fn missing_price_is_null_not_zero() {
        let fake = FakePortfolio::new(vec![holding("AAPL", 10.0, 100.0, None)]);
        let output = tool(fake, Duration::from_secs(1))
            .call(&ctx(), json!({}))
            .await
            .expect("成功");
        let value: Value = serde_json::from_str(&output.content).expect("JSON");
        assert!(value["holdings"][0]["market_value"].is_null());
        assert!(value["holdings"][0]["pnl"].is_null());
        assert!(value["holdings"][0]["pnl_pct"].is_null());
    }

    #[tokio::test]
    async fn filters_by_symbol_case_insensitively() {
        let fake = FakePortfolio::new(vec![
            holding("AAPL", 10.0, 100.0, Some(120.0)),
            holding("MSFT", 2.0, 100.0, Some(300.0)),
        ]);
        let output = tool(fake, Duration::from_secs(1))
            .call(&ctx(), json!({"symbol": "aapl"}))
            .await
            .expect("成功");
        let value: Value = serde_json::from_str(&output.content).expect("JSON");
        assert_eq!(value["count"], 1);
        assert_eq!(value["holdings"][0]["symbol"], "AAPL");
    }

    #[tokio::test]
    async fn timeout_has_stable_code() {
        let fake = FakePortfolio::slow(Duration::from_millis(100));
        let err = tool(fake, Duration::from_millis(10))
            .call(&ctx(), json!({}))
            .await
            .expect_err("超时");
        assert!(
            matches!(err, ToolError::Coded { ref code, .. } if code == "portfolio_timeout"),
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

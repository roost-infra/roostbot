//! 编进二进制的券商目录（issue #201）。
//!
//! 前端 `getBrokerages()` 把这份清单当"这个构建提供哪些券商"的唯一答案：
//! `name` / `label` / `url` / `site` / 能力组都从这里来。`url` 也是
//! `PATCH /mcp/brokerages/{name}/enabled` 首次创建用户级 MCP server 行时的地址，
//! 所以它只在这里写一份（`web/src/pages/Plugins/brokerages.ts` 按 host 匹配）。
//!
//! 图标不发网络请求、也不读用户数据：`/mcp/brokerages/{name}/icon` 按名字生成
//! 一个可缓存的 SVG 字母标（`Cache-Control: public, max-age=86400, immutable`）。

use serde::Serialize;

/// 一个能力组（与前端 `CapabilityGroup` 同形）。
#[derive(Debug, Clone, Serialize)]
pub struct CapabilityGroup {
    pub key: &'static str,
    pub tone: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rung: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub requires: Option<&'static [&'static str]>,
}

const MARKET_DATA: CapabilityGroup = CapabilityGroup {
    key: "market_data",
    tone: "neutral",
    rung: None,
    requires: None,
};
const ACCOUNT: CapabilityGroup = CapabilityGroup {
    key: "account",
    tone: "caution",
    rung: None,
    requires: None,
};
const TRADING: CapabilityGroup = CapabilityGroup {
    key: "trading",
    tone: "danger",
    rung: Some(true),
    requires: None,
};
const STAGED_ORDERS: CapabilityGroup = CapabilityGroup {
    key: "staged_orders",
    tone: "caution",
    rung: Some(true),
    requires: None,
};
const WATCHLISTS: CapabilityGroup = CapabilityGroup {
    key: "watchlists",
    tone: "neutral",
    rung: None,
    requires: None,
};

/// 一个券商连接器。
#[derive(Debug, Clone, Serialize)]
pub struct BrokerageDef {
    pub name: &'static str,
    pub label: &'static str,
    /// MCP 端点（用户级 server 行首次创建时用它）。
    pub url: &'static str,
    /// 券商自己的网站（与 MCP 端点不同 host）。
    pub site: &'static str,
    pub description: &'static str,
    pub native_callback_only: bool,
    pub exclusive_connection: bool,
    pub capabilities: &'static [CapabilityGroup],
}

/// 这个构建提供的券商。顺序也是 UI 的显示顺序。
pub static BROKERAGES: &[BrokerageDef] = &[
    BrokerageDef {
        name: "moomoo",
        label: "moomoo",
        url: "https://mcp.moomoo.com/mcp",
        site: "moomoo.com",
        description: "Quotes, positions, watchlists and order placement.",
        native_callback_only: false,
        exclusive_connection: false,
        capabilities: &[MARKET_DATA, ACCOUNT, WATCHLISTS, TRADING],
    },
    BrokerageDef {
        name: "robinhood",
        label: "Robinhood",
        url: "https://agent.robinhood.com/mcp/trading",
        site: "robinhood.com",
        description: "Balances, positions, and order placement.",
        native_callback_only: true,
        exclusive_connection: false,
        capabilities: &[MARKET_DATA, ACCOUNT, TRADING],
    },
    BrokerageDef {
        name: "ibkr",
        label: "Interactive Brokers",
        url: "https://api.ibkr.com/v1/api/mcp-public",
        site: "interactivebrokers.com",
        description: "Portfolio, positions, and draft orders.",
        native_callback_only: false,
        exclusive_connection: true,
        capabilities: &[MARKET_DATA, ACCOUNT, STAGED_ORDERS],
    },
    BrokerageDef {
        name: "alpaca",
        label: "Alpaca",
        url: "https://mcp.alpaca.markets/mcp",
        site: "alpaca.markets",
        description: "Account, positions, market data and paper or live trading.",
        native_callback_only: false,
        exclusive_connection: false,
        capabilities: &[MARKET_DATA, ACCOUNT, TRADING],
    },
    BrokerageDef {
        name: "webull",
        label: "Webull",
        url: "https://mcp.webull.com/mcp",
        site: "webull.com",
        description: "Positions, watchlists and staged orders.",
        native_callback_only: false,
        exclusive_connection: false,
        capabilities: &[MARKET_DATA, ACCOUNT, WATCHLISTS, STAGED_ORDERS],
    },
];

/// 按名字查一个券商（大小写敏感，与用户级 server 的名字一致）。
#[must_use]
pub fn find(name: &str) -> Option<&'static BrokerageDef> {
    BROKERAGES.iter().find(|brokerage| brokerage.name == name)
}

/// 生成一个可缓存的 SVG 字母标。名字只用于取首字母与配色；未知名字返回 `None`。
#[must_use]
pub fn icon_svg(name: &str) -> Option<String> {
    let brokerage = find(name)?;
    let initial = brokerage
        .label
        .chars()
        .next()
        .map_or('?', |ch| ch.to_ascii_uppercase());
    let color = icon_color(brokerage.name);
    Some(format!(
        r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="64" viewBox="0 0 64 64" role="img" aria-label="{label}">
<rect width="64" height="64" rx="14" fill="{color}"/>
<text x="32" y="43" text-anchor="middle" font-family="system-ui,-apple-system,Segoe UI,sans-serif" font-size="32" font-weight="600" fill="#ffffff">{initial}</text>
</svg>"##,
        label = brokerage.label,
        color = color,
        initial = initial
    ))
}

fn icon_color(name: &str) -> &'static str {
    match name.as_bytes() {
        b"moomoo" => "#ff6a00",
        b"robinhood" => "#00c805",
        b"ibkr" => "#d81f26",
        b"alpaca" => "#f5c518",
        b"webull" => "#1f6feb",
        _ => "#6b7280",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_brokerage_has_a_unique_name_and_a_usable_icon() {
        let mut names = std::collections::BTreeSet::new();
        for brokerage in BROKERAGES {
            assert!(
                names.insert(brokerage.name),
                "重复的券商名: {}",
                brokerage.name
            );
            assert!(!brokerage.label.is_empty());
            assert!(brokerage.url.starts_with("https://"));
            assert!(brokerage.site.contains('.'));
            assert!(!brokerage.capabilities.is_empty());
            assert!(icon_svg(brokerage.name).is_some());
        }
        assert!(find("moomoo").is_some());
        assert!(find("not-a-broker").is_none());
        assert!(icon_svg("not-a-broker").is_none());
    }
}

# Data sources parity: dsalpa → roostbot

Phase 1 adds the transport/config layer and the two data-source tools for the
external sources dsalpa uses. The raw upstream rows are normalized into the
`{data, as_of, stale, source}` envelope before the model sees them.

## Providers

| provider | config | status |
|---|---|---|
| ginlix-data | `ROOSTBOT_GINLIX_DATA_URL`, fallback `GINLIX_DATA_URL`; token `ROOSTBOT_GINLIX_SERVICE_TOKEN` / `INTERNAL_SERVICE_TOKEN` | snapshots / aggregates / options contracts / options snapshots; `get_options_chain` |
| FMP | `ROOSTBOT_FMP_API_KEY`, fallback `FMP_API_KEY`; base `ROOSTBOT_FMP_BASE_URL` | quote / EOD history / company screener; `screen_stocks` |
| EastMoney / Tencent / Sina | `ROOSTBOT_MARKET_SOURCES` | existing native chain |

Blank URL/key means the provider is not constructed; callers must not register
a tool that can only 503/401.

## Endpoints mirrored from dsalpa

- `GET /api/v1/data/snapshots/{stocks|indexes}`
- `GET /api/v1/data/aggregates/{stocks|indexes}/{symbol}`
- `GET /api/v1/data/options/contracts`
- `GET /api/v1/data/snapshots/options`
- `GET /stable/quote`
- `GET /stable/historical-price-eod/full`
- `GET /stable/company-screener`

## Tools

`get_options_chain` is registered only when `GINLIX_DATA_URL` is configured;
`screen_stocks` only when an FMP key is configured. Both return the normalized
envelope and are absent from the model surface otherwise.

## Routing

`RoutedMarketProvider` wraps the existing `SourceChain`:

- US snapshots: ginlix-data → FMP → native (EastMoney/Tencent/Sina);
- US daily / daily_range: ginlix-data → FMP → native;
- A-share / HK / everything else: native unchanged.

Ginlix/FMP rows are normalized to the `{as_of, stale, source, snapshots|data}`
envelope before entering the tools.

## News chain

`news_chain.rs` implements dsalpa's order:

```text
astock (ROOSTBOT_ASTOCK_NEWS_URL, optional)
  → ginlix-data
  → FMP
  → yfinance
```

Each source is normalized to `NewsFeed`; a failing source falls through, and
the first non-empty feed wins. `yfinance` needs no key, so the news tool is
available even without the paid sources.

## Yfinance provider

`YfinanceProvider` uses Yahoo's public chart/search endpoints:

- `/v8/finance/chart/{symbol}` for snapshots and daily bars;
- `/v1/finance/search` for news.

It is the last US quote/daily fallback before the native chain.

## Next

1. Add focused contract tests against recorded ginlix/FMP/yfinance fixtures.
2. Route A-share news through ginlix/tushare when `GINLIX_DATA_URL` is present.

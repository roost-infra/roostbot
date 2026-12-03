# Data sources parity: dsalpa → roostbot

Phase 1 adds the transport/config layer for the two external sources dsalpa
uses. It does **not** register tools yet: `MarketProvider` still returns
EastMoney-shaped payloads, and feeding raw ginlix/FMP JSON through it would
change the front-end contract.

## Providers

| provider | config | status |
|---|---|---|
| ginlix-data | `ROOSTBOT_GINLIX_DATA_URL`, fallback `GINLIX_DATA_URL`; token `ROOSTBOT_GINLIX_SERVICE_TOKEN` / `INTERNAL_SERVICE_TOKEN` | skeleton: snapshots / aggregates / options contracts / options snapshots |
| FMP | `ROOSTBOT_FMP_API_KEY`, fallback `FMP_API_KEY`; base `ROOSTBOT_FMP_BASE_URL` | skeleton: quote / EOD history / company screener |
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

## Next

1. Normalize ginlix/FMP rows into the existing `MarketProvider` envelope.
2. Add `OptionsProvider` / `ScreenerProvider` capabilities.
3. Wire `get_options_chain` and `screen_stocks` only when the corresponding
   provider is configured.

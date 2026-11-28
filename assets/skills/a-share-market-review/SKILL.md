---
name: a-share-market-review
description: "A-share close review: index moves, turnover, limit-up and limit-down breadth, sector rotation, northbound and market money flow, with an as-of stamp. Triggers on A股复盘, 今日盘面, market recap, close review, 涨停家数, 北向资金, 板块轮动."
---

# A-Share Close Review

## Availability in this deployment

**A-share data.** `get_quote` / `get_daily_prices` / `get_market_overview` work for CN
symbols (`600519.SH`, `000001.SZ`). The AKShare `aktools` MCP server this skill was
written against (`search_interfaces` / `describe_interface` / `get_data` /
`save_data`) is **not** part of this deployment, and neither are the datasets behind
it: limit-up and broken-board pools, 龙虎榜 seats, money flow, northbound flow,
research notes and announcements. If the tool list you were given contains `get_a_*`
tools (the optional `astock-data` connector), they cover realtime and historical
bars, indices, stock info and financial statements only.
**What the tables below are.** The interface names are the original pack's vocabulary
for the data this review needs. With no connector, that data has to come from the
user — a CSV export, a screenshot, a pasted table — and the note says which figures
came from where. Never state a count, a seat list or a flow you did not receive.

An index-and-price-only review is still possible: `get_market_overview` for the major
indexes, `get_daily_prices` for index and single-name bars, `get_quote` for a basket
the user names. Breadth, sector rotation, 北向资金 and money flow are not measurable
here — say so above the table instead of leaving a blank row.

**Files this deployment does not ship.** This asset is the `SKILL.md` only. Where the
text below points at a `references/`, `scripts/`, `assets/` or `TROUBLESHOOTING.md`
file from the original skill pack, treat it as background you must reconstruct from
the rules stated here — not as a file you can open. If the user's workspace holds a
copy of the pack, read it there and say that is where it came from.


Reconstruct one A-share trading day from data: what the indices did, how broad
the move was, which sectors led, and where money went. It is a review, not a
forecast, and it never turns into a buy or sell call.

Evidence labels, source tiers, staleness and the intake limits:
the `research-conventions` skill. Read it before the first number
enters a note.

## What data the close review needs

There is no `aktools` connector in this deployment (see Availability). The four
upstream tools (`search_interfaces`, `describe_interface`, `get_data`, `save_data`)
and the AKShare interfaces the workflow names are that pack's vocabulary for the
tables this review needs. With no connector, each step reads a table the user
supplies — a CSV export, a screenshot, a pasted sheet — and the note records the
source (Eastmoney/Sina/Tencent/CNINFO) and the retrieval time.

Never present a table you did not receive. When a step's data is missing, the row
says "unavailable" beside the as-of stamp rather than being left blank or guessed.

## Workflow

Every step reads supplied data. Where a table is absent, the step is written as
unavailable rather than skipped silently.

1. **Trading date.** Confirm the session date and that it traded
   (`tool_trade_date_hist_sina`, or search "交易日历"). Pass `date=YYYYMMDD`
   (or `start_date`/`end_date`) to every dated interface.
2. **Indices.** `stock_zh_index_spot_em` with `symbol="沪深重要指数"` for
   上证指数, 深证成指, 创业板指, 科创50, 沪深300, 中证500, 中证1000. Record
   close, % change and turnover. If the symbol spelling differs, search
   "指数 实时 行情" and use the alternative.
3. **Breadth.** `stock_zt_pool_em` (涨停池), `stock_zt_pool_dtgc_em` (跌停池),
   `stock_zt_pool_zbgc_em` (炸板池); `stock_market_activity_legu` for the
   up/down count and 赚钱效应 when it answers. Missing a pool is not zero —
   write "unavailable".
4. **Sectors.** `stock_board_industry_name_em` and `stock_board_concept_name_em`,
   sorted by 涨跌幅. Report the top and bottom five only; do not dump the board.
5. **Flows.** `stock_market_fund_flow` (主力净流入), `stock_sector_fund_flow_rank`
   (行业, `indicator="今日"`), and `stock_hsgt_fund_flow_summary_em` (北向). Note
   that northbound figures may be delayed or suspended.
6. **Write the review** in this shape, with the as-of stamp above the table:

```
As of: 2026-11-21 close (source: Eastmoney / Sina)
Index table: index, close, %chg, turnover
Breadth: limit-ups, limit-downs, broken boards, up/down ratio
Sectors: top 5 / bottom 5 by %chg
Flows: market main net flow, top sector inflows/outflows, northbound
Observations: 3 bullets (what was broad vs narrow, what led, what diverged)
Risks and data gaps: 2 bullets (missing series, source disagreement, event risk)
```

## Rules

- One green day is not a trend; say what would make it one.
- When two sources disagree on turnover or a percentage, show both and name
  the source; do not average silently.
- An index move is price; a breadth move is participation. Keep them separate.
- No prediction, no target, no "buy the dip". If the user asks for a trade,
  hand off to `trade-pitch` or `portfolio-diagnosis` instead of answering here.

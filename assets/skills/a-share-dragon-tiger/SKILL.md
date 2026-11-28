---
name: a-share-dragon-tiger
description: "A-share dragon-tiger list and money flow: brokerage and institutional seats, hot-money follow-through, and individual or sector fund flows. Triggers on 龙虎榜, 席位, 游资, 主力资金, 资金流, dragon tiger list."
---

# A-Share Dragon-Tiger List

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

Without the connector, run the analysis on 龙虎榜 data the user supplies and keep the
seat taxonomy below: it is the useful part of this skill. A day with no supplied data
is answered with "the seat data is not available in this deployment — export it from
your terminal and I will read it", never with remembered seats.

**Files this deployment does not ship.** This asset is the `SKILL.md` only. Where the
text below points at a `references/`, `scripts/`, `assets/` or `TROUBLESHOOTING.md`
file from the original skill pack, treat it as background you must reconstruct from
the rules stated here — not as a file you can open. If the user's workspace holds a
copy of the pack, read it there and say that is where it came from.


Read the 龙虎榜 as a disclosure of who traded a name and how it fits the money
flow, not as a tip to copy. A seat is a broker branch, not a person; a hot-money
seat's presence is history, not a promise.

Evidence rules: the `research-conventions` skill.

## What data the review needs

There is no `aktools` connector in this deployment (see Availability). The interface
names below are that pack's vocabulary for the tables the review runs on: with no
connector the table is a checklist of what to ask the user for, not calls to make.
Dates are `YYYYMMDD`; a single day is `start_date=end_date`.

| Need | Likely interface | Notes |
|---|---|---|
| 龙虎榜详情 | `stock_lhb_detail_em` | one row per stock per reason |
| 个股席位 | `stock_lhb_stock_detail_em` | `symbol`, `date`, `flag="买入"/"卖出"` |
| 机构买卖统计 | `stock_lhb_jgmmtj_em` | daily institutional net |
| 活跃营业部 | `stock_lhb_hyyyb_em` | daily active seats |
| 营业部统计 | `stock_lhb_traderstatistic_em` | period ranking |
| 个股资金流 | `stock_individual_fund_flow` | `stock`, `market` (`sh`/`sz`/`bj`) |
| 资金流排名 | `stock_individual_fund_flow_rank` | `indicator="今日"/"3日"/"5日"/"10日"` |
| 行业资金流 | `stock_sector_fund_flow_rank` | `indicator`, `sector_type` |

With no connector, the seat table comes from the user's export and the aggregates
are computed in code from it. A day whose seats were not supplied is a day the review
cannot cover: say that, do not reconstruct seats from memory.

## Workflow

1. **Scope.** One name or a date range. For a range, first group the detail by
   stock and by 上榜原因 (reason), because one stock can appear several times.
2. **Seats.** Pull buy and sell seats for the chosen stock/date. Aggregate by
   seat type: 机构专用, 沪股通/深股通, known hot-money branches, and the rest.
   Report net buy/sell by type, not a single "游资买了" headline.
3. **Follow-through.** For a multi-day window, check whether the seats that
   bought are still on the list selling, and how the stock traded after the
   disclosure. The list is published after the close; it cannot be traded on
   that day.
4. **Money flow.** Compare the dragon-tiger net with `stock_individual_fund_flow`
   (主力/超大单/大单/中单/小单) over 1/3/5/10 days. A big board seat with
   negative main flow is a distribution question, not confirmation.
5. **Output.**

```
As of: <date> (source)
Stock and reason(s) for listing
Buy seats: type, seat, amount; sell seats: same
Net by type: institutions / northbound / hot-money / other
Flow check: 1d, 3d, 5d main net flow
Read: 3 bullets (who bought, who sold, whether flow confirms)
Caveats: seat aliases, one-day noise, disclosure lag
```

## Rules

- "机构专用" can be a quant fund, a mutual fund or a seat used by several
  clients; do not name a fund from the seat alone.
- A hot-money branch is a route, not an identity. Never present a seat as a
  person's view.
- 龙虎榜 is a lagged, selective disclosure (only names that trigger the rules).
  Absence from the list is not absence of activity.
- No copy-trading, no "跟买" instructions. If the user wants a position, route
  to `trade-pitch` or `portfolio-diagnosis`.

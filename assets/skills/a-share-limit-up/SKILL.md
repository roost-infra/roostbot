---
name: a-share-limit-up
description: "A-share limit-up tape: first-board, consecutive-board, strong and broken-board pools, the board ladder, and next-day follow-through. Triggers on 涨停复盘, 连板, 炸板率, 打板情绪, 涨停梯队, limit-up analysis."
---

# A-Share Limit-Up Tape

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

The pools (涨停池 / 跌停池 / 炸板池), the board ladder and the session's sentiment
counts are exactly what this deployment cannot fetch. Either the user supplies the
day's pool exports or the answer names that gap and stops; do not reconstruct counts
from memory or from index moves.

**Files this deployment does not ship.** This asset is the `SKILL.md` only. Where the
text below points at a `references/`, `scripts/`, `assets/` or `TROUBLESHOOTING.md`
file from the original skill pack, treat it as background you must reconstruct from
the rules stated here — not as a file you can open. If the user's workspace holds a
copy of the pack, read it there and say that is where it came from.


Read the A-share limit-up tape as participation data: how many boards, how high
the ladder, how many broke, and what happened to yesterday's boards today. The
output describes the tape; it does not tell anyone to chase a board.

Evidence rules: the `research-conventions` skill.

## What data the review needs

There is no `aktools` connector in this deployment (see Availability). The interface
names below are that pack's vocabulary for the pools this review runs on: with no
connector the table is a list of what to ask the user for, not calls to make.
Use `date=YYYYMMDD` on a supplied pool export.

| Need | Likely interface | Notes |
|---|---|---|
| 涨停池 | `stock_zt_pool_em` | columns include 连板数, 封板资金, 首次封板时间 |
| 昨日涨停今日表现 | `stock_zt_pool_previous_em` | follow-through, average %chg |
| 强势股池 | `stock_zt_pool_strong_em` | near-limit strength |
| 炸板池 | `stock_zt_pool_zbgc_em` | failed boards |
| 跌停池 | `stock_zt_pool_dtgc_em` | the other tail |
| 市场情绪 | `stock_market_activity_legu` | up/down count, 赚钱效应 |

An empty pool is not zero: if a supplied export has no rows for a pool, or the pool
was not supplied at all, write "unavailable" and say which of the two it was.

## Workflow

1. **Pools.** Pull the four pools for the session.
2. **Counts and rates.** Limit-ups, limit-downs, broken boards; 炸板率 =
   broken / (limit-ups + broken). Do the arithmetic in code, not by eye.
3. **Ladder.** Group limit-ups by 连板数. Report the tallest board, how many
   stocks are at each height, and the first-board count. A ladder that thins at
   the top is a different tape from one that fills in.
4. **Follow-through.** `stock_zt_pool_previous_em` gives yesterday's boards'
   performance today. Report the average, the share that stayed green, and the
   share that hit limit-down. This is the honesty check on yesterday's tape.
5. **Seal quality.** When the columns are present, look at 封板资金 relative to
   turnover and at 首次封板时间; a late, thin seal is weaker than an early,
   heavy one. If the columns are missing, say so and skip the claim.
6. **Output.**

```
As of: <date> close (source)
Pool counts: limit-up / limit-down / broken / strong
炸板率: x% (formula shown)
Ladder: height -> count; tallest; first-board count
Follow-through: yesterday's boards avg %chg, green share, limit-down share
Read: 3 bullets on breadth, ladder quality, follow-through
Caveats: missing columns, late publication, 20cm/10cm board mix
```

## Rules

- Separate 主板 10%, 创业板/科创板 20%, and ST 5% when comparing counts; a raw
  total mixes three different games.
- A high 炸板率 with a tall ladder is a late-cycle tape, not a strong one.
- No "打板" instructions, no entry prices, no "next limit-up" lists. This skill
  describes what happened; `trade-pitch` owns any position discussion.

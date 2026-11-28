---
name: market-watch
description: Keep intraday analysis anchored to live prices with get_quote and get_daily_prices, re-check a stale quote before stating it, and stamp every price that leaves the thread.
---

# Market Watch

Keep intraday analysis anchored to live prices. When a task turns on the
current price, a level check, an intraday move or "where is it trading now",
pull the quote and re-pull it when the analysis runs long — a number that was
true four minutes ago is a different number at the level.

The evidence labels, source tiers, staleness rules and the readiness posture:
this deployment's `research-conventions` skill. Read it before the first price
pull lands in a deliverable.

## When to use

Intraday or live-price analysis where the price may move while you work:
"is NVDA above 205 right now", "how's TSLA trading into the print", sizing a
level off the current quote. Skip it for purely historical or end-of-day work
where one snapshot is enough.

## The tools

- `get_quote(symbols=[…])` — snapshot quote(s): price, change, day range,
  volume, currency, and the quote's own as-of. Batch up to the tool's limit;
  `market="indexes"` for indices.
- `get_daily_prices(symbol=…)` — the bar series behind the chart, with `days`
  or an explicit `start_date` / `end_date` window. Use this for anything about
  a level, a range or a trend; use `get_quote` for "now".
- `get_market_overview()` — the index basket, for the tape the ticker sits in.

Both come from the server's `/api/v1/market-data/*` surface; the as-of they
carry is the truth about the price, not the clock on your last sentence.

## Workflow

1. **At the start of the task**, identify the ticker(s) central to the request
   and pull their quotes so every later sentence has a baseline.
2. **Pull once, then reason.** Do not re-quote on every step; carry the as-of
   with the number in your working notes.
3. **Before stating a price in a final answer**, compare the as-of you hold
   against now. If the session is open and the quote is more than about a
   minute old, make one `get_quote` call and use that. Outside the session, say
   which session close the figure is.
4. **Do not mix bars and quotes in one comparison.** A close from
   `get_daily_prices` and a live `get_quote` are two different things; label
   each.

## There is no ambient feed here

This deployment has **no** price-watch subscription, no streaming stamps pushed
into the conversation, and no price-triggered wakeup. Prices only arrive when
you call a tool, and a wakeup you schedule is time-based (`schedule_wakeup`
with an RFC 3339 `when`) — it will not fire on a level break. So:

- If the user asks to be told when a level breaks, say plainly that the watch
  would have to be re-checked at a stated time, then offer `schedule_wakeup` for
  that time and re-quote when it fires.
- Never describe an update cadence, a watch list, or freshness you did not
  cause by calling a tool.

## Reading rules

- The **newest quote you pulled** is the current price. Prefer it over any
  older number in the thread, including numbers in your own earlier
  statements.
- If the price moves materially mid-analysis, acknowledge it and adapt your
  read rather than silently carrying the older figure.
- A quote has an as-of; a bar has a session. When the two disagree, the newer
  one governs and you say so.

## When a price leaves this skill

A live price is only live in the thread. The moment it lands in a note, a
table, a cell or a file, it is a historical figure, and it carries two things
beside it: **the time it was retrieved** and **where it came from**
(`get_quote`, or the session close from `get_daily_prices`). A price written
into a deliverable without its retrieval time is stale the moment the file is
saved, and nothing on the page tells the reader that.

The same stamp travels with everything built on the price: market cap,
enterprise value, and every multiple.

**When the price contradicts a number already stated this session**, restate
it: give both figures with both timestamps, and say the later one governs. One
sentence does it — "we said 204.10 at 10:42; it is 207.60 as of 11:15, and the
level check below uses the later figure". Switching silently leaves the reader
unable to tell a correction from a typo, and carrying the older figure forward
is the failure this skill exists to prevent. Where the earlier figure already
went into a saved artifact, update the artifact and say what changed in the
message that delivers it.

## Mechanics to know

- Quotes are point-in-time samples, not a stream: two calls a second apart can
  legitimately differ, and the later one is the one you quote.
- Outside the trading session (and across holidays) a quote is the last close;
  label it that way instead of implying live.
- `get_daily_prices` windows are in trading days for `days`, and calendar dates
  for `start_date` / `end_date`; the last bar is the most recent completed
  session, which is not today's move.
- Indices need `market="indexes"` and are quoted by bare symbol (`GSPC`,
  `IXIC`, `DJI`), without a `^` prefix.

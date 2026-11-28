---
name: chart-annotation
description: Guidance for draw_chart_annotation and manage_chart_annotations. Covers choosing between similar variants, aligning times to bars, several charts in one turn, and where a price line or zone belongs.
---

# Chart Annotation Skill

## When to use

You want to call out a technical level, a pattern, or an event on a stock's
price chart. Drawing directly on the chart is almost always clearer than
describing it in prose. Reach for `draw_chart_annotation` whenever you would
otherwise say "look at the level around 205" or "notice the downtrend from
October to December".

The drawing lands on the user's **MarketView** chart when that page is open
for the same ticker and timeframe. Anywhere else it renders as a chart card
in the chat that opens the live chart beside the conversation — so annotate
freely whenever it helps, then mention the user can click the card to see it.

Both tools are always available; this guide is how to use them well:

- `draw_chart_annotation` — add a single annotation to a chart.
- `manage_chart_annotations` — list, remove, or clear annotations.

## Charts are identified by `SYMBOL:timeframe`

Every annotation belongs to a chart identified by its **ticker + timeframe**
(e.g. `NVDA:1day`) — that pair *is* the chart's id:

- Pass the same `symbol` + `timeframe` again to **add to / edit that same
  chart** (annotations accumulate on it).
- Use a **different ticker or timeframe** to start a **separate** chart — so
  you can draw several charts in one turn (e.g. `AAPL:1day` and `AAPL:1hour`,
  or `AAPL:1day` and `MSFT:1day`), each rendered as its own card.

Always pass the ticker the user is discussing. `timeframe` defaults to
`1day`; set it to match the interval the user is viewing (one of `1min`,
`5min`, `15min`, `30min`, `1hour`, `4hour`, `1day`). Annotations are scoped to
that one chart instance — a line drawn on `NVDA:1day` does **not** appear on
`NVDA:1hour`.

**Time format (any annotation with a `time` field).** Pass ISO 8601 datetimes
(e.g. `2024-11-14T00:00:00Z`) aligned to a bar on the chart — for daily bars,
midnight UTC of that day is safest. A time that doesn't land on a bar still
renders but may look offset. Applies to `trendline`, `marker`, `vertical_line`,
`text`, `event`, and `fib_retracement`.

## Get the bars before you anchor a time

`get_daily_prices` (`/api/v1/market-data/*` on the server side) returns the
bars for a ticker, most recent last, with `days` or an explicit
`start_date` / `end_date` window. Pull them before you place a `trendline`,
`marker`, `vertical_line` or `fib_retracement`:

- Anchors on a non-trading day (weekend, holiday) look shifted; align to a bar
  the response actually contains.
- `get_quote` is the snapshot for "where is it now"; `get_daily_prices` is what
  the chart is drawn from. Do not mix the two when quoting a level.

## Interactive chart vs. a rendered chart (deliverable)

There are two ways to show price information visually — pick by what the user
needs:

- **The annotation tools (interactive).** Annotations land on a live,
  pannable chart. Best when the user just wants to *see and explore* a level,
  pattern, or event themselves — quick, in-the-moment, nothing to hand off.
- **A rendered chart (deliverable).** A static image produced with
  `execute_code` (matplotlib) and embedded in a written deliverable. Best when
  the output is something the user keeps, shares or exports.

The two aren't exclusive: draw on the live chart for a quick look, render a
chart when it belongs in a written artifact, or do both.

---

## Picking the right variant

`draw_chart_annotation` takes an `annotation` object discriminated by its
`type` field.

### `price_line` — horizontal level

Use for anything flat on the y-axis: support, resistance, a target, a
stop, an analyst price target, a 52-week high.

```json
{
  "type": "price_line",
  "price": 205.0,
  "label": "Resistance 205",
  "style": "dashed"
}
```

`style` options: `solid`, `dashed`, `dotted`.

### `trendline` — two anchor points

Use to connect two `(time, price)` points on the chart: channel tops,
pattern boundaries, connecting highs/lows across dates.

```json
{
  "type": "trendline",
  "point1": {"time": "2024-10-16T00:00:00Z", "price": 145.2},
  "point2": {"time": "2024-12-20T00:00:00Z", "price": 138.7},
  "label": "Descending trend"
}
```

### `marker` — single-bar event

Use for a callout at one specific date: earnings beat, entry signal,
news event, grade change.

```json
{
  "type": "marker",
  "time": "2024-11-14T00:00:00Z",
  "shape": "arrowUp",
  "position": "belowBar",
  "text": "Earnings beat"
}
```

`shape` options: `arrowUp`, `arrowDown`, `circle`, `square`.
`position` options: `aboveBar`, `belowBar`, `inBar`.

### `vertical_line` — a moment in time

Use to mark a single date across the whole chart: an earnings date, a
split, an FOMC meeting, the start of a move.

```json
{
  "type": "vertical_line",
  "time": "2024-11-14T00:00:00Z",
  "label": "Earnings",
  "style": "dashed"
}
```

### `rectangle` — a zone

Use for supply/demand zones, consolidation ranges, or any box over a
region of the chart. `point1` and `point2` are two opposite corners (the
fill is translucent so candles stay visible).

```json
{
  "type": "rectangle",
  "point1": {"time": "2024-10-16T00:00:00Z", "price": 150.0},
  "point2": {"time": "2024-11-20T00:00:00Z", "price": 140.0},
  "label": "Demand zone"
}
```

### `text` — a free-floating label

Use for a callout that isn't tied to a marker or level. Anchored at a
`(time, price)` point.

```json
{
  "type": "text",
  "time": "2024-11-14T00:00:00Z",
  "price": 205.0,
  "text": "Breakout"
}
```

### `event` — news/event badge with detail

Use when a callout needs more than a one-line label: an earnings report, an
acquisition, an analyst upgrade, a product launch. Anchored at a `(time,
price)` point, it shows a short `title` badge on the chart; the `detail` (a
few sentences) is revealed on hover (desktop) or tap (mobile). Prefer this
over `marker`/`text` when you want to explain *why* the event matters.

```json
{
  "type": "event",
  "time": "2024-11-14T00:00:00Z",
  "price": 205.0,
  "title": "Q3 earnings beat",
  "detail": "Reported EPS of $1.40 vs $1.25 consensus and raised full-year guidance ~5%. Shares gapped up the next session on the print and the brighter outlook."
}
```

### `fib_retracement` — Fibonacci levels

Use to map retracement targets of a move. Pass the two ends of the swing
(e.g. swing low → swing high); standard levels (0, 0.236, 0.382, 0.5,
0.618, 0.786, 1.0) are drawn between them automatically.

```json
{
  "type": "fib_retracement",
  "point1": {"time": "2024-10-16T00:00:00Z", "price": 100.0},
  "point2": {"time": "2024-12-20T00:00:00Z", "price": 200.0},
  "label": "Oct–Dec move"
}
```

---

## Managing annotations

`manage_chart_annotations` covers `list` / `remove` / `clear_all`:

- `manage_chart_annotations(symbol="NVDA", action="list")` — see what's there.
- `manage_chart_annotations(symbol="NVDA", action="remove", ids=["ann_ab12…"])`
  — remove specific ones (get ids from `list`).
- `manage_chart_annotations(symbol="NVDA", action="clear_all")` — wipe
  everything agent-drawn for the symbol.

Rules the tool enforces:

- `remove` requires a non-empty `ids` list; an empty call is rejected.
- `clear_all` must not be given `ids`. Use `remove` for partial deletion.
- Existing chart primitives the user set up themselves (52W high, analyst
  target lines, earnings markers) are **not** managed by these tools and are
  never touched by `clear_all`.

---

## Tips

- **Short labels.** Chart space is tight — aim for a few words
  ("Resistance 205", "Entry", not "Strong resistance level we should
  watch"). Put the reasoning in the chat message, not the label.
- **One annotation per tool call.** If you want three levels, call
  `draw_chart_annotation` three times.
- **Clean up stale work.** If you drew provisional levels and the
  conversation moved on, offer to `clear_all` before drawing a fresh set.
- **No need to flag your drawings.** Agent-drawn items render with a subtle
  dashed style, so the user can already tell them apart from their own — you
  don't have to call out which annotations you added.
- **A drawing is not a rating.** An annotation shows where a level is; it does
  not replace the sentence that says what you think about it.

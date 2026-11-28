---
name: earnings-preview
description: "Pre-print setup for a company about to report: the expectation bar, EPS-quality watch, call questions, scenarios and the reaction framework. Triggers on earnings preview, what to watch for [company] earnings, pre-earnings setup, preview Q[N]."
---

# Earnings Preview

Everything in this note locates the stock against one object: the **bar**, the
level of results the market is already positioned for. Consensus is one input to
the bar, not the bar itself. The preview says where the bar sits, what could
clear or miss it, what to listen for on the call, and what the reaction is
likely to be if the print lands each way.

After the print, route to `earnings-analysis`.

Read `research-conventions` before the first figure: evidence labels, absence
vocabulary and the readiness posture all come from there.

## What this deployment can source — read this first

Available: **prices** (`get_quote`, `get_daily_prices`, `get_market_overview`,
served by `/api/v1/market-data/*`), **the workspace**, **the knowledge base**,
and **Python**.

Not available: consensus estimates, whisper numbers, options chains, filings,
transcripts, short interest, borrow, economic calendars, news search.

That means the two halves of a preview arrive differently:

- **The setup and the reaction framework** are fully sourceable here. Price
  into the print, the event window, the last four quarters of reaction, the
  levels that matter, the scenario ladder — all from bars and quotes.
- **The bar itself** (consensus, whisper, company guide) is not sourceable
  unless the user supplies it. It arrives as `not provided` with a named gap, or
  from material the user pasted into the thread or the workspace.

Never invent a consensus number, a whisper, or an implied move. A preview whose
bar is a labelled gap is a usable preview; one whose bar is fabricated is a trap
for everyone downstream.

## Route

The full preview is the default. A short version is produced only when the user
asks for one, and it is rebuilt at the lower depth rather than truncated: the
freeze time, the source posture, the bar rows, the top two debates, the must-watch
call questions and the missing-evidence block all survive the rebuild.

**Missing inputs never shorten the note.** A section whose input is unavailable
keeps its heading and carries a labelled gap saying what is missing and what would
supply it.

## Correctness rules

Every number follows the shared market-data rules: fiscal periods taken verbatim
from the source, one base date for comparative returns, shown arithmetic, rate
changes in basis points, the margin the business is actually run on, and the
retrieval time on every price.

Preview-specific, on top of those:

- **Freeze the clock.** Record one as-of moment for the whole set of
  time-sensitive inputs. State it at the top of the note. An input with no as-of
  is a gap, not an estimate.
- Suppress a percent change when the denominator is zero, negative or
  definitionally unstable, and show the absolute delta instead.
- Mark a year-over-year comparison non-comparable when the company changed the
  metric's definition and published no restated bridge.

## Step 1: Freeze the clock and map the period

Pull the setup with the tools we have: `get_quote` for the current price and its
as-of, `get_daily_prices` for the price history and the event window,
`get_market_overview` for the tape the name sits in. Take whatever the user
supplied (a prior release, a guide, a consensus screen) and label it.

Pin the **period map** once and reuse it everywhere: the preview quarter, the
prior quarter, the year-ago quarter and the two-years-ago quarter. Every table,
chart and scenario uses those same four labels. Ask the user only when the
preview quarter is genuinely ambiguous, for example when a company reports two
quarters inside one month.

**Complete when** the four period labels are written down, the freeze-time as-of
is recorded, and the earnings date is confirmed from the user or the company
rather than inferred.

## Step 2: Build the expectation bar

Five expectation sources, kept separate because they say different things.
Collapsing them is how a preview ends up measuring the print against the wrong
number.

| Source | What it is | Where it comes from here |
|---|---|---|
| Company guide | the range management put in force, with its date and venue | provided material only; `not provided` otherwise |
| Published consensus | the mean estimate and analyst count, with vintage | provided material only; the vintage is the retrieval time when the paste carries none |
| Whisper | the buy-side number, when genuinely sourced | provided material only |
| Our base | what we expect, built from the drivers | our own work, labelled `model-derived` |
| Last-reported baseline | the operating run-rate printed last quarter | provided material only |

Close the table with one sentence stating where the bar sits and why: which of
the five the stock is trading against, and how far the others sit from it. When
the bar is a gap, that sentence names the gap and what would fill it.

**Whisper rules.** A whisper is never blended into consensus without showing the
bridge. With strong support, carry it as a value with provenance and a
confidence label. With weak support, convert it to qualitative setup language
rather than a number. With no whisper at all, either derive an implied whisper
from the guide midpoint plus this management's beat history and label it
analyst-derived, or write `not provided` and leave the row empty.

**Complete when** all five rows are filled or carry an absence reason, and the
bar sentence states the selected bar's value, source, vintage and basis,
labelled `judgement` wherever competing bars are in play.

## Step 3: Watch the EPS quality before the print

Headline EPS is a bad proxy for recurring earnings more often than a preview
assumes, and the items that break it are knowable in advance.

| Item | Why it distorts | Pre-print risk | What resolves it after the print | Model line it hits |
|---|---|---|---|---|
| Effective tax rate | one-off jurisdictions, discrete items | | | |
| Diluted share count | buyback timing, issuance, converts | | | |
| Below-the-line / mark-to-market | not operating | | | |
| FX translation and remeasurement | non-cash swing | | | |
| Disposals, impairments, restructuring, litigation | non-recurring | | | |

Then check the basis: does the published consensus measure the same thing the
company reports? Where it does not, say so, and say which figure the bar
actually rests on. The real bar is often revenue, operating income, segment
profit or free cash flow rather than EPS.

**Complete when** each screened item carries a pre-print risk, and the note
states whether the consensus and company bases match (or that the basis is
unknown).

## Step 4: Bridge the guide to an implied bar

A guide is a starting point, not an expectation. Convert it using this
management's own record:

- Beat frequency over the last eight quarters, against its own guide, per metric.
- Typical beat size, in currency for level metrics and basis points for rate
  metrics.
- Whether the conservatism is steady, widening or fading, and what changed if it
  moved.
- The limits behind those statistics: sample size, and whether the management
  team or the guidance policy changed inside it.

**Complete when** the implied bar is stated as a number or range with the beat
history that produced it, and the sample limits are named. With no guide in hand,
this step ships as a labelled gap rather than a guess.

## Step 5: Choose the metrics that decide the quarter

Financial: revenue in total and by segment, EPS, gross and operating margin, free
cash flow, and forward guidance against consensus. Rank them by which one moves
the stock, not by which one leads the P&L.

Operational, by sector, as the default pack: software and internet (ARR, net
revenue retention, RPO, customer count), retail (comparable-store sales, traffic,
basket, inventory), industrials (backlog, book-to-bill, price against volume),
financials (net interest margin, credit quality, loan growth, fee income),
healthcare (scripts, patient volumes, pipeline events), energy and materials
(volumes, realised price, unit cost).

**Selection rule.** The issuer's own disclosure model beats the generic pack. Use
the metrics this company guides on and gets asked about, and where an important
sector metric is not disclosed, list it as a data request rather than dropping it
silently.

Flag as material: a gap between guide, consensus and whisper wider than the
sector norm; a metric breaking its trailing four-quarter slope; growth
decelerating or margin compressing past a stated basis-point threshold.

**Complete when** the metric list is ranked, each entry carries the expectation it
will be measured against, and undisclosed metrics appear as data requests.

## Step 6: Read through from everyone who already reported

| Name | Relationship | What they reported | Why it matters here | Read-through | Confidence |
|---|---|---|---|---|---|

Cover competitors, suppliers, customers and sector bellwethers that have printed,
using the user's material and the price reaction each one had. A read-through with
no named transmission channel is a coincidence, not a signal, so state the channel
or drop the row.

**Complete when** every row names the channel and carries a confidence label, and
the table says which read-throughs are already in the price.

## Step 7: Scenarios and the reaction framework

Three scenarios against the bar, not against last year:

| Scenario | Revenue | EPS | Key driver | Management tell | Falsifier | Likely reaction |
|---|---|---|---|---|---|---|
| Bull | | | | | | |
| Base | | | | | | |
| Bear | | | | | | |

Calibrate the reaction column on history rather than intuition — pull
`get_daily_prices` around each of the last four prints and measure the next-day
move, then say what drove it and whether it continued or reversed:

| Quarter | Result against the bar | Next-day move | What drove the move | Continued or reversed |
|---|---|---|---|---|

Then state what is already priced, and the two asymmetries that matter: what would
make a weak print buyable, and what would make a strong print fadeable.

**Implied move.** This deployment has no options data, so an options-implied move
is `not provided` unless the user supplies the chain. Do not estimate one from
volatility you do not have; a labelled gap is the correct output. Where the user
does supply an expiry and a straddle, state the expiry beside the figure and
relabel it as expiry-tenor context when the expiry sits well past the print.

**Complete when** each scenario names its driver and its falsifier, the reaction
column is grounded in the historical table, and the implied-move row carries
either its expiry or `not provided`.

## Step 8: Write the call questions

Three or four **must-watch** items, ranked, and nothing else at the top. A list of
eight equally weighted questions is not a plan. Everything else goes into an
overflow bank below them.

Each must-watch question carries four things:

1. Why it matters, in one clause tied to the bar or a thesis pillar.
2. The answer that validates the view.
3. The answer that breaks it.
4. The specific phrases to listen for, including the hedges that signal an answer
   is being avoided.

Any material open item from the material in hand becomes a question here rather
than a standalone news bullet. The overflow bank holds the sector add-ons and
second-tier items, and can run to eight or so.

**Complete when** the must-watch list is three or four items, each ranked with all
four parts, and every open item is either a question or explicitly closed.

## Step 9: Assemble and deliver

Write to `<task>/[Company]_Q[X]_[Year]_Earnings_Preview.md` with `write_file`, then
`publish_artifact`. Sections, in order:

1. Company, quarter, earnings date, freeze-time as-of, readiness posture.
2. The expectation bar table and the bar sentence.
3. Metrics to watch, ranked, with the materiality flags.
4. EPS-quality watch and the guidance-credibility bridge.
5. Peer and macro read-throughs.
6. Scenarios, historical reactions, what is priced.
7. Must-watch call questions, then the overflow bank.
8. Trading setup: recent performance, levels that matter, and the implied move
   row with its gap or tenor caveat.
9. Missing evidence.
10. Position action.

**Salience first.** When a growth rate, an acceleration, a surprise percentage or
a guide delta is what moves the stock, that is the headline number and the
absolute figure is the supporting detail. Trend charts pick the margin the business
is actually run on rather than defaulting to net margin, and the note says which
one and why.

**Missing evidence block.** Close with the exact refreshes required before taking
event risk: each missing input, the source that supplies it, and the conclusion it
currently blocks.

**Position action.** One verb from the closed vocabulary in `research-conventions`,
gated by the inputs actually in hand. Without a sourced implied move, positioning
context and adequate consensus or guide evidence, the note delivers a setup and a
reaction framework rather than a trade-ready instruction, and says which input is
missing.

## Pre-delivery checks

- [ ] Period map explicit, and the same four labels used in every table and chart.
- [ ] Freeze-time as-of stated, and every time-sensitive figure inside its
      freshness threshold or marked aging.
- [ ] Every bar number carries source, as-of, unit and definition, or an absence word.
- [ ] Guidance, consensus and whisper appear as separate rows, never blended.
- [ ] EPS-quality section present whenever EPS is the bar, with the consensus-basis
      check stated.
- [ ] Rate figures in basis points, level figures in percent or currency, no percent
      on an unstable denominator.
- [ ] Chart axes agree with the units in the adjacent table.
- [ ] Each scenario states its driver and its falsifier.
- [ ] Implied move either carries its expiry or is labelled `not provided`.
- [ ] Must-watch questions capped at four and ranked.
- [ ] Missing-evidence block present, even when empty, and every gap labelled rather
      than dropped.
- [ ] Readiness posture stated, naming the input holding it back when it is below
      `decision-grade`.

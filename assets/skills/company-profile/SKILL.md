---
name: company-profile
description: "One-page company profile: overview, business and positioning, financial summary and price chart, plus the compact profile paragraph for a memo or a chat reply. Triggers on one-page profile, tear sheet, company snapshot, profile slide, quick profile of [company]."
---

# Company Profile

A single page that answers "what is this company" for a reader with thirty
seconds. Four quadrants, all four full: overview, business and positioning,
financial summary, and price or key facts. It is the front page of a pitch book
and the first page of a diligence pack, and it is the one page allowed to be a
document, because nobody presents from it — they read it off the page.

Read `research-conventions` before the first deliverable: evidence labels,
absence vocabulary and the readiness posture all come from there.

## What this deployment can source

Available: **prices** (`get_quote`, `get_daily_prices`, `get_market_overview`,
served by `/api/v1/market-data/*`), **the workspace** (`read_file`, `list_dir`,
`write_file`), **the knowledge base**, and **Python** (`execute_code`, with
matplotlib for the chart).

Not available: filings, fundamentals statements, consensus, valuation ratios,
share count and float, insider and institutional holdings, executive rosters,
news search.

So the two live quadrants here are **price** and **what the user or the desk
already knows**. A fundamentals table whose numbers were never supplied is four
`not provided` cells, not four plausible ones. If the user asks for a full
four-quadrant profile with nothing supplied, deliver the price and overview
quadrants, and put the rest in a named evidence-gap block that says what to
paste. That is a good profile; an invented one is a liability.

## Scope

The profile is a **baseline**: what is true about this company, sourced, on one
page. It is not a recommendation, and it holds no view. The moment the work turns
into a thesis, a scenario set, a valuation argument or a call on the stock, it has
stopped being a profile: finish the baseline, then hand off and say so.
`earnings-preview` owns the setup into a print, `earnings-analysis` owns the
post-print work, `3-statements` owns the model.

## Workflow

### 1. Scope it before researching

Confirm the entity first: the exact issuer (a similarly named parent, subsidiary
or unrelated company is the classic wrong answer), the listing line (ticker and
exchange, and which share class where more than one trades), and the fiscal year
end. Everything downstream carries this, and a profile of the wrong listing line
is wrong in every quadrant at once.

Then ask only about the forks the research cannot settle:

- **Format.** One page, recommended, or a one-pager plus two or three
  elaboration sections.
- **Reader.** Long-only (durability, capital allocation), hedge fund
  (positioning, float, days to exit), coverage starter (what a new analyst needs
  first), index constituent (weight, passive ownership, flow), diligence
  (counterparty, contracts, liquidity). Offer the two that are plausible with a
  recommendation first, and start on the recommendation when no answer comes
  back, disclosing it as a default.

Asking after the research is doing the research twice.

### 2. Pull the data

| Need | Source here |
|---|---|
| Current price, change, day range, volume, as-of | `get_quote` |
| One year of daily closes for the chart | `get_daily_prices` (days, or a date window) |
| Index and sector tape | `get_market_overview` |
| Business description, segments, mix | the user's material, or a knowledge-base note via `search_knowledge_base` / `read_knowledge_note` |
| Revenue, EBITDA, margins, EPS, FCF | provided material only; `not provided` otherwise |
| Market cap, EV, EV/EBITDA, P/E | computable **only** from a supplied share count and statements; otherwise `not provided` |
| Float, short interest, holders, executives | provided material only |

Normalise before writing anything down: one currency, one scale (`$mm` or
`$bn`, never mixed on one page), one fiscal-year convention, and every figure
labelled `A` for actual or `E` for estimate. Mark unaudited, preliminary,
pro-forma, adjusted and company-defined figures as such in the bullet itself.

**Provenance travels with every metric**, even though the page shows only the
number. Keep period, units, source and confidence beside each figure while
researching: the page prints the number, the source line prints the tools and
documents behind it, and the outline you show the user carries all four so a
wrong figure is traceable in seconds rather than re-pulled.

**Flag a conflict rather than picking silently.** Two sources disagreeing on
revenue, debt, share count or market cap; a vendor figure differing from the
material; a newer document superseding an earlier one. Take the higher tier, say
which figure you used, and keep the other visible.

### 3. Outline before you build

Write the four quadrants out as plain text with the real numbers already in
place. No placeholders: a bullet you cannot fill is a bullet the page does not
get. Show the outline and the accent colour, then build.

### 4. Build, render, look, shrink

The deliverable is Markdown with an embedded chart (the chart file lives beside
it and `publish_artifact` renders the page as a card):

1. `execute_code` (matplotlib) writes `<ticker>/price_1y.png` from the bars
   `get_daily_prices` returned — the axis range comes from the data, never from
   a typed bound, and the y-axis is **never zero-based** for a price line.
2. `write_file` writes the one-pager as Markdown with four quadrants, the image
   referenced relatively, and the source line at the bottom.
3. Check the page the way a reader will: every bullet fits one line at the
   chosen width, no quadrant is visibly lighter than its neighbour, the table
   has no row crossing the source line.
4. When something overflows, cut the least surprising fact before you cut
   quality: combine related facts, shorten the bullet, then drop one. The last
   resort is trimming the font, and there is no smaller font in Markdown — so
   the budget wins.

## Layout

Four sections, in this order, each filled:

| Section | Content | Target |
|---|---|---|
| 1 Company Overview | HQ, founded, employees, CEO and CFO, exchange and ticker, market cap, industry, one defining statistic | 6 to 8 bullets |
| 2 Business and Positioning | revenue drivers, product or segment mix with percentages, market share, the moat in one clause, customer count or concentration, geographic mix | 6 to 8 bullets |
| 3 Financial Summary | Revenue, growth, EBITDA, EBITDA margin, EPS, FCF over three columns (FY-1A, FY0A, FY+1E) | a table of header plus 6 rows, **or** a chart, never both |
| 4 Price or Key Facts | one year of daily closes with the as-of; for a private company, holders, funding history, recent developments | a chart, or 5 to 7 bullets |

**Density budget.** Each bullet is one line: roughly 70 characters. A bullet over
that takes two lines and costs the quadrant a fact. Each body holds 7 to 8
one-line bullets. Write to that budget: pack facts, never pad them.

- Combine related facts: `HQ Austin, TX; founded 2003; 14,200 employees` is one
  bullet, not three.
- Always carry the number: `$4.0bn revenue` beats `large revenue`, and `+28% y/y`
  beats `growing fast`.
- Add the comparison that makes the number mean something: `EBITDA margin 25.4%
  (peer median 18%)`.
- Bold the lead term so the quadrant scans as a list of labels.

**Never silently omitted.** These are either on the page with their as-of, or
named in the evidence gaps: market cap, float, average daily volume, index
membership, top holders, short interest, analyst coverage count, and the
consensus setup. A missing one of these changes what a reader can do with the
page, so its absence is information.

**Evidence gaps.** One compact block, never a table of empty fields. Each gap
names what is missing and, where it is not obvious, what would supply it. A gap
that costs the reader a decision is worth a bullet more than the least
surprising fact on the page.

## Content rules

**Every adjective carries its number.** `Best-in-class margins` becomes `EBITDA
margin 25.4% (peer median 18%)`; `dominant` becomes `41% share, next largest
17%`; `high quality` becomes the metric that makes it so. Where the number does
not exist, the claim does not go on the page.

**Title the valuation block by what the evidence supports.** With only a price
and derived figures behind it, the heading is `Valuation Context` or `Price
Context`, and it stays that way until forward estimates, peer evidence or an
explicit statement of market expectations is actually sourced. A heading
promising a forward debate the sourcing cannot carry is the one place a factual
page can mislead without printing a single wrong number.

**Contain a live event.** A pending transaction, a rumour, an activist position
or a regulatory action that is material but is not what the user asked about goes
in exactly three places: one line in the read, the catalyst or risk bullet, and
the evidence gap for whatever primary document is still missing. It does not get
threaded through every section, which is how one unresolved event takes over a
page that was asked to describe a company.

## Private companies

Quadrant 4 has no share price, so it becomes holders and history: top five
holders with percentages, funding rounds with dates and amounts, and the two or
three developments from the last ninety days a reader would ask about, all from
the material supplied. The source line names where each came from, and the kicker
says which figures are estimates.

## Compact profile

When the profile has to sit inside a memo, a note or a chat message rather than on
its own page, compress it to one paragraph in a fixed order: what the company does
and how it makes money, scale (revenue, growth, margin) with the period, the
balance-sheet and positioning facts that bear on the reader's decision, the price
context with its as-of, and the one thing that would change the picture. Two
hundred words or fewer, every number carrying its period and source, and the same
never-silently-omit list applies: what is not sourced is named in the last
sentence.

## Checklist

- [ ] Scope settled before research started, with any default taken named in the
      delivery message.
- [ ] All four quadrants at their target density, none visibly lighter than its
      neighbour, or a named gap where the input does not exist.
- [ ] Every bullet fits one line.
- [ ] Quadrant 3 is a table or a chart, not both.
- [ ] One currency and one scale throughout, every figure labelled A or E.
- [ ] Price chart y-axis not zero-based, as-of printed under it.
- [ ] Source line names the tools behind the numbers and the as-of date.
- [ ] Entity confirmed: issuer, ticker, exchange, share class, fiscal year end.
- [ ] Every metric traceable to period, units, source and confidence.
- [ ] No thesis, no recommendation, no scenario: the page states what is, and the
      handoff names who owns the rest.
- [ ] One posture, stated once near the top, read from the ladder in
      `research-conventions`.

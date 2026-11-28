---
name: earnings-analysis
description: "Post-print earnings update for a covered name: beat/miss decomposition, EPS quality, call debate map, estimate revisions and thesis impact. Triggers on earnings update, post-earnings report, analyze quarterly results, Q[N] update, what management said on the call."
---

# Earnings Update

A post-print report on a company already under coverage: what changed this
quarter, whether the change recurs, what it does to estimates, and what it does
to the thesis. Written for a reader who already knows the company.

Route elsewhere when the request is a pre-print setup (`earnings-preview`), a
same-morning reaction blurb (`morning-note`), or a baseline description
(`company-profile`).

Read `research-conventions` before the first figure: evidence labels, absence
vocabulary, the priced-in test and the readiness posture all come from there.

## What this deployment can and cannot source

Available: price data (`get_quote`, `get_daily_prices`, `get_market_overview`),
the workspace (`read_file`, `list_dir`, `write_file`), the knowledge base
(`search_knowledge_base`, `read_knowledge_note`, `write_knowledge_note`) and
Python (`execute_code`).

Not available: filings, transcripts, press releases, consensus estimates. **This
is the constraint that shapes the whole deliverable.** A post-print note here is
built from the materials the user supplies — a press release, the deck, a
transcript, a workbook, or a knowledge-base note — plus the price reaction, which
we can source ourselves.

So phase 1 is not "search for the release", it is "establish what the user has
given us, and label everything else as a gap". Do not reconstruct reported
figures from memory. If the user asks for a post-print report with no materials,
the deliverable is the framework plus a titled `not provided` block naming
exactly what to paste.

## Output modes

| Mode | Fires when | Contract |
|---|---|---|
| Deep dive | the default | every phase present, material handling as below |
| One-pager | the user asks for a one-pager, quick take or flash note | one page: decision box, beat/miss table, EPS-quality verdict, debate map, changed estimate lines old against new |
| Debate map alone | the whole ask is the call or the Q&A | the Q&A map and the debate map, each side carrying a falsifier tied to a dated catalyst |

A shorter mode is rebuilt at that depth, not truncated. **Missing inputs never
shorten the note**: a missing input keeps its heading and carries a labelled
gap saying what is missing and what would supply it. A short note reads as a
thin setup; a full note with three labelled gaps reads as the truth.

## The evidence contract

- Every user-facing number and every quote carries a **findable** citation: the
  document plus a pointer that puts a reader on the figure in under thirty
  seconds (page plus table, page plus section, slide number, or transcript line
  range with the speaker). The document name alone is not a citation.
- Guidance that lives only in call commentary and in no filed document is
  labelled **call-only guidance** wherever it appears.
- Every non-GAAP figure appears with its closest GAAP comparable and the
  reconciliation that bridges them, or carries `not provided`.
- Consensus names the estimate set and its as-of, or states that the as-of is
  unavailable. In this deployment consensus is usually `not provided`; say so
  instead of inventing a bar.
- Absence is one of four words, never a blank: `not guided`, `not disclosed`,
  `not provided`, `source not found`.
- The delivered document is self-contained: a reader holding only it can follow
  every number without opening the model.

## The run

Five phases. Each ends on its stated criterion.

### Phase 1: Freshness gate

The wrong quarter is the most expensive mistake this skill can make.

Write down today's date. Establish the reporting period from the material in
hand, verbatim (FY vs calendar, fiscal-quarter numbering), and the release date.
Check every artifact names the same period. If the material's date is older than
the latest quarter you would expect, say so and ask before writing: a note on the
wrong quarter is worse than no note.

**Complete when** today's date, the release date and the material's as-of are
written down, every artifact names the same fiscal period, and any
period ambiguity is stated rather than assumed.

### Phase 2: Extraction and beat/miss

Pull reported results, the pre-print comparison (consensus or the company's own
guide) and our prior estimates into one table, then decompose the variance by
segment, geography, product and channel where the material supports it.

**Complete when** every headline metric has reported, expected and variance side
by side; each cell carries a findable citation or an absence word; rate variances
are in basis points; and reported and constant-currency figures sit in separate
columns.

### Phase 3: Quality and drivers

The analytical core: the EPS-quality screen, the two or three load-bearing
drivers, the cash-quality check, the guidance read, the call Q&A map and the
debate map.

EPS-quality screen — for each item, say whether it distorts recurring earnings
and what would resolve it: effective tax rate against the guided or trailing
rate, diluted share count (buyback timing, issuance, convertible dilution),
below-the-line and mark-to-market items, FX translation and remeasurement,
disposals, impairments, restructuring and litigation, stock-based compensation.

**Complete when** the screen has either produced a recurring-EPS bridge or
recorded "no material trigger identified"; two or three drivers are named with
what moved, why, and what it does to forward expectations; the cash-quality
module reconciles earnings to cash; and the debate map carries a falsifier on
each side tied to a dated catalyst.

### Phase 4: Estimates, valuation and the model update

Revise forward estimates, restate or move the price target, and present the
model update as a packet of changed lines unless the user supplied a workbook
and asked for it to be edited. Where a three-statement model is the deliverable,
`3-statements` owns the build and this phase feeds it the changed drivers.

**Complete when** every changed line shows old, new and a one-clause reason; the
price target is explicitly changed or explicitly maintained with its reason; and
the update mode (packet or apply) is stated in the delivery message.

### Phase 5: Reaction, charts and gates

The price reaction is the one thing this deployment sources itself: pull
`get_daily_prices` around the release and state the move with its window and
its as-of. Charts, when they help, are rendered with `execute_code`
(matplotlib) and embedded or published beside the document.

**Complete when** the reaction is sourced with as-of, the hard-fail list below
is clean, and one posture from `research-conventions` is stated near the top.

## Length budget (deep dive)

| Dimension | Target |
|---|---|
| Pages | 4 to 8 |
| Words | 1,500 to 3,500 |
| Summary tables | 1 to 3, never a full P&L |
| Charts | 0 to 6, and only where the shape of the change is the point |

## Deliverable

`[Company]_Q[X]_[Year]_Earnings_Update.md` in the workspace, written with
`write_file` and published with `publish_artifact`. Charts (if any) live beside
it as `.png` files and are referenced from the document.

## Hard fails

- A number with no citation and no absence word.
- A consensus figure presented without an estimate set and as-of.
- A non-GAAP figure without its GAAP comparable.
- Guidance from call commentary presented as filed.
- A quarter or period label that disagrees with another table in the document.
- A posture that reads `decision-grade` while a load-bearing figure is a gap.

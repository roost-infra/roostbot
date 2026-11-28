---
name: research-conventions
description: The evidence, judgement and market-data rules every research deliverable follows. Read before the first deliverable of a research task, when a number has no source, when two sources disagree, when a figure may be stale, or before any valuation, thesis or recommendation.
---

# Research Conventions

The shared layer beneath the other research skills. Each skill says what to
build; this one says what a figure has to carry, how far the evidence lets the
language go, and how periods, windows and returns are computed. It is
self-contained on purpose: the rules a deliverable is judged against live here,
not in a file you have to go find.

## 1. Evidence labels

Every user-facing number carries a label from this closed set, plus where it
came from and the moment it describes:

| Label | Means |
|---|---|
| `reported` | the company filed or printed it; a document exists |
| `company claim` | the company says it about itself (guidance, deck, call commentary); name the venue |
| `street estimate` | a consensus or analyst figure; carry the estimate set and its vintage, or say the vintage is unavailable |
| `model-derived` | our own arithmetic or forecast; say what it was derived from |
| `judgement` | our opinion; must be visibly separable from the four above |
| `needs-source` | searched and unresolved; the figure does not ship as a fact |

Rules that follow from it:

- **A number with no source is not a number.** Print the source beside it, or
  label it `needs-source` and say what would settle it.
- **Fact and view never share a sentence.** What happened carries its source;
  the take carries `judgement`.
- **Absence is one of four words, never a blank and never a bare n/a**:
  `not guided` (the company declined to guide it), `not disclosed` (it does not
  publish it), `not provided` (it exists but is absent from the materials in
  hand), `source not found` (searched and unresolved, the `needs-source`
  label).
- **Non-GAAP pairs with GAAP.** Every adjusted figure appears with its closest
  reported comparable and the reconciliation that bridges them, or carries
  `not provided`.
- **A rate is stated in basis points, a level in currency or percent**, and a
  percent is suppressed when the denominator is zero, negative or definitionally
  unstable — show the absolute delta instead.
- **Staleness is per data type.** Prices: seconds to minutes while the session
  is open (`get_quote` is the authority). Daily bars: the session they close.
  Filings: the period they report. Anything older carries its as-of and the word
  `aging`.
- **Two sources disagreeing is a finding, not a nuisance.** Take the higher
  tier, say which figure you used and why, and keep the other one visible.

Source tiers, highest first: filed documents (10-K/10-Q/8-K) → the company's own
press release, deck and remarks → a transcript (narrative support, never the
source for a filed number) → a data vendor → a news report → model memory.
Anything at the last tier is `model-derived` at best, and must be checked before
it is presented as a fact.

## 2. What the available tools can and cannot source

This deployment has price data and the workspace, and no filing, consensus,
options or news feed:

- **Prices**: `get_quote`, `get_daily_prices`, `get_market_overview` — served
  by `/api/v1/market-data/*`. Real numbers, timestamped, quotable with their
  as-of.
- **The workspace and its knowledge base**: `list_dir`, `read_file`,
  `search_knowledge_base`, `list_knowledge_notes`, `read_knowledge_note`,
  `write_knowledge_note`. Anything the user supplied, or a note from an earlier
  session, is evidence once it is labelled. It is not a filing.
- **Computation**: `execute_code` (Python) and `run_command`. Derived figures
  are `model-derived`.
- **Not available**: web search, filings, consensus estimates, options chains,
  short interest, transcripts, calendars. When a deliverable needs one of these,
  it carries a labelled gap naming the input and what would supply it. Do not
  invent a consensus number, and do not present model memory as a source.

**Never fabricate a headline.** With no news feed, "what happened overnight" can
only be answered from material the user provided, from a knowledge-base note, or
from price action you actually pulled. If it is none of those, the answer is
`not provided` plus what to paste in.

## 3. The judgment layer

**Priced in, or needs proof.** Every item that moved a price splits one of two
ways, and the split is the value a note adds over a headline feed:

- **Priced in**: the move *and* the estimate revisions both already carry the
  effect. The note says which move and which revisions.
- **Needs proof**: anything short of both. The note names the print or the date
  that would put the claim in the numbers.

**Name the channel or hold the claim.** An impact claim runs from the event,
through a named transmission channel, to a specific line item. "Tariffs are a
headwind for the group" names no channel and does not ship. "A tariff on
imported cells lands in module cost of goods sold, and the two names importing
most of their supply carry it in gross margin from the September quarter" does.
When the channel cannot be named, ship an observation with no implication.

**Action vocabulary** — one verb, from this closed set, and no adverbs doing the
work of a number: `buy`, `add`, `hold`, `trim`, `sell`, `avoid`, `no view`. With
a published rating, put the rating word beside it (`maintain`, `upgrade`,
`downgrade`). Always say what would change it.

**Calibration.** "Cheap" needs the multiple and its comparison; "risky" needs
the exposure and its size; "beat" needs the bar it beat. Where the number does
not exist, the adjective does not ship.

## 4. Periods, windows and market-data mechanics

- **Period labels come from the source**, verbatim, and one label is used in
  every table, chart and sentence. FY vs calendar, fiscal-quarter numbering and
  52/53-week years are the usual drift points.
- **One base date for comparative returns.** Every return in a document is
  measured to the same as-of, stated once.
- **LTM is per company**: the trailing four reported quarters as that company
  reports them, not the last four calendar quarters.
- **NTM is four quarterly estimates**, not "next year".
- **Show the arithmetic for any computed figure** (`$4.0bn / 12.4x = $49.6bn`,
  or the formula in the script that produced it).
- **Rate against level changes**: a margin move is basis points, a revenue move
  is percent, a level move is currency. A "10% improvement in margin" from 8% to
  8.8% is 80bp and says so.
- **Margin selection**: name the margin the business is actually run on
  (operating, adjusted operating, EBITDA, contribution or free cash flow) rather
  than defaulting to net margin, and keep the same one across periods.
- **One currency, one scale** (`$mm` or `$bn`, never mixed), stated in the header.

## 5. Readiness posture

Every deliverable states **one** posture, once, near the top, in the reader's
language. Posture is about inputs, not conviction: a high-conviction view
resting on stale inputs is not decision-grade.

| Posture | Holds when | Forced down by |
|---|---|---|
| `decision-grade` | every load-bearing figure is sourced and inside its freshness threshold, and the inputs the recommended action needs are in hand | one load-bearing figure that is stale, unsourced or contested |
| `review-ready` | the analysis is complete and sourced, and one check or one input is still open | an unresolved conflict on a load-bearing claim, or a check that fails |
| `screen-grade` | coverage or depth is deliberately thin and the artifact says so | a headline conclusion that outruns the coverage behind it |
| `not-ready` | a load-bearing claim is unsupported, stale or contested with nothing settling it | already the floor for a claim problem; state what would lift it |
| `blocked` | an input cannot be obtained at all | already the floor; name the missing input and what would unblock it |

A posture below `decision-grade` names the specific figure or input responsible,
so the reader can decide whether it matters to them. Posture is read from this
table against the current input state, never stepped up or down from a previous
value: when an input changes state, re-read the rows.

## 6. Intake

Ask only what the research cannot answer for itself, and ask before starting,
not after:

- Which entity, listing line and fiscal year (a similarly named parent or a
  second share class is the classic wrong answer);
- Whether the deliverable is a note, a table, a model or a chat answer;
- What the reader is going to do with it, when that changes what is worth
  sourcing.

Offer the two options that are actually plausible with a recommendation first,
and when no answer comes back, start on the recommendation and disclose it as a
default in the delivery message.

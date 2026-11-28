---
name: morning-note
description: "Daily research briefing on what moved overnight, pre-market and opening moves, and the day ahead. Triggers on morning note, morning meeting, what happened overnight, morning call prep, daily note, trade idea for the open."
---

# Morning Note

One page, read in two minutes, with a view in it. A note that summarises the
tape without saying what to think about it wastes the only two minutes the desk
will give it.

Read `research-conventions` before the first figure enters the note: evidence
labels, absence vocabulary, the `priced in` test and the readiness posture all
come from there.

## What this deployment can source

- **Prices and moves**: `get_quote`, `get_daily_prices`, `get_market_overview`
  (server side: `/api/v1/market-data/*`). Overnight and pre-market moves are
  read off the bar series and the quote's as-of, not off a news feed.
- **The desk's own material**: `search_knowledge_base`, `list_knowledge_notes`,
  `read_knowledge_note`, and anything the user pasted.
- **Not available**: news search, filings, transcripts, earnings calendars,
  consensus estimates, economic calendars. A note that needs one of these says
  so in the deliverable rather than filling the gap from memory.

So the honest shape of a note here is: what the prices did (sourced), what the
desk already wrote down (sourced), and what we think it means (labelled
`judgement`). A headline with no source behind it does not reach the note.

## Workflow

### 1. Gather, and label each item as it lands

Label while collecting, not at write-up.

**Price action (the part that is actually sourced here).** Pull
`get_market_overview` for the index and sector tape, `get_quote` for the names
in coverage, and `get_daily_prices` for the last few sessions so "overnight"
has a bar behind it rather than an impression. Write the as-of beside each
figure as you take it.

**What the desk already knows.** `search_knowledge_base` for the tickers and
the themes; `read_knowledge_note` on anything that matches. A note from the
desk is evidence with a date, and it is labelled `company claim` or
`reported` per what it itself cites — not promoted to `reported` by being in
the knowledge base.

**Company events, deals, guidance, ratings.** Only from material the user
supplied or from the knowledge base. If the request assumes overnight news you
cannot see, ask for the paste, or write `not provided` and say what would fill
it. This is the one place a morning note is most tempted to invent, and the one
place an invention is most expensive.

### 2. Decide what is already priced

Every item that moved something splits one of two ways, and the split is the
value the note adds over a headline feed:

- **Priced in**: the move *and* the estimate revisions both already carry the
  effect. The note says which move and which revisions.
- **Needs proof**: anything short of both. The note names the print or the date
  that would put the claim in the numbers.

**Name the channel or hold the claim.** An impact claim runs from the event,
through a named transmission channel, to a specific line item. When the channel
cannot be named, the item goes in as an observation without an implication.

### 3. Write the note

Two stamps at the top, because they are different facts: when the note was
written, and the as-of of the data inside it. A note written pre-market is a
pre-market note all day; a quote inside it is stale by the open unless it says
what it is as of.

---

**[Date] Morning Note, [Analyst]**
**[Sector coverage] | Written [time]. Prices as of [time], [session]. Posture: [one word].**

**Top Call: [the one thing the desk needs to hear]**
- Two or three sentences on the development and why it matters.
- Stock impact: rating and target reiterated or changed.

**Overnight and Pre-Market**
- [Company A]: what the prices did and what the desk's material says, with its
  source. *Our take*: the view.
- [Company B]: the same.
- [Sector or macro]: the move, and which names it reaches.

**Priced In / Needs Proof**
- Priced in: [name], [what the move already reflects].
- Needs proof: [name], [the claim], [the print or date that would confirm it].

**Today**
- [Time]: [Company] event, and [what to listen for].
- [Time]: [data release], and what the desk is carrying against it.
- Anything not sourced is `not provided` here, with what would supply it.

**Trade Ideas** (when there is one)
- [Long/Short] [Company]: thesis in two sentences, plus the catalyst and its
  date. Action verb from the closed vocabulary in `research-conventions`.
- Risk: the observation that would make this wrong.

---

**Fact and view stay in separate sentences.** What happened carries its source;
the take carries the view and is marked as one. This is the deliverable most
likely to be forwarded, and the sentence quoted back has to be one that can be
defended.

### 4. Quick take on a coverage print

Use this when the user pastes results or points at material in the workspace.

| Metric | Consensus | Actual | Beat/Miss |
|---|---|---|---|
| Revenue | | | |
| EPS | | | |
| [The metric the name trades on] | | | |
| Guidance | | | |

**Our take**: two or three sentences on whether this is good or bad for the
stock, and whether it changes the thesis rather than the quarter.

**Action**: one verb from the closed vocabulary, with a rating word beside it
where a published rating exists, and what would change it.

### 5. Deliver

Write the note with `write_file` to
`<task>/morning_note_YYYY-MM-DD.md`, then `publish_artifact` it so it appears as
a card in the chat. One posture from `research-conventions`, stated once beside
the stamps.

**One page is the bar.** Over it, cut in this order: the market recap the reader
already saw on a screen, the second and third bullets on one name, the calendar
entries with no view attached, and any trade idea with no dated catalyst.

## Important notes

- Be opinionated. A note that summarises without a view is a worse version of a
  headline feed.
- Lead with the most important thing. The headline goes first, not third.
- "Nothing material overnight, maintaining positioning" is a complete morning
  note, and a better one than three paragraphs of filler.
- Separate the actionable (a print, a deal, a guidance change) from the noise (a
  small rating change, a non-event), and say which is which.
- When yesterday's call was wrong, say so in today's note and say what you
  missed. Credibility outlasts any single call.

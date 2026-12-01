---
name: impact-analysis
description: "Translate a macro, policy, rate, commodity, geopolitical or industry shock into equity exposure through a named transmission channel. Triggers on what does X mean for, impact of, exposure to, who benefits from, tariff, rate cut, oil shock, new regulation."
---

# Impact Analysis

## Availability in this deployment

**Native finance tools that do exist here.** `get_quote`, `get_daily_prices`,
`get_market_overview`, `get_company_overview`, `get_earnings` and (for US filers)
`get_sec_filing` are available. There is still no `screen_stocks`, no fundamentals /
estimates / ownership / options MCP server, no earnings or economic calendar, and no
`WebSearch` / `WebFetch` unless the deployment configured a search provider; `news`
is available when a news upstream is configured. Steps below that need a source this
deployment lacks say so in one line — do not invent a number or imply data you did
not receive.
**Market data that does exist.** `get_quote`, `get_daily_prices`,
`get_market_overview` and the native company tools above cover prices and
fundamentals. `get_daily_prices` summarises windows longer than a few weeks, so page
the window or read the artifact.
**Where the inputs come from instead.** A file in the workspace (`read_file` /
`list_dir`), a document the user attaches or pastes, or `execute_code` over data the
user supplied. Inside `execute_code` the tools of this turn are importable, for
example `from roostbot_tools import get_quote, get_daily_prices`. When an input cannot
be obtained, write one sentence in the deliverable naming what is missing and what
would supply it: an honest gap is a result, a plausible number standing in for it is
not.


**Transmission in particular.** The event text (a rule, a tariff schedule, a company
release) comes from the user. The move since the event comes from `get_daily_prices`.
Macro series, estimate revisions and short interest have no source here: name them as
missing inputs and put a sensitivity band over the user's own numbers rather than
inventing a series.

**Files this deployment does not ship.** This asset is the `SKILL.md` only. Where the
text below points at a `references/`, `scripts/`, `assets/` or `TROUBLESHOOTING.md`
file from the original skill pack, treat it as background you must reconstruct from
the rules stated here — not as a file you can open. If the user's workspace holds a
copy of the pack, read it there and say that is where it came from.


One object carries this skill: the **transmission chain**, written as event, channel, driver, line item, action. A shock reaches a share price only by reaching a named landing, a financial line item or the valuation input a discount rate moves directly, so a claim that cannot name where it lands is a mood about a theme and does not ship. This is the work between the `morning-note` skill, which says something happened, and the models, which say what a company is worth.

Evidence labels, source tiers, staleness, the readiness posture and the intake limits: the `research-conventions` skill, read before the first deliverable.

**The exposure map is the default output.** Absent a position list the user supplied, the report names candidates in research-queue language and says in one sentence what would convert the screen into an action. Every name in it is a research candidate until the user says otherwise.

## Step 1: Frame the shock and freeze the as-of

Write the event in one sentence carrying four things: what changed, who decided it, the date it takes effect, and what was expected before it. The last one is the whole analysis in miniature: a fully anticipated shock reaches the line item and never reaches the price.

**Timing bucket.** Every claim in the report carries one of four, and the headline claim carries its bucket in the first two sentences:

| Bucket | Window | What lands here |
|---|---|---|
| `immediate` | days | the multiple, sentiment, anything that reprices before a number moves |
| `this quarter` | the current reporting period | a line item that moves before the next print |
| `this year` | the next four quarters | contract resets, hedge roll-offs, inventory turning over |
| `structural` | beyond four quarters | capacity siting, supply-chain relocation, a changed cost curve |

**Freeze the as-of.** Record one moment for the whole set of time-sensitive inputs (prices, consensus, the macro series, the policy text as published) and state it at the top. An input with no as-of is a gap rather than an estimate.

**Read the mandate before asking anything.** Sectors and geographies in scope, horizon, benchmark and delivery preferences come from user-tier memory per `intake.md` (a reference file not shipped here); ask only about the forks it leaves open, at most three questions, and take the recommended option when the user skips.

**Depth.** Default `working analysis`. A single "what does this mean for X" is a `first pass`. Bands and cut order: `depth.md` (a reference file not shipped here).

**Done when** the event sentence carries its effective date and what was expected before it, the headline claim carries one timing bucket, the freeze-time as-of is written down, and the output mode is stated as an exposure map or as a named list the user supplied.

## Step 2: Name the channel or hold the claim

Every impact is one written chain with five links:

**Event** → **channel** (the mechanism that carries it) → **driver** (the operating quantity that moves: units, price per unit, input cost per unit, the rate paid, the days of working capital) → **line item** → **action**.

The landing comes from a closed set: revenue (net interest income for a bank or a lender), gross margin, opex, interest, tax, capex, working capital, share count, and the valuation input itself (the discount rate, and the multiple that carries it) for a shock that reaches the price through no operating line at all. Which of them a given channel reaches first is governed by `channels.md` (a reference file not shipped here).

Worked shape: a 100bp policy-rate cut runs through the rates channel, lowers the coupon on the floating-rate half of the debt, lands in interest expense from the next reset date, and the action is to watch interest expense in the first print after that reset.

**A claim with no channel goes back to source work.** The next move is a search, not a softer sentence: the primary text of the rule or release, the company's segment and geographic disclosure, and the input-cost or hedging note. Where the chain still will not close, the item ships as an observation with no implication attached, and the report says what would close it.

The event runs through a channel not already mapped, or the first affected line item is not obvious from the disclosure: read `channels.md` (a reference file not shipped here), which carries the standing channels with the line items each reaches first, its typical lag and the tell that it is happening.

**Done when** every impact claim in the draft is one chain with all five links written out, and every claim that will not complete the chain is either removed or listed as source work naming the document that would complete it.

## Step 3: Separate the orders of effect

Three orders, reported in separate rows or paragraphs, at declining confidence, never blended into one conclusion.

| Order | What it must name | Confidence ceiling |
|---|---|---|
| direct | the channel and the line item on the company's own statements | as strong as the disclosure that sizes it |
| second | whose behaviour has to change in between (a third party, never the subject), and what they do differently | below the direct claim behind it, always |
| third | both intermediaries, and the price, policy or competitive position that shifted between them | directional only: a sign and a mechanism, never a magnitude |

A second-order claim inherits the uncertainty of the direct claim under it and adds a behavioural assumption, so a conclusion blending a direct and a third-order effect at one confidence reads as evidence while being arithmetic on a guess. Where a third-order effect is the whole reason a name is in the table, say so in the row.

**Done when** every claim carries its order, the orders sit in separate rows or paragraphs, and no sentence states a second or third-order claim in the language `evidence.md` (a reference file not shipped here) reserves for a sourced one.

## Step 4: Build the exposure table

**Find the names from disclosure rather than reputation:** a name enters the table because a disclosed figure puts it there.

- **candidate universe**: no screener here — the set comes from a supplied index
  membership, a peer list the user names, or the sector the request fixes.
- **segment note, geographic split, input-cost and hedging notes, debt maturities,
  risk factors**: from the filings the user supplies, read with `read_file` and
  `execute_code`. There is no filings tool.
- **the line item and its trailing sensitivity**: from the user's statements or model
  workbook. No fundamentals tool here.
- **moves since the event**: `get_daily_prices` — this one exists. Consensus and the
  estimate history do not, and the multiple against its own range needs a supplied
  history.
- **macro series and the confirmation calendar**: no tool here. Name them as missing
  inputs and put a sensitivity band over the user's own numbers.
- **the primary text** (the rule, the tariff schedule, the agency release, the
  company statement): supplied by the user, pasted or attached. The text of the
  instrument beats every summary of it, so ask for it rather than describing it.

| Name | Order | Channel | First line item | Direction | Magnitude | Timing | Confidence | Priced-in | Label | As-of |
|---|---|---|---|---|---|---|---|---|---|---|

Rank by sign first, then magnitude, timing, confidence, directness and priced-in status, so the most exposed and least priced names sit at the top.

**Magnitude comes from a disclosed figure with its arithmetic shown**, in the units the line item uses: basis points for a margin, percent or currency for a level, per `market-data-rules.md` (a reference file not shipped here). Where the disclosure will not size it, write the bound instead of a point ("imported inputs are under 20% of cost of sales, so the gross-margin effect is at most 180bp") and name the disclosure that would size it.

**Row-merge discipline.** The rule for sharing a row is in `judgment.md` (a reference file not shipped here). The case it protects here is one name reached by one shock through two channels with different signs and lags: that is two rows, never a merged one.

**Both signs, or the reason there is only one.** A shock with only losers usually means the search stopped at the obvious side: the domestic substitute, the toller who passes the cost through, the supplier of the workaround. A one-sided table carries the sentence explaining why the other side is empty.

**Done when** every row names its channel, first line item and direction; every magnitude is either sized with its arithmetic shown or written as a bound naming the disclosure that would size it; every row carries an evidence label and an as-of; both signs are populated or the one-sided reason is written; and no two rows were merged on theme alone.

## Step 5: Split priced-in from needs-proof

For each name in the top rows, pull three readings against the freeze-time as-of and one common base date set at the event:

- **The move since the event**, from `get_daily_prices`, with the same base and end dates for every name in the table.
- **The revision direction**: no ratings or estimates feed exists here, so a row that
  needs the revision direction is labelled an evidence gap unless the user supplies
  their own revision history — never inferred.
- **The multiple against its own range**, from `get_financial_ratios`: `priceToEarningsRatio` in the `ratios` list, `evToEBITDA` in `key_metrics`.

Then one of two labels per name, decided by the test in `judgment.md` (a reference file not shipped here) under "Priced in":

- **Priced in**: both the move and the revisions carry the channel's effect, and the row says which move and which revisions.
- **Needs proof**: anything short of both, with the print, filing or release that would put the claim in the numbers and its date.

**Attribute the move.** A move nobody can attribute is a question rather than a confirmation: attribute what the data supports and say what stays unattributed, keeping price as belief per `judgment.md` (a reference file not shipped here).

**Done when** every top-ranked name carries its move with the common base date, its revision direction with the consensus vintage, and exactly one of the two labels, and every needs-proof label names a dated event that would settle it.

## Step 6: Answer the strongest counterargument

State the best case against the conclusion as someone who holds it would state it, then answer it with exactly one of the four verdicts in `judgment.md` (a reference file not shipped here): **weaker** (the channel is real and smaller than it looks), **later** (the lag pushes it past the horizon the report is written for), **already priced** (step 5 found it in the revisions), or **it wins**, in which case the conclusion changes to match and the report says the counterargument moved it. A counterargument dismissed in a clause was not the strongest one available.

Five mechanisms defeat impact claims often enough to test by name:

1. **Pass-through.** Who actually absorbs the cost. A supplier with pricing power moves the effect to its customer, and the name in the table is then the wrong one.
2. **Substitution and re-routing.** The input, the route or the jurisdiction changes, and the exposure the filing describes stops being the one the company runs.
3. **Contracts and hedges.** A hedge book or a fixed-price contract can delay the whole effect past the horizon, which converts a magnitude claim into a timing claim.
4. **Reversal and carve-outs.** Exemptions, transition provisions, phase-ins and litigation move the effective date that step 1 recorded.
5. **Offsetting exposure inside one name.** The same shock reaching a company through two channels with opposite signs nets to less than either row implies.

**Done when** the counterargument names a mechanism rather than a mood, the answer is one of the four verdicts with the evidence behind it and the conclusion has changed wherever the verdict was that it wins, and each of the five mechanisms is either tested or listed as open with what would test it.

## Step 7: Deliver

Sections in order: the answer in the first two sentences; the event, its effective date and the freeze-time as-of; posture and depth in one sentence; the transmission map; orders of effect; the exposure table; priced-in against needs-proof; the counterargument; monitoring; missing evidence.

**Format.** A short ask is answered inline at `first pass` depth. A document is built through the `docx` skill when the user wants one or when the work runs to `working analysis` or deeper. Save to `{task}/`.

**Posture.** One readiness posture, near the top, from the table in the `research-conventions` skill. Below `decision-grade` it names the input responsible, which for this skill is usually the disclosure that would size a magnitude or the effective date the rule text has not fixed yet.

**Monitoring table**, one row per item, all five fields present:

| Metric | Threshold | Source | Date or window | Action each side |
|---|---|---|---|---|

The metric is the one the channel moves first, so the row is the channel's tell from Step 2 turned into a dated observation. The bar for a monitored item is set in `judgment.md` (a reference file not shipped here).

**Missing evidence**, present even when empty: each missing input, the tool or document that supplies it, and the conclusion it blocks.

**Action.** One verb from the closed vocabulary, gated by the inputs in hand. With an exposure map and no holdings, the honest verbs are `watchlist`, `wait for proof` and `re-underwrite`, each naming its trigger level or dated proof point. This skill produces analysis and stops short of personalised investment advice and execution instructions.

**Done when** the answer sits in the first two sentences, posture and depth travel together in one sentence near the top, every monitoring row carries all five fields, the missing-evidence block is present, every action verb has its inputs in hand, and the artifact sits inside its depth band.

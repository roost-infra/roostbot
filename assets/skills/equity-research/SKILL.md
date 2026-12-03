---
name: equity-research
description: "End-to-end single-stock research: read the user's position and prior coverage, gather dated news and announcements, verify prices and any available fundamentals, then produce a sourced conclusion with assumptions, risks, and what would change the view. Triggers on analyze / research / value a stock, is <ticker> worth owning, what is the setup in <ticker>."
---

# Equity Research

Answer one question: **what is the evidence on this stock, and what does it support?**
The deliverable is a research note, not a trade instruction. Every number carries a
source and an as-of; every conclusion is separable from the facts it rests on.

Read the `research-conventions` skill for the evidence labels and absence words used
below. This skill is the single-stock workflow; for a deep dive on one slice, load the
specialist skill — `company-profile` (business model), `comps-analysis` (relative
valuation), `dcf-model` (intrinsic value), `earnings-analysis` (results), `trade-pitch`
(pitch structure).

## Availability in this deployment

**Core tools.** `portfolio`, `workspace_history`, `knowledge_search`,
`read_file`, `write_file`, `list_dir`, `grep`, `news`, `web_search`, `web_fetch`,
`get_quote`, `get_daily_prices`, `get_market_overview`, `get_company_overview`,
`get_earnings`, `get_sec_filing` (US filers), `execute_code` (when the execution
capability is on), `publish_artifact`, `load_skill`.

**Conditional tools.** `get_options_chain` and `screen_stocks` are registered only
when this deployment has the matching upstream (GINLIX / FMP). Use them when they
appear in the tool list; when they do not, say which input is missing instead of
renaming or inventing a substitute. `web_fetch` exists, but a fetched page is
evidence only with its URL and date. `get_sec_filing` covers 10-K / 10-Q / 8-K for
US SEC filers; non-US issuers need user-supplied documents or a market MCP.

Do not call names this deployment lacks, do not rename an available tool into
them, and do not imply data you were not given. When a valuation needs an input
this deployment cannot source, say which input is missing, give the range the
available evidence supports, and stop there — a bounded view is a result, a
plausible-looking number standing in for a filing is not.

## Workflow

### 1. Frame the question and the position

- Clarify the ticker, the horizon, and the reader: a single name, a peer
  comparison, or "I already own it — is the thesis still intact?".
- If the answer depends on the user's holdings, call `portfolio` first and read the
  position and cost basis. If the portfolio is empty or unavailable, say so in one
  sentence; never assume a position.
- Honour the user's profile and output format (risk style, depth, language,
  report shape). The session already carries the profile; follow it rather than
  asking again.

### 2. Prior coverage: what has already been said

- `workspace_history` for recent reports and notes on this ticker or theme; open
  the relevant ones with `read_file`. `knowledge_search` for background notes.
- Treat every old conclusion as a **stale hypothesis**, not a fact: restate the
  prior view, then check whether the evidence still supports it. Say explicitly
  what changed (price, results, guidance, event, or nothing).
- No prior coverage is a normal answer — write "no prior coverage" instead of
  inventing history.

### 3. External facts: news and announcements

- `news` by symbol, keyword, or time window for company and sector events.
  `web_search` for public context: announcements, industry data, management
  commentary. Search only public information — never put holding size, cost basis,
  or profile details into a query.
- Each external claim carries **source and publication time**. Prefer primary
  sources (exchange filings, company releases) over commentary.
- When sources disagree, keep both visible, say which tier you used and why. One
  sourced fact repeated in ten articles is still one source.

### 4. Market data: verify the numbers yourself

- `get_quote` for the current mark (carries its own as-of); `get_daily_prices` for
  the bar history behind any level, range, trend, or return; `get_market_overview`
  for the market backdrop.
- Compute derived numbers (returns, volatility, drawdown, multiples that only need
  price and available series) in `execute_code` from the raw bars — do not do
  arithmetic in your head, and do not quote a number you did not compute or source.
- Stamp every market figure with symbol, period, and as-of. A live quote in the
  thread is not a filing; a bar close is a session, not "now". Before stating a
  price in the final answer, re-check it if the session is open (`market-watch` has
  the staleness rules).

### 5. Business, valuation, and the view

- Build the business picture only from sourced facts: what it sells, to whom, the
  revenue and margin drivers, the cycle and competitive position. Where a needed
  fact is missing, mark the gap.
- Value with the data that exists: relative multiples against peers and the name's
  own history when peer data is available; an explicit DCF only when the inputs
  (cash flow base, growth, discount rate, terminal assumptions) can be stated and
  defended. Every projection needs a stated assumption and a sensitivity showing
  how the answer moves. No target price out of thin air.
- State the conclusion with its confidence: what the evidence supports, what it
  does not, and **what would change the view** (a price level, a reported number, a
  guidance cut, a regulatory event, a date).

### 6. Deliver

- Lead with the answer, then the evidence. Suggested note structure:

  ```
  ## Conclusion
  ## What the evidence shows       (table: claim | value | source + as-of)
  ## Business and drivers
  ## Valuation                     (method, inputs, assumptions, sensitivity)
  ## Risks and what would falsify the view
  ## What to watch next            (dated catalysts, levels, data points)
  ```

- Keep fact, model-derived, and judgement visibly separate (`research-conventions`
  labels). Cite files, tools, URLs, and dates so a reader can retrace every number.
- **Persist the note before summarizing it.** Create a task directory
  `<task_name>/` (e.g. `aapl_20261204/`) with the raw evidence in
  `<task_name>/data/`, charts in `<task_name>/charts/`, and the note at
  `<task_name>/report.md`. Append one line for it to the workspace's `agent.md`
  index. Then link the report path in the chat and call `publish_artifact` when
  it is available; the file panel opens the note beside the conversation. A
  short answer can stay in the thread, but a research note is a file first.
  Follow the user's requested format.
- If the bot's mandate is research-only, do not convert the note into a buy/sell
  call, a target price, or a return promise; frame it as evidence and scenarios.

## Degraded mode is explicit, never silent

| Missing | What to write |
|---|---|
| No position / portfolio unavailable | "Not provided: no portfolio data in this session" — analysis proceeds without the holding assumption |
| No prior coverage | "No prior coverage in the workspace" — the note starts fresh |
| No news / search returns nothing usable | "Searched <window>, no relevant results" — do not fill with memory |
| Fundamentals / filings unavailable | Name the missing input and the limit it puts on valuation |
| Execution capability off | Do the arithmetic from quoted data only; say which derived numbers were skipped |
| A tool is not registered or times out | Name the class of evidence that is missing; give a conditional view from what exists |

Never present the absence of data as a finding about the company, and never let a
plausible recollection stand in for a source.

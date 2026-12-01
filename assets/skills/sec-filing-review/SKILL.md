---
name: sec-filing-review
description: "SEC filing review for US-listed companies: 10-K, 10-Q, 8-K and proxy statements plus XBRL financials, with a checklist for business, risk factors, MD&A, cash quality and red flags. Triggers on 10-K, 10-Q, 8-K, SEC filing, annual report, quarterly report, read the filing."
---

# SEC Filing Review

## Availability in this deployment

**Native SEC tool.** `get_sec_filing(symbol, filing_type)` returns the latest 10-K /
10-Q / 8-K for a US SEC filer: Item sections, XBRL financial facts, the SEC EDGAR
original URL, and a best-effort link to the latest 8-K Item 2.02 earnings release.
Non-US issuers are rejected explicitly — use documents the user supplies for those.
There is no general XBRL query tool and no browser; for narrative the user supplies,
read it with `read_file`, pull tables with `execute_code`, and cite document and page.
`get_daily_prices` is available for the reaction since the filing.

**Files this deployment does not ship.** This asset is the `SKILL.md` only. Where the
text below points at a `references/`, `scripts/`, `assets/` or `TROUBLESHOOTING.md`
file from the original skill pack, treat it as background you must reconstruct from
the rules stated here — not as a file you can open. If the user's workspace holds a
copy of the pack, read it there and say that is where it came from.


Read the primary document, not a summary of it. This skill turns one filing
into a review a portfolio manager can argue with: what the company says it does,
what changed, what the numbers show, and what the filing itself flags.

Evidence rules: the `research-conventions` skill.

## What data the review needs

The `secedgar_*` MCP connector is not part of this deployment. The **native**
`get_sec_filing` covers the first four rows below for US SEC filers; the table stays
as the checklist of what the review needs when the native tool cannot supply it:

| Upstream tool | What to ask the user for |
|---|---|
| `secedgar_company_search` | the issuer, its CIK and fiscal year end |
| `secedgar_search_filings` | the filing itself — form type, filing date, accession number |
| `secedgar_get_filing` | the full text of the sections, not a summary |
| `secedgar_get_financials` | the XBRL facts, or the financial statements as filed |
| `secedgar_get_snapshot` | the latest financial snapshot, if they have one |
| `secedgar_get_material_events` | the 8-Ks in the window |
| `secedgar_fetch_frames` | one concept across companies, if they have it |

Cite `form type`, `filing date` and `accession number` for every claim, and quote the
section itself rather than a summary of it.

## Workflow

1. **Resolve the company.** `secedgar_company_search` by ticker; confirm the CIK
   and the fiscal year end (a retailer's FY is not the calendar year).
2. **Pick the comparison.** Latest 10-K or 10-Q plus the prior-year same period
   and the intervening 8-Ks. Note the filing date of each; a later 8-K can
   supersede part of an older 10-K.
3. **Read the filing** in this order: business, risk factors (what is new or
   reworded), MD&A (revenue drivers, margin bridge, liquidity), segments,
   critical accounting estimates, debt and commitments, legal proceedings,
   related-party transactions, subsequent events.
4. **Numbers.** Pull revenue, margins, operating cash flow, capex, debt
   maturities, share count and dilution from XBRL. Reconcile the MD&A narrative
   against the XBRL facts; when they disagree, the filing's own tables win and
   the disagreement is the finding.
5. **8-K events.** Use `secedgar_get_material_events` for the window: earnings,
   guidance, M&A, financing, delisting, auditor change, cybersecurity, officer
   changes. State the item number.
6. **Output.**

```
As of: filing date (accession)
Company / CIK / fiscal year end
Filing: form, period, accession
What changed: 3 bullets versus prior period
Numbers: revenue, margin, OCF, capex, debt, shares (period labelled)
Red flags or open questions: 2-3 bullets
Market context: price reaction since filing (optional, from get_daily_prices)
```

## Checklist for red flags

- Revenue growing faster than receivables turn or cash collection.
- Operating cash flow below net income for several periods without a stated reason.
- Capitalised costs, capitalised software or inventory rising faster than sales.
- Goodwill and intangibles large relative to equity; impairment language.
- Debt covenants close to breach; going-concern or substantial-doubt language.
- Auditor change, restatement, material weakness, late filing (NT 10-K/10-Q).
- Related-party transactions, pledges, guarantees, variable-interest entities.
- Share count rising through SBC or converts faster than the buyback retires it.

## Rules

- Quote the filing or cite the XBRL fact; no paraphrase without the source.
- A risk factor is a disclosure, not a prediction; say what would have to happen.
- Do not infer next quarter from one filing. No target price, no buy/sell call.
- If a section is missing from the extraction, say so and open the filing
  rather than inventing the content.

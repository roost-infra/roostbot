/**
 * The benchmark reply document, on its own so a renderer test can use it
 * without the SSE stream fixture's mock-server imports.
 *
 * Mixed constructs on purpose: headings, emphasis, inline code, links, lists,
 * fenced code in three languages, a table, math and a blockquote. Each one
 * exercises a different remark/rehype path, so a renderer change that only
 * helps paragraphs shows up as a smaller gain here, not as a false win.
 */

export const END_MARKER = 'END-OF-REPLY';

const PARA = [
  'Revenue growth **accelerated to 18% year over year**, driven by the data-center segment, while gross margin expanded 140 bps on mix. Management guided *above* consensus for the next quarter and reiterated the capex envelope.',
  'The balance sheet remains net cash positive at `$4.2B`, and free cash flow conversion improved to 92% of adjusted EBITDA. See the [10-Q filing](https://example.com/10q) for segment detail and the reconciliation tables.',
  'Risks include customer concentration (top three customers are 41% of revenue), export-control exposure in two regions, and a lumpy services backlog that can move quarterly recognition by several points.',
  'Valuation sits at 24x forward earnings against a five-year median of 19x; the premium is roughly explained by the growth differential versus peers, but it leaves little room for a guidance miss.',
];

function codePython(i) {
  return `\`\`\`python
import pandas as pd

def load_prices_${i}(symbol: str) -> pd.DataFrame:
    """Load daily closes and compute a ${20 + i}-day rolling mean."""
    df = pd.read_parquet(f"data/{symbol}.parquet")
    df["ma"] = df["close"].rolling(${20 + i}).mean()
    return df.dropna()

prices = load_prices_${i}("NVDA")
print(prices.tail())
\`\`\``;
}

const CODE_JSON = `\`\`\`json
{
  "symbol": "NVDA",
  "quarter": "Q2 FY27",
  "revenue_bn": 46.7,
  "gross_margin": 0.751,
  "segments": [{ "name": "Data Center", "share": 0.88 }, { "name": "Gaming", "share": 0.08 }]
}
\`\`\``;

const CODE_BASH = `\`\`\`bash
uv run python scripts/backtest.py --symbol NVDA --window 20 --start 2024-01-01
\`\`\``;

const TABLE = `| Metric | Q1 | Q2 | Q3 | Q4 |
|---|---:|---:|---:|---:|
| Revenue ($B) | 26.0 | 30.0 | 35.1 | 39.3 |
| Gross margin | 78.4% | 75.1% | 74.6% | 73.0% |
| Op. margin | 64.9% | 62.3% | 62.3% | 61.1% |
| FCF ($B) | 14.9 | 13.5 | 16.8 | 15.5 |`;

const MATH = 'The implied growth rate solves $g = \\frac{r \\cdot P - D}{P}$ where $P$ is price and $D$ the dividend, which gives $g \\approx 7.8\\%$ at the current quote.';

const QUOTE = '> "We see demand visibility extending through next year and are supply constrained in two product lines.": CFO, Q2 call';

function list(i) {
  return `- **Thesis ${i}.1**: the installed base compounds services revenue at ~30% with minimal incremental capex.
- **Thesis ${i}.2**: pricing power holds while the competitor roadmap slips by two quarters.
  - Sub-point: channel checks in ${['Taiwan', 'Korea', 'Germany', 'Texas'][i % 4]} corroborate lead times.
- **Thesis ${i}.3**: buybacks absorb dilution; the share count is flat since 2023.`;
}

function numbered(i) {
  return `1. Pull the last ${8 + i} quarters of segment data.
2. Normalize for the fiscal-year shift in ${2020 + i}.
3. Regress margin on mix and utilization; report the residual.`;
}

/** The whole reply as one markdown string (about 8 KB at the default six sections). */
export function buildReply(sections = 6) {
  const parts = ['# NVDA earnings deep dive\n'];
  for (let i = 0; i < sections; i++) {
    parts.push(`## Section ${i + 1}: ${['Growth', 'Margins', 'Cash', 'Risks', 'Valuation', 'Setup'][i % 6]}\n`);
    parts.push(PARA[i % PARA.length]);
    parts.push(list(i));
    parts.push(PARA[(i + 1) % PARA.length]);
    if (i % 2 === 0) parts.push(codePython(i));
    if (i % 6 === 1) parts.push(TABLE);
    if (i % 6 === 3) parts.push(CODE_JSON);
    if (i % 6 === 4) parts.push(MATH);
    if (i % 6 === 5) parts.push(CODE_BASH);
    parts.push(numbered(i));
    parts.push(QUOTE);
  }
  parts.push(`Summary: the setup is constructive into the print. ${END_MARKER}`);
  return parts.join('\n\n');
}

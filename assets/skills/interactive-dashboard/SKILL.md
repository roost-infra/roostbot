---
name: interactive-dashboard
description: "Interactive web dashboards: stock trackers, sector heatmaps, portfolio monitors, served via preview URL"
---

# Interactive Dashboard

Build interactive web dashboards inside the sandbox and expose them to the user via `get_preview_url`. Use this skill for any request involving dashboards, trackers, monitors, live visualizations, or interactive web apps.

## Availability in this deployment

- **No YF MCP servers.** There is no `tools.yf_price` / `yf_fundamentals` / `yf_analysis` / `yf_market` module and no `screen_stocks`, `get_predefined_screen`, `get_earnings_calendar` or `get_sector_info`. Use `yfinance` (installed) plus the platform's `get_quote` / `get_daily_prices` / `get_market_overview` tools.
- **No Docker.** There is no engine and no image cache, so nothing in this skill builds or runs a container. FastAPI and Vite/React dashboards run as plain processes started with `run_command`.
- **`get_preview_url` depends on the deployment.** It exists only where the sandbox provider supports port preview (docker/daytona). Without it there is no way to show the user a served app: build the same content as a self-contained `html-report` file instead, and say the preview is unavailable rather than leaving them with an unreachable server.
- **Playwright + Chromium are installed**, so the browser verification tier below is available, not optional hardware you have to probe for.

## When to Use

Use this skill for a **live, served web app** — one that needs a running server, not a single file:

- User asks for a **dashboard**, **tracker**, or **monitor** that **refreshes live data** (polling, auto-update)
- The app needs **server-side logic** — filtering/screening over a large dataset, on-demand fetches, computed endpoints
- **Multi-page / routed** apps, or anything that needs React-level component interactivity
- The dataset is **too large to embed** in a single HTML file
- User explicitly says "preview", "web view", "web app", or wants it running at a URL

**Do NOT use if:**
- User wants a **self-contained HTML report** — even an *interactive* one (sortable tables, tabs, hover/zoom charts) over a **data snapshot**. That's the `html-report` skill: one file in the task directory, keepable, printable, PDF-exportable, share-linkable. Interactivity by itself does **not** require a dashboard.
- User wants a **static chart image** → matplotlib/plotly `savefig`.
- User wants an **in-chat figure** → `inline-widget` (`show_widget`).

### Dashboard vs. HTML Report

Both can be interactive, so the divide is **live served app vs. self-contained snapshot file**, not static vs. interactive:

| | interactive-dashboard (this skill) | html-report |
|---|---|---|
| Delivery | A **running server**, exposed via `get_preview_url` | One **`.html` file** in `<task_name>/` |
| Data | **Live / refreshing**, fetched from a backend; large datasets OK | A **snapshot** embedded in the file |
| Interactivity | Full app — routing, server-side filtering, live updates | Client-side over the snapshot — sort, filter, tabs, chart hover/zoom |
| Keep / print / share | A URL, live only while the workspace runs | Downloadable, PDF-exportable, share-linkable as one artifact |
| Pick when | Data must be live, or compute/scale needs a server | The answer is a deliverable the user keeps |

## Architecture

Choose the tier based on complexity:

| Tier | When | Stack | Serve command |
|------|------|-------|---------------|
| **Simple** | Snapshot-at-load data, few charts, no backend logic (still served via preview URL) | Self-contained HTML + CDN libs | `python -m http.server 8050 --bind 0.0.0.0` |
| **FastAPI + HTML** | Live data refresh, server-side logic, no React needed | FastAPI serves `static/` + `fetch()` polling | `bash start.sh` |
| **Complex** | Filtering, routing, component interactivity, multi-page | FastAPI backend + Vite/React frontend | `bash start.sh` |

**Decision rule:** Start with Simple. Escalate to FastAPI + HTML when user needs live data refresh or server-side logic. Escalate to Complex only when user needs React-level component interactivity, client-side routing, or a multi-page SPA.

**No containers.** Everything runs directly on the sandbox machine; there is no Docker engine and no `docker build`. The FastAPI and Complex tiers are a `uvicorn` process and, for Complex, an `npm run build` — `start.sh` does exactly that, and every tier binds `0.0.0.0` on the port the preview uses. This is also why the tiers are ordered by what they cost to get running: Simple needs nothing installed, FastAPI needs the two packages the image already has, and Complex additionally needs the npm registry.

**Port convention:** Use port **8050** (default). Range 8050-8059 for dashboards.

### CSP / Iframe Safety

The preview iframe enforces Content Security Policy (CSP). Certain patterns are **silently blocked** — no error banner, just dead UI elements. Always use the safe alternatives:

| Blocked pattern | Safe alternative |
|-----------------|-----------------|
| `<button onclick="fn()">` | `el.addEventListener('click', fn)` |
| `<div onmouseover="fn()">` | `el.addEventListener('mouseover', fn)` |
| Any `on*="..."` HTML attribute | `el.addEventListener(event, fn)` |
| `innerHTML` with `onclick` | `document.createElement()` + `addEventListener` |
| `eval("code")` | Direct function calls |
| `new Function("code")` | Named function declarations |
| `setTimeout("code string", ms)` | `setTimeout(fn, ms)` (function reference) |
| `<a href="javascript:...">` | `<a href="#" data-action="...">` + `addEventListener` |

**Quick self-check** — run before serving to catch violations:

```python
import subprocess
result = subprocess.run(
    ["grep", "-rnE", r'on(click|input|change|focus|blur|submit|load|error|mouse|key)\s*=',
     "dashboard/"],
    capture_output=True, text=True
)
if result.stdout.strip():
    raise RuntimeError(f"CSP-unsafe inline handlers found:\n{result.stdout}")
```

**Template literal hygiene** — when building HTML strings in JS template literals, CSS semicolons inside `${}` expressions cause silent parse failures:

```javascript
// BAD — semicolon inside ${} terminates the expression early
const el = `<div style="color:${positive ? 'green' : 'red'; font-weight:600}">`;

// GOOD — close the expression first, then continue the attribute string
const el = `<div style="color:${positive ? 'green' : 'red'};font-weight:600">`;
```

Rule: **never put a CSS semicolon inside `${}`** — always close `}` before the semicolon.

### How Preview Serving Works

`get_preview_url(port, command, title?, path?)` is a **platform tool**, not a Python function — do not `import` it or call it from `execute_code`. The agent invokes it as a tool call.

**The tool does not start your server.** It asks the sandbox provider for a signed URL pointing at `port`, records `command` so the user and the card can see how the app is run, and returns. Nothing executes `command`, and nothing restarts it for you. Your order of operations is therefore:

1. Start the server yourself with `run_command`, backgrounded and with its output going to a file, so the call returns and the process survives.
2. Poll the port in a separate foreground call until it answers.
3. Call `get_preview_url(port=…, command=…, title=…)` and the URL will resolve to the server you already have running.

If the port is not listening when you call it, the preview is simply blank — there is no retry loop behind the tool. And after a workspace restart only files survive, not processes, so if the user comes back later, re-run the same start command and the URL works again: write it idempotently for exactly that reason.

**Sub-agent fallback:** `get_preview_url` is not available to sub-agents. A sub-agent builds the dashboard files, starts the server to verify them, then returns the serve details to the orchestrating agent, which makes the call.

**All tiers:** start the server from `run_command` with `&` and its output sent to a file, so the call returns at once and the server keeps running:

```bash
# Simple tier
cd <task> && nohup python -m http.server 8050 --bind 0.0.0.0 > server.log 2>&1 &

# FastAPI + HTML tier / Complex tier
cd <task> && nohup bash start.sh > server.log 2>&1 &
```

Then verify it's up in a separate (foreground) `run_command` call:

```bash
for i in $(seq 1 15); do curl -sf http://127.0.0.1:8050/ > /dev/null && echo "Server ready" && exit 0 || sleep 1; done; echo "FAIL"; cat server.log; exit 1
```

Then call the tool with **all three fields**:

```
get_preview_url(
    port=8050,
    command="cd <task> && python -m http.server 8050 --bind 0.0.0.0",   # or "bash <task>/start.sh"
    title="AAPL Stock Dashboard",
)
```

The skill pack ships the FastAPI skeleton and `start.sh` templates under `references/`; copy them into `<task>/` and adjust. `.agents/` is a read-only mount, so `read_file` the template and `write_file` it where you need it — a shell cannot read that path.

**If `get_preview_url` is not in your tool list**, this deployment has no preview-capable sandbox (see Availability above) and there is nothing to serve the app to — deliver a self-contained `html-report` file instead and say why.

### Sandbox Capabilities

Installed in this sandbox, no `pip install` or `apt-get` needed:

- **Python 3.12** + pandas, numpy, scipy, scikit-learn, matplotlib, plotly, pillow, requests, httpx, yfinance
- **FastAPI + uvicorn** — both in the venv, so the FastAPI tier runs with no install step
- **Node.js 24 + npm** — `pptxgenjs` and `docx` are installed globally with `NODE_PATH` set
- **Playwright + Chromium** — installed, with browsers, for the verification tier below
- **LibreOffice, pandoc, poppler-utils, qpdf** — for converting or rendering whatever the dashboard exports

**Not installed:** Docker (there is no engine and no image cache — run everything directly), and any MCP data server. `pip install` and `npm install` of a fresh package need network egress and may be blocked on a limited-egress sandbox; prefer what is already here.

## Workflow

### Step 1: Clarify Scope

Before writing any code:
- What data? (specific tickers, sector, portfolio, screener results)
- What visualizations? (price chart, comparison table, heatmap, etc.)
- Static snapshot or live refresh?
- How complex? (determines simple vs complex tier)

### Step 2: Fetch Data

`yfinance` is installed in the sandbox venv, so fetch directly in `execute_code` — there is no `tools.yf_*` MCP module in this deployment:

```python
import yfinance as yf

ticker = yf.Ticker("AAPL")
hist = ticker.history(period="1y", interval="1d")   # price history
info = ticker.info                                  # profile, multiples, marketCap
```

For a single quote or a headline number the platform's own market tools are cheaper than a library call — `get_quote`, `get_daily_prices`, `get_market_overview` are agent tools, not Python functions. Anything they do not cover comes from `yfinance`.

Always fetch and validate data **before** writing any HTML/React code. Check for empty responses, and check that egress worked at all: if `yfinance` raises or returns an empty frame, the sandbox is probably blocked from Yahoo. In that case do not retry in a loop — say the data source was unreachable, and either build the dashboard over data the user provides or over a snapshot you state the as-of date for.

### Step 3: Process Data

Use pandas to clean, aggregate, and compute derived metrics:

```python
import pandas as pd
import json
import yfinance as yf

# Fetch
ticker = yf.Ticker("AAPL")
history = ticker.history(period="1y", interval="1d").reset_index()
info = ticker.info

# Process
df = pd.DataFrame(history)
df['change_pct'] = df['Close'].pct_change() * 100

# Prepare for frontend
chart_data = json.dumps({
    "dates": df['date'].tolist(),
    "prices": df['close'].tolist(),
    "volumes": df['volume'].tolist(),
})
```

### Step 4: Build Dashboard

**Simple tier** — write a self-contained HTML file:

```python
html = f"""<!DOCTYPE html>
<html lang="en">
<head>
    <meta charset="UTF-8">
    <meta name="viewport" content="width=device-width, initial-scale=1.0">
    <title>AAPL Dashboard</title>
    <script src="https://cdn.jsdelivr.net/npm/chart.js@4/dist/chart.umd.min.js"></script>
    <style>
        /* See references/ui-components.md for the theme foundation CSS */
    </style>
</head>
<body>
    <script>const DATA = {chart_data};</script>
    <script>
        /* Chart rendering code */
    </script>
</body>
</html>"""

with open("dashboard/index.html", "w") as f:
    f.write(html)
```

**FastAPI + HTML tier** — write a FastAPI server with API routes + `StaticFiles` mount, and a single `static/index.html` with `fetch()` polling (see FastAPI + HTML Tier section below).

**Complex tier** — scaffold a FastAPI + Vite/React project (see Complex Tier section below).

### Step 5: Verify Before Serving

**Tier 1 — Syntax check (required, < 1 second)**

Extract `<script>` blocks from the HTML and check with `node --check`:

```python
import re, subprocess, tempfile, os

with open("dashboard/index.html") as f:
    html = f.read()

scripts = re.findall(r'<script(?![^>]*src)[^>]*>(.*?)</script>', html, re.DOTALL)
for i, src in enumerate(scripts):
    with tempfile.NamedTemporaryFile(suffix=".js", mode="w", delete=False) as tmp:
        tmp.write(src)
        tmp_path = tmp.name
    result = subprocess.run(["node", "--check", tmp_path], capture_output=True, text=True)
    os.unlink(tmp_path)
    if result.returncode != 0:
        raise RuntimeError(f"JS syntax error in script block {i+1}:\n{result.stderr}")
print("Syntax check passed")
```

Also run the CSP self-check grep from the CSP section above.

**Tier 2 — Browser verification (recommended for interactive dashboards)**

Run when the dashboard has buttons, filters, or tabs. Skip for static data displays.

After `get_preview_url` starts the server, run a Playwright check to catch runtime errors:

```python
from playwright.sync_api import sync_playwright

with sync_playwright() as p:
    browser = p.chromium.launch()
    page = browser.new_page()
    js_errors = []
    page.on("pageerror", lambda exc: js_errors.append(str(exc)))
    page.goto("http://127.0.0.1:8050/", wait_until="networkidle", timeout=20000)
    assert not js_errors, f"JS runtime errors: {js_errors}"
    assert len(page.locator("body").inner_text().strip()) > 20, "Page appears blank"
    page.screenshot(path="dashboard/verify-screenshot.png", full_page=True)
    browser.close()
print("Browser verification passed")
```

See [references/verification.md](references/verification.md) for extended templates with button-click testing and API response validation.

### Step 6: Serve & Expose

```python
# Simple tier
get_preview_url(port=8050, command="cd dashboard && python -m http.server 8050 --bind 0.0.0.0", title="AAPL Dashboard")

# FastAPI + HTML tier / Complex tier
get_preview_url(port=8050, command="bash dashboard/start.sh", title="Stock Dashboard")
```

**Local verification before `get_preview_url`** — the Playwright tier needs the server already running, so start it from `run_command` with `&` and its output sent to a file (see above). Do NOT use `subprocess.Popen` from `execute_code` — the process becomes a zombie when the tool-call shell exits.

### Step 7: Iterate

After the user sees the preview, adjust layout, data, or charts based on feedback.

## Data Integration

Default data sources for common dashboard needs, all with `yfinance` (installed) unless noted:

| Need | Call | Key params |
|------|------|------------|
| Price history | `yf.Ticker(t).history` | `period="1y", interval="1d"` |
| Multi-stock prices | `yf.download([...])` | `tickers, period, interval` |
| Dividends & splits | `yf.Ticker(t).dividends` / `.splits` | ticker |
| Company profile | `yf.Ticker(t).info` | ticker |
| Income statement | `yf.Ticker(t).income_stmt` / `.quarterly_income_stmt` | `quarterly=True` selects the second |
| Balance sheet | `yf.Ticker(t).balance_sheet` / `.quarterly_balance_sheet` | as above |
| Cash flow | `yf.Ticker(t).cashflow` / `.quarterly_cashflow` | as above |
| Valuation & financial comps | build from `info` plus the statements above | one row per ticker |
| Earnings data | `yf.Ticker(t).earnings_dates` | ticker |
| Analyst targets / recommendations | `yf.Ticker(t).analyst_price_targets` / `.recommendations` | ticker |
| Upgrades/downgrades | `yf.Ticker(t).upgrades_downgrades` | ticker |
| Estimates | `yf.Ticker(t).earnings_estimate` / `.revenue_estimate` / `.growth_estimates` | ticker |
| Holders / insider transactions | `yf.Ticker(t).institutional_holders` / `.insider_transactions` | ticker |
| ESG | `yf.Ticker(t).sustainability` | ticker |
| News | `yf.Ticker(t).news` | ticker |
| Ticker search | `yf.Search(query)` | `query, max_results=8` |
| Market-level view | the platform's `get_market_overview` tool | — |
| Sector / industry breakdown | **not available** — neither the library nor the platform exposes it. Build it from the constituents the user names and say the universe is limited to those | — |
| Screener / predefined screens | `yf.screen("day_gainers", count=5)` — present in recent yfinance, but it calls a Yahoo endpoint that may be blocked. Catch the failure instead of assuming it works | `count` |
| Earnings calendar | **not available** — build the view from `earnings_dates` for tickers the user named, and say the calendar covers only those tickers | — |

### Yahoo Finance Field Conventions

Many fields are already in display units — do NOT multiply by 100:

| Field | Unit | Example | Note |
|-------|------|---------|------|
| `regularMarketChangePercent` | % (not decimal) | `0.389` = +0.39% | Do NOT multiply by 100 |
| `dividendYield` | % (not decimal) | `0.41` = 0.41% | Same convention |
| `marketCap` | Absolute USD | `3.71e12` | Divide by 1e9 for $B display |
| `trailingPE` | Ratio | `31.98` | Display directly |

`history()` returns a `DatetimeIndex` and capitalized columns (`Open`, `High`, `Low`, `Close`, `Volume`): call `reset_index()` before building JSON, and use those exact names. `info` is a raw Yahoo dict and is often missing keys — `.get()` with a fallback, never `info["trailingPE"]`.

### `yf.screen` Response Structure

Quotes sit at the top level of the returned dict:

```python
result = yf.screen("day_gainers", count=5)
quotes = result["quotes"]
# Each quote: symbol, regularMarketPrice, regularMarketChangePercent, marketCap, ...
```

### Server-side data fetching

The FastAPI tier runs in the same venv, so `server/main.py` can `import yfinance` directly — there is no MCP hop and nothing to copy into an image. List `yfinance` in `server/requirements.txt` only so the dependency documents itself; it is already installed.

## UI Design Rules

Read the `ui-design` skill for design quality (typography, color, avoiding generic AI aesthetics).

### Theming

A dashboard must **follow the theme it is viewed in** — never ship a fixed palette:

- **In the app**, the viewer injects theme tokens (`--color-bg-page`, `--color-text-primary`, …) that flip with the user's light/dark setting.
- **Standalone** (downloaded and opened directly) no tokens exist, so the dashboard follows the OS via `prefers-color-scheme`.

The **Theme Foundation block** in [references/ui-components.md](references/ui-components.md) §1 implements both: each bridge variable reads the app token first and falls back to an OS-adaptive value. Include that block **verbatim** in every dashboard, then style only with the bridge variables. Canvas/SVG chart code can't read `var()` — read the resolved value with the `pick()` helper (see [references/chart-patterns.md](references/chart-patterns.md)). **Never hardcode a palette hex in styles.**

| Bridge variable | App token | Role |
|---|---|---|
| `--bg-page` | `--color-bg-page` | Page background |
| `--bg-card` | `--color-bg-card` | Card / panel background |
| `--bg-elevated` | `--color-bg-elevated` | Raised surface (menus, popovers) |
| `--bg-subtle` | `--color-bg-subtle` | Zebra rows, quiet fills |
| `--bg-hover` | `--color-bg-hover` | Hover highlight, table headers |
| `--text-primary` | `--color-text-primary` | Primary text |
| `--text-secondary` | `--color-text-secondary` | Labels, captions, axis ticks |
| `--text-tertiary` | `--color-text-tertiary` | De-emphasized text |
| `--border` | `--color-border-muted` | Borders, grid lines |
| `--accent` | `--color-accent-primary` | Links, primary series, active tab |
| `--positive` | `--color-profit` | Gains |
| `--negative` | `--color-loss` | Losses |
| `--warning` | `--color-warning` | Cautions |

Light and dark literal values live **only** in the foundation block — don't restate them elsewhere.

### Layout

- KPI cards in a row at top (price, change, volume, market cap)
- Charts in a responsive 2-column grid below
- Tables full-width at bottom
- No horizontal scroll — everything fits the iframe width
- Use CSS Grid with `auto-fit` and `minmax()` for responsive columns

### Typography

```css
font-family: -apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, sans-serif;
```

| Element | Size |
|---------|------|
| Page title (h1) | `1.5rem` |
| Section title (h2) | `1.125rem` |
| Body text | `0.875rem` |
| Labels / captions | `0.75rem` |
| KPI value | `1.75rem` (bold) |

### Financial Data Formatting

- **Prices**: 2 decimal places with `$` prefix (`$182.52`)
- **Percentages**: 2 decimal places with `%` suffix, color-coded green/red (`+2.34%` / `-1.56%`)
- **Large numbers**: Abbreviated with suffix (`$2.87T`, `$142.5B`, `$3.2M`)
- **Volumes**: Comma-separated (`12,345,678`) or abbreviated (`12.3M`)
- **Dates**: `MMM DD, YYYY` format (`Mar 15, 2026`)

See [references/ui-components.md](references/ui-components.md) for complete CSS and component code.

## FastAPI + HTML Tier — Project Structure

For live-data dashboards without React. FastAPI serves API endpoints and static HTML directly — no npm, no build step. The template files live in this pack's `references/`; `.agents/` is a read-only mount a shell cannot read, so `read_file` each one and `write_file` it into place rather than `cp`.

```
<task>/
├── start.sh             # read references/start.sh, write here
├── server/
│   ├── main.py          # read references/server-main.fastapi-html.py, write here
│   └── requirements.txt # read references/requirements.txt, write here
└── static/
    └── index.html       # single HTML file with fetch() polling
```

### Setup Workflow

1. **Copy the template files** out of `references/` into `<task>/`, then add your API routes to `server/main.py`
2. **Add your Python deps** to `server/requirements.txt` — `fastapi` and `uvicorn` are already installed, and pandas/yfinance are too, so this file is documentation unless you add something new
3. **Write `static/index.html`** with `fetch()` calls to your API routes for live data
4. **Start it**: `cd <task> && nohup bash start.sh > server.log 2>&1 &`, poll port 8050, then `get_preview_url(port=8050, command="bash <task>/start.sh", title="Dashboard")`

### Template Files

**`server/main.py`** (`references/server-main.fastapi-html.py`) — FastAPI skeleton with CORS, `HEAD /`, `/healthz`, and a `StaticFiles` mount for `static/`. `StaticFiles` is the last mount, so it catches every unmatched route.

**`start.sh`** (`references/start.sh`) — the same script for every tier: frees a stale port, builds `frontend/` if there is one, then execs uvicorn. `PORT` overrides the default 8050.

### Key Differences from Complex Tier

- **No `frontend/` directory** — HTML lives in `static/`
- **No npm, no build step** — `start.sh` finds no `frontend/package.json` and goes straight to uvicorn
- **`StaticFiles` mount** — serves `static/` with `html=True`, so `/` resolves to `index.html`
- **`fetch()` for live data** — `setInterval(() => fetch('/api/data').then(...), 30000)`
- **No SPA routing** — a single `index.html`, no client-side router

## Complex Tier — Project Structure

When using FastAPI + Vite/React, scaffold this structure from the templates in `references/`:

```
<task>/
├── start.sh             # read references/start.sh, write here
├── server/
│   ├── main.py          # read references/server-main.py, then add your API routes
│   ├── requirements.txt # read references/requirements.txt, then add your deps
│   ├── routes/          # API route modules (stocks.py, sectors.py)
│   └── models.py        # Pydantic response models
├── frontend/
│   ├── package.json     # Vite + React + chart libraries
│   ├── vite.config.js   # read references/vite.config.js, write here
│   ├── index.html
│   └── src/
│       ├── App.jsx      # Main app with routing/tabs
│       ├── components/  # Chart, KPI, Table components
│       ├── hooks/       # useStockData, useSectorData, etc.
│       └── utils/       # formatters, color helpers
└── verify.py            # from references/verification.md (optional)
```

### Setup Workflow

1. **Copy the template files** out of `references/` into `<task>/` — they work unmodified for port 8050
2. **Add your API routes** to `server/main.py` (the template already has CORS, `HEAD /`, `/healthz` and the static mount)
3. **Add your Python deps** to `server/requirements.txt` (the template lists fastapi + uvicorn, both installed)
4. **Write the frontend** in `frontend/src/` (`vite.config.js` proxies `/api` to a backend on 8051 — that is the dev arrangement, `npm run dev` on 8050 in front of uvicorn on 8051; in the built app `start.sh` puts everything on one port)
5. **Start it**: `cd <task> && nohup bash start.sh > server.log 2>&1 &`, poll port 8050, then `get_preview_url(port=8050, command="bash <task>/start.sh", title="Dashboard")`

### Template Files

**`start.sh`** (`references/start.sh`) — frees a stale listener on `PORT`, runs `npm install && npm run build` in `frontend/` when there is no `frontend/dist` yet, then execs `uvicorn server.main:app` on `0.0.0.0`. Env var overrides: `PORT` (default 8050). Re-running it is safe: an already-answering port is left alone.

**`server/main.py`** (`references/server-main.py`) — FastAPI skeleton with CORS, `HEAD /` (liveness for the platform proxy), `/healthz`, an SPA catch-all for client-side routing (`/tab/news`, `/stocks/AAPL` → `index.html`), and a 503 fallback if the frontend build is missing.

**`server/requirements.txt`** (`references/requirements.txt`) — minimal: fastapi + uvicorn. Append project-specific packages, though pandas, numpy, scipy, matplotlib, plotly and yfinance are already installed.

**`frontend/vite.config.js`** (`references/vite.config.js`) — Vite + React, `host: '0.0.0.0'`, dev server on 8050 with an `/api` proxy to `127.0.0.1:8051`.

> **Critical: the Vite proxy is dev-only.** The `proxy` setting in `vite.config.js` applies only during `npm run dev`; the production build emits plain static files with no proxy. FastAPI must serve both `frontend/dist/` and all `/api/*` routes from the **same port** — the `server-main.py` template already does. Do not run a two-process architecture with a separate static server and API server.

### Complex Tier Gotchas

- **`npm install` needs the registry.** It has to work at build time; if egress is blocked the build fails and Complex tier is not available for this task — fall back to FastAPI + HTML and say so instead of shipping an unbuilt SPA.
- **`frontend/dist` caches across restarts** because files survive and processes do not: `start.sh` skips the rebuild when the directory is already there. Delete it after changing frontend source, or the preview serves the old bundle.
- **Bind `0.0.0.0`**, not `127.0.0.1` or `localhost` — the preview proxy reaches the sandbox from outside the process.
- **Logs**: `server.log`, plus uvicorn's own stderr, which `nohup` also sends there. Read it before guessing why the page is blank.
- **No containers**: there is no Docker engine, no `docker build`, no `--network host` flag and no image cache. Everything above is a plain process on the sandbox machine.

## Chart Libraries

### Simple Tier (CDN-loaded, no install)

| Library | CDN URL | Best for |
|---------|---------|----------|
| **Chart.js** | `https://cdn.jsdelivr.net/npm/chart.js@4/dist/chart.umd.min.js` | Line, bar, pie, doughnut, area |
| **Plotly.js** | `https://cdn.plot.ly/plotly-2.35.2.min.js` | Candlestick, heatmap, treemap |
| **Lightweight Charts** | `https://unpkg.com/lightweight-charts@4/dist/lightweight-charts.standalone.production.js` | TradingView-style candlestick |

Default to **Chart.js**. Use Plotly for candlesticks/heatmaps. Lightweight Charts only for TradingView-style.

### Complex Tier (npm packages)

| Library | Package | Best for |
|---------|---------|----------|
| **Recharts** | `recharts` | Composable React charts — line, bar, area, pie |
| **Plotly React** | `react-plotly.js plotly.js` | Candlestick, heatmap, treemap |
| **Lightweight Charts** | `lightweight-charts` | TradingView-style financial charts |

Default to **Recharts**. Use Plotly for advanced financial charts.

See [references/chart-patterns.md](references/chart-patterns.md) for ready-to-use code snippets.

## Common Dashboard Patterns

### 1. Single Stock Dashboard

**Data**: `yf.Ticker(t).history`, `.info`, `.analyst_price_targets`, `.news`

Layout:
- KPI row: current price, day change %, 52-week range, market cap, P/E
- Price chart (line/candlestick) with volume bars
- Analyst price target range (horizontal bar)
- Recent news list

### 2. Multi-Stock Comparison

**Data**: `yf.download([...])` for the prices, `.info` + the statements for the valuation table

Layout:
- Normalized price overlay chart (base 100)
- Performance bar chart (YTD, 1Y, 3Y returns)
- Valuation comparison table (P/E, EV/EBITDA, P/B, etc.)
- Revenue/earnings growth comparison

### 3. Sector Heatmap

**Data**: `yf.Ticker(t).info` for each constituent the user names — there is no screener endpoint and no sector feed here, so a heatmap has to be built over an explicit list

Layout:
- Treemap colored by daily/weekly performance
- Sector summary cards (top movers, average P/E)
- Top gainers/losers table
- Sector rotation chart

### 4. Earnings Tracker

**Data**: `yf.Ticker(t).earnings_dates`, `.earnings_estimate`, `.revenue_estimate` — there is no earnings calendar here, so the tracker covers the tickers the user named

Layout:
- Calendar view with upcoming earnings dates
- Beat/miss history chart (bar chart with surprise %)
- EPS estimate vs actual trend line
- Revenue estimate revision chart

### 5. Portfolio Monitor

**Data**: `yf.download([...])` for prices, `yf.Ticker(t).info` per holding

Layout:
- Holdings table (ticker, shares, price, value, weight, day P&L)
- Allocation pie chart (by sector/stock)
- Total portfolio value line chart
- Sector exposure bar chart

## Best Practices

### General

- **Data-first**: Fetch and validate ALL data before writing any HTML/React code
- **Fail gracefully**: If a ticker is invalid or API returns empty, show "No data available" — don't crash
- **No console errors**: Verify chart rendering works before calling `get_preview_url`
- **Responsive**: CSS Grid `auto-fit` for layouts. No horizontal scroll at any width
- **Performance**: Resample data if > 1000 rows. Don't load unused chart libraries

### Simple Tier

- **Embed data as JSON**: `<script>const DATA = ${json.dumps(data)}</script>` — never inline raw Python dicts
- **Escape properly**: Always use `json.dumps()` with `ensure_ascii=False` for safe JSON embedding
- **Self-contained**: All CSS in `<style>`, all JS in `<script>`, libraries via CDN `<script src="...">`
- **One HTML file**: Keep everything in a single `index.html` — eliminates path bugs

### Complex Tier

- **Separation of concerns**: FastAPI = data API, Vite/React = UI rendering
- **Pydantic models**: Define response schemas for type safety
- **Component per widget**: One React component per chart/card/table
- **Shared hooks**: `useStockData(ticker)`, `useSectorData(key)` for data fetching
- **Error boundaries**: Wrap chart components so one failure doesn't crash the whole page
- **Single-port production**: the Vite proxy is dev-only. In the built app FastAPI serves both `/api/*` and the SPA from one port
- **`host: '0.0.0.0'`**: Both FastAPI and Vite must bind to `0.0.0.0`, not `127.0.0.1` or `localhost`

## Error Handling & Debugging

| Problem | Solution |
|---------|----------|
| `get_preview_url` returns error | Port already in use, or nothing listening yet. Try 8051, 8052, … and confirm the poll loop answered first |
| Page is blank | Check for JS errors — ensure all `getElementById` targets exist, and read `server.log` |
| Preview URL loads nothing | `get_preview_url` does not start the server. Start it with `run_command` first, poll the port, then call the tool |
| Data is empty | Validate the data source before embedding — check for `None`, empty frames, or a blocked fetch |
| Buttons/inputs do nothing | CSP blocking inline handlers — replace `onclick=` etc. with `addEventListener`. Run CSP self-check |
| FastAPI won't start | Ensure `host='0.0.0.0'` in `uvicorn.run()` |
| Vite won't start | Ensure `--host 0.0.0.0` flag and check if port is free |
| CORS errors | Add `CORSMiddleware` to FastAPI or use Vite proxy |
| Charts don't render | CDN scripts must load before chart initialization — use `DOMContentLoaded` event |
| Iframe shows "refused to connect" | Server not ready yet — add a small delay or retry logic |
| HEAD / returns 404 or 405 | Add `@app.head("/")` as its own function — don't stack with `/healthz` (use `server-main.py` template) |
| SPA deep route returns 404 | Add catch-all `@app.get("/{full_path:path}")` that serves `index.html` for non-file paths (use `server-main.py` template) |
| `start.sh` fails on restart | It is idempotent by design: an answering port is left alone, a stale one is freed with `fuser -k`. Read `server.log` for what actually failed |
| `ModuleNotFoundError: tools.*` | There are no `tools.*` MCP modules here — `import yfinance` directly |
| `npm install` fails while building the frontend | Registry egress is blocked. Complex tier is unavailable for this task; fall back to FastAPI + HTML |
| `get_preview_url` not in the tool list | The deployment has no preview-capable sandbox (see Availability). Deliver `html-report` instead and say so |
| Playwright `ERR_CONNECTION_REFUSED` | Use `127.0.0.1:PORT` not `localhost` — the sandbox resolves `localhost` to IPv6 (`::1`) first |
| Background server died / `<defunct>` | Start it from `run_command` with `&` and its output sent to a file — do NOT use `subprocess.Popen` from `execute_code` (the process becomes a zombie when the tool-call shell exits) |

## Quality Checklist

Before calling `get_preview_url`:

**Data & Code**
- [ ] All data fetched and validated (no empty dataframes or None values)
- [ ] Files written to `<task>/` directory
- [ ] JSON data properly escaped with `json.dumps()`
- [ ] All chart containers exist in HTML before JS tries to reference them

**CSP Safety**
- [ ] No inline event handlers (`onclick`, `oninput`, `onchange`, etc.) — all events via `addEventListener`
- [ ] No `eval()`, `new Function()`, or string-based `setTimeout()`
- [ ] No `javascript:` URLs
- [ ] CSP self-check grep passes (no matches)

**Verification**
- [ ] Tier 1: JS syntax check passed (`node --check` on extracted script blocks)
- [ ] Tier 2: Playwright verification passed (for interactive dashboards with buttons/filters/tabs)

**Serving**
- [ ] Server binds to `0.0.0.0` (not `127.0.0.1` or `localhost`)
- [ ] Correct port used (default 8050)
- [ ] `get_preview_url` records a command that is idempotent, so re-running it after a restart brings the same URL back
- [ ] Complex tier: `start.sh` copied out of `references/`, and `frontend/dist` rebuilt after any frontend change
- [ ] Complex tier: FastAPI includes `HEAD /` endpoint (use `server-main.py` template)

**UI Quality**
- [ ] Theme foundation block included verbatim; only bridge variables (and `pick()` for canvas colors) used — no palette hexes in styles
- [ ] Renders correctly in **both** light and dark
- [ ] Responsive layout — no horizontal scroll
- [ ] Financial numbers properly formatted (currency, %, abbreviations)
- [ ] Title passed to `get_preview_url` is descriptive (e.g., "AAPL Stock Dashboard", not "Preview")

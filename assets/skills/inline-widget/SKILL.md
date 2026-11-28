---
name: inline-widget
description: "Interactive HTML visualizations - charts, metric cards, data tables - as one self-contained HTML file published as a document; this deployment has no inline chat rendering. Triggers on inline widget, chart in chat, quick visualization, interactive table."
---

# Inline Widget

## Availability in this deployment

**No inline-widget surface.** This deployment has no `ShowWidget` tool, so nothing can
be rendered inside the chat. Deliver the same HTML as a file and publish it with
`publish_artifact`, telling the user it opens as a document rather than appearing
inline. Everything below about HTML, CSS, layout and chart choices still applies to
that file; the `ShowWidget` API, the sandboxed-iframe and CSP rules, `sendPrompt()`
and `window.__WIDGET_DATA__` are host features that do not exist here — embed the
data in the file instead of passing `data_files`.

**Files this deployment does not ship.** This asset is the `SKILL.md` only. Where the
text below points at a `references/`, `scripts/`, `assets/` or `TROUBLESHOOTING.md`
file from the original skill pack, treat it as background you must reconstruct from
the rules stated here — not as a file you can open. If the user's workspace holds a
copy of the pack, read it there and say that is where it came from.


Build interactive HTML/SVG visualizations — charts, metric cards, data tables — as one
self-contained HTML file. The upstream product renders them inline in the chat with
`ShowWidget`; this deployment has no such tool (see Availability), so the same HTML is
written to the task directory and published with `publish_artifact`, and the user opens
it as a document. Everything below about making a visualization **interactive and
explorable** still applies: something the user can sort, filter, toggle and hover over,
not just a static picture.

## When to Use

- User wants a **quick visualization** embedded in the conversation (chart, metric card, data table)
- The visualization is **self-contained** — all data is embedded in the HTML, no server needed
- User wants **interactivity** within the chat: buttons, toggles, hover effects, animated charts
- The output is a **single view** — not a multi-page app or dashboard that needs routing

**Use `interactive-dashboard` instead if:** User needs a multi-page web app, server-side data, live data refresh, or complex interactivity requiring React/FastAPI.

Read the `ui-design` skill for design quality — its color discipline, chart restraint, and anti-slop principles apply here too. Its font pairings and type scale, though, are for full documents; a widget sits on the chat surface, so use the host-font typography rules below instead.

## Delivery surface

```
write_file("<task>/widget.html", <the full HTML document>)
publish_artifact(path="<task>/widget.html", title=<what the user sees>)
```

- The file is a **complete HTML document** here — nothing wraps it, so include
  `<!DOCTYPE html>`, `<html>`, `<head>` and `<body>`.
- All data is **embedded or fetched by the page itself**: there is no `data_files`
  argument and no `window.__WIDGET_DATA__`; write the JSON into a `<script>` block, or
  fetch a file that sits next to the page.
- No theme variables are injected and there is no `sendPrompt()` bridge: define the
  `--color-*` properties yourself (the tables below give the naming convention and the
  light literals), and drop any follow-up-prompt affordance.
- CDN `<script>` tags work only where the user's browser has network access. If the
  page has to work offline, inline the library or hand-roll the chart.

## Layout

A standalone page owns the whole viewport, so the upstream iframe rules do not apply:
the body carries the page background and normal padding, and inner cards use the theme
variables with literals as fallbacks. Keep chart containers `position: relative`, and
give each card its own border and radius instead of relying on a transparent shell.

### Inner Elements — Use Theme Variables

Inner cards, sections, and components should use CSS variables for styling, always in the fallback form:

```css
/* Card */
background: var(--color-bg-card, #ffffff);
border: 0.5px solid var(--color-border-muted, #e4e1dc);
border-radius: 8px;
padding: 16px;

/* Metric card */
background: var(--color-bg-subtle, #f4f2ee);
border: 0.5px solid var(--color-border-muted, #e4e1dc);
border-radius: 8px;
```

Nothing injects these variables here, so the fallback is what renders. Use the light
literals from the `html-report` skill's theme table, and add a dark-mode block if the
page should follow the system theme.

### Positioning

- `position: fixed` is fine on a standalone page; the iframe-sizing constraint is gone
- Use `position: relative` for chart containers
- Avoid nested scroll areas — the page scrolls normally

## Theme Variables

The upstream host injects these; nothing injects them here, so declare each one you use
and keep the names (they are the shared convention across the deliverable skills):

| Variable | Purpose |
|----------|---------|
| `--color-bg-page` | Page background |
| `--color-bg-card` | Card/panel background |
| `--color-bg-elevated` | Elevated surface |
| `--color-bg-subtle` | Subtle/muted background |
| `--color-bg-hover` | Hover state background |
| `--color-text-primary` | Primary text |
| `--color-text-secondary` | Secondary/muted text |
| `--color-text-tertiary` | Hint/label text |
| `--color-border-muted` | Default border (use with 0.5px) |
| `--color-accent-primary` | Brand/accent color |
| `--color-profit` | Positive/gain (green) |
| `--color-loss` | Negative/loss (red) |
| `--color-warning` | Warning (amber) |
| `--color-info` | Info (blue) |
| `--color-success` | Success (green) |

**Never hardcode colors** like `#333` or `rgb(...)` for text, backgrounds, or borders — they break in dark mode. Author every color as `var(--color-x, #lightLiteral)`: the injected variable always wins in chat, and the fallback keeps the widget legible on its secondary surfaces. The only exception is chart canvas colors — Chart.js canvas cannot read CSS variables; resolve them via `getComputedStyle` with a literal fallback.

## Charts (Chart.js)

Load Chart.js from CDN and follow these rules:

```html
<!-- Wrapper div with explicit height — REQUIRED -->
<div style="position: relative; height: 200px;">
  <canvas id="myChart"></canvas>
</div>

<script src="https://cdn.jsdelivr.net/npm/chart.js"></script>
<script>
  // Read CSS variables for chart colors (canvas can't use var());
  // the literal fallback covers the widget opened outside the chat surface.
  var cs = getComputedStyle(document.documentElement);
  function pick(name, fallback) { return cs.getPropertyValue(name).trim() || fallback; }
  var accent = pick('--color-accent-primary', '#1f5fb4');
  var border = pick('--color-border-muted', '#e4e1dc');

  new Chart(document.getElementById('myChart'), {
    type: 'line',
    data: {
      labels: [...],
      datasets: [{
        data: [...],
        borderColor: accent,
        backgroundColor: accent + '20',
        tension: 0.4,
        fill: true
      }]
    },
    options: {
      responsive: true,
      maintainAspectRatio: false,
      plugins: { legend: { display: true } },
      scales: {
        y: { grid: { color: border } },
        x: { grid: { display: false } }
      }
    }
  });
</script>
```

**Key rules:**
- Set height on the **wrapper div**, never on the canvas
- Always use `responsive: true, maintainAspectRatio: false`
- Use UMD build from CDN (sets `window.Chart` global)
- Read CSS variables via `getComputedStyle` with a literal fallback (`pick()`) for chart colors

## Typography

- Font: inherited from host (`-apple-system, BlinkMacSystemFont, 'Segoe UI', sans-serif`)
- Weight: favor **400** (regular) and **500** (medium); use 600 sparingly for a key figure or heading. Avoid 700 — it reads heavy on the chat surface
- Heading sizes: h1 = 22px, h2 = 18px, h3 = 16px (all weight 500)
- Body: 14-16px, weight 400
- Use **sentence case** — no Title Case or ALL CAPS (except short metric labels)

## Interactivity

### Make it explorable

A widget runs JavaScript, so prefer something the user can **poke at**, not just read. When the data supports it, reach for:

- **Sortable / filterable tables** — click a header to sort by P&L or weight; filter to a sector or watchlist.
- **Series & metric toggles** — show/hide chart series, switch price ↔ % change, flip timeframe (1M / 6M / 1Y).
- **Hover detail** — tooltips on chart points and table rows that surface the underlying numbers.
- **What-if inputs** — a slider or field that recomputes a figure live (drag a growth rate, watch the projection update).
- **Tabs / segmented views** — split a dense widget (Overview / Holdings / Performance) so the reader drills in.

It all runs **client-side over the embedded data** — never `fetch()` a non-CDN origin (CSP blocks it; use `data_files` for anything large). Keep a meaningful default state so the widget reads correctly before any interaction. Use `sendPrompt()` only when the next step genuinely belongs back in the chat (a new query, a deeper analysis) — handle exploration the widget can do itself in-place.

### sendPrompt()

Call `sendPrompt('text')` from buttons to trigger a follow-up chat message:

```html
<button onclick="sendPrompt('Show detailed revenue breakdown')"
        style="padding: 8px 16px; background: var(--color-accent-primary); color: white;
               border: none; border-radius: 6px; cursor: pointer;">
  Revenue Details ↗
</button>
```

Add a **↗ arrow** on buttons that call `sendPrompt()` to signal they trigger a chat action.

### Refresh / Animation

`setInterval` and `requestAnimationFrame` work normally for animations and live tickers:

```javascript
setInterval(function() {
  // Update prices, rotate data, animate
  updateDisplay();
}, 3000);
```

## File Data

A standalone page has no file bridge. Two workable routes:

1. **Embed it**: generate the JSON with `execute_code` and paste it into a
   `<script id="data" type="application/json">` block in the HTML.
2. **Fetch it**: write the data file next to the page and `fetch("./chart_data.json")`
   from the page. This needs the user to open the folder over `http` (or a browser that
   allows local file reads), so say which one you produced.

```python
# execute_code: generate the numbers, then the page
import json
data = {"labels": ["Q1", "Q2", "Q3"], "values": [100, 150, 200]}
with open("<task>/chart_data.json", "w") as f:
    json.dump(data, f)
```

Keep embedded datasets small — under a few hundred KB — and aggregate or sample
anything larger before putting it in a page the user has to load.

## Checks before publishing

Nothing validates the file here, so run these yourself:

| Check | Why |
|---|---|
| Open it and look at it (or read the HTML back and sanity-check the structure) | There is no host rejection to catch a broken page |
| A `ResizeObserver` that resizes its own container | It can loop; size from the viewport instead |
| `window.top.*` / `window.parent.*` | There is no parent frame; the reference fails silently |
| Background/border on the outermost element | Was an iframe rule; on a standalone page give the body a real background |

## Design Patterns

### Metric Cards Row

```html
<div style="display: grid; grid-template-columns: repeat(auto-fit, minmax(150px, 1fr)); gap: 12px; margin-bottom: 16px;">
  <div style="background: var(--color-bg-subtle); padding: 14px 16px; border-radius: 8px; border: 0.5px solid var(--color-border-muted);">
    <div style="font-size: 11px; color: var(--color-text-tertiary); text-transform: uppercase; letter-spacing: 0.06em; margin-bottom: 6px;">Revenue</div>
    <div style="font-size: 24px; font-weight: 500;">$2.4M</div>
    <div style="font-size: 12px; color: var(--color-profit);">+12.5%</div>
  </div>
  <!-- more cards... -->
</div>
```

### Data Table

```html
<table style="width: 100%; border-collapse: collapse; font-size: 14px;">
  <thead>
    <tr style="border-bottom: 0.5px solid var(--color-border-muted);">
      <th style="text-align: left; padding: 8px; color: var(--color-text-secondary); font-weight: 500; font-size: 12px;">Symbol</th>
      <th style="text-align: right; padding: 8px; color: var(--color-text-secondary); font-weight: 500; font-size: 12px;">Price</th>
    </tr>
  </thead>
  <tbody>
    <tr style="border-bottom: 0.5px solid var(--color-border-muted);">
      <td style="padding: 8px; font-weight: 500;">AAPL</td>
      <td style="text-align: right; padding: 8px;">$213.18</td>
    </tr>
  </tbody>
</table>
```

### Section with Chart

```html
<div style="background: var(--color-bg-card); border-radius: 8px; border: 0.5px solid var(--color-border-muted); padding: 16px; margin-bottom: 16px;">
  <div style="font-size: 16px; font-weight: 500; margin-bottom: 12px;">Performance</div>
  <div style="position: relative; height: 200px;">
    <canvas id="perfChart"></canvas>
  </div>
</div>
```

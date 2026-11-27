#!/usr/bin/env node
/**
 * 前端接口缺口探针：用系统 Chrome 走一遍主要页面，记录每条 /api/v1 请求的
 * 状态码与控制台错误，输出一份"前端实际调用 × 后端响应"的清单。
 *
 * 用法（后端与 vite dev 都要在跑）：
 *   node scripts/api-gap-probe.mjs http://127.0.0.1:5273 /tmp/api-gaps.json
 *
 * 为什么不用手写清单：接口形状对不对是编译器管不了的，只有真页面跑一遍才知道
 * 谁在 404、谁返回 undefined。
 */
import { chromium } from '@playwright/test';
import { writeFileSync } from 'node:fs';

const base = process.argv[2] ?? 'http://127.0.0.1:5273';
const out = process.argv[3] ?? '/tmp/api-gaps.json';
const threadId = process.env.PROBE_THREAD ?? '';

const pages = [
  ['dashboard', '/dashboard'],
  ['home', '/'],
  ['chat', threadId ? `/chat/t/${threadId}` : '/chat'],
  ['new-chat', '/chat'],
  ['automations', '/automations'],
  ['plugins', '/plugins'],
  ['computers', '/computers'],
  ['settings', '/settings'],
  ['store', '/store'],
  ['research', '/research/NVDA'],
];

const browser = await chromium.launch({ channel: 'chrome', headless: true });
const report = { base, pages: [] };

for (const [name, path] of pages) {
  const ctx = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  const page = await ctx.newPage();
  const calls = new Map();
  const consoleErrors = [];

  page.on('response', async (res) => {
    const url = res.url();
    if (!url.includes('/api/v1/') && !url.includes('/ws/v1/')) return;
    const u = new URL(url);
    const key = `${res.request().method()} ${u.pathname}`;
    const entry = calls.get(key) ?? { method: res.request().method(), path: u.pathname, statuses: {} };
    const s = String(res.status());
    entry.statuses[s] = (entry.statuses[s] ?? 0) + 1;
    calls.set(key, entry);
  });
  page.on('console', (m) => {
    if (m.type() === 'error') consoleErrors.push(m.text().slice(0, 220));
  });
  page.on('pageerror', (e) => consoleErrors.push('PAGEERROR ' + String(e).slice(0, 220)));

  try {
    await page.goto(base + path, { waitUntil: 'networkidle', timeout: 20000 });
  } catch {
    /* 页面自己会重试；探针只关心这段时间里发生了什么 */
  }
  await page.waitForTimeout(2500);

  const failed = [...calls.values()]
    .filter((c) => Object.keys(c.statuses).some((s) => s.startsWith('4') || s.startsWith('5')))
    .sort((a, b) => a.path.localeCompare(b.path));

  report.pages.push({ name, path, total: calls.size, failed, consoleErrors });
  await ctx.close();
  console.log(`${name.padEnd(12)} ${calls.size} 个接口, ${failed.length} 个失败`);
}

const totals = new Map();
for (const p of report.pages) {
  for (const f of p.failed) {
    for (const [s, n] of Object.entries(f.statuses)) {
      if (!s.startsWith('4') && !s.startsWith('5')) continue;
      const key = `${f.method} ${f.path} -> ${s}`;
      totals.set(key, (totals.get(key) ?? 0) + n);
    }
  }
}
report.summary = [...totals.entries()].sort((a, b) => b[1] - a[1]).map(([k, n]) => ({ call: k, count: n }));

writeFileSync(out, JSON.stringify(report, null, 2));
console.log(`\n写入 ${out}`);
console.log(`失败接口 ${report.summary.length} 种`);
await browser.close();

/* global process, console -- Node globals; this root scratch script is outside the node-globals block for scripts/ */
import { chromium } from '@playwright/test';
const url = process.argv[2]; const out = process.argv[3];
const b = await chromium.launch({ channel: 'chrome', headless: true });
const ctx = await b.newContext({ viewport: { width: 1440, height: 900 } });
const p = await ctx.newPage();
const errs = [];
p.on('console', m => { if (m.type() === 'error') errs.push(m.text().slice(0,200)); });
p.on('pageerror', e => errs.push('PAGEERROR ' + String(e).slice(0,200)));
await p.goto(url, { waitUntil: 'networkidle', timeout: 25000 }).catch(()=>{});
await p.waitForTimeout(3000);
await p.screenshot({ path: out });
console.log('errors:', errs.slice(0,5).join(' || ') || 'none');
await b.close();

#!/usr/bin/env node
// 生成 docs/progress.html：把契约总表、已实现路由、批次规格合成一张进度看板。
//
// 数据源（全部是仓库里既有文件，不手写数字）：
//   contract/api-contract.json        342 条前端调用 → 后端契约
//   contract/implemented-routes.json  --dump-routes 的输出
//   contract/v1-scope.md              每条路由的决策（替换/简化/保留/暂缓）
//   scripts/batches.data.mjs          批次规格（与 gen-batch-docs.mjs 共用）
//
// 用法：node scripts/gen-progress.mjs [--check]

import { readFileSync, writeFileSync, existsSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { BATCHES } from './batches.data.mjs';

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..');
const read = (p) => JSON.parse(readFileSync(join(ROOT, p), 'utf8'));

const contract = read('contract/api-contract.json').routes;
// 与 check-contract.mjs 一致的归一化：`{path:path}`（FastAPI）与 `{*path}`（axum）
// 是同一条路由。
const normalizePath = (path) => path.replace(/\{[^}]+\}/g, '{}');
const implemented = new Set(
  read('contract/implemented-routes.json').map(
    (r) => `${r.method} ${normalizePath(r.path)}`,
  ),
);

// 决策表：一条路由是"设计上被取代/暂缓"还是"真的待办"
const decisions = new Map();
for (const m of readFileSync(join(ROOT, 'contract/v1-scope.md'), 'utf8').matchAll(
  /^\| (GET|POST|PUT|PATCH|DELETE) \| `([^`]+)` \| (替换|保留|简化|暂缓|待定) \|/gm,
)) {
  decisions.set(`${m[1]} /api/v1${m[2]}`, m[3]);
}

// 待确认（券商/交易域）与不做：单独一档，别混进"未排期"
const pendingPatterns = [
  [/^\/api\/v1\/orders/, '券商域待确认'],
  [/\/users\/me\/portfolio/, '券商域待确认'],
  [/\/users\/me\/trading-permission/, '券商域待确认'],
  [/^\/api\/v1\/sec-proxy/, '安全代理待定'],
];

const excluded = {
  'GET /api/v1/workspaces/quota': '移交 roost-console',
  'GET /api/v1/mcp/brokerages': '券商连接不做',
  'PATCH /api/v1/mcp/brokerages/{name}/enabled': '券商连接不做',
  'GET /api/v1/mcp/brokerages/{name}/icon': '券商连接不做',
};

const rows = contract.map((r) => {
  const key = `${r.method} ${r.path}`;
  const done = implemented.has(`${r.method} ${normalizePath(r.path)}`);
  const decision = decisions.get(key) ?? '保留';
  const batch = BATCHES.find((b) => b.patterns.some((p) => p.test(r.path)));
  let status = 'todo';
  let pendingNote = null;
  for (const [re, note] of pendingPatterns) {
    if (re.test(r.path)) pendingNote = note;
  }
  if (done) status = 'done';
  else if (excluded[key]) status = 'excluded';
  else if (pendingNote) status = 'pending';
  else if (decision === '替换') status = 'replaced';
  else if (decision === '暂缓') status = 'deferred';
  return {
    method: r.method,
    path: r.path,
    batch: batch ? `${batch.id} ${batch.title}` : status === 'pending' || status === 'excluded' ? '—（待确认/不做）' : '未排期',
    batchId: batch?.id ?? '99',
    slug: batch?.slug ?? 'unassigned',
    status,
    note: excluded[key] ?? pendingNote ?? (decision === '替换' ? '被 thread/turn/item 取代' : decision === '暂缓' ? 'v1 暂缓' : ''),
  };
});

const counts = { done: 0, todo: 0, replaced: 0, deferred: 0, excluded: 0, pending: 0 };
for (const r of rows) counts[r.status] += 1;
const total = rows.length;

// 我们自己新增、dsalpha 总表里没有的接口
const contractKeys = new Set(
  contract.map((r) => `${r.method} ${normalizePath(r.path)}`),
);
const extra = [...implemented].filter((k) => !contractKeys.has(k)).sort();

const byBatch = new Map();
for (const b of BATCHES) byBatch.set(`${b.id} ${b.title}`, { spec: b, rows: [] });
for (const r of rows) {
  if (!byBatch.has(r.batch)) byBatch.set(r.batch, { spec: null, rows: [] });
  byBatch.get(r.batch).rows.push(r);
}

const esc = (s) =>
  String(s).replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' })[c]);

const ICON = { done: '✅', todo: '☐', replaced: '⇄', deferred: '⊘', excluded: '⊖', pending: '⏳' };
const LABEL = { done: '已实现', todo: '待实现', replaced: '已取代', deferred: '暂缓', excluded: '不做/移交', pending: '待确认' };

const batchRows = [...byBatch.entries()]
  .sort((a, b) => a[0].localeCompare(b[0]))
  .map(([name, { spec, rows: list }]) => {
    const done = list.filter((r) => r.status === 'done').length;
    const pct = list.length ? Math.round((done / list.length) * 100) : 0;
    const link = spec ? `<a href="./batches/batch-${spec.id}-${spec.slug}.md">batch-${spec.id}</a>` : '—';
    return `<tr>
      <td>${esc(name)}</td>
      <td>${list.length}</td>
      <td>${done}</td>
      <td><div class="bar"><i style="width:${pct}%"></i></div><span class="pct">${pct}%</span></td>
      <td>${link}</td>
    </tr>`;
  })
  .join('\n');

const sections = [...byBatch.entries()]
  .sort((a, b) => a[0].localeCompare(b[0]))
  .map(([name, { spec, rows: list }]) => {
    const items = list
      .sort((x, y) => x.path.localeCompare(y.path))
      .map(
        (r) => `<li class="row ${r.status}">
          <span class="ic">${ICON[r.status]}</span>
          <code>${esc(r.method)}</code>
          <span class="path">${esc(r.path.replace('/api/v1/', '/'))}</span>
          <span class="b ${r.status}">${LABEL[r.status]}</span>
          ${r.note ? `<span class="note">${esc(r.note)}</span>` : ''}
        </li>`,
      )
      .join('\n');
    const open = spec && (spec.id === '01' || spec.id === '03') ? 'open' : '';
    return `<details ${open}>
      <summary>${esc(name)} <span class="muted">(${list.length})</span></summary>
      <ul class="rows">${items}</ul>
    </details>`;
  })
  .join('\n');

const html = `<!doctype html>
<html lang="zh-CN"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>roostbot 进度看板</title>
<style>
  :root { --bg:#0f1115; --panel:#171a21; --line:#2a2f3a; --fg:#e6e8ee; --muted:#8b93a7;
          --done:#3fb950; --todo:#4a5163; --replaced:#a371f7; --deferred:#7d8590; --ex:#f0883e; }
  * { box-sizing:border-box }
  body { margin:0; padding:32px; background:var(--bg); color:var(--fg);
         font:14px/1.6 ui-sans-serif,-apple-system,"PingFang SC","Microsoft YaHei",sans-serif }
  h1 { margin:0 0 4px; font-size:22px }
  .sub { color:var(--muted); margin-bottom:24px }
  .sub code { color:var(--fg) }
  .cards { display:grid; grid-template-columns:repeat(auto-fit,minmax(150px,1fr)); gap:12px; margin-bottom:24px }
  .card { background:var(--panel); border:1px solid var(--line); border-radius:10px; padding:14px 16px }
  .card b { display:block; font-size:24px; line-height:1.2 }
  .card span { color:var(--muted); font-size:12px }
  table { width:100%; border-collapse:collapse; background:var(--panel);
          border:1px solid var(--line); border-radius:10px; overflow:hidden; margin-bottom:24px }
  th,td { padding:8px 12px; text-align:left; border-bottom:1px solid var(--line); font-size:13px }
  th { color:var(--muted); font-weight:500 }
  tr:last-child td { border-bottom:0 }
  .bar { display:inline-block; width:120px; height:6px; background:#242a35; border-radius:3px; vertical-align:middle }
  .bar i { display:block; height:100%; background:var(--done); border-radius:3px }
  .pct { margin-left:8px; color:var(--muted); font-size:12px }
  details { background:var(--panel); border:1px solid var(--line); border-radius:10px;
            margin-bottom:10px; padding:10px 14px }
  summary { cursor:pointer; font-weight:600 }
  .muted { color:var(--muted); font-weight:400 }
  ul.rows { list-style:none; margin:10px 0 0; padding:0 }
  .row { display:flex; align-items:center; gap:10px; padding:4px 0; border-top:1px dashed var(--line) }
  .row .ic { width:16px; text-align:center }
  .row code { color:#d2a8ff; min-width:58px }
  .row .path { color:var(--fg); font-family:ui-monospace,SFMono-Regular,Menlo,monospace; font-size:12.5px }
  .row.done .path { color:var(--muted) }
  .row.replaced .path, .row.deferred .path { color:var(--muted); text-decoration:line-through }
  .b { margin-left:auto; font-size:11px; padding:1px 8px; border-radius:999px; border:1px solid var(--line); white-space:nowrap }
  .b.done { color:var(--done); border-color:#1f4029 }
  .b.todo { color:var(--muted) }
  .b.replaced { color:var(--replaced); border-color:#3a2d5a }
  .b.deferred { color:var(--deferred); border-color:#333 }
  .b.excluded { color:var(--ex); border-color:#4a3320 }
  .b.pending { color:#d29922; border-color:#4a3a12 }
  .note { color:var(--muted); font-size:12px }
  footer { color:var(--muted); font-size:12px; margin-top:24px }
  a { color:#58a6ff }
</style></head>
<body>
<h1>roostbot 进度看板</h1>
<div class="sub">数据来自 <code>contract/api-contract.json</code>（${total} 条）、
<code>contract/v1-scope.md</code>（决策）与 <code>--dump-routes</code>（已实现）。
重新生成：<code>node scripts/gen-progress.mjs</code>；批次规格见 <a href="./batches/README.md">docs/batches</a>。</div>

<div class="cards">
  <div class="card"><b>${counts.done} / ${total}</b><span>契约命中（${((counts.done / total) * 100).toFixed(1)}%）</span></div>
  <div class="card"><b>${counts.todo}</b><span>待实现</span></div>
  <div class="card"><b>${counts.replaced}</b><span>已取代（设计如此）</span></div>
  <div class="card"><b>${counts.deferred + counts.excluded}</b><span>暂缓 / 不做</span></div>
  <div class="card"><b>${counts.pending}</b><span>待确认（券商/交易域）</span></div>
  <div class="card"><b>${extra.length}</b><span>新增接口（总表外）</span></div>
</div>

<table>
  <thead><tr><th>批次</th><th>条数</th><th>已完成</th><th>进度</th><th>文档</th></tr></thead>
  <tbody>${batchRows}</tbody>
</table>

${sections}

<details>
  <summary>新增接口（不在 dsalpha 总表里） <span class="muted">(${extra.length})</span></summary>
  <ul class="rows">
    ${extra
      .map(
        (k) => `<li class="row done"><span class="ic">✅</span>
          <code>${esc(k.split(' ')[0])}</code>
          <span class="path">${esc(k.split(' ')[1].replace('/api/v1/', '/'))}</span>
          <span class="b done">已实现</span></li>`,
      )
      .join('\n')}
  </ul>
</details>

<footer>
  图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓 ｜ ⊖ 不做或已移交。<br>
  状态判定顺序：已实现 → 明确不做/移交 → 契约决策（替换/暂缓）→ 待实现。
</footer>
</body></html>
`;

const out = join(ROOT, 'docs/progress.html');
if (process.argv.includes('--check')) {
  if (!existsSync(out)) { console.error('缺少 docs/progress.html'); process.exit(1); }
  const same = readFileSync(out, 'utf8') === html;
  console.log(same ? '一致' : '不一致：请重新运行生成命令');
  process.exit(same ? 0 : 1);
}
writeFileSync(out, html);
console.log(
  `docs/progress.html 已生成：done=${counts.done} todo=${counts.todo} replaced=${counts.replaced} ` +
  `deferred=${counts.deferred} excluded=${counts.excluded} extra=${extra.length}`,
);

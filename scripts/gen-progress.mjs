#!/usr/bin/env node
// 生成 docs/progress.html：把契约总表、已实现路由、批次计划合成一张可读的进度看板。
//
// 数据源（全部是仓库里的既有文件，不手写数字）：
//   contract/api-contract.json      342 条前端调用 → 后端契约
//   contract/implemented-routes.json  --dump-routes 的输出
//   docs/design/api-batches.md       批次归属（这里用模块 → 批次的映射表）
//
// 用法：node scripts/gen-progress.mjs [--check]
//   --check 只校验生成结果与磁盘上的一致（不给 CI 用，供人手动确认）

import { readFileSync, writeFileSync, existsSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..');
const read = (p) => JSON.parse(readFileSync(join(ROOT, p), 'utf8'));

const contract = read('contract/api-contract.json').routes;
const implemented = new Set(
  read('contract/implemented-routes.json').map((r) => `${r.method} ${r.path}`),
);

// 模块 → 批次。这里刻意手写：批次是"人的决策"，不该从路径猜。
const batchOf = {
  workspaces: '1 工作区与文件',
  users: '2 用户中心',
  threads: '3 线程与审批',
  artifacts: '4 制品',
  mcp: '5 MCP',
  bots: '6 多智能体（bot/room/dm）',
  rooms: '6 多智能体（bot/room/dm）',
  dm: '6 多智能体（bot/room/dm）',
  automations: '7 自动化',
  'market-data': '8 行情与记忆',
  market: '8 行情与记忆',
  memo: '8 行情与记忆',
  memory: '8 行情与记忆',
  knowledge: '8 行情与记忆',
  skills: '8 行情与记忆',
  insights: '8 行情与记忆',
  'claude-code': '9 支线集成',
  wechat: '9 支线集成',
  plugins: '9 支线集成',
  'public': '9 支线集成',
  'content-desk': '9 支线集成',
  news: '9 支线集成',
  share: '9 支线集成',
};

// 明确不做 / 移交（与 docs/design/api-batches.md §0 对齐）
const excluded = {
  'GET /api/v1/workspaces/quota': '移交 roost-console',
  'GET /api/v1/mcp/brokerages': '券商连接不做',
  'PATCH /api/v1/mcp/brokerages/{name}/enabled': '券商连接不做',
  'GET /api/v1/mcp/brokerages/{name}/icon': '券商连接不做',
};

// 在飞：批次 3 的审批三条（工作树 feat/batch3-approvals）
const inflight = new Set([
  'GET /api/v1/threads/{thread_id}/approvals',
  'GET /api/v1/approvals/{approval_id}',
  'POST /api/v1/approvals/{approval_id}/answer',
]);

const moduleOf = (path) => {
  const m = path.match(/^\/api\/(?:v\d+\/)?([a-z0-9-]+)/);
  return m ? m[1] : 'other';
};

const rows = contract.map((r) => {
  const key = `${r.method} ${r.path}`;
  const mod = moduleOf(r.path);
  const done = implemented.has(key);
  const fly = inflight.has(key);
  const ex = excluded[key];
  return {
    method: r.method,
    path: r.path,
    module: mod,
    batch: batchOf[mod] ?? '未排期',
    status: done ? 'done' : fly ? 'inflight' : ex ? 'excluded' : 'todo',
    note: ex ?? '',
  };
});

// 我们自己新增、dsalpha 总表里没有的接口（健康检查、模型别名、审批…）
const contractKeys = new Set(contract.map((r) => `${r.method} ${r.path}`));
const extra = [...implemented].filter((k) => !contractKeys.has(k)).sort();

const counts = { done: 0, inflight: 0, excluded: 0, todo: 0 };
for (const r of rows) counts[r.status] += 1;
const total = rows.length;

const byBatch = new Map();
for (const r of rows) {
  if (!byBatch.has(r.batch)) byBatch.set(r.batch, []);
  byBatch.get(r.batch).push(r);
}
const batchOrder = [...byBatch.keys()].sort();

const esc = (s) =>
  String(s).replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' })[c]);

const badge = (status) =>
  ({
    done: '<span class="b done">已完成</span>',
    inflight: '<span class="b fly">在飞</span>',
    excluded: '<span class="b ex">不做</span>',
    todo: '<span class="b todo">未开始</span>',
  })[status];

const batchTable = batchOrder
  .map((b) => {
    const list = byBatch.get(b);
    const done = list.filter((r) => r.status === 'done').length;
    const fly = list.filter((r) => r.status === 'inflight').length;
    const pct = Math.round((done / list.length) * 100);
    return `<tr>
      <td>${esc(b)}</td><td>${list.length}</td><td>${done}</td><td>${fly}</td>
      <td><div class="bar"><i style="width:${pct}%"></i></div><span class="pct">${pct}%</span></td>
    </tr>`;
  })
  .join('\n');

const sections = batchOrder
  .map((b) => {
    const list = byBatch.get(b);
    const items = list
      .map(
        (r) => `<li class="row ${r.status}">
          <input type="checkbox" ${r.status === 'done' ? 'checked' : ''} disabled>
          <code>${esc(r.method)}</code>
          <span class="path">${esc(r.path.replace('/api/v1/', '/'))}</span>
          ${badge(r.status)}
          ${r.note ? `<span class="note">${esc(r.note)}</span>` : ''}
        </li>`,
      )
      .join('\n');
    return `<details ${b.startsWith('1 ') || b.startsWith('3 ') ? 'open' : ''}>
      <summary>${esc(b)} <span class="muted">(${list.length})</span></summary>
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
          --done:#3fb950; --fly:#d29922; --todo:#4a5163; --ex:#7d8590; }
  * { box-sizing:border-box }
  body { margin:0; padding:32px; background:var(--bg); color:var(--fg);
         font:14px/1.6 ui-sans-serif,-apple-system,"PingFang SC","Microsoft YaHei",sans-serif }
  h1 { margin:0 0 4px; font-size:22px }
  .sub { color:var(--muted); margin-bottom:24px }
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
  .row code { color:var(--fly); min-width:58px }
  .row .path { color:var(--fg); font-family:ui-monospace,SFMono-Regular,Menlo,monospace; font-size:12.5px }
  .row.done .path { color:var(--muted); text-decoration:line-through }
  .b { margin-left:auto; font-size:11px; padding:1px 8px; border-radius:999px; border:1px solid var(--line) }
  .b.done { color:var(--done); border-color:#1f4029 } .b.fly { color:var(--fly); border-color:#4a3a12 }
  .b.todo { color:var(--muted) } .b.ex { color:var(--ex); border-color:#333 }
  .note { color:var(--ex); font-size:12px; margin-left:8px }
  footer { color:var(--muted); font-size:12px; margin-top:24px }
  a { color:#58a6ff }
</style></head>
<body>
<h1>roostbot 进度看板</h1>
<div class="sub">数据来自 <code>contract/api-contract.json</code>（${total} 条）与 <code>--dump-routes</code>。
重新生成：<code>node scripts/gen-progress.mjs</code></div>

<div class="cards">
  <div class="card"><b>${counts.done} / ${total}</b><span>契约命中（${((counts.done / total) * 100).toFixed(1)}%）</span></div>
  <div class="card"><b>${counts.inflight}</b><span>在飞（批次 3 审批）</span></div>
  <div class="card"><b>${counts.todo}</b><span>未开始</span></div>
  <div class="card"><b>${counts.excluded}</b><span>移交 / 不做</span></div>
  <div class="card"><b>${extra.length}</b><span>新增接口（总表外）</span></div>
</div>

<table>
  <thead><tr><th>批次</th><th>条数</th><th>已完成</th><th>在飞</th><th>进度</th></tr></thead>
  <tbody>${batchTable}</tbody>
</table>

<details>
  <summary>新增接口（不在 dsalpha 总表里） <span class="muted">(${extra.length})</span></summary>
  <ul class="rows">
    ${extra
      .map(
        (k) => `<li class="row done"><input type="checkbox" checked disabled>
          <code>${esc(k.split(' ')[0])}</code>
          <span class="path">${esc(k.split(' ')[1].replace('/api/v1/', '/'))}</span>
          <span class="b done">已实现</span></li>`,
      )
      .join('\n')}
  </ul>
</details>

${sections}

<footer>
  说明：<code>已完成</code> 指 <code>--dump-routes</code> 里有、且与 dsalpha 契约路径一致；
  「在飞」是尚未合并的工作树分支。新增批次后请同步 <code>scripts/gen-progress.mjs</code> 里的 <code>batchOf</code> 映射。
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
console.log(`docs/progress.html 已生成：done=${counts.done} inflight=${counts.inflight} todo=${counts.todo} excluded=${counts.excluded}`);

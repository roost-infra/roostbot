#!/usr/bin/env node
// 生成 v1 施工清单：把前端调用清单逐条标成 保留 / 替换 / 简化 / 暂缓。
//
// 用法: node scripts/gen-scope.mjs [--out contract/v1-scope.md]

import { readFileSync, writeFileSync } from "node:fs";

const args = process.argv.slice(2);
const outFlag = args.indexOf("--out");
const out = outFlag >= 0 ? args[outFlag + 1] : "contract/v1-scope.md";
const manifest = JSON.parse(readFileSync("contract/api-contract.json", "utf8"));

// 决策规则：从上到下，第一条命中生效。
// 决策含义见文件末尾的图例。
const RULES = [
  // ---- 会话：由 thread/turn/item 协议整体替换 ----
  { m: /\/wakeups(\/|$)/, d: "保留", n: "定时唤醒是产品功能，不随会话协议改动" },
  { m: /^\/api\/v1\/threads\/messages$/, d: "替换", n: "→ POST /v1/threads" },
  { m: /^\/api\/v1\/threads\/\{[a-z_]+\}\/messages$/, d: "替换", n: "→ POST /v1/threads/{id}/turns" },
  { m: /\/messages\/stream$/, d: "替换", n: "→ GET /v1/threads/{id}/events（SSE + Last-Event-ID）" },
  { m: /\/messages\/replay$/, d: "替换", n: "→ GET /v1/threads/{id}（历史即 items）" },
  { m: /^\/api\/v1\/threads\/\{[a-z_]+\}\/stream$/, d: "替换", n: "→ 同上，mux 不再需要" },
  { m: /\/watch$/, d: "替换", n: "→ 同一事件流" },
  { m: /\/turns$/, d: "替换", n: "→ GET /v1/threads/{id}（Turn[]）" },
  { m: /\/cancel$/, d: "替换", n: "→ POST /v1/threads/{id}/turns/{tid}/interrupt" },
  { m: /\/retry$/, d: "替换", n: "→ POST /v1/threads/{id}/turns（新 turn，retry_of 字段）" },
  { m: /\/tasks(\/|$)/, d: "替换", n: "→ 子代理 = 独立 thread，走同一事件流" },
  { m: /^\/api\/v1\/runs\//, d: "保留", n: "run 仍是内部概念，前端只用 turn" },
  { m: /^\/api\/v1\/threads\/\{[a-z_]+\}\/(summarize|offload)$/, d: "简化", n: "合并进 POST /v1/threads/{id}/compact" },
  { m: /^\/api\/v1\/threads\/\{[a-z_]+\}\/(feedback|seen|external-id|share|market-watch)/, d: "保留", n: "产品功能，路径不变" },
  { m: /^\/api\/v1\/threads/, d: "保留", n: "线程 CRUD" },

  // ---- 工作区：保留，只砍"移动/备份恢复"这类历史包袱 ----
  { m: /\/move(\/|$)/, d: "暂缓", n: "依赖 computer 迁移，v1 不做" },
  { m: /\/files\/(backup|backup-status|restore-choice)$/, d: "暂缓", n: "文件备份/恢复，v1 不做" },
  { m: /\/files\/(uploads|upload|download|download-url|read|write|resolve)/, d: "保留", n: "文件读写与分片上传" },
  { m: /\/sandbox\/(browser-|preview-|packages|stats)/, d: "保留", n: "沙箱能力探测与浏览器" },
  { m: /\/share-links/, d: "保留", n: "对外分享" },
  { m: /\/skills/, d: "保留", n: "工作区技能开关" },
  // ---- MCP：明确不做（响应里不存在，统一 404）----
  { m: /^\/api\/v1\/mcp\/brokerages(\/|$)/, d: "暂缓", n: "不做：券商连接不在本项目范围" },
  { m: /^\/api\/v1\/mcp\/vault\/secrets\/\{[a-z_]+\}\/reveal$/, d: "暂缓", n: "永不做：密钥永不回显" },
  // OAuth 契约 6 条：只做 servers/{name}/oauth/start，其余 5 条不做（三方应用 + 回调域名）。
  { m: /^\/api\/v1\/mcp\/oauth\//, d: "暂缓", n: "不做：需要三方 OAuth 应用与回调域名" },
  { m: /^\/api\/v1\/mcp\/servers\/\{[a-z_]+\}\/oauth(\/refresh-schemas)?$/, d: "暂缓", n: "不做：需要三方 OAuth 应用与回调域名" },
  { m: /\/mcp\/servers/, d: "保留", n: "工作区级 / 用户级 MCP" },
  { m: /^\/api\/v1\/workspaces/, d: "保留", n: "工作区 CRUD / 启停" },

  // ---- 机器层：保留（产品含"租用云桌面"），但内部简化 ----
  { m: /\/computers\/(spec|reinstall)$/, d: "简化", n: "v1 只支持一种规格，接口先返回 501" },
  { m: /^\/api\/v1\/computers\/ssh\/(pairings|key|probe)/, d: "保留", n: "用户自带 SSH 机器" },
  { m: /^\/api\/v1\/computers/, d: "保留", n: "机器生命周期 + 桌面" },

  // ---- 其余产品资源：全部保留 ----
  { m: /^\/api\/v1\/(mcp|plugins|skills|oauth|users|artifacts|public|memo|memory|knowledge)/, d: "保留", n: "" },
  { m: /^\/api\/v1\/(automations|bots|rooms|dm|wechat|connected-apps|agui|claude-code)/, d: "保留", n: "已确认需要" },
  { m: /^\/api\/v1\/(market-data|market)/, d: "保留", n: "行情刚需" },
  { m: /^\/api\/v1\/(news|calendar|insights|research|sec-proxy)/, d: "保留", n: "行情/研究面板" },
  { m: /^\/api\/v1\/(orders)/, d: "保留", n: "订单账本（只读）" },
  { m: /^\/api\/v1\/(models|providers|keys)/, d: "保留", n: "模型目录与密钥测试" },
  { m: /^\/api\/v1\/(features|billing)/, d: "保留", n: "feature gate / 计费展示" },
  { m: /^\/api\/v1\/(content-desk|page-plugins|subagents)/, d: "保留", n: "已确认需要" },
  { m: /^\/ws\//, d: "保留", n: "WebSocket 通道（桌面 / 行情）" },
  { m: /^\/api\/(auth|v1\/auth)/, d: "保留", n: "登录与模型清单" },
];

const decide = (path) => {
  for (const rule of RULES) {
    if (rule.m.test(path)) return { decision: rule.d, note: rule.n };
  }
  return { decision: "待定", note: "未命中规则，需人工判定" };
};

const rows = manifest.routes.map((r) => {
  const { decision, note } = decide(r.path);
  return { ...r, decision, note };
});

const PRIORITY = {
  threads: "P0", workspaces: "P0", users: "P0", models: "P0", providers: "P0",
  keys: "P0", features: "P0", runs: "P0", oauth: "P0",
  artifacts: "P1", public: "P1", mcp: "P1", computers: "P1", automations: "P1",
  bots: "P1", rooms: "P1", dm: "P1", memo: "P1", memory: "P1", knowledge: "P1",
  "market-data": "P1", market: "P1", news: "P1", calendar: "P1", insights: "P1",
  research: "P1", "sec-proxy": "P1", orders: "P1", subagents: "P1", skills: "P1",
  claude_code: "P2", wechat: "P2", "connected-apps": "P2", plugins: "P2",
  "page-plugins": "P2", "content-desk": "P2", agui: "P2", billing: "P2",
};
const ORDER = ["替换", "简化", "保留", "暂缓", "待定"];
const counts = new Map(ORDER.map((d) => [d, 0]));
for (const row of rows) counts.set(row.decision, (counts.get(row.decision) ?? 0) + 1);

const module = (path) => {
  const segs = path.split("/").filter(Boolean).filter((s) => s !== "api" && s !== "v1");
  return segs[0] ?? path;
};

const priorityOf = (path) => {
  const segs = path.split("/").filter(Boolean).filter((s) => s !== "api" && s !== "v1" && s !== "ws");
  return PRIORITY[segs[0]] ?? "P2";
};

const byModule = new Map();
for (const row of rows) {
  const key = module(row.path);
  if (!byModule.has(key)) byModule.set(key, []);
  byModule.get(key).push(row);
}

const lines = [];
lines.push("# v1 施工清单");
lines.push("");
lines.push("由 `scripts/gen-scope.mjs` 从 `contract/api-contract.json` 生成，**改规则请改脚本**，不要手改本文件。");
lines.push("");
lines.push("## 决策图例");
lines.push("");
lines.push("| 决策 | 含义 |");
lines.push("|---|---|");
lines.push("| **替换** | 由 `thread / turn / item` 协议整体取代，不按原路径实现 |");
lines.push("| **简化** | 保留能力，但合并/收敛接口（N 条变 1 条） |");
lines.push("| **保留** | 按资源化 REST 实现，字段按新模型重设计 |");
lines.push("| **暂缓** | v1 不做，留待后续 |");
lines.push("| **待定** | 规则未覆盖，需人工判定 |");
lines.push("");
lines.push("## 总量");
lines.push("");
lines.push("| 决策 | 条数 |");
lines.push("|---|---:|");
for (const d of ORDER) lines.push(`| ${d} | ${counts.get(d) ?? 0} |`);
lines.push(`| **合计** | **${rows.length}** |`);
lines.push("");
lines.push("## 按优先级");
lines.push("");
const byPriority = new Map();
for (const row of rows) {
  const p = priorityOf(row.path);
  byPriority.set(p, (byPriority.get(p) ?? 0) + 1);
}
lines.push("| 优先级 | 条数 | 含义 |");
lines.push("|---|---:|---|");
lines.push(`| P0 | ${byPriority.get("P0") ?? 0} | 登录、线程、工作区、模型 —— 没有它产品跑不起来 |`);
lines.push(`| P1 | ${byPriority.get("P1") ?? 0} | 核心业务：制品、MCP、自动化、bot/room/dm、行情 |`);
lines.push(`| P2 | ${byPriority.get("P2") ?? 0} | 支线：Claude Code、微信、Composio、插件 |`);
lines.push("");
lines.push("## 按模块");
lines.push("");
lines.push("| 模块 | 条数 | 替换 | 简化 | 保留 | 暂缓 | 待定 |");
lines.push("|---|---:|---:|---:|---:|---:|---:|");
for (const [key, list] of [...byModule.entries()].sort((a, b) => b[1].length - a[1].length)) {
  const c = (d) => list.filter((r) => r.decision === d).length;
  lines.push(
    `| ${key} | ${list.length} | ${c("替换")} | ${c("简化")} | ${c("保留")} | ${c("暂缓")} | ${c("待定")} |`,
  );
}
lines.push("");
lines.push("## 逐条清单");
for (const [key, list] of [...byModule.entries()].sort((a, b) => a[0].localeCompare(b[0]))) {
  lines.push("");
  lines.push(`### ${key}（${list.length}）`);
  lines.push("");
  lines.push("| 方法 | 路径 | 决策 | 说明 | 调用点 |");
  lines.push("|---|---|---|---|---|");
  for (const row of list.sort((a, b) => a.path.localeCompare(b.path) || a.method.localeCompare(b.method))) {
    const site = row.sites[0] ?? "";
    lines.push(
      `| ${row.method} | \`${row.path.replace("/api/v1", "")}\` | ${row.decision} | ${row.note || "—"} | ${site ? `\`${site}\`` : "—"} |`,
    );
  }
}

writeFileSync(out, `${lines.join("\n")}\n`);
console.log(`写入 ${out}`);
for (const d of ORDER) console.log(`  ${d}: ${counts.get(d) ?? 0}`);

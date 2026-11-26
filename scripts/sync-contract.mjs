#!/usr/bin/env node
// 从勘察产出的调用点清单生成前端契约清单。
//
// 用法：
//   node scripts/sync-contract.mjs <client_calls.json> [输出路径]
//
// 输入来自 dsalpha 仓库的静态调用点提取（dsalpha-rust-rewrite/data/client_calls.json）。
// 只保留 client=web 的条目；指向别家服务（Supabase / Roost Console）的路径单独归入 external，
// 这样校验脚本不会把它们当成"后端缺失"。

import { readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { mkdirSync } from "node:fs";

const [, , input, outputArg] = process.argv;
if (!input) {
  console.error("用法: node scripts/sync-contract.mjs <client_calls.json> [输出路径]");
  process.exit(2);
}

// 少数路径与真实后端共用前缀，但由别的服务提供，只能逐个列出。
const EXTERNAL_PATHS = new Map([
  ["/api/auth/invitations/redeem", "平台侧（邀请码兑换）"],
  ["/api/auth/connected-apps/revoke-all", "平台侧（撤销全部连接）"],
]);

const EXTERNAL_PREFIXES = [
  ["/sb/", "Supabase（前端直连，经 nginx 代理）"],
  ["/console-api/", "Roost Console（计费与套餐）"],
  ["/relay/", "Roost Relay（模型网关）"],
];

const calls = JSON.parse(readFileSync(input, "utf8"));
const routes = new Map();
const external = new Map();

for (const call of calls) {
  if (call.client !== "web") continue;
  const path = call.path;
  const site = `${call.file}:${call.line}`;
  const explicit = EXTERNAL_PATHS.get(path);
  const externalHit = explicit
    ? [path, explicit]
    : EXTERNAL_PREFIXES.find(([prefix]) => path.startsWith(prefix));
  if (externalHit) {
    const entry = external.get(path) ?? {
      path,
      service: externalHit[1],
      sites: [],
    };
    if (!entry.sites.includes(site)) entry.sites.push(site);
    external.set(path, entry);
    continue;
  }
  const key = `${call.method} ${path}`;
  const entry = routes.get(key) ?? {
    method: call.method,
    path,
    transport: call.transport ?? "rest",
    sites: [],
  };
  if (!entry.sites.includes(site)) entry.sites.push(site);
  routes.set(key, entry);
}

const sorted = [...routes.values()].sort((a, b) =>
  a.path === b.path ? a.method.localeCompare(b.method) : a.path.localeCompare(b.path),
);

const manifest = {
  $comment:
    "前端契约清单：web/ 实际调用的后端接口。由 scripts/sync-contract.mjs 生成，不要手改。",
  source: "dsalpha web/src（静态调用点提取）",
  counts: {
    routes: sorted.length,
    sites: sorted.reduce((n, r) => n + r.sites.length, 0),
    external: external.size,
  },
  routes: sorted,
  external: [...external.values()].sort((a, b) => a.path.localeCompare(b.path)),
};

const out = outputArg ?? "contract/api-contract.json";
mkdirSync(dirname(resolve(out)), { recursive: true });
writeFileSync(out, `${JSON.stringify(manifest, null, 2)}\n`);
console.log(
  `写入 ${out}: ${manifest.counts.routes} 条接口 / ${manifest.counts.sites} 个调用点 / ${manifest.counts.external} 条外部路径`,
);

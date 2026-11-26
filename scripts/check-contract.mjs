#!/usr/bin/env node
// 校验"前端要的接口"与"后端实现了的接口"的差集。
//
// 用法：
//   node scripts/check-contract.mjs [--implemented <json>] [--manifest <json>] [--quiet]
//
// 退出码：
//   0  在预算内
//   1  缺失数超过 contract/coverage-budget.json 的 max_missing
//   2  输入文件不可读 / 格式不对
//
// 归一化：路径参数 {anything} 一律折叠成 {}，这样 {thread_id} 与 {id} 视为同一路由。

import { readFileSync, existsSync } from "node:fs";

const args = process.argv.slice(2);
const flag = (name, fallback) => {
  const i = args.indexOf(name);
  return i >= 0 && args[i + 1] ? args[i + 1] : fallback;
};
const quiet = args.includes("--quiet");
const manifestPath = flag("--manifest", "contract/api-contract.json");
const implementedPath = flag("--implemented", "contract/implemented-routes.json");
const budgetPath = flag("--budget", "contract/coverage-budget.json");

const readJson = (path, what) => {
  if (!existsSync(path)) {
    console.error(`缺少${what}: ${path}`);
    process.exit(2);
  }
  try {
    return JSON.parse(readFileSync(path, "utf8"));
  } catch (err) {
    console.error(`${what} 不是合法 JSON: ${path} (${err.message})`);
    process.exit(2);
  }
};

const normalize = (path) => path.replace(/\{[^}]+\}/g, "{}");

const manifest = readJson(manifestPath, "前端契约清单");
const implementedRaw = readJson(implementedPath, "已实现路由清单");
const budget = existsSync(budgetPath) ? readJson(budgetPath, "覆盖预算") : { max_missing: 0 };

const implemented = new Set(
  (Array.isArray(implementedRaw) ? implementedRaw : implementedRaw.routes ?? []).map(
    (r) => `${r.method.toUpperCase()} ${normalize(r.path)}`,
  ),
);

const wanted = manifest.routes.map((r) => ({
  key: `${r.method.toUpperCase()} ${normalize(r.path)}`,
  method: r.method.toUpperCase(),
  path: r.path,
  sites: r.sites ?? [],
}));

const missing = wanted.filter((r) => !implemented.has(r.key));
const wantedKeys = new Set(wanted.map((r) => r.key));
const extra = [...implemented].filter((key) => !wantedKeys.has(key)).sort();

const covered = wanted.length - missing.length;
const pct = wanted.length === 0 ? 100 : (covered / wanted.length) * 100;

if (!quiet) {
  console.log(`前端契约: ${wanted.length} 条接口`);
  console.log(`后端已实现并覆盖: ${covered} 条 (${pct.toFixed(1)}%)`);
  console.log(`缺口: ${missing.length} 条；后端多出(前端未调用): ${extra.length} 条`);
  if (missing.length > 0) {
    const byPrefix = new Map();
    for (const r of missing) {
      const prefix = r.path.split("/").slice(0, 4).join("/");
      byPrefix.set(prefix, (byPrefix.get(prefix) ?? 0) + 1);
    }
    console.log("\n缺口按前缀:");
    for (const [prefix, count] of [...byPrefix.entries()].sort((a, b) => b[1] - a[1]).slice(0, 12)) {
      console.log(`  ${String(count).padStart(3)}  ${prefix}`);
    }
    console.log("\n示例（前 10 条）:");
    for (const r of missing.slice(0, 10)) {
      console.log(`  ${r.method.padEnd(6)} ${r.path}   ← ${r.sites[0] ?? "?"}`);
    }
  }
  if (extra.length > 0 && process.env.ROOSTBOT_CONTRACT_VERBOSE) {
    console.log("\n后端多出的路由:");
    for (const key of extra) console.log(`  ${key}`);
  }
}

const maxMissing = Number(budget.max_missing ?? 0);
if (budget.enforced === false) {
  if (!quiet) console.log(`\n参考模式（enforced=false）：缺口 ${missing.length}，不作为失败条件`);
  process.exit(0);
}
if (missing.length > maxMissing) {
  console.error(
    `\n覆盖回退：缺口 ${missing.length} 条 > 预算 ${maxMissing} 条。` +
      `\n实现接口后请更新 ${budgetPath}（只允许调小）。`,
  );
  process.exit(1);
}
if (!quiet) console.log(`\n在预算内（缺口 ${missing.length} ≤ ${maxMissing}）`);

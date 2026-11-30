#!/usr/bin/env node
/**
 * 分层边界检查（阶段 0）。
 *
 * 目标（见 docs/design/harness-business-split.md）：
 *   harness（agent / protocol / core）不得依赖领域或 HTTP 面；
 *   tools 运行时不得依赖 api / market 适配；
 *   金融路由只能出现在 packs/finance。
 *
 * 只读 cargo metadata，不编译。CI 里是独立 job，失败信息给出具体依赖边。
 */
import { execFileSync } from 'node:child_process';
import { existsSync, readdirSync } from 'node:fs';
import path from 'node:path';

const root = process.cwd();
const metadata = JSON.parse(
  execFileSync('cargo', ['metadata', '--no-deps', '--format-version', '1'], {
    cwd: root,
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'pipe'],
  }),
);

const byName = new Map(metadata.packages.map((p) => [p.name, p]));
const normalDeps = (name) =>
  (byName.get(name)?.dependencies ?? [])
    .filter((d) => (d.kind ?? null) === null)
    .map((d) => d.name);

const failures = [];
function forbid(pkg, forbidden, why) {
  const deps = normalDeps(pkg);
  for (const dep of forbidden) {
    if (deps.includes(dep)) failures.push(`${pkg} 不能依赖 ${dep}：${why}`);
  }
}

forbid('roostbot-agent', ['roostbot-api', 'roostbot-market', 'roostbot-market-stream', 'roostbot-tools', 'roostbot-sandbox', 'roostbot-identity', 'roostbot-billing', 'roostbot-models', 'roostbot-finance-tools'], 'harness 内核不能依赖平台/领域/执行面');
forbid('roostbot-protocol', ['roostbot-api', 'roostbot-market', 'roostbot-market-stream', 'roostbot-tools', 'roostbot-sandbox', 'roostbot-identity', 'roostbot-billing', 'roostbot-models', 'roostbot-finance-tools'], '协议层不能依赖平台/领域/执行面');
forbid('roostbot-core', ['roostbot-api', 'roostbot-market', 'roostbot-market-stream', 'roostbot-tools', 'roostbot-sandbox', 'roostbot-identity', 'roostbot-billing', 'roostbot-models', 'roostbot-finance-tools'], 'core 不能依赖平台/领域/执行面');
forbid('roostbot-api-core', ['roostbot-api'], 'api-core 不能反向依赖 API');
forbid('roostbot-tools', ['roostbot-api', 'roostbot-market', 'roostbot-market-stream', 'roostbot-sandbox', 'roostbot-identity', 'roostbot-billing', 'roostbot-models', 'roostbot-finance-tools'], '工具运行时不能依赖 HTTP 面/平台/行情适配');

// 金融路由只能归 packs/finance；routes/ 里出现即说明有人把边界挪回去了。
const routesDir = path.join(root, 'crates/roostbot-api/src/routes');
const financeRoutes = ['market.rs', 'market_data.rs', 'market_ashare.rs', 'market_indicators.rs', 'market_ws.rs'];
const present = readdirSync(routesDir).filter((f) => financeRoutes.includes(f));
for (const file of present) {
  failures.push(`crates/roostbot-api/src/routes/${file} 仍在 core：金融路由必须放 packs/finance/routes/`);
}
const packFinance = path.join(root, 'crates/roostbot-api/src/packs/finance/routes');
if (!existsSync(packFinance)) {
  failures.push('缺少 crates/roostbot-api/src/packs/finance/routes/');
}

if (failures.length > 0) {
  console.error('✗ 分层边界检查失败：');
  for (const f of failures) console.error(`  - ${f}`);
  process.exit(1);
}
console.log('✓ 分层边界检查通过（harness / tools / packs/finance）');

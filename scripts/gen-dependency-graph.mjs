#!/usr/bin/env node
/**
 * 生成 workspace crate 依赖图（Mermaid）。
 *
 *   node scripts/gen-dependency-graph.mjs > docs/design/dependency-graph.mmd
 *
 * 只画 workspace 内部的普通依赖（不含 dev/build）；外部 crate 省略。
 * 分层是**目标归属**，不是 Cargo 强制边界；`roostbot-api` 仍是装配枢纽。
 */
import { execFileSync } from 'node:child_process';

const metadata = JSON.parse(
  execFileSync('cargo', ['metadata', '--no-deps', '--format-version', '1'], {
    encoding: 'utf8',
  }),
);
const names = new Set(metadata.packages.map((p) => p.name));

const layers = {
  harness: new Set([
    'roostbot-core',
    'roostbot-protocol',
    'roostbot-agent',
    'roostbot-telemetry',
    'roostbot-compaction',
    'roostbot-wire',
    'roostbot-client',
    // 上下文投影（L4 从 store 搬出来）：判断，不碰 IO。
    'roostbot-history',
    // 编排原语：零依赖，工具运行时与 API 都用它。
    'roostbot-workflow',
  ]),
  platform: new Set([
    'roostbot-identity',
    'roostbot-billing',
    'roostbot-models',
    'roostbot-config',
    'roostbot-grant',
    'roostbot-vault',
  ]),
  domain: new Set([
    // Coding 是一个领域包（ADR 0045）。
    'roostbot-coding',
    'roostbot-market',
    'roostbot-market-stream',
    'roostbot-finance-tools',
  ]),
  runtime: new Set([
    'roostbot-tools',
    'roostbot-exec',
    'roostbot-sandbox',
    'roostbot-policy',
    'roostbot-store',
    'roostbot-db',
    'roostbot-frame',
    'roostbot-frame-redis',
    'roostbot-frame-nats',
    'roostbot-mcp-overlay',
    'roostbot-providers',
    'roostbot-patch',
    // 可观测的部署侧（L7 拆出来）：导出器/`/metrics`/axum 中间件。
    'roostbot-telemetry-otlp',
  ]),
  app: new Set([
    'roostbot-server',
    'roostbot-worker',
    'roostbot-gateway',
    'roostbot-api',
    // API 的 HTTP 契约层（Route/Module）。
    'roostbot-api-core',
    // 装配根：唯一允许 new 出数据面实现的地方，跟其它 apps 一层。
    'roostbot-assembly',
  ]),
};

function layerOf(name) {
  for (const [layer, set] of Object.entries(layers)) {
    if (set.has(name)) return layer;
  }
  return 'runtime';
}
const id = (name) => 'p_' + name.replace(/[^a-zA-Z0-9]/g, '_');
const labels = {
  harness: 'harness（通用 agent 运行时）',
  platform: 'platform（身份/计费/模型）',
  domain: 'domain（金融）',
  runtime: 'runtime（执行面/存储/帧）',
  app: 'apps（装配与 HTTP）',
};

console.log('flowchart LR');
const byLayer = new Map(Object.keys(layers).map((l) => [l, []]));
for (const pkg of metadata.packages) {
  byLayer.get(layerOf(pkg.name)).push(pkg.name);
}
for (const [layer, packages] of byLayer) {
  console.log(`  subgraph ${layer}["${labels[layer]}"]`);
  for (const pkg of packages.sort()) {
    console.log(`    ${id(pkg)}["${pkg}"]`);
  }
  console.log('  end');
}
for (const pkg of metadata.packages) {
  const deps = pkg.dependencies
    .filter((d) => (d.kind ?? null) === null && names.has(d.name))
    .map((d) => d.name);
  for (const dep of deps.sort()) {
    console.log(`  ${id(pkg.name)} --> ${id(dep)}`);
  }
}
console.log('  classDef hub fill:#7c3aed,color:#fff,stroke:#4c1d95;');
console.log('  class p_roostbot_api hub;');

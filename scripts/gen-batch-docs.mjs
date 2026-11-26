#!/usr/bin/env node
// 生成 docs/batches/batch-NN-*.md：每个批次一份"需求文档 + 开发约束"。
//
// 数字（路由清单、完成状态）从 contract/api-contract.json 与
// contract/implemented-routes.json 读取；叙述性内容（目标/约束/验收/风险）
// 写在本脚本的 BATCHES 里——那是人的决策，不该被工具猜。
//
// 用法：node scripts/gen-batch-docs.mjs

import { readFileSync, writeFileSync, mkdirSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..');
const read = (p) => JSON.parse(readFileSync(join(ROOT, p), 'utf8'));
import { BATCHES } from './batches.data.mjs';
const contract = read('contract/api-contract.json').routes;
// 决策（替换/保留/简化/暂缓）来自 docs 总表，用于区分"没做"与"设计上不做"
const scopeText = readFileSync(join(ROOT, 'contract/v1-scope.md'), 'utf8');
const decisions = new Map();
for (const m of scopeText.matchAll(/^\| (GET|POST|PUT|PATCH|DELETE) \| `([^`]+)` \| (替换|保留|简化|暂缓|待定) \|/gm)) {
  decisions.set(`${m[1]} /api/v1${m[2]}`, m[3]);
}
// 路径参数一律折叠成 `{}`：契约里写的是 FastAPI 的 `{path:path}`，axum 导出的是
// `{*path}`，两者是同一条路由（与 scripts/check-contract.mjs 的归一化一致）。
const normalizePath = (path) => path.replace(/\{[^}]+\}/g, '{}');
const implemented = new Set(
  read('contract/implemented-routes.json').map((r) => `${r.method} ${normalizePath(r.path)}`),
);

const esc = (s) => String(s).replace(/[|]/g, '\\|');
const cells = (list) => list.map((x) => `- ${x}`).join('\n');

let written = 0;
for (const b of BATCHES) {
  const rows = contract
    .filter((r) => b.patterns.some((p) => p.test(r.path)))
    .map((r) => {
      const key = `${r.method} ${r.path}`;
      const done = implemented.has(`${r.method} ${normalizePath(r.path)}`);
      const decision = decisions.get(key) ?? '保留';
      // 设计上被取代的路由（替换/暂缓）不该显示成"待办"
      const state = done ? 'done' : decision === '替换' ? 'replaced' : decision === '暂缓' ? 'deferred' : 'todo';
      return { ...r, done, decision, state };
    })
    .sort((a, b2) => a.path.localeCompare(b2.path));
  const done = rows.filter((r) => r.state === 'done').length;
  const replaced = rows.filter((r) => r.state === 'replaced').length;
  const deferred = rows.filter((r) => r.state === 'deferred').length;
  const todo = rows.filter((r) => r.state === 'todo').length;
  const body = rows
    .map((r) => `| ${{ done: '✅', todo: '☐', replaced: '⇄', deferred: '⊘' }[r.state]} | \`${r.method}\` | \`${esc(r.path)}\` | ${esc(r.sites?.[0] ?? '')} |`)
    .join('\n');

  const md = `# 批次 ${b.id}：${b.title}

> 状态：**${b.status}** ｜ 契约内路由 ${rows.length} 条：✅ ${done} ／ ☐ ${todo} ／ ⇄ ${replaced} ／ ⊘ ${deferred} ｜
> 依赖：${b.deps}
>
> 本文件由 \`scripts/gen-batch-docs.mjs\` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

${b.goal}

## 2. 数据模型

${cells(b.tables)}

## 3. 接口清单（${rows.length} 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
${body || '| — | — | （本批路由尚未进入契约） | — |'}

图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓

## 4. 开发约束（硬性）

${cells(b.constraints)}

## 5. 验收标准（可执行）

${cells(b.acceptance)}

## 6. 风险与已知取舍

${cells(b.risks)}

## 7. 明确不做

${cells(b.outOfScope)}

## 8. 通用门禁（每批都必须过）

\`\`\`bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh      # 连真库，验证迁移与端到端
node scripts/gen-progress.mjs # 刷新进度看板
\`\`\`
`;

  writeFileSync(join(ROOT, 'docs/batches', `batch-${b.id}-${b.slug}.md`), md);
  written += 1;
}

// 索引页：批次顺序的"为什么" + 明确不做的清单 + 每批交付物规则
const index = `# 批次索引

每个批次一份需求文档 + 开发约束，由 \`scripts/gen-batch-docs.mjs\` 生成。
数字（路由条数/完成状态）来自契约；叙述来自脚本里的 BATCHES（人工决策）。

## 1. 为什么按"切片"而不是按模块

342 条路由按模块平推会做成一堆孤立的 CRUD：每个模块单独能用，但拼不出一个
能演示的场景。所以分批的依据是**能跑通的一条链路**，每批结束时必须有一个
可执行的演示（见各批的"验收标准"）。

## 2. 批次一览

| 批次 | 标题 | 状态 | 文档 |
|---|---|---|---|
${BATCHES.map((b) => `| ${b.id} | ${b.title} | ${b.status} | [batch-${b.id}-${b.slug}.md](./batch-${b.id}-${b.slug}.md) |`).join('\n')}

## 3. 依赖关系

\`\`\`text
1 工作区与文件 ─┬─→ 3 线程与审批 ─┬─→ 6 多智能体 ─→ 7 自动化
                │                 └─→ 8 行情/记忆/技能
                ├─→ 4 制品 ──→ 9 支线集成（分享）
                └─→ 5 MCP（配置面）  ← 执行面等容器
2 用户中心 ─────┘（提供 plan_tier / BYOK）
\`\`\`

## 4. 明确不实现（已移交或不做）

| 路由 | 处理 | 原因 |
|---|---|---|
| \`GET /api/v1/workspaces/quota\` | **移交 roost-console** | 配额与计费收敛到 console |
| \`GET /api/v1/mcp/brokerages\` | **不做** | 券商连接不在本项目范围 |
| \`PATCH /api/v1/mcp/brokerages/{name}/enabled\` | **不做** | 同上 |
| \`GET /api/v1/mcp/brokerages/{name}/icon\` | **不做** | 同上 |

### 待确认（疑似同属交易域，暂缓实现）

\`orders\`（2）、\`users/me/portfolio\`（4）、\`users/me/trading-permission\`（2）、
\`connected-apps\`（5）、\`oauth\`（6）。

它们要么依赖券商连接，要么是交易权限/持仓数据；**在确认归属之前不实现**。

## 5. 每批结束时必须做的三件事

1. 重新生成 \`contract/implemented-routes.json\`（\`--dump-routes\` 输出）；
2. \`node scripts/gen-progress.mjs\` 刷新进度看板；
3. \`bash scripts/pg-smoke.sh\` 连真库跑一遍（迁移 + 端到端），并更新
   \`docs/design/pg-smoke.md\` 里的结论。

**不要出现"代码里有、清单里没有"的路由。** \`contract/\` 下的清单是唯一事实源。

## 6. 通用门禁

\`\`\`bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh
node scripts/gen-progress.mjs
\`\`\`
`;

writeFileSync(join(ROOT, 'docs/batches/README.md'), index);
console.log(`生成 ${written} 份批次文档 + 索引`);

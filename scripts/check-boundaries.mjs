#!/usr/bin/env node
/**
 * 分层边界检查。
 *
 * 两组规则，来源不同、互补，不要合并：
 *
 *   A【责任轴】面矩阵 + workspace 内部传递闭包
 *     定义见 reviews/roostbot-harness/06-plane-split-plan.md §2/§5：
 *       K 契约（零 IO、零决策）  H harness（只判断，零 IO）  C 控制面（决定 + 记账）  D 数据面（执行 + 外部 IO）
 *     面的关系是**菱形不是全序**：apps 在顶；C 与 D 是兄弟且互不依赖实现；二者都依赖 H；H 依赖 K。
 *     所以规则写成"谁可以依赖谁"的边集，而不是"优先级高→低"的链（后者会让 K 依赖别人）。
 *
 *   B【归属轴】阶段 0 的既有黑名单（harness-business-split.md）
 *     harness 不 import 业务；tools 不依赖 HTTP 面；金融路由只在 packs/finance。
 *     这一组**不可被 A 覆盖**：A 允许 D→D，而"tools 不得依赖 market"是归属问题，不是面的问题。
 *
 * 判定用 `cargo metadata --no-deps`：只读、不编译、不需要网络（内部闭包只沿 workspace 成员走）。
 * 当前未达标的地方进 WHITELIST，每条带原因与消除它的步骤（TODO(L#)）；
 * 白名单条目一旦不再命中会告警——债还完了必须把条目删掉，否则白名单会烂成第二个 TODO 墙。
 *
 * 用法：
 *   node scripts/check-boundaries.mjs                 # CI
 *   node scripts/check-boundaries.mjs --verbose       # 打印全部命中（含白名单）
 *   node scripts/check-boundaries.mjs --strict-whitelist  # 未命中的白名单条目也算失败
 *   BOUNDARY_SELFTEST=1 node scripts/check-boundaries.mjs  # 自检：注入一条假违规，必须 exit 1
 */
import { execFileSync } from 'node:child_process';
import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs';
import path from 'node:path';

const root = process.cwd();
const argv = new Set(process.argv.slice(2));
const verbose = argv.has('--verbose');
const strictWhitelist = argv.has('--strict-whitelist');

// ──────────────────────────────────────────────────────────── 面归属
// 新 crate 必须在这里声明面：未登记即失败（否则"新增 crate 自动合法"这个洞永远堵不住）。
const PLANE = {
  // K 契约层（零 IO、零决策）。K 内部另有一个小顺序，见 K_LEVEL。
  'roostbot-core': 'K',
  'roostbot-protocol': 'K',
  'roostbot-policy': 'K',
  'roostbot-api-core': 'K',
  'roostbot-ports': 'K', // 数据面能力的 trait 与值类型（零实现、零 IO）
  'roostbot-workflow': 'K',
  'roostbot-telemetry': 'K', // L7 已拆：只剩指标名/句柄/配置（零 IO）

  // H harness（只判断，零 IO）
  'roostbot-agent': 'H',
  'roostbot-wire': 'H',
  'roostbot-compaction': 'H',
  'roostbot-history': 'H',

  // C 控制面（决定 + 记账；唯一的真相表写者）
  'roostbot-api': 'C',
  'roostbot-store': 'C',
  'roostbot-db': 'C',
  'roostbot-identity': 'C',
  'roostbot-billing': 'C',
  'roostbot-models': 'C',
  'roostbot-vault': 'C',
  'roostbot-grant': 'C',
  'roostbot-frame': 'C',
  'roostbot-frame-redis': 'C',
  'roostbot-frame-nats': 'C',

  // D 数据面（执行 + 外部 IO）
  'roostbot-exec': 'D',
  'roostbot-sandbox': 'D',
  'roostbot-providers': 'D',
  'roostbot-tools': 'D',
  'roostbot-mcp-overlay': 'D',
  'roostbot-coding': 'D',
  'roostbot-client': 'D', // HTTP 传输（reqwest），不是契约
  'roostbot-telemetry-otlp': 'D', // 导出器：OTLP/axum/prometheus（K 面 telemetry 只剩指标名）
  'roostbot-finance-tools': 'D',
  'roostbot-market': 'D',
  'roostbot-market-stream': 'D',

  // X 待删（零消费者；任何 crate 不得依赖它）

  // X 待删（零消费者；任何 crate 不得依赖它）
  'roostbot-config': 'X',
  'roostbot-patch': 'X',

  // apps（唯一的装配根）
  'roostbot-assembly': 'apps', // 装配根：唯一允许 new 出数据面实现的地方
  'roostbot-server': 'apps',
  'roostbot-gateway': 'apps',
  'roostbot-worker': 'apps',
};

// 菱形边集：某面**可以**依赖哪些面。同面另行判断（C/D/H 允许同面，K 只允许向内）。
const ALLOWED = {
  apps: new Set(['apps', 'C', 'D', 'H', 'K']),
  C: new Set(['C', 'H', 'K']),
  D: new Set(['D', 'H', 'K']),
  H: new Set(['H', 'K']),
  K: new Set(['K']),
  X: new Set(['X', 'H', 'K']),
};

// K 内部只允许 core → protocol → policy → {ports, api-core}；数字大的可以依赖数字小的。
const K_LEVEL = {
  'roostbot-core': 0,
  'roostbot-workflow': 0,
  'roostbot-telemetry': 0,
  'roostbot-protocol': 1,
  'roostbot-policy': 2,
  'roostbot-ports': 3,
  'roostbot-api-core': 3,
  'roostbot-ports': 3, // 尚未创建
};

// K/H 的闭包里不该出现的网络与 IO 栈（V9：agent → telemetry → axum/otlp）。
// api-core 豁免：它是 HTTP 契约层，axum 是它的语言。
const NET_STACK = ['axum', 'hyper', 'reqwest', 'tonic', 'h2', 'sqlx', 'redis', 'opentelemetry-otlp', 'tokio-postgres', 'aws-sdk-s3'];
const NET_EXEMPT = new Set(['roostbot-api-core']);

// ──────────────────────────────────────────────────────────── 白名单
// 每条：key（机器判定用）、reason（为什么现在不合规）、todo（谁来消掉）。
// 规矩：债还完必须删条目——脚本会对未命中的条目告警（--strict-whitelist 下算失败）。
// 有意保留的违规：**这不是债，是决定**。
//
// 与 WHITELIST 的区别很重要：白名单是"我们知道它错了，某一步会消掉"，
// 这里是"这样做是对的，别再提"。混在一起会让债务台账失真。
//
// 条目失效（不再命中）时同样会告警——决定也可能过期，那时该删掉。
const ACCEPTED = [
  {
    key: 'plane:roostbot-api->roostbot-coding',
    reason:
      'coding 工具的装配要按回合解析 GitHub 连接（`connection(...).await`：查库 + SecretBox 解封），' +
      '而当前的 `ToolPack` 缝是同步纯函数。把这条边做掉的前提是把**明文 GitHub token** 或' +
      '"能铸造 token 的源"注入进数据面（pack），凭据生命周期会从 api 里的几行扩散到 pack 的' +
      '对象图 / 测试夹具 / Debug 面。为 1 条边动凭据面不划算。',
    decision: '07-pack-extension-design.md §为什么 coding 这条边没有直接做（倾向 B）',
    // 没有触发条件：这是"不该做"，不是"以后做"。
    trigger: null,
  },
  {
    key: 'plane:roostbot-api->roostbot-market',
    reason:
      '行情路由（`api/src/packs/finance/routes/**`，3992 行 / 34 条）仍住在控制面。搬它需要给 pack 一条' +
      '"窄 state trait + Module 泛型化"的缝（`api-core` 的 `Module<S>` 本来就是为这个设计的，但没用起来）。',
    decision: '08-pack-routes-design.md（方案 1，已写好分批与停手条件）',
    trigger: '第二个**带路由**的 pack 落地时（media / coding 路由）。只有工具面的 pack 不触发。',
  },
  {
    key: 'plane:roostbot-api->roostbot-market-stream',
    reason: '行情流（`market_ws.rs`，3 条路由）与行情路由同批；它不是独立问题，跟着上一条一起走。',
    decision: '08-pack-routes-design.md §4 的 V8c',
    trigger: '同上。',
  },
];

const WHITELIST = [
  // A 组：C → D 的实现依赖。api 是今天的装配根（apps/server 的实现依赖还全在 dev-dependencies），
  // 所以它必须自己 new 出数据面；L6 把装配搬回 apps/server 后这些边才会消失。
  { key: 'plane:roostbot-api->roostbot-tools', reason: 'api 自己装配工具面', todo: 'L6' },
  // `api → exec`、`vault → tools`、`api → telemetry-otlp`、`models → providers` 已消除。
  // 剩下的是 api 的工具/沙箱/模型工厂装配债。pack 边里 `finance-tools` 已在 V7a 断开
  // （`ToolPack` 缝 + 端口化行情/SEC 网关），其余 pack 照同一套复制。
  // `api → exec` 已在 L6a 消失：契约上提到 roostbot-ports，api 只依赖端口。
  // 以下 4 条不在 L6 的账上：随 pack 化迁出 api（见 06 §7.2），所以 #266 的 ≤15 偏高。
  { key: 'plane:roostbot-api->roostbot-mcp-overlay', reason: 'MCP 覆盖层在 api 装配', todo: 'L0.2+ / #77' },

  // C 组：结构检查 —— 目前无存量债。
  // L3 已还清两条（agent 的 tokio/process + verify.rs 的 Command::new）。
  // 这两条规则仍然生效：谁把起进程的代码写回 harness，CI 立刻红。
  // C 组：闭包检查 —— 目前无存量债。
  // L7 已还清 10 条（H 的 4 个 crate + telemetry 自身 × axum/otlp）：根因是 telemetry
  // 把"指标名"和"导出器"放在一个 crate 里，拆成 K/D 后一次全消。
  // 规则仍然生效：谁把网络栈带回 K 或 H 的闭包，CI 立刻红。
];

// ──────────────────────────────────────────────────────────── 读 cargo metadata
const metadata = JSON.parse(
  execFileSync('cargo', ['metadata', '--no-deps', '--format-version', '1'], {
    cwd: root,
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'pipe'],
  }),
);

const members = new Set(metadata.packages.filter((p) => p.source === null).map((p) => p.name));
const byName = new Map(metadata.packages.map((p) => [p.name, p]));
const normalDeps = (name) =>
  (byName.get(name)?.dependencies ?? []).filter((d) => (d.kind ?? null) === null).map((d) => d.name);
const internalDeps = (name) => normalDeps(name).filter((d) => members.has(d));
const externalDeps = (name) => normalDeps(name).filter((d) => !members.has(d));

const failures = []; // { key, msg }
const fail = (key, msg) => failures.push({ key, msg });

// ──────────────────────────────────────────────────────────── A 组：面矩阵 + 闭包
const planeOf = (name) => PLANE[name];

for (const name of members) {
  if (!planeOf(name)) {
    fail(`plane:undeclared:${name}`, `${name} 未在 PLANE 里声明所属面（新 crate 必须登记，否则边界规则形同虚设）`);
  }
}

const packDomain = (name) => {
  const m = /^roostbot-pack-([a-z0-9]+)/.exec(name);
  return m ? m[1] : null;
};

for (const from of members) {
  const pf = planeOf(from);
  if (!pf) continue;
  for (const to of internalDeps(from)) {
    const pt = planeOf(to);
    if (!pt) continue;
    const key = `plane:${from}->${to}`;

    // R7/X：待删的 crate 谁都不许依赖
    if (pt === 'X' && pf !== 'X') {
      fail(key, `${from} 依赖了待删的 ${to}（零消费者的 crate 不应有调用方）`);
      continue;
    }

    // R3'：pack 内的 **C 面**可以依赖本 pack 的 **D 面**（限域豁免）。
    // 只豁免这一个方向：同域的 D→C 是反向依赖，必须继续走下面的矩阵判断。
    const df = packDomain(from);
    if (pf === 'C' && pt === 'D' && df && df === packDomain(to)) continue;

    if (!ALLOWED[pf]?.has(pt)) {
      fail(key, `${from}(${pf}) → ${to}(${pt})：${pf} 不允许依赖 ${pt} 面（见 06 §2 的菱形边集）`);
      continue;
    }

    // K 内部：只允许向内（core → protocol → policy → {ports, api-core}）
    if (pf === 'K' && pt === 'K') {
      const lf = K_LEVEL[from];
      const lt = K_LEVEL[to];
      if (lf !== undefined && lt !== undefined && lt >= lf) {
        fail(key, `${from}(L${lf}) → ${to}(L${lt})：K 内部只允许 core → protocol → policy → {ports, api-core}`);
      }
    }
  }
}

// 闭包：K 与 H 不得把网络/IO 栈带进来（真相在传递依赖里，只看直接依赖抓不到）
function closureInternals(start) {
  const seen = new Set();
  const ext = new Set();
  const stack = [start];
  while (stack.length > 0) {
    const cur = stack.pop();
    if (seen.has(cur)) continue;
    seen.add(cur);
    for (const d of internalDeps(cur)) stack.push(d);
    for (const e of externalDeps(cur)) ext.add(e);
  }
  return { seen, ext };
}

for (const name of members) {
  const plane = planeOf(name);
  if (plane !== 'K' && plane !== 'H') continue;
  if (NET_EXEMPT.has(name)) continue;
  const { ext } = closureInternals(name);
  for (const dep of NET_STACK) {
    if (ext.has(dep)) {
      fail(
        `closure:${plane}:${name}:${dep}`,
        `${name}(${plane}) 的依赖闭包里出现 ${dep}：${plane} 面不得触网/连库`,
      );
    }
  }
}

// ──────────────────────────────────────────────────────────── C 组：结构检查
function walkRs(dir) {
  const out = [];
  if (!existsSync(dir)) return out;
  for (const entry of readdirSync(dir)) {
    const full = path.join(dir, entry);
    if (statSync(full).isDirectory()) out.push(...walkRs(full));
    else if (full.endsWith('.rs')) out.push(full);
  }
  return out;
}

// 1) agent 的 tokio 不得含 process（查 metadata：workspace 继承与 [dependencies.tokio]
//    表写法都会合并进 `features`，比解析清单文本可靠）
const agentTokio = (byName.get('roostbot-agent')?.dependencies ?? []).find((d) => d.name === 'tokio');
if (agentTokio?.features?.includes('process')) {
  fail(
    'struct:agent-tokio-process',
    'roostbot-agent 的 tokio 带 process feature（harness 不得起进程）；workspace 继承也算',
  );
}

// 2) agent 源码不得起进程。
//
// 只匹配 `Command::new(` 不够：分组导入 + 别名（`use std::process::{self as child};`
// 然后 `child::Command::new(...)`）能完全绕过它。所以同时抓"导入了 process 模块"。
const hits = [];
const processImport = /^\s*use\s+(std|tokio)::process\b|^\s*use\s+(std|tokio)::\{[^}]*\bprocess\b/;
for (const file of walkRs(path.join(root, 'crates/roostbot-agent/src'))) {
  const lines = readFileSync(file, 'utf8').split('\n');
  lines.forEach((line, i) => {
    const startsProcess =
      /\b(tokio::process|std::process::Command|std::process::exit)\b/.test(line) ||
      /\bCommand::new\s*\(/.test(line) ||
      processImport.test(line);
    if (startsProcess) hits.push(`${path.relative(root, file)}:${i + 1}`);
  });
}
if (hits.length > 0) {
  fail('struct:agent-src-process', `harness 里出现了起进程的代码：${hits.slice(0, 5).join('、')}${hits.length > 5 ? ` 等 ${hits.length} 处` : ''}`);
}

// ──────────────────────────────────────────────────────────── B 组：阶段 0 既有黑名单（保留）
// 归属轴：harness 不 import 业务；tools 不依赖 HTTP 面。A 组允许 D→D，抓不到这些。
function forbid(pkg, forbidden, why) {
  const deps = normalDeps(pkg);
  for (const dep of forbidden) {
    if (deps.includes(dep)) fail(`legacy:${pkg}->${dep}`, `${pkg} 不能依赖 ${dep}：${why}`);
  }
}
const HARNESS_FORBIDDEN = ['roostbot-api', 'roostbot-market', 'roostbot-market-stream', 'roostbot-tools', 'roostbot-sandbox', 'roostbot-identity', 'roostbot-billing', 'roostbot-models', 'roostbot-finance-tools'];
forbid('roostbot-agent', HARNESS_FORBIDDEN, 'harness 内核不能依赖平台/领域/执行面');
forbid('roostbot-protocol', HARNESS_FORBIDDEN, '协议层不能依赖平台/领域/执行面');
forbid('roostbot-core', HARNESS_FORBIDDEN, 'core 不能依赖平台/领域/执行面');
forbid('roostbot-api-core', ['roostbot-api'], 'api-core 不能反向依赖 API');
forbid('roostbot-tools', HARNESS_FORBIDDEN.filter((d) => d !== 'roostbot-tools'), '工具运行时不能依赖 HTTP 面/平台/行情适配');

// 金融路由只能归 packs/finance；routes/ 里出现即说明有人把边界挪回去了。
const routesDir = path.join(root, 'crates/roostbot-api/src/routes');
const financeRoutes = ['market.rs', 'market_data.rs', 'market_ashare.rs', 'market_indicators.rs', 'market_ws.rs'];
if (existsSync(routesDir)) {
  for (const file of readdirSync(routesDir).filter((f) => financeRoutes.includes(f))) {
    fail(`legacy:finance-route:${file}`, `crates/roostbot-api/src/routes/${file} 仍在 core：金融路由必须放 packs/finance/routes/`);
  }
}
if (!existsSync(path.join(root, 'crates/roostbot-api/src/packs/finance/routes'))) {
  fail('legacy:pack-finance-missing', '缺少 crates/roostbot-api/src/packs/finance/routes/');
}

// ──────────────────────────────────────────────────────────── 自检（证明规则真的会咬人）
if (process.env.BOUNDARY_SELFTEST === '1') {
  fail('selftest:injected', '自检注入的假违规（这条不该出现在正常输出里）');
}

// ──────────────────────────────────────────────────────────── 白名单结算
const allowed = new Map(WHITELIST.map((w) => [w.key, w]));
const accepted = new Map(ACCEPTED.map((a) => [a.key, a]));
const remaining = [];
const used = new Set();
const acceptedUsed = new Set();
for (const f of failures) {
  const w = allowed.get(f.key);
  const a = accepted.get(f.key);
  if (w) {
    used.add(f.key);
    if (verbose) console.log(`  · 已豁免 [${w.todo}] ${f.msg}\n    ${w.reason}`);
  } else if (a) {
    acceptedUsed.add(f.key);
    if (verbose) {
      console.log(`  · 有意保留 ${f.msg}\n    ${a.reason}\n    决定：${a.decision}`);
      if (a.trigger) console.log(`    触发条件：${a.trigger}`);
    }
  } else {
    remaining.push(f);
  }
}
const stale = [
  ...WHITELIST.filter((w) => !used.has(w.key)),
  ...ACCEPTED.filter((a) => !acceptedUsed.has(a.key)),
];

if (remaining.length > 0) {
  console.error('✗ 分层边界检查失败（新增违规）：');
  for (const f of remaining) console.error(`  - ${f.msg}`);
  console.error(`\n新增 ${remaining.length} 条。若确属存量债，请加入 scripts/check-boundaries.mjs 的 WHITELIST 并写明 TODO(L#)。`);
  process.exit(1);
}

if (stale.length > 0) {
  const lines = stale.map((w) => `  - [${w.todo}] ${w.key}`);
  if (strictWhitelist) {
    console.error('✗ 白名单有已还清的条目，必须删掉：');
    for (const l of lines) console.error(l);
    process.exit(1);
  }
  console.warn(`⚠ 白名单有 ${stale.length} 条不再命中，债已还完，请删除：`);
  for (const l of lines) console.warn(l);
}

const planes = { K: 0, H: 0, C: 0, D: 0, X: 0, apps: 0 };
for (const name of members) planes[planeOf(name)] = (planes[planeOf(name)] ?? 0) + 1;
console.log(
  `✓ 分层边界检查通过（K ${planes.K} · H ${planes.H} · C ${planes.C} · D ${planes.D} · 待删 ${planes.X} · apps ${planes.apps}；` +
    `豁免 ${used.size} 条存量债 + ${acceptedUsed.size} 条有意保留）`,
);

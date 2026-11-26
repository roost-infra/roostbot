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
const contract = read('contract/api-contract.json').routes;
// 决策（替换/保留/简化/暂缓）来自 docs 总表，用于区分"没做"与"设计上不做"
const scopeText = readFileSync(join(ROOT, 'contract/v1-scope.md'), 'utf8');
const decisions = new Map();
for (const m of scopeText.matchAll(/^\| (GET|POST|PUT|PATCH|DELETE) \| `([^`]+)` \| (替换|保留|简化|暂缓|待定) \|/gm)) {
  decisions.set(`${m[1]} /api/v1${m[2]}`, m[3]);
}
const implemented = new Set(read('contract/implemented-routes.json').map((r) => `${r.method} ${r.path}`));

/** 每个批次的完整规格。patterns 是路径子串匹配；order 决定文档顺序。 */
const BATCHES = [
  {
    id: '01',
    slug: 'workspaces-files',
    title: '工作区与文件',
    status: '已完成',
    patterns: [/^\/api\/v1\/workspaces(\/home)?$/, /^\/api\/v1\/workspaces\/\{workspace_id\}(\/files.*)?$/],
    goal:
      '让用户拥有"一个能放文件的地方"，并让 HTTP 面能列目录、读、写、删、上传。\n' +
      '文件不建表：磁盘是真相，DB 只记 `root_path`。',
    tables: [
      '`workspaces(id, user_id, name, description, access, root_path, status, created_at, updated_at)`',
      '`workspaces_one_home_per_user`（部分唯一索引：每人一间 home）',
    ],
    constraints: [
      '`root_path` **必须服务端决定**（`<data_dir>/workspaces/<id>`）；请求体里出现该字段要忽略。',
      '所有文件操作走 `roostbot-tools::FileSystem`（异步 trait），复用它的路径校验：拒绝绝对路径、`..`、NUL，canonicalize 后校验前缀（防符号链接逃逸）。',
      '`access` 三值映射到 `SandboxPolicy` 只在 `workspace_fs()` 一处做：`read_only` / `workspace_write` / `full`。',
      '上传 v1 只做单次 JSON（`content_base64`，≤1 MiB），**不做分片**；分片是独立工程。',
      '错误一律对象 detail：`path_invalid` / `write_denied` / `directory_not_empty`。',
    ],
    acceptance: [
      '`POST /workspaces` → 201，`root_path` 由服务端生成',
      '`GET/POST /workspaces/home` 两次返回同一 id（唯一索引生效）',
      '`write → read` 往返一致；`../../etc/passwd` 被拒且错误里不含宿主绝对路径',
      '`read_only` 工作区写入 → 403 `write_denied`；删非空目录 → 409',
    ],
    risks: [
      '不要实现 `/workspaces/quota`——配额已移交 `roost-console`。',
      '本批**没有** `POST /threads`；线程由发消息时创建并挂到 home 工作区。',
    ],
    deps: '无（本批是其它工作区级批次的前置）',
    outOfScope: ['分片上传 5 条', 'move/duplicate/reorder/refresh', 'sandbox/* 11 条（等容器）', 'skills/share-links/artifacts 子路由'],
  },
  {
    id: '02',
    slug: 'users',
    title: '用户中心',
    status: '已完成',
    patterns: [/^\/api\/v1\/users\/me/, /^\/api\/auth\/models$/, /^\/api\/v1\/auth\/sync$/],
    goal: '用户的资料、偏好、BYOK 密钥、交易权限。其中 BYOK 是"用户自带模型 key"的地基。',
    tables: [
      '`users(id, display_name, avatar_url, plan_tier, created_at, updated_at)`',
      '`user_preferences(user_id, payload jsonb)`',
      '`user_api_keys(user_id, provider, ciphertext, fingerprint)`',
      '`user_trading_permission(user_id, level)`',
    ],
    constraints: [
      '**明文 key 只用于加密一次**，任何日志 / Debug / 错误体 / 响应都不得包含明文。响应只回 `{provider, fingerprint, created_at}`。',
      '`SecretBox` 的 v1 实现必须显式注释「**这不是加密，v1 占位，接 KMS 前不得用于生产**」。',
      '指纹格式统一 `sha256:<hex16>`（带算法前缀，将来换 KMS 时自解释）。',
      '`plan_tier` 从 `users.plan_tier` 读；`GET /v1/models` 的 `locked` 与发消息校验共用同一个取值点。',
    ],
    acceptance: [
      '首次 `GET /users/me` 自动建行；`PUT` 更新资料幂等',
      'preferences 不同用户互不影响',
      'api-keys 列表不含明文、不含密文；`Debug` 也不含',
      '`plan_tier=0` 用户看到 tier 3 的模型是 `locked: true`',
    ],
    risks: ['密钥加密是占位实现，上线前必须换 KMS；这条写在代码注释里而不是只写在文档里。'],
    deps: '无',
    outOfScope: ['avatar（对象存储）', 'portfolio / watchlists（交易域）'],
  },
  {
    id: '03',
    slug: 'threads-approvals',
    title: '线程、回合与审批',
    status: '已完成',
    patterns: [/^\/api\/v1\/threads/, /^\/api\/v1\/runs/, /^\/api\/v1\/approvals/],
    goal:
      '对话闭环：线程 / 回合 / item / SSE，以及"agent 想动手先问人"的审批。\n' +
      '事件即真相：`items` 是跨回合历史，SSE 帧只是它的投影。',
    tables: [
      '`threads(id, user_id, title, workspace_id, settings jsonb, next_seq)`',
      '`items(thread_id, item_id, run_id, turn_id, seq, status, kind, payload)`',
      '`runs(id, thread_id, status, error, started_at, finished_at)` + `runs_one_running_per_thread`',
      '`approvals` + `approval_rules`',
    ],
    constraints: [
      '`seq` **每线程无空洞、从 1 开始**（内存与 PG 必须一致）。upsert 不消耗序号。',
      '同线程并发回合靠 `runs_one_running_per_thread` 挡：插入 run 时 `on conflict (id) do nothing`，**不能**裸写（会吞掉唯一冲突）。',
      '违反时返回 409 `turn_in_progress`（对象 detail），不是 503。',
      '审批超时 = 拒绝但 `decision` 区分 `timeout` 与 `deny`；超时清扫由 worker 的 `approval_timeout_sweep` 做，**不要用进程内定时器**。',
      '`approve_always` 落 `approval_rules(thread_id, tool)`：作用域是线程，不是全局。',
    ],
    acceptance: [
      '两轮对话：第二轮请求里带第一轮 user + assistant；`GET /threads/{id}` 的 seq 从 1 连续',
      'SSE 帧序 `turn_started → item_* → turn_completed`，游标 `run:<id>#<seq>`',
      '同线程第二个 POST → 409 `turn_in_progress`',
      'guarded 工具在无人作答时超时 → 回合 Stop、工具未执行、item `decision=timeout`',
    ],
    risks: [
      '拒绝后"回合继续、把拒绝当工具结果回模型"目前做不到：`before_tool` 的 Flow 无法注入结果，需要给引擎加钩子（另开批次）。',
      '跨实例审批靠 DB 1 秒轮询；单实例是 v1 受支持形态。',
    ],
    deps: '依赖批次 1 的 `workspaces`（线程挂在 home 工作区）',
    outOfScope: ['线程重命名/归档/列表（`POST /v1/threads` 等，仍缺）', '审批规则撤销端点'],
  },
  {
    id: '04',
    slug: 'artifacts',
    title: '制品',
    status: '已完成',
    patterns: [/^\/api\/v1\/artifacts/],
    goal: '工作区里的文件 → 可分享的制品：版本快照、分享码、绑定线程、评论。',
    tables: [
      '`artifacts(id, workspace_id, path, name, code, shared_at, keep_updated, latest_seq, bound_thread_id)`',
      '`artifact_versions(artifact_id, seq, entry_path, byte_len, sha256, origin)`',
      '`artifact_comments` / `artifact_reads`',
    ],
    constraints: [
      '发布 = **快照复制**到 `<data>/artifacts/<id>/<seq>/`，不是引用；之后工作区改文件不影响已发布版本。',
      '`sha256` 相同 → 不新增版本（幂等）；`unshare` 后再次发布**生成新分享码**。',
      '目录制品上限：200 文件 / 50 MiB，超限 400 `artifact_too_large`。',
      '分享码 8 位 base32，字符集去掉易混字符；不可枚举。',
    ],
    acceptance: [
      'publish 产生 version + code；重复 publish 同内容不新增版本',
      'unshare 后旧码失效、再 publish 换新码',
      '非作者改/删评论 → 403；不存在的制品 → 404 对象 detail',
    ],
    risks: ['`artifacts.workspace_id` 的外键在 0009 才补，之前只有裸 uuid。'],
    deps: '依赖批次 1（工作区目录）；binding 依赖批次 3（线程）',
    outOfScope: ['destinations/grant/left-out/status/queued-comments', '评论线程化', '公开访问限流'],
  },
  {
    id: '05',
    slug: 'mcp',
    title: 'MCP（工作区级配置）',
    status: '已完成（配置面）',
    patterns: [/^\/api\/v1\/mcp/, /^\/api\/v1\/workspaces\/\{workspace_id\}\/mcp/],
    goal:
      'MCP server 是**工作区级**配置，进程跑在用户沙箱里；控制面只存配置、转发、缓存工具清单。',
    tables: [
      '`mcp_servers(workspace_id, name, transport, command/args/env_refs, url/header_refs, enabled, tools, tools_synced_at)`',
      '`mcp_vault_secrets(workspace_id, name, ciphertext, fingerprint)`',
    ],
    constraints: [
      '密钥**只存引用**：`env_refs` / `header_refs` 里是 secret 名，值在 vault（密文 + 指纹），永不回显。',
      '`discover` / `probe` 在沙箱未就绪时返回 **503 `sandbox_not_ready`**，**不许伪造工具清单**。',
      '工具清单缓存 10 分钟或配置变更即失效；单工作区 server 上限 20。',
      '`import` 整体原子：任一条非法则全部不落库，返回第一个错误位置。',
      'server 配置变更要撤销该 server 的 `approval_rules`（换进程 = 换能力）。',
    ],
    acceptance: [
      'stdio 缺 command / sse 缺 url → 400；非法 name → 400',
      'vault 明文不出现在响应、列表、Debug',
      'discover 返回 503 且带 workspace_id',
      'import 第 3 条非法 → 一条都没落库',
    ],
    risks: ['执行面（真连、工具注入 ToolSurface、runner 的 `/mcp/call`）要等容器，属 5b。'],
    deps: '依赖批次 1（workspaces 外键）；执行依赖容器（ADR 0011）',
    outOfScope: ['brokerages（券商，已划出）', 'builtin-servers', 'oauth 6 条', 'binding/new-workspaces', 'vault reveal'],
  },
  {
    id: '06',
    slug: 'multi-agent',
    title: '多智能体（bot / room / dm）',
    status: '未开始',
    patterns: [/^\/api\/v1\/bots/, /^\/api\/v1\/rooms/, /^\/api\/v1\/dm/],
    goal: '把"一个人和一个 agent 对话"扩展成"多个 agent 在一个房间里协作"，以及 agent 之间的私信。',
    tables: [
      '`bots(id, user_id, name, role, runtime, model, created_at)`',
      '`rooms(id, owner_id, name, created_at)` + `room_members(room_id, bot_id)`',
      '`dm_threads / dm_contacts / dm_invites`',
    ],
    constraints: [
      'bot 是**持久身份**，线程是它的会话；不要用线程代替 bot。',
      '房间消息走 thread/turn/item 协议，不另起一套事件流。',
      'dm 的每段对话是一条 thread，`parent_thread_id` 不用来表达 DM。',
      '与 `subagents`（引擎内的临时子代理）区分开：bot 是用户可见的、持久的。',
    ],
    acceptance: [
      '建 bot → 建 room → 拉 bot 进 room → 发消息 → 成员能看到 item 流',
      'dm：邀请 → 接受 → 双向发消息；被拉黑后发送 403',
    ],
    risks: ['房间并发回合的准入粒度（每房间还是每 bot）需要先定。'],
    deps: '依赖批次 3（线程）；引擎的子代理能力（ADR 0006）',
    outOfScope: ['群公告/置顶', 'bot 市场'],
  },
  {
    id: '07',
    slug: 'automations',
    title: '自动化',
    status: '未开始',
    patterns: [/^\/api\/v1\/automations/],
    goal: '定时或事件触发的任务：到点自动开一个回合/给 bot 派活。',
    tables: ['`automations(id, user_id, target_kind, target_id, cron, prompt, enabled, next_run_at)`'],
    constraints: [
      '调度权威在数据库（`next_run_at` + `SKIP LOCKED` 认领），不在进程内存。',
      '每次触发要么落一条 `runs`，要么写 `jobs`；不要直接在线程里跑。',
      '必须有"连续失败自动停用"的熔断，否则一个坏 cron 会烧穿配额。',
    ],
    acceptance: ['建自动化 → 下一分钟触发一次 → runs 里有记录', '停用后不再触发', '连续失败 3 次自动停用'],
    risks: ['依赖批次 3 的回合创建；cron 解析需要引依赖或手写（建议手写最小子集）。'],
    deps: '批次 3（线程/回合） + 批次 6（bot 目标）',
    outOfScope: ['事件触发的复杂编排（v1 只做定时）'],
  },
  {
    id: '08',
    slug: 'market-memory',
    title: '行情、记忆与技能',
    status: '未开始',
    patterns: [/^\/api\/v1\/market/, /^\/api\/v1\/memo/, /^\/api\/v1\/memory/, /^\/api\/v1\/knowledge/, /^\/api\/v1\/skills/, /^\/api\/v1\/insights/, /^\/api\/v1\/research/, /^\/api\/v1\/news/],
    goal:
      '行情数据代理（外部转发 + 缓存）、跨回合记忆（挂载点模型）、用户/工作区级技能。\n' +
      '记忆与技能**不引入新工具**：模型用普通 read/write 访问 `.agents/*` 挂载点。',
    tables: [
      '`memory_entries(user_id, workspace_id, path, content, updated_at)`（或对象存储）',
      '`skills(id, user_id, workspace_id, name, content)`',
    ],
    constraints: [
      '行情只是**代理 + 缓存**，不做自己的行情库；限流与退避在这一层做。',
      '记忆挂载 `CompositeFs`：`.agents/user/` 与 `.agents/workspace/`，按最长前缀路由到不同后端。',
      '`CompositeFs` **每请求按 principal 构造**，禁止缓存到 `AppState` 跨请求（会串用户）。',
      '记忆容量：单条 256 KiB、user 层总计 8 MiB；超限明确报错，不要静默截断。',
      '写记忆要过工作区 `access` 策略（`read_only` 时禁止写）。',
    ],
    acceptance: [
      '行情接口在数据源不可用时返回 503 且不返回陈旧数据（或明确标注 as-of）',
      '写 `.agents/user/a.md` → 新线程里 read 得到；另一用户读不到',
      '超过 8 MiB 写入被拒且错误可读',
    ],
    risks: [
      'skills 的正确顺序是先有 `CompositeFs`，否则路径/容量/安全逻辑要写两遍。',
      'ts 语义：行情缓存命中率与新旧程度的可观测性要先定。',
    ],
    deps: '批次 1（工作区）+ 批次 3（线程）',
    outOfScope: ['向量检索 / embedding', 'memo 的 PDF 抽取与索引重建', '跨用户共享记忆'],
  },
  {
    id: '09',
    slug: 'integrations',
    title: '支线集成',
    status: '未开始',
    patterns: [/^\/api\/v1\/(plugins|wechat|connected-apps|oauth|claude-code|public|share-links|calendar|marketplace|page-plugins|content-desk|features|keys|providers|subagents|billing)/, /^\/ws\/v1\//, /^\/api\/v1\/computers/],
    goal: '外部渠道与生态集成：微信、插件、OAuth 应用、Claude Code 桥接、分享、日历、计费。',
    tables: ['按集成各自建表；v1 只有 `share_links` 与 `connected_apps` 需要持久化'],
    constraints: [
      '所有外部凭据与 `user_api_keys` 同等级处理：密文 + 指纹，永不回显。',
      '外部回调必须验签；没有验签的 webhook 一律 401。',
      '`claude-code` 侧的 CLI 调用在沙箱内执行，不在控制面起进程。',
      '计费相关端点归 `roost-console`，这里只做转发，不建计费表。',
    ],
    acceptance: ['一条真实端到端（例如分享链接匿名可读、撤销后 404）', '外部凭据不出现在任何响应'],
    risks: ['这一批高度依赖三方文档与账号，成本最不可控；建议按需单独开批次。'],
    deps: '批次 1–5 全部 + 容器（claude-code）',
    outOfScope: ['orders/portfolio/trading-permission（券商域，待确认）'],
  },
];

const esc = (s) => String(s).replace(/[|]/g, '\\|');
const cells = (list) => list.map((x) => `- ${x}`).join('\n');

let written = 0;
for (const b of BATCHES) {
  const rows = contract
    .filter((r) => b.patterns.some((p) => p.test(r.path)))
    .map((r) => {
      const key = `${r.method} ${r.path}`;
      const done = implemented.has(key);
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

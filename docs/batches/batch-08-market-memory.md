# 批次 08：行情、记忆与技能

> 状态：**未开始** ｜ 契约内路由 49 条：✅ 45 ／ ☐ 4 ／ ⇄ 0 ／ ⊘ 0 ｜
> 依赖：批次 1（工作区）+ 批次 3（线程）
>
> 本文件由 `scripts/gen-batch-docs.mjs` 生成，**改需求请改脚本里的 BATCHES**，不要手改。

## 1. 目标

行情数据代理（外部转发 + 缓存）、跨回合记忆（挂载点模型）、用户/工作区级技能。
记忆与技能**不引入新工具**：模型用普通 read/write 访问 `.agents/*` 挂载点。

## 2. 数据模型

- `memory_entries(user_id, workspace_id, path, content, updated_at)`（或对象存储）
- `skills(id, user_id, workspace_id, name, content)`

## 3. 接口清单（49 条）

| 状态 | 方法 | 路径 | 前端调用点 |
|---|---|---|---|
| ☐ | `GET` | `/api/v1/insights/{market_insight_id}` | web/src/pages/Dashboard/utils/api.ts:484 |
| ☐ | `POST` | `/api/v1/insights/generate` | web/src/pages/Dashboard/utils/api.ts:489 |
| ☐ | `GET` | `/api/v1/insights/today` | web/src/pages/Dashboard/utils/api.ts:474 |
| ✅ | `GET` | `/api/v1/knowledge/notes` | web/src/pages/Dashboard/widgets/definitions/KnowledgeWidget.tsx:62 |
| ✅ | `GET` | `/api/v1/knowledge/notes/{path:path}` | web/src/pages/Dashboard/widgets/definitions/KnowledgeWidget.tsx:109 |
| ✅ | `GET` | `/api/v1/knowledge/search` | web/src/pages/Dashboard/widgets/definitions/KnowledgeWidget.tsx:94 |
| ✅ | `GET` | `/api/v1/knowledge/summary` | web/src/pages/Dashboard/widgets/definitions/KnowledgeWidget.tsx:61 |
| ✅ | `GET` | `/api/v1/market-data/bars/{instrument}` | web/src/lib/bars/barsClient.ts:68 |
| ✅ | `GET` | `/api/v1/market-data/daily/indexes/{symbol}` | web/src/lib/bars/legacyBars.ts:76 |
| ✅ | `GET` | `/api/v1/market-data/daily/stocks/{symbol}` | web/src/lib/bars/legacyBars.ts:76 |
| ✅ | `GET` | `/api/v1/market-data/intraday/indexes/{symbol}` | web/src/lib/bars/legacyBars.ts:77 |
| ✅ | `GET` | `/api/v1/market-data/intraday/stocks/{symbol}` | web/src/lib/bars/legacyBars.ts:77 |
| ✅ | `GET` | `/api/v1/market-data/market-status` | web/src/lib/marketUtils.ts:225 |
| ✅ | `GET` | `/api/v1/market-data/search/stocks` | web/src/lib/marketUtils.ts:208 |
| ✅ | `GET` | `/api/v1/market-data/snapshots/indexes` | web/src/lib/quotes/snapshotApi.ts:28 |
| ✅ | `GET` | `/api/v1/market-data/snapshots/stocks` | web/src/lib/quotes/snapshotApi.ts:47 |
| ✅ | `GET` | `/api/v1/market-data/snapshots/stocks/{symbol}` | web/src/pages/MarketView/utils/api.ts:43 |
| ✅ | `GET` | `/api/v1/market-data/stocks/{symbol}/analyst-data` | web/src/pages/MarketView/utils/api.ts:189 |
| ✅ | `GET` | `/api/v1/market-data/stocks/{symbol}/overview` | web/src/pages/MarketView/utils/api.ts:168 |
| ✅ | `POST` | `/api/v1/market-data/stocks/names` | web/src/pages/Dashboard/utils/api.ts:383 |
| ✅ | `GET` | `/api/v1/market/bots` | web/src/pages/Store/api.ts:123 |
| ✅ | `GET` | `/api/v1/market/bots/{slug}` | web/src/pages/Store/api.ts:131 |
| ✅ | `POST` | `/api/v1/market/bots/{slug}/install` | web/src/pages/Store/api.ts:146 |
| ✅ | `GET` | `/api/v1/market/me/installs` | web/src/pages/Store/api.ts:153 |
| ✅ | `GET` | `/api/v1/marketplace` | web/src/pages/ChatAgent/utils/api/marketplace.ts:82 |
| ✅ | `DELETE` | `/api/v1/memo/user` | web/src/pages/ChatAgent/utils/api/memos.ts:111 |
| ✅ | `GET` | `/api/v1/memo/user` | web/src/pages/ChatAgent/utils/api/memos.ts:60 |
| ✅ | `GET` | `/api/v1/memo/user/download` | web/src/pages/ChatAgent/utils/api/memos.ts:135 |
| ✅ | `GET` | `/api/v1/memo/user/read` | web/src/pages/ChatAgent/utils/api/memos.ts:65 |
| ✅ | `POST` | `/api/v1/memo/user/regenerate` | web/src/pages/ChatAgent/utils/api/memos.ts:118 |
| ✅ | `POST` | `/api/v1/memo/user/upload` | web/src/pages/ChatAgent/utils/api/memos.ts:88 |
| ✅ | `PUT` | `/api/v1/memo/user/write` | web/src/pages/ChatAgent/utils/api/memos.ts:103 |
| ✅ | `GET` | `/api/v1/memory/user` | web/src/pages/ChatAgent/utils/api/memory.ts:28 |
| ✅ | `GET` | `/api/v1/memory/user/read` | web/src/pages/ChatAgent/utils/api/memory.ts:33 |
| ✅ | `GET` | `/api/v1/memory/workspaces/{workspace_id}` | web/src/pages/ChatAgent/utils/api/memory.ts:42 |
| ✅ | `GET` | `/api/v1/memory/workspaces/{workspace_id}/read` | web/src/pages/ChatAgent/utils/api/memory.ts:53 |
| ✅ | `GET` | `/api/v1/news` | web/src/pages/Dashboard/utils/api.ts:448 |
| ✅ | `GET` | `/api/v1/news/{article_id}` | web/src/pages/Dashboard/utils/api.ts:464 |
| ☐ | `GET` | `/api/v1/research/quarter/{symbol}` | web/src/pages/Research/quarterData.ts:49 |
| ✅ | `GET` | `/api/v1/skills` | web/src/pages/ChatAgent/utils/api/skills.ts:58 |
| ✅ | `POST` | `/api/v1/skills` | web/src/pages/ChatAgent/utils/api/skills.ts:100 |
| ✅ | `DELETE` | `/api/v1/skills/{name}` | web/src/pages/ChatAgent/utils/api/skills.ts:131 |
| ✅ | `PATCH` | `/api/v1/skills/{name}` | web/src/pages/ChatAgent/utils/api/skills.ts:111 |
| ✅ | `GET` | `/api/v1/skills/{name}/content` | web/src/pages/ChatAgent/utils/api/skills.ts:158 |
| ✅ | `POST` | `/api/v1/skills/{name}/move` | web/src/pages/ChatAgent/utils/api/skills.ts:87 |
| ✅ | `GET` | `/api/v1/skills/limits` | web/src/pages/ChatAgent/utils/api/skills.ts:75 |
| ✅ | `POST` | `/api/v1/workspaces/{workspace_id}/skills` | web/src/pages/ChatAgent/utils/api/skills.ts:172 |
| ✅ | `DELETE` | `/api/v1/workspaces/{workspace_id}/skills/{name}` | web/src/pages/ChatAgent/utils/api/skills.ts:211 |
| ✅ | `PATCH` | `/api/v1/workspaces/{workspace_id}/skills/{name}` | web/src/pages/ChatAgent/utils/api/skills.ts:187 |

图例：✅ 已实现 ｜ ☐ 待实现 ｜ ⇄ 被 thread/turn/item 取代 ｜ ⊘ v1 暂缓

## 4. 开发约束（硬性）

- 行情只是**代理 + 缓存**，不做自己的行情库；限流与退避在这一层做。
- 记忆挂载 `CompositeFs`：`.agents/user/` 与 `.agents/workspace/`，按最长前缀路由到不同后端。
- `CompositeFs` **每请求按 principal 构造**，禁止缓存到 `AppState` 跨请求（会串用户）。
- 记忆容量：单条 256 KiB、user 层总计 8 MiB；超限明确报错，不要静默截断。
- 写记忆要过工作区 `access` 策略（`read_only` 时禁止写）。

## 5. 验收标准（可执行）

- 行情接口在数据源不可用时返回 503 且不返回陈旧数据（或明确标注 as-of）
- 写 `.agents/user/a.md` → 新线程里 read 得到；另一用户读不到
- 超过 8 MiB 写入被拒且错误可读

## 6. 风险与已知取舍

- skills 的正确顺序是先有 `CompositeFs`，否则路径/容量/安全逻辑要写两遍。
- ts 语义：行情缓存命中率与新旧程度的可观测性要先定。

## 7. 明确不做

- 向量检索 / embedding
- memo 的 PDF 抽取与索引重建
- 跨用户共享记忆

## 8. 通用门禁（每批都必须过）

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
bash scripts/pg-smoke.sh      # 连真库，验证迁移与端到端
node scripts/gen-progress.mjs # 刷新进度看板
```

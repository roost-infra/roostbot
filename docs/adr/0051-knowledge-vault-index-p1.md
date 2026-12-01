# ADR 0051：知识库 Vault P1 —— 可重建的派生索引（#107）

- 状态：**已定（Accepted，P1 实施中）**
- 日期：2026-12-01
- 关联：#107、ADR 0020、`crates/roostbot-api/src/routes/knowledge.rs`、
  `crates/roostbot-db/migrations/0093_knowledge_index.sql`

## 结论

P1 新增 **写接口 + 两张派生索引表**，但**文件仍是唯一真相**：

1. `PUT /knowledge/notes/{path}`：先校验 frontmatter（`type` 枚举；`entity` 必须有
   `symbols`；`sector` 必须有 `sectors`；`confidence` 三档），再写文件，最后同步索引。
   索引失败**不回滚文件**，响应里 `indexed=false`。
2. `DELETE` 删文件后删索引行；`POST /knowledge/notes/rename` 先**整份读取**源笔记与
   所有引用方（读不到完整正文就失败，绝不写回截断正文），再写新文件、改所有
   `[[...]]`、后删旧文件，最后全量重建索引；文件阶段任一步失败会回滚已写文件，
   磁盘回到改名前的状态，因此可以安全重试。
3. `GET /knowledge/backlinks|graph` 读索引；索引为空时按文件**懒重建**一次。
   `POST /knowledge/reconcile` 是显式对账入口（启动任务将来可复用同一实现）。
4. 表 `knowledge_notes` / `knowledge_links` 都以 `(workspace_id, ...)` 为主键：
   issue 的 DDL 只写了 `path`，但每个用户的 home 工作区都可以有
   `entities/600519.md`，不按工作区隔离会串数据（AGENTS.md 第 4 条）。
5. 改名接口实际路径是 `POST /knowledge/notes/rename` + body `{from,to}`：
   axum/matchit 要求 wildcard 必须是最后一段，`POST /notes/{*path}/rename` 无法注册。

## 为什么

- P0（ADR 0020）证明实时扫文件足够支撑读；P1 需要反链 / graph，关系查询在
  `knowledge_links` 上比每次 O(n) 扫正文便宜，且索引随时可删。
- **先文件后索引 + reconcile** 让“写文件成功、索引失败”不丢用户内容；索引一致性靠
  全量对账收敛，不做双写事务（跨文件系统与 PG 没有共同事务）。
- 索引不带 CRDT：v1 冲突仍以文件 mtime / last write wins 为准。

## 代价

- 每个写接口多一次索引写；PUT 为了解析短链 `[[贵州茅台]]` 会列一次目录（不读正文）。
- `graph` / `backlinks` 在索引为空时要扫全库一次；用户绕过 write API（文件接口、
  沙箱直接改）后，索引可能滞后到下一次 reconcile / 懒重建。
- rename 会先整份读取源笔记与所有引用方（成本随正文总量增长），再重写命中的
  引用文件（成本随命中文件数增长）；超过 1 MiB 的笔记会让整个改名在写入前失败，
  而不是被截断。文件阶段失败会回滚（只恢复未被并发修改的文件）；进程在写盘
  中途崩溃时没有日志可续做，重试前需确认目标文件是否已是本篇内容。

## 何时重估

- 单工作区 note 超过约 2000 篇，或 reconcile 冷启动 > 1s → 把对账放进后台任务 +
  文件事件（inotify / 沙箱写 hook）。
- 需要正文 symbol 自动识别、中文全文搜索 → P2/P3 的索引扩展（tantivy），
  `knowledge_notes` 形状保持不变。
- 需要版本历史 / 协同编辑 → 另开 ADR（当前非目标）。

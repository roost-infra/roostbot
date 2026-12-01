# ADR 0052：知识库 Vault P3 —— 中文搜索 / 版本历史 / 导出（#107）

- 状态：**已定（Accepted，P3 实施中）**
- 日期：2026-12-01
- 关联：#107、ADR 0020、ADR 0051、
  `crates/roostbot-api/src/routes/knowledge.rs`、
  `crates/roostbot-db/migrations/0094_knowledge_note_versions.sql`

## 结论

1. **搜索走 P1 的派生索引**：`GET /knowledge/search?q=` 从 `knowledge_notes` 的
   `title / body / tags / symbols / sectors` 做大小写不敏感的子串匹配（中文按
   Unicode 子串，不需要分词）；`symbol` / `sector` 过滤与关键词仍是 AND。
   索引为空时沿用 P1 的按文件懒重建。响应保留既有 `items` / `hits` / `filters`
   键，只新增 `title / type / tags / updated`。
2. **版本历史是文件之外的旁路记录**：新表
   `knowledge_note_versions(workspace_id, path, content_hash, body, frontmatter,
   created_at, actor)`，主键含 `content_hash`，重复保存幂等。`body` 存**整篇
   markdown（含 frontmatter）**，恢复时逐字节写回。表**不设外键**：笔记删除后
   历史仍可查看 / 恢复。写入 / 删除 / 改名都记一版；改名把旧路径历史复制到新路径。
3. **接口**：
   - `GET /knowledge/versions?path=`、`GET /knowledge/versions/{hash}?path=`；
   - `POST /knowledge/notes/restore`（body `{path, content_hash}`）；
   - `GET /knowledge/export[?path=]`：无 `path` 时返回整库 tar，有 `path` 时返回
     单篇 markdown（`text/markdown; charset=utf-8` + attachment）。
   版本接口用 query 传 `path`、恢复用固定子路径，都是因为 axum/matchit 的
   wildcard 必须是最后一段（同 ADR 0051 的 rename）。
4. 整库 tar 用已声明的 `tar` 依赖生成（ustar 头，超长路径走 GNU long name
   扩展），**不新增依赖**；无法编码的路径明确报错，不生成有损归档。导出只读
   文件，不碰索引。

## 为什么

- P1 的索引已经存了搜索需要的全部字段，P3 直接在其上做子串匹配，零迁移即可让
  中文可用；真实全文排序 / 分词留到索引规模证明必要时再做。
- 版本历史与“文件是真相”不冲突：版本表只是写入时旁路留档，不参与读取真相；
  恢复仍走“写文件 → 同步索引”的既有路径，失败也不回滚文件。
- 删除后保留历史、恢复不重新校验 frontmatter，是为了让用户能从误删 / 规则收紧中
  回到旧内容；准入规则只约束新写入。

## 代价

- 每次不同内容的写入新增一行完整正文；没有保留期 / 压缩策略，长期会随编辑次数增长。
- 搜索是 O(索引行数) 的扫描并把正文取回进程内匹配，没有排名与中文分词；大 vault
  会变慢。
- tar 在内存里拼装，没有流式输出与大小上限；超大附件会占相应内存。
- 搜索依赖索引的新鲜度：绕过 knowledge API 直接改文件后，要等索引为空时的懒重建
  或显式 reconcile 才能搜到。

## 何时重估

- 单工作区索引超过约 10^4 篇或搜索 P95 变慢 → 改用 pg_trgm / tsvector，或 P3 之外的
  tantivy；API 形状可保持不变。
- 版本表超过容量预算 → 加保留策略（按条数 / 时间 / 只留每日首尾）。
- tar 导出出现大文件或内存压力 → 改为流式 tar writer 或后台导出任务。
- 需要实时协同 / 冲突合并 → 另开 ADR（CRDT，当前非目标）。

# ADR 0020：知识库 Vault P0 的跨端契约（#107）

- 状态：**已定（Accepted，P0 实施中）**
- 日期：2026-11-29
- 关联：#107、`crates/roostbot-api/src/routes/knowledge.rs`（655 行，现有 4 条只读接口）、
  `apps/server/tests/api_memo_knowledge.rs`、`/Users/hjx/athena-vault/wiki`（参考实现）

## 结论

1. **P0 后端只做增量，不建索引表。** 现有 4 条只读接口加 1 处字段扩展、加 1 条新端点：
   - `GET /api/v1/knowledge/notes` 每条 entry 增加 `frontmatter`（解析后对象）；
   - `GET /api/v1/knowledge/related?symbol=|sector=`。
   `knowledge_notes` / `knowledge_links` 索引表（迁移 0047）放进 **P1**，P0 一律实时扫文件。
2. **P0 前端只读**：`/knowledge` 页面 = 文件树 + markdown 渲染 + `[[...]]` 可点 + 图片 + 搜索；
   编辑/保存、graph、反链放 P1。
3. **文件是真相，索引是派生**。P0 不引入任何「写文件 + 写索引」的双写路径，
   所以不存在索引与文件不一致的并发问题 —— 这也是把索引表推到 P1 的理由。

## 契约

### 1. `GET /api/v1/knowledge/notes?path=&depth=&folder=&limit=`（扩展）

既有键（`root`/`path`/`entries`/`notes`/`count` 等）**一个都不改**，只加字段：

```json
{
  "path": "entities",
  "notes": [{
    "path": "entities/600519-贵州茅台.md",
    "title": "贵州茅台",
    "updated": "2026-11-28T15:04:05.123Z",
    "kind": "file",
    "size": 2048,
    "frontmatter": {
      "title": "贵州茅台", "type": "entity",
      "symbols": ["600519.SH"], "sectors": ["白酒"],
      "tags": ["消费"], "confidence": "medium"
    }
  }]
}
```

- 没有 frontmatter → `{}`；有 `---` 但 YAML 解析失败 → `null`（**不 500、不丢条目**）。
- `entries` 与 `notes` 两个键继续保持同值（既有兼容约定）。
- 只在 `kind=file` 且扩展名 `.md` 上解析；目录不带 `frontmatter`。

**解析器：手写子集，不引入 YAML 依赖。** Cargo.lock 里没有 `serde_yaml`/`serde_yml`，
为了一个 frontmatter 加一个 YAML 引擎不值得。支持的语法就是 athena/本 issue 用到的那些：

```yaml
key: scalar            # 含中文、冒号在值里（取第一个 ": " 切分）
key: [a, b, "c d"]     # 行内数组
key:
  - a                  # 块数组
  - b
```

`---` 判定复用 `crates/roostbot-api/src/skills_sync.rs:329` 的既有口径（第一行必须是单独的
`---`，整行 `---` 才算闭合），但**不复用那个函数**：它只返回 name/description 两个标量。
新模块 `crates/roostbot-api/src/knowledge_frontmatter.rs`，纯函数 + 单测，不新增 crate。

### 2. `GET /api/v1/knowledge/related?symbol=600519.SH` 或 `?sector=白酒`

`symbol` / `sector` 二选一，都给 → 400；都不给 → 400。

```json
{
  "root": "knowledge",
  "query": { "symbol": "600519.SH" },
  "items": [{
    "path": "entities/600519-贵州茅台.md",
    "title": "贵州茅台", "type": "entity",
    "symbols": ["600519.SH"], "sectors": ["白酒"],
    "updated": "2026-11-28T15:04:05.123Z",
    "reason": "frontmatter"
  }]
}
```

- `reason`：`frontmatter`（`symbols`/`sectors` 命中）或 `body`（正文出现代码/板块名）。
  P0 只做 `frontmatter`，`body` 留 P1；字段先留着，前端不要依赖 `body`。
- 排序：`updated` 倒序；`limit` 默认 50、上限 200。
- 复用现有路径校验（`normalize_relative` / `normalize_rel`），**不允许越出 `knowledge/`**。

### 3. 前端 `/knowledge` 页面（P0 只读）

- 路由：`/knowledge`，挂在现有 App router（`apps/web/src/App.tsx`）与侧栏导航。
- 左：vault 文件树，数据来自 `/knowledge/notes`（递归）；按 `frontmatter.type` 上图标。
- 中：markdown 渲染。已装依赖直接用：`react-markdown` + `remark-gfm` + `remark-math` +
  `rehype-katex`（`katex`）+ `mermaid` + `react-syntax-highlighter`。
- `[[entities/x|别名]]` / `![[assets/x.png]]`：写一个 remark 插件（本地，约 50 行）转成
  路由链接/图片，**不引入新的 markdown 生态依赖**。
- 图片走现有鉴权 workspace image 路由，不自己拼 URL。
- `cmd+k` 搜索：调 `/knowledge/search`，结果跳转。
- 空 vault（无 `knowledge/` 目录）→ 空态 + 一句「让 agent 写第一篇」的引导，不报错。

### 4. Dashboard widget（2 个，P0）

| 类型 | 内容 | 依赖 |
|---|---|---|
| `knowledge.recent` | 最近 N 篇（`/notes` 按 `updated` 倒序） | 现有 |
| `knowledge.relatedStock` | 与自选/持仓相关的笔记（`/related?symbol=`） | Onyx 的 `/related` |

- 既有 `knowledge.base`（`KnowledgeWidget.tsx`）**不动**，新 widget 是新类型，不覆盖。
- 插件 id：`knowledge-vault`；`knowledge.recent` 可先用现有 `/notes` 出形状，不等后端。

## 为什么

- **P0 不建索引表**：一旦有了索引，就得决定「写文件成功但索引失败」「文件被沙箱直接改」
  怎么对账；P0 只读时这些都不存在。先把页面做出来，再决定索引粒度。
- **`frontmatter` 加在 `notes` 上而不是新端点**：widget 和文件树都要它，
  一次请求拿全，避免 N+1（每篇再请求一次详情）。
- **`/related` 独立于 `/search`**：搜索是全文/模糊，关联是结构化（symbol/sector 精确匹配），
  混在一个端点会让排序规则打架。
- **不放进 ChatAgent 文件面板**：#107 §1 已定，长文编辑与 graph 不适合塞进 files/browser tab。

## 代价

- P0 每次请求实时扫 `knowledge/`（最多 5 层、搜索最多 200 文件），大 vault 会变慢；
  `related` 需要读全部 `.md` 的 frontmatter，冷请求是 O(n)。vault 上万篇时再上索引。
- `frontmatter=null` 的容错会让前端多一个分支，但换来坏 YAML 不会让整棵树不可用。
- 编辑/保存推到 P1，意味着 P0 上线后用户能看不能改；这是刻意的切片。

## 何时重估

- vault 超过约 2000 篇或 `/related` 冷请求 > 500ms → 上迁移 0047 索引表 + 对账任务。
- 需要 graph / 反链 → 索引表是前置，一起做。
- 需要编辑 → 加 `PUT /knowledge/notes/{path}`（frontmatter 校验 + 原子写），
  并同时决定索引更新方式（同进程 hook 还是后台任务）。
- 中文全文搜索要质量 → P3 换 tantivy，`/search` 形状保持。

## 明确不做（P0）

- 不做 graph、不改名、不删除、不做附件管理界面。
- 不做 CRDT / 实时协同；冲突以文件 mtime 为准。
- 不做外部 Obsidian vault 双向同步。

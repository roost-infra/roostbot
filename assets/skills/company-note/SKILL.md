---
name: company-note
description: "建一篇个股实体笔记：按模板写 knowledge/entities/<代码>-<名称>.md，强制 symbols，并链到所属板块。Triggers on 建个股笔记, company note, 公司档案, 个股卡片, 跟踪一只股票."
---

# Company Note

一只股票一篇 `entities/<代码>-<名称>.md`。它是这只票的**长期档案**：事实、来源、
跟踪指标与未解决的问题，不是一次性的观点。

## Availability in this deployment

价格与指数可用 `get_quote` / `get_daily_prices` / `get_market_overview`。财报、
公告、股东结构、一致预期在本部署没有数据源；需要时让用户提供，或写「未提供」。
永远不要编造财务数字。

## 命名与 frontmatter

- 路径：`entities/<代码>-<名称>.md`，例如 `entities/600519-贵州茅台.md`。
  同一只票只建一篇；先 `find_related_notes` / `list_knowledge_notes` 查重。
- `type` 必须是 `entity`，`symbols` **必须非空**（如 `600519.SH`）。工具会拒绝
  缺 `symbols` 的 entity——这是 issue #107 的硬约束，不是提示。
- `sectors` 写所属板块（可多个），`tags` 写主题（消费、护城河…）。
- `sources` 记录每个数字的来源（工具输出 id、URL、用户提供的文件）。

```json
{
  "path": "entities/600519-贵州茅台.md",
  "frontmatter": {
    "title": "贵州茅台",
    "type": "entity",
    "symbols": ["600519.SH"],
    "sectors": ["白酒"],
    "tags": ["消费", "护城河"],
    "sources": [],
    "confidence": "medium",
    "created": "2026-11-28",
    "updated": "2026-11-28"
  },
  "body": "## 概览\n…"
}
```

## Body template

按顺序写；没有资料的段落写「未提供」，不要删掉标题：

1. **概览**：主营、上市地、所属板块。
2. **业务与护城河**：收入来源、竞争位置、可验证的长期优势。
3. **财务**：能拿到的指标 + 口径 + 期间；没有就写未提供。
4. **估值与价格**：`get_quote` / `get_daily_prices` 的收盘与区间，注明日期。
5. **跟踪指标**：接下来看什么（价格位、事件、财报口径）。
6. **风险与反证**：什么会让当前理解失效。
7. **来源**：与 frontmatter `sources` 对应。

## Workflow

1. 查重：`find_related_notes({"symbol": "600519.SH"})`，已有就改写那一篇。
2. 没找到就 `write_knowledge_note` 建 entity（frontmatter + body）。
3. 把板块笔记链上：`link_knowledge_notes({"from": "entities/600519-贵州茅台.md",
   "to": "sectors/白酒.md"})`。板块笔记不存在也允许先留双链，后续再补。
4. `knowledge/index.md` 由服务端自动重建，不要手改。

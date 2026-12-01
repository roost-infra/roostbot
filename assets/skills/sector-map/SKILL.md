---
name: sector-map
description: "维护板块到个股的映射：写 knowledge/sectors/<板块>.md，强制 sectors，列出成分股并链到 entities。Triggers on 板块地图, sector map, 板块成分股, 板块笔记, 产业链梳理."
---

# Sector Map

一个板块一篇 `sectors/<板块>.md`。它回答「这个板块由哪些票组成、谁领涨、彼此
怎么关联」，并作为 `entities/…` 的聚合入口。

## Availability in this deployment

价格可用 `get_quote` / `get_daily_prices` / `get_market_overview`。板块成分、
行业分类、涨跌幅排名与资金流在本部署**没有数据源**：成分股名单只能来自用户提供
的表格/截图或已知的公司笔记。缺数据时明确写「未提供」，不要把猜测写成成分股。

## 文件与 frontmatter

- 路径：`sectors/<板块>.md`，例如 `sectors/白酒.md`。
- `type` 必须是 `sector`，`sectors` **必须非空**，且至少包含本篇板块名。
  工具会拒绝缺 `sectors` 的 sector 笔记。
- `symbols` 可以列本篇覆盖到的成分股；`tags` 写风格（高股息、周期、成长…）。
- `sources` 记录成分来源（用户表格、公司公告、既有笔记）。

```json
{
  "path": "sectors/白酒.md",
  "frontmatter": {
    "title": "白酒",
    "type": "sector",
    "sectors": ["白酒"],
    "symbols": ["600519.SH", "000858.SZ"],
    "tags": ["消费"],
    "sources": [],
    "confidence": "low",
    "created": "2026-11-28",
    "updated": "2026-11-28"
  },
  "body": "## 成分与分层\n…"
}
```

## Body template

1. **定义**：这个板块的边界（行业分类或自定义口径）。
2. **成分与分层**：龙头 / 二线 / 边缘；每只票用双链指向 `entities/…`。
3. **驱动因素**：需求、价格、政策、成本，写可验证的变量。
4. **关联板块**：上下游与替代关系，链到其它 `sectors/…`。
5. **跟踪清单**：价格/事件/指标。
6. **来源与缺口**：成分来源，哪些数据没拿到。

## Workflow

1. `find_related_notes({"sector": "白酒"})` 看已有板块笔记与相关实体。
2. 没有就 `write_knowledge_note` 建 sector 笔记（frontmatter + body）。
3. 对每只成分股：已有 entity 笔记就用 `link_knowledge_notes` 从板块链过去；
   没有就先用双链占位，或按 `company-note` 技能补建。
4. 反向补链：用 `link_knowledge_notes` 从 entity 链回板块，形成双向关系。
5. `knowledge/index.md` 由服务端按 `type` 自动重建，不要手改。

## Quality bar

- 成分股名单必须可追溯；没有来源就标「未提供」，不要凑数。
- 板块笔记的 `sectors` 是索引与 `find_related_notes` 的匹配键，不能省。
- 涨跌幅与资金流只在有数据时写，并注明 as-of 时间。

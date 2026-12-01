---
name: daily-review
description: "收盘复盘：把当天的指数、成交、涨跌家数与板块轮动写成 knowledge/daily/YYYY-MM-DD.md，并接上相关个股/板块笔记。Triggers on 收盘复盘, 今日复盘, daily review, market recap, 写日报, 盘中总结."
---

# Daily Review

收盘后写一篇**可回看的**复盘，落成 Vault 里的 `daily/YYYY-MM-DD.md`。它是当天
观察的存档，不是预测，也不是买卖建议。

## Availability in this deployment

指数与个股价格可用 `get_market_overview` / `get_daily_prices` / `get_quote` 获取。
涨跌家数、涨跌停池、龙虎榜、北向资金、板块资金流在本部署**没有数据源**：这些
数字只能来自用户粘贴的表格或截图，并在 `sources` 里写清来源与时间。拿不到就写
「unavailable」，不要估、不要补。

## Workflow

1. **确定日期。** 用用户给的交易日；没有就用最近一个已收盘交易日。不要把周末
   或未来日期写成发布日期。
2. **收集证据。** 指数收盘/涨跌幅/成交额来自 `get_market_overview`；个别标的用
   `get_quote` / `get_daily_prices`。用户提供的表格注明来源（东方财富 / 同花顺 /
   截图）与获取时间。
3. **找上下文。** 用 `find_related_notes` 按板块或个股查已有笔记；复盘里提到
   的标的尽量链到 `entities/…`，板块链到 `sectors/…`。
4. **写文件。** 调 `write_knowledge_note`，参数用结构化形式：

```json
{
  "path": "daily/2026-11-28.md",
  "frontmatter": {
    "title": "2026-11-28 复盘",
    "type": "daily",
    "symbols": ["600519.SH"],
    "sectors": ["白酒"],
    "tags": ["复盘", "缩量"],
    "sources": ["market_overview@2026-11-28T15:05+08:00"],
    "confidence": "medium",
    "created": "2026-11-28",
    "updated": "2026-11-28"
  },
  "body": "## 指数\n…\n\n## 板块\n…\n\n## 观察与明日验证\n…"
}
```

`symbols` / `sectors` 至少写当天真正讨论到的；没有就留空数组。正文建议固定四段：
指数、宽度与情绪、板块轮动、观察与明日验证。每段先给结论再给数字。

5. **补链。** 用 `link_knowledge_notes` 把复盘链到当天反复出现的实体/板块笔记，
   例如 `{"from": "daily/2026-11-28.md", "to": "sectors/白酒.md"}`。已有链接不会
   重复追加。
6. **不要手改 `knowledge/index.md`。** 每次写入后由服务端按 `type` 重新生成。

## Quality bar

- 数字与来源成对出现；没有来源的数字删掉。
- 区分「事实」与「解释」：事实写数据，解释写推断，`confidence` 反映后者。
- 同一天重复写会整文件覆盖；要补充就重写整篇，不要追加流水账。
